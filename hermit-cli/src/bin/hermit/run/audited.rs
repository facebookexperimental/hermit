/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `hermit run --audit=DIR`: what an audited run implies and refuses
//! (`crate::app::audit` describes the record it writes).
//!
//! An audited run's record must hold every input of the run, so each option
//! that would let a host input reach the guest unrecorded is refused by
//! name, with the way to run without it. Every refusal is a
//! [`PolicyRefusal`] (exit 122) and comes before the guest starts and before
//! stdin is read.

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use hermit::Backend;
use hermit::Error;
use reverie::process::ExitStatus;
use reverie::process::Output;

use super::GlobalOpts;
use super::ImageMountKind;
use super::NetworkingMode;
use super::PolicyRefusal;
use super::RunOpts;
use super::TMP_DIR;
use super::image_mount_kind;
use crate::app::audit::capture::CaptureFailure;
use crate::app::audit::capture::capture_writable_view;
use crate::app::audit::listing::Walked;
use crate::app::audit::listing::escape_bytes;
use crate::app::audit::objects::ObjectDir;
use crate::app::audit::record;
use crate::app::audit::record::Blob;
use crate::app::audit::record::Execution;
use crate::app::audit::record::ExecutionHermit;
use crate::app::audit::record::ListingRef;
use crate::app::audit::record::SCHEDULE_FILE;
use crate::app::audit::record::StepHermit;
use crate::app::audit::record::StepRecord;
use crate::app::audit::record::StepResult;
use crate::app::audit::record::TRACE_FILE;
use crate::app::audit::record::whole_output_digest;
use crate::app::image::OUTBOX_DIR;
use crate::app::image::RootfsVariant;

/// The guest path of the audited run's outbox.
pub(super) const OUTBOX: &str = "/outbox";

/// A refusal of an audited run: exit 122, with `message` as its text.
pub(super) fn refused(message: String) -> Error {
    Error::new(PolicyRefusal).context(message)
}

impl RunOpts {
    /// The record directory `--audit` names, if this run is audited.
    pub(crate) fn audit_dir(&self) -> Option<&Path> {
        self.audit.as_deref()
    }

    /// What `--audit` implies, applied once by the top-level parser before
    /// anything reads the options: `--strict`, and the fixed schedule
    /// destination below. Its other implication, the fixed default epoch,
    /// is the parser's not taking the host clock for an omitted `--epoch`
    /// (`crate::app::args_from_matches_with_schema`).
    pub(crate) fn apply_audit_implications(&mut self) {
        let Some(dir) = self.audit.clone() else {
            return;
        };
        self.strict = true;
        // A traced audited run implies its schedule at the fixed name
        // in the record directory (the trace's records name schedule
        // positions, and the record should hold the schedule they
        // name). The trigger is exactly: a trace, `--record-preemptions`
        // or `--record-preemptions-to` was given. The implication
        // mutates the parsed options after the parser captured the
        // given ones, so the captured inputs (and the step record)
        // never see it.
        let config = &mut self.det_opts.det_config;
        if config.access_trace.is_some()
            || config.record_preemptions
            || config.record_preemptions_to.is_some()
        {
            config.record_preemptions = true;
            if config.record_preemptions_to.is_none() {
                config.record_preemptions_to = Some(dir.join(SCHEDULE_FILE));
            }
        }
    }

    /// The image tree this run gets: the audited one, which holds an empty
    /// `/outbox`, for an audited run.
    pub(super) fn rootfs_variant(&self) -> RootfsVariant {
        if self.audit.is_some() {
            RootfsVariant::Audited
        } else {
            RootfsVariant::Plain
        }
    }

    /// Refuses, each by name, the options an audited run cannot record or
    /// does not support in this version (see `--audit`'s help).
    pub(super) fn refuse_unauditable_options(&self) -> Result<(), Error> {
        let Some(dir) = &self.audit else {
            return Ok(());
        };
        let refuse = |what: &str, remedy: &str| -> Result<(), Error> {
            Err(refused(format!("--audit refuses {what}. {remedy}")))
        };
        if self.image.is_none() {
            return refuse(
                "a run without --image: the record pins the guest's files by the image's \
                 content identity",
                "Pass --image=REFERENCE (an `oci-dir:` directory, a `docker-archive:` file or a \
                 podman store reference) with the files the program needs.",
            );
        }
        if self.application_backend.is_some() || self.runtime_backend() != Backend::Ptrace {
            return refuse(
                "a backend other than ptrace, on which audited runs are not qualified yet",
                "Run it with `hermit run`, without --backend.",
            );
        }
        if self.no_namespace || self.namespace_only {
            return refuse(
                "--no-namespace and --namespace-only: an audited run needs the image container",
                "Drop the option.",
            );
        }
        if self.verify || self.verify_run.is_some() {
            return refuse(
                "--verify and --verify-run in this version",
                "Record the run with --audit, and check the same command at L2 in a separate \
                 `hermit run --strict --verify --verify-strict --verify-json FILE` run.",
            );
        }
        if !self.bind.is_empty() {
            return refuse(
                "--bind: it gives the guest live host files, which the record cannot pin",
                "Put the files in the image instead.",
            );
        }
        for mount in &self.mount {
            if image_mount_kind(mount)? == ImageMountKind::Bind {
                return refuse(
                    &format!(
                        "the bind mount --mount {}: it gives the guest live host files, which \
                         the record cannot pin",
                        mount.spec
                    ),
                    "Put the files in the image, or use a tmpfs mount \
                     (--mount type=tmpfs,target=GUEST) for scratch space.",
                );
            }
            if mount.get_target().starts_with(OUTBOX) {
                return refuse(
                    &format!(
                        "--mount {}: {OUTBOX} is the audited run's own fresh, empty tmpfs",
                        mount.spec
                    ),
                    &format!(
                        "Mount under {TMP_DIR} or at a directory the image has; the guest can \
                         write anywhere under {OUTBOX} already."
                    ),
                );
            }
        }
        if self.tmp.is_some() {
            return refuse(
                "--tmp: the guest would see that host directory and leave files behind in it",
                "Drop --tmp: the guest's /tmp is private, and the record lists it.",
            );
        }
        if let Some((name, _)) = self.env.iter().find(|(_, value)| value.is_none()) {
            return refuse(
                &format!("--env {name} without a value: it passes the host's {name} to the guest"),
                &format!("Give the value: --env {name}=VALUE."),
            );
        }
        if self.network == NetworkingMode::Host {
            return refuse(
                "--network=host: the guest would read the outside network, which the record \
                 cannot hold",
                "Drop it: the default --network=local gives the guest its own loopback-only \
                 network. Fetch remote data into the image before the run.",
            );
        }
        if self.record_networking.is_some() || self.replay_networking.is_some() {
            return refuse(
                "--record-networking and --replay-networking: a network recording is an input \
                 the record does not hold",
                "Drop the option and fetch remote data into the image before the run.",
            );
        }
        if self.happens_before.is_some() {
            return refuse(
                "--happens-before: the specification is a host file the record does not hold",
                "Drop the option; record the run without a happens-before specification.",
            );
        }
        if self.det_opts.det_config.gdbserver || self.dap_listen.is_some() {
            return refuse(
                "a debugger (--gdbserver, --dap-listen): a live debugging session cannot be \
                 rerun from the record",
                "Debug the command without --audit.",
            );
        }
        let config = &self.det_opts.det_config;
        if config.replay_schedule_from.is_some() || config.replay_preemptions_from.is_some() {
            return refuse(
                "--replay-schedule-from and --replay-preemptions-from: the replayed record is a \
                 host file the step record does not hold, and in an image run Detcore reads it \
                 inside the image",
                "Drop the option; record the run without a replayed schedule.",
            );
        }
        // The trace and its schedule are opened host-side before the
        // image replaces the root (`trace_sinks`), so they are not
        // written from inside the image; their destinations must name
        // the fixed files in the record directory, so every traced
        // record looks the same and tracing never moves the step
        // identity.
        for (given, fixed) in [
            (config.access_trace.as_ref(), TRACE_FILE),
            (config.record_preemptions_to.as_ref(), SCHEDULE_FILE),
        ] {
            let Some(given) = given else { continue };
            let option = if fixed == TRACE_FILE {
                "--record-access-trace-to"
            } else {
                "--record-preemptions-to"
            };
            let resolved = match super::trace_sinks::absolutize(given) {
                Ok(path) => path,
                Err(err) => {
                    return refuse(
                        &format!("{option}={}: {err}", given.display()),
                        "Pass an absolute path.",
                    );
                }
            };
            let expected = match super::trace_sinks::absolutize(dir) {
                Ok(path) => path.join(fixed),
                Err(err) => {
                    return refuse(
                        &format!("--audit={}: {err}", dir.display()),
                        "Pass an absolute record directory.",
                    );
                }
            };
            if resolved != expected {
                return refuse(
                    &format!(
                        "{option}={}: an audited run's trace and schedule live at fixed \
                         names in the record directory, outside step.json",
                        given.display()
                    ),
                    &format!("Pass {option}={}.", expected.display()),
                );
            }
        }
        // An image run's container chroots into the image, so a file Hermit
        // writes there fails after the guest ran, or lands among the guest's
        // own files, where the record would list it as the guest's output.
        // The trace and schedule options are filtered out locally: their
        // sinks are host-side (above), while `options_trials_refuse`
        // keeps refusing both for analyze trials, which share one
        // destination across trials.
        let mut inside: Vec<&str> = self
            .options_detcore_writes_to_a_path()
            .into_iter()
            .filter_map(|(given, option)| given.then_some(option))
            .filter(|option| {
                *option != "--record-preemptions-to" && *option != "--record-access-trace-to"
            })
            .collect();
        if self.summary_json.is_some() {
            inside.push("--summary-json");
        }
        if config.work_span_report.is_some() {
            inside.push("--work-span-report");
        }
        if !inside.is_empty() {
            return refuse(
                &format!(
                    "{}: Hermit would write the file from inside the image, where it fails \
                     after the guest ran or lands among the guest's own files",
                    inside.join(", ")
                ),
                "Drop the option.",
            );
        }
        if self.backend_engagement_json.is_some() {
            return refuse(
                "--backend-engagement-json, which only a plain run writes",
                "Drop the option.",
            );
        }
        if self.no_sequentialize_threads || self.no_deterministic_io || self.strace_only {
            return refuse(
                "--no-sequentialize-threads, --no-deterministic-io and --strace-only, which \
                 --strict refuses; --audit implies --strict",
                "Drop the option.",
            );
        }
        refuse_unusable_record_dir(dir)
    }

    /// Refuses the global options an audited run cannot record:
    /// `--unsafe-ignore-host-seccomp`, which (as its help says) admits a host
    /// input the guest can observe and nothing records.
    pub(super) fn refuse_unauditable_global_options(
        &self,
        global: &GlobalOpts,
    ) -> Result<(), Error> {
        if self.audit.is_some() && global.unsafe_ignore_host_seccomp {
            return Err(refused(
                "--audit refuses --unsafe-ignore-host-seccomp: it admits an inherited seccomp \
                 filter, a host input the guest can observe and the record does not hold. \
                 Drop it, and run from a process without a seccomp filter."
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Refuses an audited run that would draw an input from the host, naming
    /// for each the option that supplies it. Called once every input is
    /// resolved, before the guest starts and before stdin is read. `--strict`
    /// already refuses an epoch from the host clock and a seed from
    /// `--seed-from=SystemRandom`; this adds what `--strict` lets through, the
    /// CPU profile auto chose from this host and the preemption timer this
    /// host turned off, because the record states that nothing came from the
    /// host.
    pub(super) fn refuse_audit_with_host_drawn_inputs(&self) -> Result<(), Error> {
        use crate::app::manifest::MAX_TIMESLICE_KEY;
        use crate::app::run_config::CPU_PROFILE_KEY;
        use crate::app::run_config::EPOCH_KEY;
        use crate::app::run_config::PID_BASE_KEY;
        use crate::app::run_config::SEED_KEY;

        if self.audit.is_none() {
            return Ok(());
        }
        let drawn = self.host_drawn_inputs();
        if drawn.is_empty() {
            return Ok(());
        }
        let remedies = drawn
            .iter()
            .map(|(key, source)| match key.as_str() {
                CPU_PROFILE_KEY => format!(
                    "the CPU profile, which auto chose from this host ({source}): pass \
                     --cpu-profile=PROFILE, for example --cpu-profile=x86-64-v2"
                ),
                MAX_TIMESLICE_KEY => "the preemption timer, which this host turned off because \
                                      it has no usable performance counter: pass \
                                      --max-timeslice=disabled to choose that, or run on a host \
                                      with an exact branch counter"
                    .to_owned(),
                EPOCH_KEY => "the epoch, from the host clock: pass --epoch".to_owned(),
                SEED_KEY => "the seed, from --seed-from=SystemRandom: pass --seed=N".to_owned(),
                PID_BASE_KEY => "the guest process ID base: pass --pid-base=N".to_owned(),
                other => format!("{other} ({source}): pass --{other} explicitly"),
            })
            .collect::<Vec<_>>()
            .join("; ");
        Err(refused(format!(
            "--audit records every input of the run, but this run would draw {remedies}"
        )))
    }

    /// Refuses an image whose own `/outbox` the audited run cannot mount on:
    /// a symlink, something other than a directory, or a directory with
    /// files in it. `rootfs` is the audited tree.
    pub(super) fn refuse_unusable_image_outbox(&self, rootfs: &Path) -> Result<(), Error> {
        let outbox = rootfs.join(OUTBOX_DIR);
        let meta = std::fs::symlink_metadata(&outbox)
            .map_err(|e| anyhow::anyhow!("cannot inspect the image's {OUTBOX}: {e}"))?;
        let problem = if meta.file_type().is_symlink() {
            Some("a symlink")
        } else if !meta.is_dir() {
            Some("not a directory")
        } else if std::fs::read_dir(&outbox)?.next().is_some() {
            Some("a directory with files in it")
        } else {
            None
        };
        match problem {
            None => Ok(()),
            Some(problem) => Err(refused(format!(
                "--audit keeps what the guest writes under {OUTBOX}, but this image's own \
                 {OUTBOX} is {problem}, so the run cannot give the guest an empty one there. \
                 Rebuild the image without {OUTBOX}, or with it as an empty directory."
            ))),
        }
    }

    /// Refuses a `--mount` target that the image does not have, outside
    /// `/tmp`: creating it would write into the image's cached tree
    /// (<https://github.com/facebookexperimental/hermit/issues/505>), which an
    /// audited run never does. `rootfs` is the audited tree and `target` the
    /// guest path.
    pub(super) fn refuse_missing_audit_mount_target(
        &self,
        rootfs: &Path,
        target: &Path,
    ) -> Result<(), Error> {
        if self.audit.is_none() || target.starts_with(TMP_DIR) {
            return Ok(());
        }
        let relative = target.strip_prefix("/").unwrap_or(target);
        if std::fs::symlink_metadata(rootfs.join(relative)).is_ok() {
            return Ok(());
        }
        Err(refused(format!(
            "--audit refuses --mount target {}: the image has no such path, and an audited run \
             never creates one in the image's cached tree. Mount under {TMP_DIR}, or at a \
             directory the image has.",
            target.display()
        )))
    }
}

/// What the container child of an audited run sends back: the guest's
/// status and output as a capturing run returns them, and the capture, its
/// [`Walked`] as JSON text. The container result travels in a format that is
/// not self-describing (bincode), which cannot carry the listing's optional
/// fields that serde skips when absent: decoding one misreads every byte
/// after it (measured: "UnexpectedVariant ... Option<T> ... found: 9").
type AuditedOutcome = (
    ExitStatus,
    Option<Output>,
    Option<detcore::TerminalOutcome>,
    Option<Result<String, CaptureFailure>>,
);

impl RunOpts {
    /// The guest paths an audited run can write, which its listing covers:
    /// the private `/tmp`, `/outbox` and each tmpfs `--mount`.
    fn audit_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![PathBuf::from(TMP_DIR), PathBuf::from(OUTBOX)];
        for mount in &self.mount {
            if matches!(image_mount_kind(mount), Ok(ImageMountKind::Tmpfs)) {
                roots.push(mount.get_target().to_path_buf());
            }
        }
        roots
    }

    /// The step record's `inputs`: the options this run was given, as a run
    /// manifest records them (outputs left out, `--audit` among them), with
    /// what `--audit` implied written out (`strict`, and the epoch, given or
    /// defaulted), and a local image's path made absolute, so that the record
    /// reruns from any directory.
    fn audit_inputs(&self) -> Result<crate::app::manifest::Inputs, Error> {
        use crate::app::run_config::EPOCH_KEY;
        let config = self.saved_run_config()?;
        let (mut global, mut run) = crate::app::run_config::to_manifest_parts(&config)?;
        crate::app::manifest::drop_outputs(&mut global, &mut run);
        // Recording is a semantic input, not an output: a run
        // that records (given, or implied by a trace or schedule
        // destination) states it in the step inputs, so traced
        // and schedule-only steps bind to the same effective
        // recording inputs and an untraced step differs by
        // exactly this input. Destinations stay outputs.
        if self.det_opts.det_config.record_preemptions {
            run.insert("record-preemptions".to_owned(), true.into());
        }
        run.insert("strict".to_owned(), true.into());
        run.insert(EPOCH_KEY.to_owned(), self.epoch_rfc3339().into());
        if let Some(serde_json::Value::String(image)) = run.get("image").cloned()
            && let Some((prefix, path)) = image.split_once(':')
            && matches!(prefix, "oci-dir" | "docker-archive")
            && !Path::new(path).is_absolute()
        {
            let absolute = std::path::absolute(path).map_err(|error| {
                anyhow::anyhow!("cannot make the --image path {path} absolute: {error}")
            })?;
            let absolute = absolute.to_str().ok_or_else(|| {
                anyhow::anyhow!("the --image path {} is not UTF-8", absolute.display())
            })?;
            run.insert("image".to_owned(), format!("{prefix}:{absolute}").into());
        }
        let host_drawn = self.host_drawn_inputs();
        if !host_drawn.is_empty() {
            // `refuse_audit_with_host_drawn_inputs` refused this run before
            // it started; a record that said otherwise would be false.
            return Err(refused(format!(
                "--audit cannot record this run: it drew {host_drawn:?} from the host"
            )));
        }
        Ok(crate::app::manifest::Inputs {
            global,
            run,
            host_drawn,
        })
    }

    /// The image's resolved identity for the record, with the reference as
    /// it was given (as `begin_manifest` records it), bound to this run so
    /// that the container refuses a tree of any other content.
    fn audit_image(
        &mut self,
        inputs: &crate::app::manifest::Inputs,
    ) -> Result<crate::app::manifest::Image, Error> {
        let image_ref = self
            .image
            .clone()
            .ok_or_else(|| refused("--audit needs --image".to_owned()))?;
        let mut image =
            crate::app::image::resolved_image_identity(&image_ref).map_err(|error| {
                refused(format!(
                    "--audit cannot bind the image's content identity for the record: {error:#}"
                ))
            })?;
        if image.reference.is_some()
            && let Some(serde_json::Value::String(supplied)) = inputs.run.get("image")
        {
            image.reference = Some(supplied.clone());
        }
        self.manifest_image = Some(image.clone());
        Ok(image)
    }

    /// `hermit run --audit=DIR`: runs the guest once, capturing its output and
    /// its writable view, writes the record to DIR, prints the guest's stdout
    /// and stderr, and returns the guest's status. A run that fails or is
    /// refused leaves no record; what it began in DIR is removed.
    pub(super) fn run_audited(&mut self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        let dir = self
            .audit
            .clone()
            .ok_or_else(|| anyhow::anyhow!("run_audited needs --audit"))?;
        let created_dir = std::fs::symlink_metadata(&dir).is_err();
        let result = self.run_audited_into(global, &dir);
        if result.is_err() {
            // `refuse_unusable_record_dir` admitted only a new or empty
            // directory, so everything in it is this run's.
            let _ = std::fs::remove_dir_all(dir.join("objects"));
            for file in [
                record::LISTING_FILE,
                record::STEP_FILE,
                record::EXECUTION_FILE,
                // A traced run's sinks are this run's too: a failed or
                // refused run leaves no partial trace beside no record.
                record::TRACE_FILE,
                record::SCHEDULE_FILE,
            ] {
                let _ = std::fs::remove_file(dir.join(file));
            }
            if created_dir {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        result
    }

    fn run_audited_into(&mut self, global: &GlobalOpts, dir: &Path) -> Result<ExitStatus, Error> {
        let started = std::time::SystemTime::now();
        // Read before the guest runs: a malformed embedded revision stops the
        // run here, with nothing written.
        let step_hermit = StepHermit::running()?;
        let binary_sha256 = step_hermit.binary_sha256.clone();
        let inputs = self.audit_inputs()?;
        let image = self.audit_image(&inputs)?;
        let guest_env = self
            .guest_command()?
            .get_captured_envs()
            .into_iter()
            .map(|(name, value)| {
                use std::os::unix::ffi::OsStrExt;
                (
                    escape_bytes(name.as_bytes()),
                    escape_bytes(value.as_bytes()),
                )
            })
            .collect::<Vec<_>>();
        let objects = std::sync::Arc::new(ObjectDir::create(dir)?);
        let roots = self.audit_roots();

        let mut options = self.clone();
        options.capture_launch_namespace_mounts();
        options.det_opts.det_config.annotated_priority_replay =
            options.annotated_priority_replay_admission()?;
        options.take_property_snapshot()?;
        let child_global = global.clone();
        let (outcome, _) = self.launch_in_container(
            std::sync::Arc::clone(&objects),
            "the audit record's object directory",
            self.run_timeout(),
            move |objects, identity, native| -> Result<AuditedOutcome, Error> {
                if native.is_some() {
                    return Err(Error::msg("native exec does not run audited runs"));
                }
                // The claim the run's finish reads too (`claims_determinism`):
                // one computation, so the two loss decisions agree.
                let claims_determinism = options.claims_determinism(super::RunCapture::Audited);
                let (status, output, outcome) = options
                    .run_in_container(&child_global, super::RunCapture::Audited, identity)
                    // A failed run names its losses, as a plain run's does
                    // (`apply_determinism_loss_contract`): among such failures
                    // is the refusal of a finished run's loss beneath a skid
                    // report, which says the reasons are named above.
                    .inspect_err(|_| {
                        super::print_determinism_loss_lines();
                    })?;
                if outcome.is_some() {
                    return Ok((status, output, outcome, None));
                }
                // A run that lost determinism is refused, as a plain run
                // refuses it, and leaves no record. The refusal crosses back
                // to the parent by its kind (`FailureKind::DeterminismLoss`),
                // as it does from beneath a skid report, so the run takes the
                // same class with or without one.
                if let Err(error) =
                    super::apply_determinism_loss_contract(claims_determinism, Ok(status))
                {
                    return Err(error.context("--audit records no run that lost determinism"));
                }
                let captured =
                    capture_writable_view(&roots, Path::new(OUTBOX), objects).and_then(|walked| {
                        serde_json::to_string(&walked).map_err(|error| CaptureFailure {
                            refusal: false,
                            message: format!("cannot encode the audited run's capture: {error}"),
                        })
                    });
                Ok((status, output, None, Some(captured)))
            },
        )?;
        let (status, output, terminal, captured) = outcome;
        if let Some(terminal) = terminal {
            return Err(Error::new(hermit::SchedulerEndedRun::new(terminal, output)));
        }
        let walked: Walked = match captured {
            Some(Ok(json)) => serde_json::from_str(&json).map_err(|error| {
                anyhow::anyhow!("cannot decode the audited run's capture: {error}")
            })?,
            Some(Err(failure)) if failure.refusal => return Err(refused(failure.message)),
            Some(Err(failure)) => return Err(Error::msg(failure.message)),
            None => return Err(Error::msg("the audited run returned no capture")),
        };
        let output =
            output.ok_or_else(|| Error::msg("the audited run returned no guest output"))?;

        // A traced audited run records only a complete trace: the
        // end line present, its event count matching the schedule
        // beside it. A write failure or a cap stop leaves no end
        // line (the run summary says why); the record is refused
        // and the failure cleanup removes record and sinks.
        if self.det_opts.det_config.access_trace.is_some() {
            verify_trace_complete(dir)?;
        }

        // The record, written once the guest's bytes are all in hand.
        let (stdout_digest, stdout_size) = objects.store(&output.stdout[..])?;
        let (stderr_digest, stderr_size) = objects.store(&output.stderr[..])?;
        let stdout = Blob {
            sha256: stdout_digest.to_string(),
            size: stdout_size,
        };
        let stderr = Blob {
            sha256: stderr_digest.to_string(),
            size: stderr_size,
        };
        let listing_bytes = walked.listing.canonical_bytes()?;
        let listing = ListingRef {
            schema: walked.listing.schema.clone(),
            sha256: detcore::Digest::new(&listing_bytes).to_string(),
            entries: walked.listing.entries.len(),
        };
        let exit = crate::app::manifest::Exit::from_status(status);
        let output_digest = whole_output_digest(&exit, &stdout, &stderr, &listing.sha256)?;
        let program = self.program_path();
        let step = StepRecord {
            schema: crate::app::manifest::SCHEMA_V5.to_owned(),
            kind: record::KIND_AUDITED.to_owned(),
            hermit: step_hermit,
            command: crate::app::manifest::Command {
                program: Some(program.to_str().map(str::to_owned).ok_or_else(|| {
                    refused(format!(
                        "--audit records the guest program as UTF-8, and {} is not",
                        program.display()
                    ))
                })?),
                args: self.args.clone(),
                cwd: None,
            },
            inputs,
            image,
            guest_env,
            stdin: None,
            result: StepResult {
                exit,
                stdout,
                stderr,
                listing,
                output: output_digest,
                kept: walked.kept.clone(),
                policy_refusals: Vec::new(),
            },
        };
        let step_bytes = step.canonical_bytes()?;
        // What this hermit writes, it must read back the same.
        anyhow::ensure!(
            StepRecord::parse(&step_bytes)? == step,
            "the step record this hermit encoded parses back differently"
        );
        let step_id = step.step_id()?;
        record::write_file(&dir.join(record::LISTING_FILE), &listing_bytes)?;
        record::write_file(&dir.join(record::STEP_FILE), &step_bytes)?;
        let host = serde_json::to_value(
            detcore_model::host_capability::HostCapabilitiesReport::probe(
                crate::app::host_capabilities::exact_branch_counter_verdict(),
            ),
        )?;
        let execution = Execution {
            schema: record::EXECUTION_SCHEMA.to_owned(),
            step: step_id.clone(),
            started: crate::app::manifest::rfc3339_utc(started),
            hermit: ExecutionHermit {
                binary_sha256,
                path: std::env::current_exe()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            },
            host,
            reproduction: None,
        };
        record::write_file(
            &dir.join(record::EXECUTION_FILE),
            &crate::app::audit::canonical_bytes(&execution)?,
        )?;

        // The guest's own streams, then Hermit's summary. The record is
        // complete, and nothing removes it from here on: a failure to print
        // (a closed pipe, a full disk) is reported, and the run still exits
        // with the guest's status.
        use std::io::Write;
        let failed = print_guest_streams(&output.stdout, &output.stderr);
        let mut err = std::io::stderr();
        if !failed.is_empty() {
            let _ = writeln!(
                err,
                "hermit: warning: cannot print {}; the record in {} is complete",
                failed.join(" or "),
                dir.display()
            );
        }
        let _ = writeln!(
            err,
            "hermit: step {step_id}  exit {}  kept {} file(s) from {OUTBOX}  listed {} path(s)",
            record::exit_text(&step.result.exit),
            step.result.kept.len(),
            step.result.listing.entries,
        );
        let _ = writeln!(
            err,
            "hermit: record written to {}; check it with: hermit reproduce {}",
            dir.display(),
            dir.display()
        );
        if self.det_opts.det_config.access_trace.is_some() {
            let _ = writeln!(
                err,
                "hermit: access trace written to {}; schedule written to {}",
                dir.join(record::TRACE_FILE).display(),
                dir.join(record::SCHEDULE_FILE).display()
            );
        }
        Ok(status)
    }
}

/// Refuse an audited record whose access trace is incomplete. The trace is
/// read whole by the access-trace reader: it must have its end line, the end
/// line's record count must equal the records between header and end, and
/// its event count must equal the stored rows of the schedule beside it,
/// counted by Detcore's recording reader in every schedule format.
fn verify_trace_complete(dir: &Path) -> Result<(), Error> {
    let incomplete = |why: String| {
        refused(format!(
            "--audit records no run whose access trace is incomplete: {why}"
        ))
    };
    let trace_path = dir.join(record::TRACE_FILE);
    let file = std::fs::File::open(&trace_path)
        .map_err(|error| incomplete(format!("cannot read {}: {error}", trace_path.display())))?;
    let trace = detcore_model::access_trace::read_access_trace(std::io::BufReader::new(file))
        .map_err(|error| {
            incomplete(format!(
                "{} is not a readable access trace: {error}",
                trace_path.display()
            ))
        })?;
    let Some(end) = trace.end else {
        return Err(incomplete("the trace has no end line".to_owned()));
    };
    let records = trace.records.len() as u64;
    if end.records != records {
        return Err(incomplete(format!(
            "its end line counts {} records, but the trace holds {records}",
            end.records
        )));
    }
    let schedule_path = dir.join(record::SCHEDULE_FILE);
    let events =
        detcore::preemptions::read_recorded_event_count(&schedule_path).map_err(|error| {
            incomplete(format!(
                "cannot count the events of the schedule {}: {error}",
                schedule_path.display()
            ))
        })?;
    if end.events != events {
        return Err(incomplete(format!(
            "its end line covers {} events, the schedule {events}",
            end.events
        )));
    }
    Ok(())
}

/// Prints the guest's stdout and stderr on this process's own, returning
/// what could not be printed.
fn print_guest_streams(stdout: &[u8], stderr: &[u8]) -> Vec<String> {
    use std::io::Write;
    let mut failed = Vec::new();
    let mut out = std::io::stdout().lock();
    if let Err(error) = out.write_all(stdout).and_then(|()| out.flush()) {
        failed.push(format!("the guest's stdout ({error})"));
    }
    let mut err = std::io::stderr().lock();
    if let Err(error) = err.write_all(stderr).and_then(|()| err.flush()) {
        failed.push(format!("the guest's stderr ({error})"));
    }
    failed
}

/// Refuses a record directory that exists and is not an empty directory: a
/// record is never written over another or mixed with other files.
fn refuse_unusable_record_dir(dir: &Path) -> Result<(), Error> {
    match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::anyhow!(
            "cannot inspect the --audit directory {}: {error}",
            dir.display()
        )),
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let mut entries = std::fs::read_dir(dir).map_err(|error| {
                anyhow::anyhow!(
                    "cannot read the --audit directory {}: {error}",
                    dir.display()
                )
            })?;
            if entries.next().is_some() {
                Err(refused(format!(
                    "--audit {} names a directory that is not empty; a record is never written \
                     over another or beside other files. Give a new or empty directory.",
                    dir.display()
                )))
            } else {
                Ok(())
            }
        }
        Ok(_) => Err(refused(format!(
            "--audit {} exists and is not a directory. Give a new or empty directory.",
            dir.display()
        ))),
    }
}

/// Admits an audited run's stdin: `/dev/null`, or a closed stdin. The guest
/// of an audited run reads an empty stdin, so any other stdin would be
/// dropped without a trace; it is refused instead, naming what it is.
pub(super) fn admit_audit_stdin(stdin: Option<File>) -> Result<(), Error> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::MetadataExt;

    let Some(stdin) = stdin else {
        return Ok(());
    };
    let meta = stdin.metadata()?;
    let null = std::fs::metadata("/dev/null")?;
    if meta.file_type().is_char_device() && meta.rdev() == null.rdev() {
        return Ok(());
    }
    // SAFETY: `isatty` only inspects the open descriptor.
    let what = if unsafe { libc::isatty(stdin.as_raw_fd()) } == 1 {
        "a terminal"
    } else if meta.file_type().is_fifo() {
        "a pipe"
    } else if meta.is_file() {
        "a file"
    } else if meta.file_type().is_socket() {
        "a socket"
    } else {
        "something other than /dev/null"
    };
    Err(refused(format!(
        "--audit gives the guest an empty stdin, and this run's stdin is {what}, whose input \
         would be dropped unrecorded. Run it with `< /dev/null`."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audited(extra: &[&str]) -> RunOpts {
        // A path nothing creates: a new record directory is admitted.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hermit-audit-unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let audit = format!("--audit={}", dir.display());
        let mut argv = vec![
            "hermit",
            "run",
            "--image=oci-dir:/nonexistent/image",
            audit.as_str(),
        ];
        argv.extend_from_slice(extra);
        argv.extend(["--", "/bin/true"]);
        let mut opts = super::super::run_opts_for(&argv);
        opts.apply_audit_implications();
        opts
    }

    /// `refuse_unauditable_options`'s answer to `extra`: the refusal's
    /// message, or, as the error, why it is not a policy refusal.
    fn refusal(extra: &[&str]) -> Result<String, String> {
        match audited(extra).refuse_unauditable_options() {
            Ok(()) => Err(format!("{extra:?}: admitted")),
            Err(error) if error.downcast_ref::<PolicyRefusal>().is_some() => {
                Ok(format!("{error:#}"))
            }
            Err(error) => Err(format!("{extra:?}: not a policy refusal: {error:#}")),
        }
    }

    /// The capture crosses from the container child in the container
    /// result's codec (bincode, legacy configuration). As JSON text it comes
    /// back intact, optional listing fields included; the `Walked` value
    /// itself does not, which is why it travels as text.
    #[test]
    fn the_capture_survives_the_container_result_codec() {
        use crate::app::audit::listing::Entry;
        use crate::app::audit::listing::EntryKind;
        use crate::app::audit::listing::Kept;
        use crate::app::audit::listing::LISTING_SCHEMA;
        use crate::app::audit::listing::Listing;

        let entry = |path: &str, sha256: Option<&str>, link: Option<usize>| Entry {
            path: path.to_owned(),
            kind: if sha256.is_some() {
                EntryKind::File
            } else {
                EntryKind::Dir
            },
            mode: "0644".to_owned(),
            uid: 0,
            gid: 0,
            size: sha256.map(|_| 4),
            sha256: sha256.map(str::to_owned),
            target: None,
            link,
            xattrs: Vec::new(),
        };
        let walked = Walked {
            listing: Listing {
                schema: LISTING_SCHEMA.to_owned(),
                entries: vec![
                    entry("/outbox", None, None),
                    entry("/outbox/a", Some("aa"), Some(1)),
                    entry("/outbox/b", Some("aa"), Some(1)),
                ],
            },
            kept: vec![Kept {
                path: "/outbox/a".to_owned(),
                sha256: "aa".to_owned(),
                size: 4,
            }],
        };
        let codec = bincode::config::legacy();
        let outcome: AuditedOutcome = (
            ExitStatus::Exited(3),
            None,
            None,
            Some(Ok(serde_json::to_string(&walked).unwrap())),
        );
        let bytes = bincode::serde::encode_to_vec(&outcome, codec).unwrap();
        let (decoded, used): (AuditedOutcome, usize) =
            bincode::serde::decode_from_slice(&bytes, codec).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded.0, ExitStatus::Exited(3));
        let Some(Ok(json)) = decoded.3 else {
            panic!("the capture did not come back");
        };
        assert_eq!(serde_json::from_str::<Walked>(&json).unwrap(), walked);

        // The control: the value itself, in the same codec, does not.
        let direct: Option<Result<Walked, CaptureFailure>> = Some(Ok(walked.clone()));
        let bytes = bincode::serde::encode_to_vec(&direct, codec).unwrap();
        let decoded = bincode::serde::decode_from_slice::<Option<Result<Walked, CaptureFailure>>, _>(
            &bytes, codec,
        );
        assert!(
            !matches!(decoded, Ok((Some(Ok(ref back)), _)) if *back == walked),
            "the listing now survives bincode itself: {decoded:?}"
        );
    }

    #[test]
    fn audit_implies_strict_and_selects_the_audited_tree() {
        let opts = audited(&[]);
        assert!(opts.strict);
        assert_eq!(opts.rootfs_variant(), RootfsVariant::Audited);
        opts.refuse_unauditable_options().unwrap();
        let plain = super::super::run_opts_for(&["hermit", "run", "--", "/bin/true"]);
        assert_eq!(plain.rootfs_variant(), RootfsVariant::Plain);
        assert!(plain.audit_dir().is_none());
    }

    #[test]
    fn each_unauditable_option_is_refused_by_name() {
        let mut wrong = Vec::new();
        for (extra, named) in [
            (&["--bind=/etc"][..], "--bind"),
            (
                &["--mount=type=bind,source=/etc,target=/srv"][..],
                "bind mount",
            ),
            (&["--mount=type=tmpfs,target=/outbox/x"][..], "/outbox"),
            (&["--tmp=/tmp/host-tmp"][..], "--tmp"),
            (&["--env=HOME"][..], "--env HOME"),
            (&["--network=host"][..], "--network=host"),
            (&["--record-networking=/tmp/t"][..], "--record-networking"),
            (&["--replay-networking=/tmp/t"][..], "--replay-networking"),
            (&["--happens-before=/tmp/hb.json"][..], "--happens-before"),
            (&["--verify"][..], "--verify"),
            (&["--verify-run=/tmp/v"][..], "--verify-run"),
            (
                &["--no-sequentialize-threads"][..],
                "--no-sequentialize-threads",
            ),
            (
                &["--replay-schedule-from=/tmp/s.json"][..],
                "--replay-schedule-from",
            ),
            (
                &["--replay-preemptions-from=/tmp/p.json"][..],
                "--replay-preemptions-from",
            ),
            (
                &["--record-preemptions-to=/tmp/r.json"][..],
                "--record-preemptions-to",
            ),
            (
                &["--stacktrace-event=1,/tmp/st.txt"][..],
                "--stacktrace-event",
            ),
            (
                &["--preemption-stacktrace-log-file=/tmp/ps.txt"][..],
                "--preemption-stacktrace-log-file",
            ),
            (
                &["--record-access-trace-to=/tmp/at.json"][..],
                "--record-access-trace-to",
            ),
            (&["--summary-json=/tmp/sum.json"][..], "--summary-json"),
            (
                &["--work-span-report=/tmp/ws.json"][..],
                "--work-span-report",
            ),
            (
                &["--backend-engagement-json=/tmp/b.json"][..],
                "--backend-engagement-json",
            ),
        ] {
            match refusal(extra) {
                Err(why) => wrong.push(why),
                Ok(message) => {
                    if !(message.starts_with("--audit refuses") && message.contains(named)) {
                        wrong.push(format!("{extra:?}: does not name {named}: {message}"));
                    }
                }
            }
        }
        // Every row is judged before the verdict, so an option let through
        // cannot hide another: the failure names each such row.
        assert!(
            wrong.is_empty(),
            "not refused by name:\n{}",
            wrong.join("\n")
        );
        // The values an audited run can record are accepted.
        audited(&["--env=A=1", "--mount=type=tmpfs,target=/tmp/scratch"])
            .refuse_unauditable_options()
            .unwrap();
        // Without a path, --stacktrace-event prints to Hermit's own stderr.
        audited(&["--stacktrace-event=1"])
            .refuse_unauditable_options()
            .unwrap();
    }

    /// Swapped fixed names inside the record directory itself refuse by
    /// name: the trace option naming DIR/schedule.json, the schedule option
    /// naming DIR/access-trace.jsonl. The directory is the record directory,
    /// so the swapped name is the only reason, and the remedy names the
    /// right fixed file there.
    #[test]
    fn swapped_fixed_names_in_the_record_directory_refuse() {
        let dir =
            std::env::temp_dir().join(format!("hermit-audit-unit-swap-{}", std::process::id()));
        let audit = format!("--audit={}", dir.display());
        for (given, option, fixed) in [
            (
                dir.join(SCHEDULE_FILE),
                "--record-access-trace-to",
                TRACE_FILE,
            ),
            (
                dir.join(TRACE_FILE),
                "--record-preemptions-to",
                SCHEDULE_FILE,
            ),
        ] {
            let flag = format!("{option}={}", given.display());
            let mut opts = super::super::run_opts_for(&[
                "hermit",
                "run",
                "--image=oci-dir:/nonexistent/image",
                audit.as_str(),
                flag.as_str(),
                "--",
                "/bin/true",
            ]);
            opts.apply_audit_implications();
            let error = opts.refuse_unauditable_options().unwrap_err();
            assert!(
                error.downcast_ref::<PolicyRefusal>().is_some(),
                "{flag}: not a policy refusal: {error:#}"
            );
            let message = format!("{error:#}");
            let remedy = format!("Pass {option}={}.", dir.join(fixed).display());
            assert!(message.contains(&remedy), "{flag}: {message}");
        }
    }

    /// `verify_trace_complete` reads the trace with the access-trace reader
    /// and counts the schedule with Detcore's recording reader: a complete
    /// trace whose end line covers the schedule's stored rows passes; a
    /// missing end line, a record count or an event count that disagrees,
    /// and a schedule that is not a recording each refuse by name.
    #[test]
    fn trace_completeness_is_read_through_the_typed_readers() {
        use detcore_model::access_trace::TraceEnd;
        use detcore_model::access_trace::TraceHeader;
        use detcore_model::access_trace::TraceRecord;
        let dir = tempfile::tempdir().unwrap();
        let schedule = dir.path().join(SCHEDULE_FILE);
        let tid = detcore::DetTid::from_raw(3);
        let mut writer = detcore::preemptions::PreemptionWriter::new(Some(schedule.clone()));
        writer.register_thread(tid, 1000);
        writer.insert_schedevent(detcore_model::schedule::SchedEvent::branches(tid, 10));
        writer.insert_schedevent(detcore_model::schedule::SchedEvent::branches(tid, 20));
        writer.flush().unwrap();
        let write_trace = |end: Option<TraceEnd>| {
            let mut text =
                serde_json::to_string(&TraceRecord::Header(TraceHeader::new(0))).unwrap();
            text.push('\n');
            if let Some(end) = end {
                text.push_str(&serde_json::to_string(&TraceRecord::End(end)).unwrap());
                text.push('\n');
            }
            std::fs::write(dir.path().join(TRACE_FILE), text).unwrap();
        };
        let verdict = || verify_trace_complete(dir.path()).map_err(|e| format!("{e:#}"));
        write_trace(Some(TraceEnd {
            events: 2,
            records: 0,
        }));
        assert_eq!(verdict(), Ok(()));
        write_trace(None);
        let refusal = verdict().unwrap_err();
        assert!(refusal.contains("the trace has no end line"), "{refusal}");
        write_trace(Some(TraceEnd {
            events: 2,
            records: 1,
        }));
        let refusal = verdict().unwrap_err();
        assert!(
            refusal.contains("counts 1 records, but the trace holds 0"),
            "{refusal}"
        );
        write_trace(Some(TraceEnd {
            events: 3,
            records: 0,
        }));
        let refusal = verdict().unwrap_err();
        assert!(
            refusal.contains("covers 3 events, the schedule 2"),
            "{refusal}"
        );
        std::fs::write(&schedule, b"not a recording").unwrap();
        write_trace(Some(TraceEnd {
            events: 2,
            records: 0,
        }));
        let refusal = verdict().unwrap_err();
        assert!(
            refusal.contains("cannot count the events of the schedule"),
            "{refusal}"
        );
    }

    #[test]
    fn a_traced_audited_run_implies_its_fixed_schedule() {
        // No trace, no schedule options: nothing is implied.
        let plain = audited(&[]);
        assert!(!plain.det_opts.det_config.record_preemptions);
        assert!(plain.det_opts.det_config.record_preemptions_to.is_none());

        // A trace at the fixed name is admitted and implies the
        // schedule at its fixed name.
        let dir =
            std::env::temp_dir().join(format!("hermit-audit-unit-traced-{}", std::process::id()));
        let trace = format!(
            "--record-access-trace-to={}",
            dir.join(TRACE_FILE).display()
        );
        let mut argv = [
            "hermit".to_owned(),
            "run".to_owned(),
            "--image=oci-dir:/nonexistent/image".to_owned(),
            format!("--audit={}", dir.display()),
            trace,
            "--".to_owned(),
            "/bin/true".to_owned(),
        ];
        let mut opts =
            super::super::run_opts_for(&argv.iter().map(|s| s.as_str()).collect::<Vec<_>>());
        opts.apply_audit_implications();
        opts.refuse_unauditable_options().unwrap();
        assert!(opts.det_opts.det_config.record_preemptions);
        assert_eq!(
            opts.det_opts.det_config.record_preemptions_to.as_deref(),
            Some(dir.join(SCHEDULE_FILE).as_path())
        );

        // A bare --record-preemptions implies the fixed destination
        // too, and the schedule alone is admitted.
        argv[4] = "--record-preemptions".to_owned();
        let mut opts =
            super::super::run_opts_for(&argv.iter().map(|s| s.as_str()).collect::<Vec<_>>());
        opts.apply_audit_implications();
        opts.refuse_unauditable_options().unwrap();
        assert_eq!(
            opts.det_opts.det_config.record_preemptions_to.as_deref(),
            Some(dir.join(SCHEDULE_FILE).as_path())
        );
    }

    #[test]
    fn the_global_unsafe_ignore_host_seccomp_is_refused_by_name() {
        use clap::Parser;
        let parse = |global: &[&str]| {
            let mut argv = vec!["hermit"];
            argv.extend_from_slice(global);
            argv.extend([
                "run",
                "--image=oci-dir:/nonexistent/image",
                "--audit=/tmp/never-created-audit-dir",
                "--",
                "/bin/true",
            ]);
            let args = crate::app::Args::try_parse_from(&argv).unwrap();
            let crate::app::Subcommand::Run(mut run) = args.command else {
                panic!("not run");
            };
            run.apply_audit_implications();
            (run, args.global)
        };
        let (run, global) = parse(&["--unsafe-ignore-host-seccomp"]);
        let error = run.refuse_unauditable_global_options(&global).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(
            format!("{error:#}").contains("--unsafe-ignore-host-seccomp"),
            "{error:#}"
        );
        let (run, global) = parse(&[]);
        run.refuse_unauditable_global_options(&global).unwrap();
    }

    #[test]
    fn a_run_without_an_image_is_refused_with_the_remedy() {
        let mut opts = super::super::run_opts_for(&[
            "hermit",
            "run",
            "--audit=/tmp/never-created-audit-dir",
            "--",
            "/bin/true",
        ]);
        opts.apply_audit_implications();
        let error = opts.refuse_unauditable_options().unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(
            format!("{error:#}").contains("--image=REFERENCE"),
            "{error:#}"
        );
    }

    #[test]
    fn the_record_directory_must_be_new_or_empty() {
        let parent = tempfile::TempDir::new().unwrap();
        let fresh = parent.path().join("fresh");
        refuse_unusable_record_dir(&fresh).unwrap();
        std::fs::create_dir(&fresh).unwrap();
        refuse_unusable_record_dir(&fresh).unwrap();
        std::fs::write(fresh.join("step.json"), b"{}").unwrap();
        let error = refuse_unusable_record_dir(&fresh).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(format!("{error:#}").contains("not empty"), "{error:#}");
        let file = parent.path().join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(
            format!("{:#}", refuse_unusable_record_dir(&file).unwrap_err())
                .contains("not a directory")
        );
    }

    #[test]
    fn only_dev_null_or_a_closed_stdin_is_admitted() {
        admit_audit_stdin(None).unwrap();
        admit_audit_stdin(Some(File::open("/dev/null").unwrap())).unwrap();
        let file = tempfile::tempfile().unwrap();
        let error = admit_audit_stdin(Some(file)).unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(format!("{error:#}").contains("a file"), "{error:#}");
        let (reader, _writer) = std::io::pipe().unwrap();
        let error =
            admit_audit_stdin(Some(File::from(std::os::fd::OwnedFd::from(reader)))).unwrap_err();
        assert!(format!("{error:#}").contains("a pipe"), "{error:#}");
        let zero = File::open("/dev/zero").unwrap();
        assert!(admit_audit_stdin(Some(zero)).is_err());
    }

    #[test]
    fn the_images_own_outbox_must_be_an_empty_directory() {
        let opts = audited(&[]);
        let rootfs = tempfile::TempDir::new().unwrap();
        let outbox = rootfs.path().join(OUTBOX_DIR);
        std::fs::create_dir(&outbox).unwrap();
        opts.refuse_unusable_image_outbox(rootfs.path()).unwrap();
        std::fs::write(outbox.join("f"), b"").unwrap();
        let error = opts
            .refuse_unusable_image_outbox(rootfs.path())
            .unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(format!("{error:#}").contains("files in it"), "{error:#}");
        std::fs::remove_dir_all(&outbox).unwrap();
        std::os::unix::fs::symlink("etc", &outbox).unwrap();
        assert!(
            format!(
                "{:#}",
                opts.refuse_unusable_image_outbox(rootfs.path())
                    .unwrap_err()
            )
            .contains("a symlink")
        );
    }

    #[test]
    fn a_mount_target_the_image_lacks_is_refused_outside_tmp() {
        let opts = audited(&[]);
        let rootfs = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(rootfs.path().join("srv")).unwrap();
        opts.refuse_missing_audit_mount_target(rootfs.path(), Path::new("/srv"))
            .unwrap();
        opts.refuse_missing_audit_mount_target(rootfs.path(), Path::new("/tmp/new"))
            .unwrap();
        let error = opts
            .refuse_missing_audit_mount_target(rootfs.path(), Path::new("/data"))
            .unwrap_err();
        assert!(error.downcast_ref::<PolicyRefusal>().is_some());
        assert!(format!("{error:#}").contains("/data"), "{error:#}");
        // Without --audit nothing is refused here.
        let plain = super::super::run_opts_for(&["hermit", "run", "--", "/bin/true"]);
        plain
            .refuse_missing_audit_mount_target(rootfs.path(), Path::new("/data"))
            .unwrap();
    }
}
