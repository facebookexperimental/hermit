/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::cell::RefCell;
#[cfg(test)]
use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::Args;
use colored::Colorize;
use hermit::Backend;
use hermit::Context;
use hermit::Error;
use hermit::HermitData;
use hermit::Shebang;
use nix::sys::signal::SaFlags;
use nix::sys::signal::SigAction;
use nix::sys::signal::SigHandler;
use nix::sys::signal::SigSet;
use nix::sys::signal::Signal;
use nix::sys::signal::sigaction;
use reverie::process::Command;
use reverie::process::Container;
use reverie::process::ExitStatus;
use reverie::process::Mount;
use reverie::process::MountFlags;

use super::container::IdentityGuard;
use super::container::PlanStep;
use super::container::PlannedMount;
use super::container::container_proc_mount;
use super::container::host_mount_rows;
use super::container::identity_hardening_mounts;
use super::container::is_below_dev_shm;
use super::container::namespace_container;
use super::container::private_dev_shm;
use super::container::private_devpts;
use super::container::private_mqueue;
use super::container::refuse_bind_from_host_dev_shm;
use super::container::refuse_binds_on_autofs;
use super::container::refuse_mounts_landing_on_root;
use super::gdb_client::CLIENT_EXITED_BEFORE_CONNECTING;
use super::gdb_client::GdbClientWatch;
use super::global_opts::GlobalOpts;
use super::record_envelope::RecordEnvelope;
use super::run::BaseEnv;
use super::run::NetworkingMode;
use super::run::apply_base_environment;
use super::run::parse_assignment;
use super::run::path_resolution_visits_prefix;
use super::verify::ComparedRun;
use super::verify::ComparisonOptions;
use super::verify::LogCompareStrictness;
use super::verify::SecondRun;
use super::verify::announce_verification_outcome;
use super::verify::compare_two_runs;
use super::verify::emit_compared_guest_output;
use super::verify::emit_refused_guest_output;
use super::verify::setup_double_run;
use super::verify::validate_log_level;
use super::verify::write_pending_verification_json;
use super::verify::write_verification_json;

#[derive(Debug)]
struct RecordOverlay {
    source: PathBuf,
    target: PathBuf,
}

type RecordPrepareCallback<'a> = &'a dyn Fn(&Path) -> Result<Option<PathBuf>, Error>;

#[derive(Clone, Copy)]
struct RecordPreparation<'a> {
    backend_name: &'static str,
    prepare: Option<RecordPrepareCallback<'a>>,
}

static TIMEOUT_MESSAGE: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
static TIMEOUT_MESSAGE_LEN: AtomicUsize = AtomicUsize::new(0);

extern "C" fn recording_timeout_handler(_signal: libc::c_int) {
    let len = TIMEOUT_MESSAGE_LEN.load(Ordering::Acquire);
    let message = TIMEOUT_MESSAGE.load(Ordering::Acquire);
    if !message.is_null() && len != 0 {
        // SAFETY: `message` is leaked before the timer is armed, and fcntl(2),
        // write(2), and _exit(2) are all async-signal-safe.
        unsafe {
            // Make stderr non-blocking before writing. If stderr is a pipe or
            // socket whose buffer is full, a blocking write(2) would wedge the
            // handler and never reach _exit, defeating the deadline. A dropped
            // diagnostic is acceptable; a hung timeout is not.
            let flags = libc::fcntl(libc::STDERR_FILENO, libc::F_GETFL);
            if flags != -1 {
                libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            libc::write(libc::STDERR_FILENO, message.cast(), len);
        }
    }

    // Exiting PID 1 tears down the isolated recording namespace and its tracees.
    // SAFETY: _exit(2) is async-signal-safe and does not run Rust destructors.
    unsafe { libc::_exit(124) }
}

struct RecordingDeadline {
    previous_handler: SigAction,
    // Whether SIGALRM was blocked in the inherited mask and must be re-blocked
    // when the deadline is disarmed.
    reblock_sigalrm: bool,
}

fn sigalrm_set() -> SigSet {
    let mut set = SigSet::empty();
    set.add(Signal::SIGALRM);
    set
}

impl RecordingDeadline {
    fn arm(timeout: Duration) -> Result<Self, Error> {
        let seconds: libc::c_uint = timeout
            .as_secs()
            .try_into()
            .map_err(|_| Error::msg("record timeout exceeds the platform alarm limit"))?;
        let message = Box::leak(
            format!(
                "Error: Recording timed out after {} seconds; the recording container was terminated\n",
                timeout.as_secs()
            )
            .into_boxed_str(),
        );
        TIMEOUT_MESSAGE.store(message.as_mut_ptr(), Ordering::Release);
        TIMEOUT_MESSAGE_LEN.store(message.len(), Ordering::Release);

        let action = SigAction::new(
            SigHandler::Handler(recording_timeout_handler),
            SaFlags::SA_RESETHAND,
            SigSet::empty(),
        );
        // SAFETY: the handler uses only async-signal-safe operations and remains
        // installed until this guard disarms the alarm.
        let previous_handler = unsafe { sigaction(Signal::SIGALRM, &action) }?;

        // A signal mask inherited from our parent may have SIGALRM blocked. If
        // it is, the alarm signal stays perpetually pending and the handler
        // never runs, silently disabling the deadline. Unblock SIGALRM so the
        // alarm is deliverable, and remember to restore the original state.
        let reblock_sigalrm = SigSet::thread_get_mask()
            .map(|mask| mask.contains(Signal::SIGALRM))
            .unwrap_or(false);
        if reblock_sigalrm {
            let _ = sigalrm_set().thread_unblock();
        }

        // SAFETY: the timeout is nonzero and fits c_uint.
        unsafe { libc::alarm(seconds) };

        Ok(Self {
            previous_handler,
            reblock_sigalrm,
        })
    }
}

impl Drop for RecordingDeadline {
    fn drop(&mut self) {
        // SAFETY: disarm the process-local alarm before restoring its handler.
        unsafe {
            libc::alarm(0);
            let _ = sigaction(Signal::SIGALRM, &self.previous_handler);
        }
        // Restore SIGALRM to its inherited blocked state without disturbing the
        // rest of the mask.
        if self.reblock_sigalrm {
            let _ = sigalrm_set().thread_block();
        }
        TIMEOUT_MESSAGE_LEN.store(0, Ordering::Release);
        TIMEOUT_MESSAGE.store(ptr::null_mut(), Ordering::Release);
    }
}

fn with_recording_deadline<T>(
    timeout: Duration,
    record: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let _deadline = RecordingDeadline::arm(timeout)?;
    record()
}

#[derive(Debug, Args, Clone)]
#[clap(group(clap::ArgGroup::new("verification").args(["verify", "verify_run"])))]
pub struct StartOpts {
    /// Program to run.
    #[clap(value_name = "PROGRAM", required = true)]
    program: Option<PathBuf>,

    /// The CPU the recorded guest sees: auto (the default), x86-64-v2 or
    /// x86-64-v3, offered only on qualified ptrace hosts. Here auto reads
    /// only declarations: x86-64-v2 unless the program, its interpreter
    /// or (for an image) the C library beside that interpreter declares
    /// x86-64-v3. It is resolved before recording, and the recording
    /// holds what it resolved to. The long help states what the
    /// qualification leaves uncovered.
    /// HERMIT_CPU_PROFILE supplies it when the flag is absent, as for `hermit
    /// run`; the flag wins.
    #[clap(long, value_enum, default_value = "auto", env = "HERMIT_CPU_PROFILE", long_help = detcore_model::cpu_profile::CPU_PROFILE_LONG_HELP)]
    cpu_profile: detcore_model::cpu_profile::CpuProfile,

    /// What `--cpu-profile auto` resolved to and why, logged once the
    /// recording's tracing starts.
    #[clap(skip)]
    auto_resolution: Option<String>,

    /// The C library beside the guest's interpreter whose x86-64-v3
    /// declaration auto resolved for, where only it declared, so an
    /// admission refusal can name the file that decided the profile.
    #[clap(skip)]
    auto_libc_path: Option<PathBuf>,

    /// The choice `--cpu-profile auto` made, where it is not the plain
    /// declared answer `cpu_profile_choice` reconstructs: a detail
    /// (the C library's name) only the choice itself holds. `None` for
    /// a named profile and for a declared one without a detail.
    #[clap(skip)]
    auto_choice: Option<hermit::cpu_profile_admission::ProfileChoice>,

    /// What else auto said, logged after [`Self::auto_resolution`].
    #[clap(skip)]
    auto_log: Vec<String>,

    /// Refuse to record (exit 122) on a host whose retired-conditional-branch counter
    /// fails Reverie's performance-counter validation, as `hermit run --strict` does: the
    /// ptrace record runtime reads its virtual clock and preemption points from that
    /// counter, so a replay could diverge from its recording for a hardware reason
    /// (<https://github.com/rrnewton/hermit/issues/3810>). That refusal is the flag's only
    /// effect. Recording does NOT run under `run --strict`'s configuration: see
    /// `hermit_cli::metadata::record_or_replay_config`, which deliberately sets
    /// `virtualize_time: false`, `deterministic_io: false`, `passthru_opt: true` and
    /// `panic_on_unsupported_syscalls: true`. A recorded guest therefore reads the REAL
    /// host clock, and two independent recordings of the same program observe different
    /// times. What `--verify` establishes is that a recording REPLAYS faithfully, not that
    /// two independent recordings agree.
    #[clap(long = "strict")]
    strict: bool,

    /// Arguments for the program.
    #[clap(value_name = "ARGS")]
    args: Vec<String>,

    /// Additionally append one or more environment variables to the recorded
    /// guest environment. If a name is provided without a value, pass that
    /// variable through from the host.
    #[clap(short = 'e', long, value_parser = parse_assignment, value_name = "name[=val]")]
    env: Vec<(String, Option<String>)>,

    /// The base environment presented to the recorded guest. This uses the
    /// same contract as `hermit run`; record and replay must not diverge merely
    /// because the manifest selected a different front door.
    #[clap(long, default_value = "host", value_name = "str")]
    base_env: BaseEnv,

    /// Mount a file, directory, or fresh filesystem for recording and an immediate verify replay.
    /// As for `hermit run`, every mount at `/` is refused, a bind of `/` itself included: Hermit
    /// does not enter a mount made at `/`.
    #[clap(long)]
    mount: Vec<Mount>,

    /// Select guest networking, with the same contract as `hermit run --network`. `local`
    /// (the default) gives the recording and its verify replay an isolated loopback
    /// interface; `host` exposes the host network to the recording. The choice is
    /// stored in the recording, and `hermit replay` replays in the same network,
    /// served to gdb or not, as does `--verify-with-gdbex`: a replay's gdbserver
    /// port is bound in the host's network namespace, where the gdb client reaches it.
    #[clap(long, alias = "net", value_name = "local|host")]
    network: Option<NetworkingMode>,

    /// `--pinned-cpu-dir` and `--pinned-cpu-notice`, as for `hermit run`. The
    /// recording and its verify replay are pinned to one CPU under the
    /// default policy, `--pinned-cpu=share`, unless `--no-pin-threads`.
    #[clap(flatten)]
    pinned_cpu_placement: super::pinned_cpu::PinnedCpuPlacementArgs,

    /// Do not pin the recording, or the replays this command runs
    /// (`--verify`, `--verify-run`), to a CPU: Linux places their threads and
    /// may migrate them, as under `hermit run --no-pin-threads`. For
    /// measuring whether recording and replay stay deterministic unpinned.
    /// `--pinned-cpu-dir` and `--pinned-cpu-notice` stay accepted and have no
    /// effect. A later `hermit replay` of the recording is pinned as usual.
    #[clap(long)]
    no_pin_threads: bool,

    /// How much of `/proc` the recorded guest sees, as for `hermit run --proc`
    /// (`minimal`, the default, or `standard`). The level is stored in the
    /// recording, and its replay runs at it.
    #[clap(
        long = "proc",
        default_value = "minimal",
        value_name = "minimal|standard"
    )]
    proc: detcore_model::config::ProcLevel,

    /// Schedule guest threads in chaos mode, as `hermit run --chaos` does. The
    /// recording stores the schedule and its replays follow it, so a failure
    /// that one seed provokes can be replayed under a debugger. Recording runs
    /// under its own configuration (`--strict` describes how it differs from
    /// `hermit run`), so a seed does not produce the interleaving it produces
    /// under `hermit run --chaos`.
    #[clap(long)]
    chaos: bool,

    /// Seed for `--chaos` scheduling (default 0). It seeds only the scheduler:
    /// the guest's random numbers are recorded.
    #[clap(long, alias = "sched-seed", value_name = "uint64", requires = "chaos")]
    seed: Option<u64>,

    /// Experimental: answer the chaos scheduler's choice points from this
    /// byte tape, as `hermit run --chaos --choice-tape` does. Hermit reads
    /// the tape before the container starts and the recording holds its own
    /// copy, so `hermit replay` follows the schedule the tape made without
    /// being given the tape again. Editing this file afterwards changes
    /// neither the recording nor its ordinary replay, though a split
    /// `--verify-replay-of` half that names the edited file is refused,
    /// since that command does read it. Byte 0, or an exhausted tape, takes
    /// the seeded
    /// choice, so an empty tape is the ordinary chaos recording. The tape
    /// answers choices under the recording configuration, whose choices are
    /// not the ones the same tape meets under `hermit run`. There is no
    /// `--choice-controller` here: a controller's answers are not recording
    /// content, so record from a tape, or capture a controller run with
    /// `hermit run --record-preemptions-to`.
    #[clap(long, value_name = "filepath", requires = "chaos")]
    choice_tape: Option<PathBuf>,

    /// Set the working directory for both recording and replay after mounts apply.
    #[clap(long, value_name = "path")]
    workdir: Option<String>,

    /// Directory where recorded syscall data is stored.
    #[clap(long, value_name = "DIR", env = "HERMIT_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Kill the recording if the guest does not finish within this many seconds.
    #[clap(long, value_name = "SECONDS")]
    record_timeout: Option<NonZeroU64>,

    /// After recording, immediately replays the command to verify that it works.
    /// This is useful for testing purposes where we often want to verify that
    /// recording was successful.
    ///
    /// The recording is deleted if the replay was successful.
    #[clap(long)]
    verify: bool,

    /// With --verify, write the verification verdict as a single JSON line to
    /// this path: `{"verified":bool,"bitwise_parity":bool,
    /// "verdict":"matched"|"diverged","comparison":{"strictness":
    /// "stripped"|"canonical","display_name":str,"compare_logs":bool,
    /// "compare_io_buffers":bool,
    /// "log_scope":
    /// "deterministic"|"info"|"full_trace","record_envelope":
    /// "all_records_v1","strip_lines":bool,
    /// "canonicalize_addresses":bool,"full_trace":bool,"exact_remainder":bool,
    /// "stripped_prefixes":[str],"canonicalizations":[str],"ignore_lines":bool,
    /// "skip_commit":bool,"skip_detlog":bool},"guest_exit_code":int|null,
    /// "guest_signal":int|null,"first_divergent_scheduler_turn":int|null,
    /// "first_divergent_virtual_nanoseconds":int|null,
    /// "first_divergent_record":int|null,"first_divergent_syscall":int|null}`.
    /// ALL FOUR divergence coordinates are emitted, and they are four
    /// DIFFERENT KEYSPACES that must never be compared across axes: one real
    /// divergence was record 7495, syscall 1074, scheduler turn 196 -- three
    /// numbers for one event. A consumer that reads a subset silently drops
    /// located evidence. This is the
    /// exit-code-independent verdict
    /// channel: `verified` reflects whether the record and replay runs matched,
    /// regardless of what the guest exited with, so a caller need not (and must
    /// not) infer the verdict from the process exit code. A record/replay parity
    /// ratchet must key on `bitwise_parity`, NOT `verified`: `bitwise_parity` is
    /// true only under the `canonical` (`BitwiseInfoV1`) policy — a full-INFO
    /// comparison inside a named canonical record envelope that strips only the
    /// real wall-clock prefix, canonicalizes host addresses to first-appearance
    /// ordinals, includes syscall output-buffer hashes, and compares everything
    /// else exactly (see --verify-strict) — rather than a stripped, content-blind,
    /// or opaque filtered match.
    #[clap(long, requires = "verify", value_name = "PATH")]
    verify_json: Option<PathBuf>,

    /// With --verify, compare the record and replay logs under the CANONICAL
    /// parity policy: strip only the real wall-clock timestamp prefix, canonicalize
    /// host memory addresses to first-appearance ordinals (tolerating an ASLR
    /// shift while still diverging on allocation-order or aliasing changes), and
    /// compare every INFO message's remaining bytes — virtual-time timestamps,
    /// raw syscall argument/result values, counts, sizes, flags — exactly. An
    /// explicit DEBUG/TRACE level remains captured for diagnostics but does not
    /// change the INFO verdict. Without this the
    /// default `--verify` normalizes away numbers, addresses, tmp paths, and
    /// timestamps before comparing, so a "verified" result asserts only stripped
    /// parity, not bitwise identity. A record/replay determinism ratchet keying on
    /// the verdict should set this so it cannot be silently weakened to a stripped
    /// comparison.
    #[clap(long, requires = "verification")]
    verify_strict: bool,

    /// One half of `--verify`, written to NEW_DIR, which must not exist: the
    /// recording, kept in NEW_DIR/recording, with its verification log, the
    /// guest's output and a verify-run.json record of how it ended. With
    /// `--verify-replay-of FIRST`, the replay of FIRST's recording instead.
    /// `hermit log-diff --verify-json REPORT FIRST NEW_DIR` compares the two
    /// as `--verify` compares its recording and replay, and writes the report
    /// `--verify --verify-json` writes. Give both halves the same options.
    #[clap(
        long,
        value_name = "NEW_DIR",
        conflicts_with_all = ["verify", "gdbex"]
    )]
    verify_run: Option<PathBuf>,

    /// With `--verify-run`, replay the recording in this `--verify-run`
    /// directory, instead of recording.
    #[clap(long, value_name = "FIRST", requires = "verify_run")]
    verify_replay_of: Option<PathBuf>,

    /// After recording, immediately replays the command to verify that it works
    /// With provided gdb command (passed by `-ex`).
    /// This is useful for testing purposes where we often want to verify that
    /// recording was successful with gdbserver enabled.
    ///
    /// The recording is deleted if the replay was successful.
    #[clap(long = "verify-with-gdbex", value_delimiter = ';')]
    gdbex: Vec<String>,

    /// Why this host's retired-branch counter is inexact, if it is. Only the
    /// `--strict` refusal and the warning without `--strict` consult it; tests
    /// replace it to reach both on a host whose counters pass.
    #[clap(skip = crate::app::host_capabilities::host_inexact_branch_counter as fn() -> Option<String>)]
    inexact_branch_counter: fn() -> Option<String>,
}

impl StartOpts {
    fn program(&self) -> &PathBuf {
        self.program
            .as_ref()
            .expect("Clap requires PROGRAM unless a record management subcommand is selected")
    }

    fn record_timeout(&self) -> Option<Duration> {
        self.record_timeout
            .map(|seconds| Duration::from_secs(seconds.get()))
    }

    /// The host path a guest path is read at in this launch's completed
    /// view: under a `--mount` target, its source (the file the guest
    /// sees); `None` where a mount with no source hides it. Outside every
    /// mount, the path itself.
    fn mapped_launch_path(&self, guest: &Path) -> Option<PathBuf> {
        for mount in self.mount.iter().rev() {
            if let Ok(suffix) = guest.strip_prefix(mount.get_target()) {
                return mount.get_source().map(|source| {
                    // An exact file bind has an empty suffix; joining it
                    // would append a separator and name `SOURCE/`, which
                    // no regular file can be read at.
                    if suffix.as_os_str().is_empty() {
                        source.to_path_buf()
                    } else {
                        source.join(suffix)
                    }
                });
            }
        }
        Some(guest.to_path_buf())
    }

    fn guest_command(&self) -> Result<Command, Error> {
        let mut command = Command::new(self.program());
        command.args(&self.args);
        if let Some(workdir) = &self.workdir {
            command.current_dir(workdir);
        }
        apply_base_environment(&mut command, &self.base_env, &self.env)?;
        Ok(command)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-696): Review /proc magic-link rejection for record overlays.
    fn resolve_record_target(&self, backend: &str) -> Result<PathBuf, Error> {
        let command = Command::new(self.program());
        let resolved = command.find_program().with_context(|| {
            format!(
                "Could not resolve program {:?} in PATH for {backend} preprocessing",
                self.program()
            )
        })?;
        if path_resolution_visits_prefix(&resolved, Path::new("/proc"))? {
            anyhow::bail!(
                "{backend} cannot safely overlay executable {} because its path resolves through \
                 /proc; use the executable's stable filesystem path",
                self.program().display()
            );
        }
        fs::canonicalize(&resolved).with_context(|| {
            format!(
                "failed to resolve {backend} executable {}",
                resolved.display()
            )
        })
    }

    fn prepare_record_overlay(
        &self,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<Option<RecordOverlay>, Error> {
        let Some(prepare) = preparation.prepare else {
            // No optional built-in preprocessor remains here. Preserve the
            // former unavailable-backend refusal until its CLI enum is retired.
            if let Some(backend) = global.backend
                && backend != Backend::Ptrace
            {
                backend.ensure_available()?;
                anyhow::bail!("record preprocessing requires its statically selected executable");
            }
            return Ok(None);
        };
        Backend::Ptrace.ensure_available()?;
        self.resolve_and_prepare_record_overlay(preparation.backend_name, prepare)
    }

    fn resolve_and_prepare_record_overlay(
        &self,
        backend: &str,
        prepare: RecordPrepareCallback<'_>,
    ) -> Result<Option<RecordOverlay>, Error> {
        let target = self.resolve_record_target(backend)?;
        Ok(prepare(&target)?.map(|source| RecordOverlay { source, target }))
    }

    /// The profile this recording holds and why, for its manifest: auto
    /// resolves by declarations alone (`declared`), the C library's
    /// included, never by the host
    /// ([`hermit::cpu_profile_admission::choose_record_auto`]).
    fn cpu_profile_choice(&self) -> hermit::cpu_profile_admission::ProfileChoice {
        use hermit::cpu_profile_admission::ProfileReason;
        if let Some(choice) = &self.auto_choice {
            return choice.clone();
        }
        hermit::cpu_profile_admission::ProfileChoice {
            profile: self.cpu_profile,
            reason: if self.auto_resolution.is_some() {
                ProfileReason::Declared
            } else {
                ProfileReason::Explicit
            },
            detail: None,
        }
    }

    /// This command with `--cpu-profile auto` resolved for `program`, a host
    /// path in this launch's completed view: `needs` and `why` from what the
    /// program and its interpreter declare
    /// ([`hermit::cpu_profile_admission::resolve_auto`]), and the answer of
    /// `choose` ([`hermit::cpu_profile_admission::choose_record_auto`]) for
    /// whether the program's C library declares x86-64-v3: a declared
    /// x86-64-v3 either way, admitted (or refused by name) afterwards as
    /// an explicit one is. That C library is read, through the same view,
    /// only for an `image`: a program that is not one keeps its own fault
    /// under the declarations' profile.
    fn with_auto_resolved(
        &self,
        program: &Path,
        image: bool,
        needs: detcore_model::cpu_profile::CpuProfile,
        why: String,
        choose: impl FnOnce(
            detcore_model::cpu_profile::CpuProfile,
            bool,
        ) -> Result<hermit::cpu_profile_admission::AutoChoice, String>,
    ) -> Result<Self, Error> {
        use hermit::cpu_profile_admission::ProfileReason;
        let libc_path = (image && needs != detcore_model::cpu_profile::CpuProfile::X86_64V3)
            .then(|| {
                hermit::cpu_profile_admission::v3_libc_path(program, |guest| {
                    self.mapped_launch_path(guest)
                })
            })
            .flatten();
        let auto = choose(needs, libc_path.is_some()).map_err(Error::msg)?;
        let mut resolved = self.clone();
        resolved.auto_libc_path = libc_path;
        resolved.cpu_profile = auto.choice.profile;
        resolved.auto_resolution = Some(
            if auto.choice.reason == ProfileReason::Declared && auto.choice.detail.is_none() {
                format!("--cpu-profile auto resolved to {needs}: {why}")
            } else if auto.choice.reason == ProfileReason::Declared {
                // (detail is Some here: the arm above took Declared with none)
                // The C library decided, so `why` (nothing exec'd first
                // declares more) would contradict the choice it follows.
                format!(
                    "--cpu-profile auto resolved to {}: {}",
                    auto.choice.profile,
                    auto.choice.because()
                )
            } else {
                format!(
                    "--cpu-profile auto resolved to {}: {}; {why}",
                    auto.choice.profile,
                    auto.choice.because()
                )
            },
        );
        // A declared choice is reconstructed by `cpu_profile_choice`
        // unless it carries a detail (only the C library's name),
        // which only the choice itself holds.
        if auto.choice.reason != ProfileReason::Declared || auto.choice.detail.is_some() {
            resolved.auto_log = auto.log;
            resolved.auto_choice = Some(auto.choice);
        }
        Ok(resolved)
    }

    /// Whether a verify match states x86-64-v3's residual for this
    /// recording: every x86-64-v3 recording states it, named or
    /// declared (record auto never asks the host, so no recording's
    /// v3 is host-admitted with the residual kept to its log and
    /// manifest the way `hermit run` keeps an admitted one's).
    fn states_v3_residual(&self) -> bool {
        self.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V3
    }

    /// Logs what `--cpu-profile auto` resolved to, and what else auto said,
    /// at debug level, once the recording's tracing has started, as `hermit
    /// run` logs its choice.
    fn log_auto_choice(&self) {
        if let Some(resolution) = &self.auto_resolution {
            tracing::debug!("{resolution}");
        }
        for line in &self.auto_log {
            tracing::debug!("--cpu-profile auto: {line}");
        }
    }

    /// The tape this command named, read here, before any container: the
    /// recording holds its own copy, so the path needs no visibility inside
    /// the container and cannot change under the recording.
    fn choice_tape_bytes(&self) -> Result<Option<Vec<u8>>, Error> {
        let Some(path) = &self.choice_tape else {
            return Ok(None);
        };
        fs::read(path).map(Some).map_err(|error| {
            Error::msg(format!(
                "--choice-tape {}: cannot read the tape: {error}. Name a readable file \
                 (an empty file gives the seeded recording).",
                path.display()
            ))
        })
    }

    /// What the recording stores for its replays to honor.
    fn record_options(&self) -> Result<hermit::RecordOptions, Error> {
        let choice_tape = self.choice_tape_bytes()?;
        let seed = self.seed.unwrap_or_default();
        Ok(hermit::RecordOptions {
            local_networking: self.network() == NetworkingMode::Local,
            proc_level: self.proc,
            cpu_profile: self.cpu_profile,
            schedule: match (self.chaos, &choice_tape) {
                (true, Some(bytes)) => hermit::RecordedSchedule::ChaosChoiceTape {
                    seed,
                    tape: detcore::Digest::new(bytes),
                },
                (true, None) => hermit::RecordedSchedule::Chaos { seed },
                // Clap refuses a tape without --chaos.
                (false, _) => hermit::RecordedSchedule::Default,
            },
            choice_tape,
        })
    }

    /// Refuse a `--verify-replay-of` half that states a schedule which
    /// isn't the one its recording's metadata states. Both halves take the
    /// same options, and the replay schedules from the metadata alone, so a
    /// different seed, a different tape, or chaos where the recording has
    /// none would otherwise be silently ignored, and the comparison would
    /// claim a schedule neither half was given. The metadata is the
    /// authority here, as it is for `hermit replay`: a stray `choice-tape`
    /// file in a seeded recording states nothing. The digest inside the
    /// recorded schedule is what makes one equality cover the tape's bytes.
    fn refuse_another_schedule(&self, recorded: hermit::RecordedSchedule) -> Result<(), Error> {
        if !self.chaos {
            // Clap refuses --seed and --choice-tape without --chaos, so this
            // command states no schedule option at all.
            return Ok(());
        }
        let stated = self.record_options()?.schedule;
        if stated != recorded {
            return Err(
                Error::new(crate::app::container::PolicyRefusal).context(format!(
                    "HERMIT_RECORDED_SCHEDULE_MISMATCH: this command states {stated:?}, \
                     but the recording's metadata states {recorded:?}. The replay \
                     schedules from the recording, so the options here would be \
                     ignored; give both --verify-run halves the same --chaos, --seed \
                     and --choice-tape, or state no schedule and let the recording's \
                     stand."
                )),
            );
        }
        Ok(())
    }

    /// The network the recording (and an immediate replay of it) runs in.
    fn network(&self) -> NetworkingMode {
        self.network.unwrap_or(NetworkingMode::Local)
    }

    /// Whether the recording and the replays this command runs are pinned
    /// to one CPU: always, unless `--no-pin-threads`.
    fn pins_threads(&self) -> bool {
        !self.no_pin_threads
    }

    /// The private shared-memory filesystem (`GUEST_DEV_SHM`) the recording's
    /// container mounts, if any, and the caller's `--mount`s as its setup
    /// splits them: those below it, which go into the private one after it,
    /// then the others.
    fn dev_shm_split(&self) -> (Option<Mount>, Vec<&Mount>, Vec<&Mount>) {
        let dev_shm = private_dev_shm(self.mount.iter().map(Mount::get_target));
        let (into_dev_shm, user_mounts) = self
            .mount
            .iter()
            .partition(|mount| dev_shm.is_some() && is_below_dev_shm(mount.get_target()));
        (dev_shm, into_dev_shm, user_mounts)
    }

    /// The caller's `--mount`s as [`Self::mount_plan`] installs them, for
    /// [`refuse_mounts_landing_on_root`]: the others first, then the private
    /// shared-memory filesystem and the mounts that go into it.
    ///
    /// Hermit's own mounts are not part of it, and none of them moves a
    /// caller's step onto `/`, but for the one limit below:
    /// - the identity mounts come before the caller's: the staged `/etc`,
    ///   which mirrors the host's `/etc` at setup, its links recreated with
    ///   the same bodies, so a lookup through it resolves as on the host; and
    ///   the empty nscd directory, which only makes components missing, so a
    ///   target there fails at setup rather than land anywhere;
    /// - `backend_mounts` (e9patch's overlay of the rewritten program) come
    ///   after the caller's mounts, and precede only the steps into the
    ///   private shared-memory filesystem;
    /// - the private `/dev/mqueue` and `/dev/pts` come last, and a
    ///   caller's target below either is refused.
    ///
    /// The limit: the container's own `/proc` comes first, and the check
    /// answers a lookup below `/proc` from Hermit's own process at check time,
    /// while the setup answers its per-task links (`self`, `fd`, `cwd`,
    /// `task`) from the setup process in the guest's PID namespace. It has
    /// been so since the check's first revision.
    fn caller_mount_plan(&self) -> Vec<PlanStep<'_>> {
        fn caller(mount: &Mount) -> PlanStep<'_> {
            PlanStep::caller("--mount", mount.get_target(), mount, None)
        }
        let (dev_shm, into_dev_shm, user_mounts) = self.dev_shm_split();
        let mut plan: Vec<_> = user_mounts.into_iter().map(caller).collect();
        plan.extend(dev_shm.map(|mount| PlanStep::Fresh(mount.get_target().to_path_buf())));
        plan.extend(into_dev_shm.into_iter().map(caller));
        plan
    }

    /// The recording's mount plan, `/proc` first, installed by the container's
    /// setup and recorded in its init (`IdentityGuard::record_plan`):
    /// `identity_mounts`, the caller's mounts and `backend_mounts`, then the
    /// private shared-memory filesystem, which follows every mount sourced
    /// from a host path, as in `hermit run`, and precedes the mounts that go
    /// into it.
    fn mount_plan(
        &self,
        identity_mounts: Vec<PlannedMount>,
        backend_mounts: Vec<Mount>,
    ) -> Result<Vec<PlannedMount>, Error> {
        let (dev_shm, into_dev_shm, user_mounts) = self.dev_shm_split();
        let mut plan = vec![PlannedMount::hermit(container_proc_mount())];
        plan.extend(identity_mounts);
        plan.extend(user_mounts.into_iter().cloned().map(PlannedMount::hermit));
        plan.extend(backend_mounts.into_iter().map(PlannedMount::backend));
        plan.extend(dev_shm.map(PlannedMount::hermit));
        plan.extend(
            into_dev_shm
                .into_iter()
                .map(|mount| PlannedMount::hermit(mount.clone().touch_target())),
        );
        plan.extend(
            private_mqueue(self.mount.iter().map(Mount::get_target))?.map(PlannedMount::hermit),
        );
        plan.extend(
            private_devpts(self.mount.iter().map(Mount::get_target))?.map(PlannedMount::hermit),
        );
        Ok(plan)
    }

    /// The recording's container, with `backend_mounts` (e9patch's overlay
    /// of the rewritten program) installed as a backend's own before the
    /// private shared-memory filesystem, so that their sources are still the
    /// host's.
    fn configured_container(
        &self,
        network: NetworkingMode,
        backend_mounts: Vec<Mount>,
    ) -> Result<(Container, IdentityGuard), Error> {
        // This subcommand's own flags under the default policy, never a policy
        // another subcommand of this process set.
        super::pinned_cpu::set_settings(
            self.pinned_cpu_placement
                .settings(super::pinned_cpu::PinnedCpuPolicy::Share, None),
        );
        let mut container = namespace_container(self.pins_threads(), None, false)?;
        network.configure(&mut container, false);
        let (mut identity_mounts, mut identity_guard) = identity_hardening_mounts(None)?;
        let (_, into_dev_shm, _) = self.dev_shm_split();
        for mount in &self.mount {
            let user_target = mount.get_target();
            if into_dev_shm.contains(&mount) {
                refuse_bind_from_host_dev_shm(mount)?;
            } else {
                identity_guard.discard_mounts_shadowed_by(&mut identity_mounts, user_target);
            }
            if mount.get_source().is_some() && super::container::is_bind_mount(mount) {
                identity_guard.add_user_bind(user_target, None, mount.get_source());
            }
        }
        let plan = self.mount_plan(identity_mounts, backend_mounts)?;
        identity_guard.set_plan(&mut container, plan)?;
        if let Some(workdir) = &self.workdir {
            container.current_dir(workdir);
        }
        Ok((container, identity_guard))
    }

    fn recording_container(
        &self,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<(Container, IdentityGuard), Error> {
        // The rewritten program over its original path: backend-owned
        // mounts, which the guest's mount table leaves out.
        let overlay = self
            .prepare_record_overlay(global, preparation)?
            .map(|overlay| {
                vec![
                    Mount::bind(&overlay.source, &overlay.target).readonly(),
                    Mount::new(overlay.target).flags(
                        MountFlags::MS_BIND | MountFlags::MS_REMOUNT | MountFlags::MS_RDONLY,
                    ),
                ]
            })
            .unwrap_or_default();
        self.configured_container(self.network(), overlay)
    }

    /// The `--verify-json` path this invocation will publish a verdict to, if
    /// any. See `RunOpts::verify_json_path`: the stamp must precede the
    /// top-level preflight, not merely `record_verify`'s first statement.
    pub(crate) fn verify_json_path(&self) -> Option<&Path> {
        self.verify.then_some(self.verify_json.as_deref()).flatten()
    }

    /// `--strict` on a host whose retired-branch counter is inexact: refused,
    /// with `hermit run --strict`'s message. Every recording runs on the ptrace
    /// record runtime, with or without e9patch preprocessing, and both read the
    /// virtual clock from that counter, so unlike `run` there is no backend to
    /// exempt.
    fn refuse_strict_with_inexact_branch_counter(&self, global: &GlobalOpts) -> Result<(), Error> {
        if !self.strict {
            return Ok(());
        }
        crate::app::run::refuse_an_inexact_branch_counter(
            global.backend.unwrap_or_default(),
            self.inexact_branch_counter,
        )
    }

    /// `main`'s branch-counter check before a recording, as
    /// `RunOpts::admit_branch_counter` makes it before a run:
    /// [`Self::refuse_strict_with_inexact_branch_counter`], and a recording
    /// without `--strict` on such a counter goes on and passes
    /// `run::warning_for_an_inexact_branch_counter` to `warn` (stderr in
    /// `main`), because its replay need not follow it. Every path of `main`
    /// that records makes this check first: the plain recording, `--verify`,
    /// the first run of `--verify-run`, and `--gdbex`.
    fn admit_branch_counter(
        &self,
        global: &GlobalOpts,
        warn: &mut dyn FnMut(&str),
    ) -> Result<(), Error> {
        self.refuse_strict_with_inexact_branch_counter(global)?;
        if let Some(warning) = crate::app::run::warning_for_an_inexact_branch_counter(
            crate::app::run::CounterReader::Recording,
            self.inexact_branch_counter,
        ) {
            warn(&warning);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn main(&self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        self.main_with_backend(global, &super::core_adapter::CoreApplicationAdapter)
    }

    pub fn main_with_backend<A: super::backend_hook::BackendAdapter>(
        &self,
        global: &GlobalOpts,
        adapter: &A,
    ) -> Result<ExitStatus, Error> {
        let prepare = |target: &Path| adapter.prepare_record_program(target);
        let preparation = RecordPreparation {
            backend_name: if A::PREPARES_RECORD {
                A::NAME
            } else {
                global.backend.unwrap_or_default().as_str()
            },
            prepare: if A::PREPARES_RECORD {
                Some(&prepare)
            } else {
                None
            },
        };
        self.main_with_preparation(global, preparation)
    }

    fn main_with_preparation(
        &self,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<ExitStatus, Error> {
        // First, as `hermit run` refuses it in its option validation: a
        // `--mount` at the root that the guest would not enter, before the
        // program is resolved through the mounts or anything is launched.
        // Then a bind the container could not make because of a host autofs
        // mount, which its container (`namespace_container`) makes unbindable.
        // Where a container child's choice session leaves a fault of
        // Hermit's own in the choice protocol it exits 125 with, as for
        // `hermit run`. Armed before either container of a verify pair; a
        // replay of a tape recording whose command named no tape arms it in
        // `replay_from`.
        if self.choice_tape.is_some() {
            super::choice_internal_note::arm()?;
        }
        refuse_mounts_landing_on_root(self.caller_mount_plan())?;
        refuse_binds_on_autofs(self.caller_mount_plan(), &host_mount_rows()?)?;
        // A `--verify-replay-of` run never execs the original program: it
        // replays the first run's recording, whose metadata names the
        // recorded profile. Classifying the (possibly changed or missing)
        // original here would refuse a replay that would have run, so
        // Auto is resolved only for a run that records.
        let replay_only = self.verify_replay_of.is_some();
        // `--cpu-profile auto` records the named profile it resolves to
        // (`hermit::cpu_profile_admission::resolve_auto`, and the host's
        // answer where the program's C library needs x86-64-v3:
        // `choose_record_auto`), so replay uses that profile and never
        // derives it again. The program, every interpreter hop and that C
        // library are read in this launch's completed view: a path under a
        // `--mount` target is read at its source, as the guest sees it,
        // never at the host file the target shadows.
        if self.cpu_profile == detcore_model::cpu_profile::CpuProfile::Auto && !replay_only {
            let found = self.guest_command()?.find_program().with_context(|| {
                format!("Could not resolve program {:?} in PATH", self.program())
            })?;
            let refuse = |why: String| {
                Error::new(crate::app::container::PolicyRefusal)
                    .context(format!("--cpu-profile auto refused: {why}"))
            };
            let program = self
                .mapped_launch_path(&found)
                .ok_or_else(|| refuse(format!("{} is hidden by a mount", found.display())))?;
            let mut image = true;
            let (profile, why) =
                match hermit::cpu_profile_admission::resolve_auto(&program, |guest| {
                    self.mapped_launch_path(guest)
                }) {
                    Ok(resolved) => resolved,
                    Err(why) => {
                        // A readable initial program that is neither an ELF
                        // image nor a script declares no ISA level, and its
                        // exec cannot succeed: it keeps its own ENOEXEC fault
                        // (which the recorder rejects with its explanation),
                        // under the profile an unmarked image gets. Anything
                        // else auto could not read or decide still refuses.
                        let not_an_image = matches!(
                            detcore::exec_record::script_interpreter(&program),
                            detcore::exec_record::Script::Not
                        ) && std::fs::File::open(&program)
                            .and_then(|mut file| {
                                use std::io::Read;
                                let mut magic = [0_u8; 4];
                                file.read_exact(&mut magic).map(|()| magic)
                            })
                            .is_ok_and(|magic| magic != *b"\x7fELF");
                        if !not_an_image {
                            return Err(refuse(why));
                        }
                        image = false;
                        (
                        detcore_model::cpu_profile::CpuProfile::X86_64V2,
                        "the initial executable is not an ELF image; its exec keeps its own fault"
                            .to_owned(),
                    )
                    }
                };
            return self
                .with_auto_resolved(&program, image, profile, why, |needs, libc_v3| {
                    Ok(hermit::cpu_profile_admission::choose_record_auto(
                        needs, libc_v3,
                    ))
                })?
                .main_with_preparation(global, preparation);
        }
        if !replay_only {
            // The recording check, not only the replay one: the
            // legacy table is refused here, before any host
            // qualification or container work, not only once the
            // recorder is reached.
            hermit::cpu_profile_admission::check_record(self.cpu_profile).map_err(|refusal| {
                Error::new(crate::app::container::PolicyRefusal).context(refusal.to_string())
            })?;
        }
        // A replay-only run likewise never qualifies this invocation's
        // requested v3: the recording's own profile is selected and, if v3,
        // qualified from its metadata before the replay's container
        // (`replay_from`). An unused ambient request must not refuse a
        // replayable v2 recording on a host that cannot qualify for v3
        // (https://github.com/rrnewton/hermit/pull/4709).
        if !replay_only && self.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V3 {
            if self.states_v3_residual() {
                super::verify::CPU_PROFILE_V3_RAN.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            // Qualify here, before any container: a refusal ends the command at
            // once, and the recorder and replayer reuse the result.
            let request = hermit::cpu_profile_admission::record_or_replay_request(false);
            let refuse = |refusal| {
                let context = match &self.auto_libc_path {
                    Some(libc) => format!(
                        "--cpu-profile x86-64-v3 refused: {refusal}; auto chose x86-64-v3 \
                         because the C library at {} declares that it needs x86-64-v3 or above; \
                         pass --cpu-profile=x86-64-v2 if the guest really runs at x86-64-v2",
                        libc.display()
                    ),
                    None => format!("--cpu-profile x86-64-v3 refused: {refusal}"),
                };
                Error::new(crate::app::container::PolicyRefusal).context(context)
            };
            if self.cpu_profile_choice().reason
                == hermit::cpu_profile_admission::ProfileReason::Explicit
            {
                hermit::cpu_profile_admission::admit(&request).map_err(refuse)?;
            } else {
                // As for `hermit run`: auto's x86-64-v3 logs the qualification's
                // announcement, which only a run that finds no cached pass
                // makes, with auto's other lines (`log_auto_choice`), never on
                // stderr. This process has admitted the host now, so the same
                // path admits it again without probing or announcing.
                let mut announced = Vec::new();
                hermit::cpu_profile_admission::admit_into_log(&request, &mut announced)
                    .map_err(refuse)?;
                if !announced.is_empty() {
                    let mut logged = self.clone();
                    logged.auto_log.extend(announced);
                    return logged.main_with_preparation(global, preparation);
                }
            }
        }
        if self.verify {
            validate_log_level(global)?;
            self.record_verify(global, preparation)
        } else if let Some(directory) = &self.verify_run {
            validate_log_level(global)?;
            self.record_verify_run(directory, global, preparation)
        } else if !self.gdbex.is_empty() {
            self.admit_branch_counter(global, &mut crate::app::tracing::write_stderr_diagnostic)?;
            self.record_verify_debug(global, preparation)
        } else {
            self.admit_branch_counter(global, &mut crate::app::tracing::write_stderr_diagnostic)?;
            let hermit = HermitData::from(self.data_dir.as_ref());
            let record_timeout = self.record_timeout();
            let record_options = self.record_options()?;

            let (mut container, identity_guard) = self.recording_container(global, preparation)?;

            // Parent-owned for BOTH deadline and unbounded spellings. No
            // metadata/last-id commit occurs before real successful completion.
            let data = hermit.create_recording_dir()?;
            let resources = format!("recording {} and identity mounts", data.path().display());
            let options = self.clone();
            let global = global.clone();
            let ((exit_status, outcome), (data, _identity)) = super::owned_container::run(
                &mut container,
                (data, identity_guard),
                resources,
                true,
                if record_timeout.is_some() {
                    "record.main.deadline"
                } else {
                    "record.main"
                },
                None,
                move |(data, identity)| {
                    let _guard = global.init_tracing();
                    options.log_auto_choice();
                    identity.record_plan()?;
                    let command = options.guest_command()?;
                    let mountinfo = identity.mount_provenance()?;
                    // A deadlocked guest's recording is finished and kept.
                    hermit::SchedulerEndedRun::status_of(match record_timeout {
                        Some(timeout) => with_recording_deadline(timeout, || {
                            hermit::record_to_with_mountinfo(
                                command,
                                data.path(),
                                mountinfo,
                                record_options.clone(),
                            )
                        }),
                        None => hermit::record_to_with_mountinfo(
                            command,
                            data.path(),
                            mountinfo,
                            record_options.clone(),
                        ),
                    })
                },
            )?;
            // A deadlocked guest's recording is kept like any other: its
            // replay deadlocks at the same point. Its status is
            // `HERMIT_GUEST_DEADLOCK_EXIT`, reported below as the outcome.
            let recording = hermit.commit_recording(data, exit_status)?;
            // The recording also gets a manifest, the one format every kind of
            // recording shares (https://github.com/rrnewton/hermit/issues/4271).
            // `hermit replay` still reads metadata.json, which stays beside it.
            if let Err(error) = write_full_record_manifest(
                &hermit,
                recording.id,
                recording.exit_status,
                self.cpu_profile_choice(),
            ) {
                eprintln!(
                    "hermit record: WARNING: the recording's manifest was not written: {error:#}"
                );
            }

            // A recording that replay will refuse says so instead of offering
            // replay commands that would only print the refusal. The recording
            // ran in the container's process, so its metadata says whether.
            match hermit
                .recording_metadata(recording.id)
                .map(|metadata| metadata.replay_refused)
            {
                Ok(Some(reason)) => {
                    eprintln!(
                        "\n{}\n",
                        "RECORDING SAVED, BUT IT CANNOT BE REPLAYED".red().bold()
                    );
                    eprintln!(
                        "hermit record: WARNING: replay will refuse this recording: {reason}"
                    );
                    return Ok(recording.exit_status);
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "hermit record: WARNING: the recording's metadata could not be read back: {error:#}"
                ),
            }
            eprintln!("\n{}\n", "RECORDING COMPLETE!".yellow().bold());
            // A v3 recording replays only to the end: a GDB- or DAP-served
            // replay runs a gdbserver, which v3 refuses.
            let autopilot_only =
                self.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V3;
            for (label, command) in
                replay_hint_commands(&recording.id.to_string(), self.data_dir.as_deref())
                    .into_iter()
                    .take(if autopilot_only { 1 } else { 3 })
            {
                eprintln!(
                    "{}:\n\n    {}\n",
                    label.yellow().bold(),
                    command.blue().bold()
                );
            }

            if let Some(outcome) = outcome {
                return Err(Error::new(crate::app::container::SchedulerOutcome(
                    outcome, None,
                )));
            }
            Ok(recording.exit_status)
        }
    }

    /// This is called when `--verify` is passed to the command line.
    fn record_verify(
        &self,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<ExitStatus, Error> {
        // `record start` runs on the ptrace record runtime, whose virtual clock
        // is the retired-branch counter, and installs no PMU configuration of
        // its own, so Reverie's validation can run here.
        if self.verify_json.is_some() {
            crate::app::verify::record_exact_branch_counter(
                crate::app::run::branch_counter_verdict(),
            );
        }
        // Stamp an explicit no-result BEFORE any fallible work: the record and
        // replay steps below can fail long before a verdict exists, and a reused
        // --verify-json path must never keep showing a previous invocation's
        // green as though it described this one.
        if let Some(path) = &self.verify_json {
            write_pending_verification_json(path)?;
        }
        // After the pending report carries the counter verdict, so that a
        // refused recording still says which counter it would have read.
        self.admit_branch_counter(global, &mut crate::app::tracing::write_stderr_diagnostic)?;
        let strictness = self.verification_strictness();
        let ((global1, log1), (global2, log2)) =
            setup_double_run(global, "record", "replay", strictness)
                .context("Failed to create verification log files")?;

        let (mut recording_container, record_identity_guard) =
            self.recording_container(global, preparation)?;

        eprintln!(":: {}", "Recording...".yellow().bold());

        let temp_data_dir = tempfile::tempdir()?;
        let resources = format!(
            "verification recording {}, identity mounts and both logs",
            temp_data_dir.path().display()
        );
        let record_timeout = self.record_timeout();
        let record_options = self.record_options()?;
        let options = self.clone();
        let record_global = global1.clone();
        let (recording, (temp_data_dir, _record_identity, log1, log2)) =
            super::owned_container::run(
                &mut recording_container,
                (temp_data_dir, record_identity_guard, log1, log2),
                resources.clone(),
                true,
                "record_verify.record",
                None,
                move |(data, identity, _, _)| {
                    let _guard = record_global.init_tracing();
                    options.log_auto_choice();
                    identity.record_plan()?;
                    let command = options.guest_command()?;
                    let mountinfo = identity.mount_provenance()?;
                    emit_refused_guest_output(hermit::SchedulerEndedRun::output_of(
                        match record_timeout {
                            Some(timeout) => with_recording_deadline(timeout, || {
                                hermit::record_with_output_with_mountinfo(
                                    command,
                                    data.path(),
                                    mountinfo,
                                    record_options.clone(),
                                )
                            }),
                            None => hermit::record_with_output_with_mountinfo(
                                command,
                                data.path(),
                                mountinfo,
                                record_options.clone(),
                            ),
                        },
                    ))
                },
            )?;
        let (recording, recording_outcome) = recording;
        eprintln!(":: {}", "Replaying...".yellow().bold());
        let (mut replay_container, replay_identity) =
            self.configured_container(self.network(), Vec::new())?;
        let mounts = self.mount.clone();
        let replay_global = global2.clone();
        let (replay, (_data, _identity, log1, log2)) = super::owned_container::run(
            &mut replay_container,
            (temp_data_dir, replay_identity, log1, log2),
            resources,
            true,
            "record_verify.replay",
            None,
            move |(data, _, _, _)| {
                let _guard = replay_global.init_tracing();
                emit_refused_guest_output(hermit::SchedulerEndedRun::output_of(
                    hermit::replay_with_output_and_mounts(data.path(), &mounts),
                ))
            },
        )?;
        let (replay, replay_outcome) = replay;

        let status = conclude_record_replay(
            [&recording, &replay],
            [log1.into_temp_path(), log2.into_temp_path()],
            strictness,
            self.verify_json.as_deref(),
            false,
        )?;
        ended_pair_outcome(status, recording_outcome, replay_outcome)
    }

    fn verification_strictness(&self) -> LogCompareStrictness {
        if self.verify_strict {
            LogCompareStrictness::Canonical
        } else {
            LogCompareStrictness::Stripped
        }
    }

    /// `record start --verify-run DIR`: one half of `--verify`, the recording
    /// or (`--verify-replay-of`) its replay, run as `record_verify` runs it,
    /// with what its comparison reads written to DIR (`verify_run`).
    fn record_verify_run(
        &self,
        directory: &Path,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<ExitStatus, Error> {
        use super::verify_run;

        let strictness = self.verification_strictness();
        let first = self
            .verify_replay_of
            .as_deref()
            .map(verify_run::VerifyRunDirectory::read)
            .transpose()?;
        if let Some(first) = &first {
            first.recording()?;
        }
        let writer = verify_run::VerifyRunWriter::create(directory)?;
        let log_path = writer.path(verify_run::LOG);
        fs::File::create_new(&log_path)
            .with_context(|| format!("creating the verification log {}", log_path.display()))?;
        let mut run_global = global.clone();
        run_global.log_file = Some(log_path);
        run_global.log = Some(super::verify::verification_log_level(
            global.log, strictness, false,
        ));
        let exact_branch_counter = crate::app::run::branch_counter_verdict();
        let result = match &first {
            None => self
                .admit_branch_counter(global, &mut crate::app::tracing::write_stderr_diagnostic)
                .and_then(|()| {
                    self.record_into(
                        &writer.path(verify_run::RECORDING),
                        &run_global,
                        preparation,
                    )
                }),
            Some(first) => {
                self.replay_from(&first.directory().join(verify_run::RECORDING), &run_global)
            }
        };
        let (outcome, result) = match result {
            Ok((output, outcome)) => {
                writer.write(verify_run::STDOUT, &output.stdout)?;
                writer.write(verify_run::STDERR, &output.stderr)?;
                let (guest_deadlock, virtual_timeout_ns) =
                    detcore::TerminalOutcome::to_fields(outcome);
                (
                    verify_run::VerifyRunOutcome::Completed {
                        status: verify_run::recorded_status(output.status),
                        skid_overshoots: 0,
                        forwarded_syscalls: None,
                        guest_deadlock,
                        virtual_timeout_ns,
                    },
                    match outcome {
                        Some(outcome) => Err(Error::new(crate::app::container::SchedulerOutcome(
                            outcome, None,
                        ))),
                        None => Ok(output.status),
                    },
                )
            }
            Err(error) => (crate::app::run::verify_run_outcome_of(&error), Err(error)),
        };
        writer.commit(&verify_run::VerifyRunRecord {
            schema: verify_run::SCHEMA,
            backend: preparation.backend_name.to_string(),
            comparison: verify_run::RecordedComparison {
                strictness,
                diagnostic_full_trace: false,
                compare_io_buffers: hermit::RECORD_REPLAY_HASHES_IO_BUFFERS,
                virtualize_time: hermit::RECORD_REPLAY_VIRTUALIZES_TIME,
            },
            passthru_opt: false,
            epoch: verify_run::RECORDING_EPOCH.into(),
            exact_branch_counter: Some(exact_branch_counter),
            // Record/replay runs only on ptrace: startup is monitored.
            startup_unmonitored: Some(false),
            dbt: None,
            role: if first.is_some() {
                verify_run::RunRole::Replay
            } else {
                verify_run::RunRole::Record
            },
            outcome,
        })?;
        result
    }

    /// Record the guest into `data`, as `record_verify` records it, with
    /// the terminal outcome it ended with, if any.
    fn record_into(
        &self,
        data: &Path,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<(reverie::process::Output, Option<detcore::TerminalOutcome>), Error> {
        fs::create_dir(data).with_context(|| format!("creating {}", data.display()))?;
        let (mut container, identity_guard) = self.recording_container(global, preparation)?;
        eprintln!(":: {}", "Recording...".yellow().bold());
        let record_timeout = self.record_timeout();
        let record_options = self.record_options()?;
        let options = self.clone();
        let record_global = global.clone();
        let data = data.to_owned();
        let resources = format!(
            "verification recording {} and identity mounts",
            data.display()
        );
        let (recording, _identity) = super::owned_container::run(
            &mut container,
            identity_guard,
            resources,
            true,
            "record_verify_run.record",
            None,
            move |identity| {
                let _guard = record_global.init_tracing();
                identity.record_plan()?;
                let command = options.guest_command()?;
                let mountinfo = identity.mount_provenance()?;
                hermit::SchedulerEndedRun::output_of(match record_timeout {
                    Some(timeout) => with_recording_deadline(timeout, || {
                        hermit::record_with_output_with_mountinfo(
                            command,
                            &data,
                            mountinfo,
                            record_options.clone(),
                        )
                    }),
                    None => hermit::record_with_output_with_mountinfo(
                        command,
                        &data,
                        mountinfo,
                        record_options.clone(),
                    ),
                })
            },
        )?;
        Ok(recording)
    }

    /// Replay the recording in `data`, as `record_verify` replays it, with
    /// the terminal outcome it ended with, if any.
    fn replay_from(
        &self,
        data: &Path,
        global: &GlobalOpts,
    ) -> Result<(reverie::process::Output, Option<detcore::TerminalOutcome>), Error> {
        let recorded = hermit::Metadata::load(data)?.schedule;
        self.refuse_another_schedule(recorded)?;
        if recorded.has_choice_tape() {
            super::choice_internal_note::arm()?;
        }
        // A v3 recording's host qualification runs here, before the
        // container, as the recording's did: inside it, a cache miss would
        // put the probe's lines in the replay's log and its threads among the
        // guest's thread ids
        // (https://github.com/facebookexperimental/hermit/issues/118). Its
        // refusal is a policy refusal, as `hermit replay` reports it and as it
        // was from inside the container.
        hermit::qualify_host_for_replay(data, false).map_err(|error| {
            if error
                .chain()
                .any(|cause| cause.is::<hermit::cpu_profile_admission::CpuProfileRefusal>())
            {
                Error::new(crate::app::container::PolicyRefusal).context(error.to_string())
            } else {
                error
            }
        })?;
        eprintln!(":: {}", "Replaying...".yellow().bold());
        let (mut container, identity) = self.configured_container(self.network(), Vec::new())?;
        let mounts = self.mount.clone();
        let replay_global = global.clone();
        let data = data.to_owned();
        let resources = format!("verification replay {} and identity mounts", data.display());
        let (replay, _identity) = super::owned_container::run(
            &mut container,
            identity,
            resources,
            true,
            "record_verify_run.replay",
            None,
            move |_| {
                let _guard = replay_global.init_tracing();
                hermit::SchedulerEndedRun::output_of(hermit::replay_with_output_and_mounts(
                    &data, &mounts,
                ))
            },
        )?;
        Ok(replay)
    }

    /// This is called when `--verify-with-gdbex` is passed to the command line.
    fn record_verify_debug(
        &self,
        global: &GlobalOpts,
        preparation: RecordPreparation<'_>,
    ) -> Result<ExitStatus, Error> {
        let (mut container, identity_guard) = self.recording_container(global, preparation)?;

        eprintln!(":: {}", "Recording...".yellow().bold());

        let temp_data_dir = tempfile::tempdir()?;
        let record_timeout = self.record_timeout();
        let record_options = self.record_options()?;
        let options = self.clone();
        let record_global = global.clone();
        let resources = format!(
            "debug recording {}, identity mounts and GDB watcher",
            temp_data_dir.path().display()
        );
        let (_, (temp_data_dir, _identity)) = super::owned_container::run(
            &mut container,
            (temp_data_dir, identity_guard),
            resources.clone(),
            true,
            "record_verify_debug.record",
            None,
            move |(data, identity)| {
                let _guard = record_global.init_tracing();
                identity.record_plan()?;
                let command = options.guest_command()?;
                let mountinfo = identity.mount_provenance()?;
                hermit::SchedulerEndedRun::status_of(match record_timeout {
                    Some(timeout) => with_recording_deadline(timeout, || {
                        hermit::record_to_with_mountinfo(
                            command,
                            data.path(),
                            mountinfo,
                            record_options.clone(),
                        )
                    }),
                    None => hermit::record_to_with_mountinfo(
                        command,
                        data.path(),
                        mountinfo,
                        record_options.clone(),
                    ),
                })
                .map(|(status, _)| status)
            },
        )?;
        let data_dir = temp_data_dir.path();

        eprintln!(":: {}", "Replaying...".yellow().bold());

        // Find the path to the executable so that GDB can use it to resolve
        // symbols.
        let exe = data_dir.join("exe");
        let real_exe = Shebang::new(&exe).map_or(exe, |s| s.interpreter().into());

        // Any free port: this is mainly for tests, which can run in parallel.
        // Bound here, in the host's network namespace, before the container
        // exists, so the gdb client reaches it whatever network the replay
        // has (`hermit::gdbserver`).
        let bound_port = hermit::gdbserver::GdbPort::bind(0)?;
        let gdbserver_port = bound_port.port();

        // Run the gdb client outside of the PID namespace. This cannot be done
        // inside of the PID namespace because it would perturb the
        // deterministic PID allocation that is needed for the replay.
        let mut gdb_command = std::process::Command::new("gdb");
        gdb_command
            .arg(real_exe)
            .arg("-quiet")
            .arg("-iex")
            // don't prompt (dialog) when breakpoint symbol doesn't exist.
            .arg("set breakpoint pending on")
            .arg("-ex")
            .arg(format!("target remote :{}", gdbserver_port));
        for ex in &self.gdbex {
            gdb_command.arg("-ex").arg(ex);
        }
        // Make sure gdb always exit.
        gdb_command.arg("-batch");
        gdb_command.arg("--return-child-result");

        // TODO: For replay, we ought to construct the container from
        // `metadata.json`. That logic belongs in `hermit::replay`, but we have
        // to initialize logging inside the container because it may spawn a
        // thread. If we can guarantee that tracing won't spawn a thread, then
        // that restriction be lifted.
        // ⚠️ HAND THE CLIENT OVER BEFORE THE CONTAINER STARTS. The gdbserver
        // inside the container waits for this process with an UNBOUNDED accept,
        // so if it has already died the container blocks forever -- and the
        // `gdb_client.wait()` that would have noticed used to sit BELOW the `?`
        // on that container result, unreachable in exactly the case that needed
        // it. The watch owns the reap and releases the accept.
        let gdb_watch = GdbClientWatch::spawn(gdb_command, gdbserver_port)?;
        let (mut container, identity) = self.configured_container(self.network(), Vec::new())?;
        let guards = Rc::new(RefCell::new((
            temp_data_dir,
            identity,
            gdb_watch,
            Some(bound_port),
        )));
        let replay_global = global.clone();
        let mounts = self.mount.clone();
        let result = super::owned_container::run(
            &mut container,
            Rc::clone(&guards),
            resources,
            true,
            "record_verify_debug.replay",
            None,
            move |guards| {
                let _guard = replay_global.init_tracing();
                if let Some(port) = guards.borrow_mut().3.take() {
                    port.serve_next_gdbserver();
                }
                hermit::replay_with_gdbserver_and_mounts(
                    guards.borrow().0.path(),
                    gdbserver_port,
                    &mounts,
                )
            },
        );
        if result.as_ref().is_err_and(|e| {
            e.downcast_ref::<super::owned_container::ParentCleanupUnconfirmed>()
                .is_some()
        }) {
            return result.map(|(status, _)| status);
        }
        let finished = guards.borrow_mut().2.finish();
        match (result, finished) {
            (Ok((status, _)), Ok(_)) => Ok(status),
            (Ok(_), Err(watcher)) => Err(watcher),
            (Err(primary), Err(watcher)) => {
                Err(primary.context(format!("GDB watcher also failed: {watcher:#}")))
            }
            (Err(primary), Ok(true)) => Err(primary.context(CLIENT_EXITED_BEFORE_CONNECTING)),
            (Err(primary), Ok(false)) => Err(primary),
        }
    }
}

/// The replay commands offered after a successful `hermit record start`, as
/// `(label, command)` pairs in the order they are printed.
///
/// Plain playback comes first because a bare `hermit replay` starts an
/// interactive GDB session (see `ReplayOpts::main`), which is a debugging
/// tool, not the way to watch a recording run again. `--autopilot` replays to
/// the end without a debugger. `--dap-listen` serves the replay to an editor
/// or another Debug Adapter Protocol client, with stepBack (DEBUGGING.md). A
/// recording made with `--data-dir` (or `HERMIT_DATA_DIR`) is only found by a
/// replay given the same directory, so the directory is repeated in every
/// command.
/// Writes `DATA/<id>/manifest.json` for the syscall recording `id`, from its
/// metadata: the guest command, the recording's `RECORD_VERSION`, how the
/// guest ended, and the CPU profile it recorded and why (`cpu_profile`). A
/// syscall recording draws no input from the host that it does not record.
/// Its `inputs` name only a CPU profile auto chose by the host, which the
/// recording holds, in `host_drawn` as `hermit run`'s manifest names it.
fn write_full_record_manifest(
    hermit: &HermitData,
    id: hermit::Id,
    exit_status: ExitStatus,
    cpu_profile: hermit::cpu_profile_admission::ProfileChoice,
) -> Result<(), Error> {
    use super::manifest;
    let metadata = hermit.recording_metadata(id)?;
    let mut document = manifest::Manifest::new(
        id,
        manifest::Kind::FullSyscall,
        manifest::Command {
            program: Some(metadata.program.clone()),
            args: metadata.args.clone(),
            cwd: metadata.current_dir.to_str().map(str::to_owned),
        },
        manifest::Inputs {
            global: Default::default(),
            run: Default::default(),
            host_drawn: manifest::host_drawn_cpu_profile(Some(&cpu_profile))
                .into_iter()
                .collect(),
        },
    );
    document.exit = Some(manifest::Exit::from_status(exit_status));
    document.cpu_profile_residual = crate::app::manifest::residual_of(Some(&cpu_profile));
    document.cpu_profile = Some(cpu_profile);
    document.artifacts = Some(manifest::Artifacts {
        network_trace: None,
        syscall_recording: Some(manifest::SyscallRecording {
            record_version: serde_json::to_value(metadata.version)?,
            metadata: hermit::RECORDING_METADATA_NAME.to_owned(),
        }),
    });
    manifest::write(
        &hermit
            .data_dir()
            .join(id.to_string())
            .join(manifest::MANIFEST_NAME),
        &document,
    )
}

/// Compare a recording with its replay, publish the report to `verify_json`,
/// announce the verdict and return the status `record start --verify` exits
/// with. `record start --verify` reaches it after its replay, and `hermit
/// log-diff --verify-json` after reading the two `--verify-run` directories,
/// whose logs it owns (`caller_owns_logs`).
pub(super) fn conclude_record_replay(
    [recording, replay]: [&reverie::process::Output; 2],
    [log1, log2]: [tempfile::TempPath; 2],
    strictness: LogCompareStrictness,
    verify_json: Option<&Path>,
    caller_owns_logs: bool,
) -> Result<ExitStatus, Error> {
    let outcome = compare_two_runs(
        ComparedRun {
            output: recording,
            log: log1,
            label: "the recording",
        },
        ComparedRun {
            output: replay,
            log: log2,
            label: "the replay",
        },
        ComparisonOptions {
            verbose: false,
            strictness,
            compare_logs: true,
            diagnostic_full_trace: false,
            // Recording DOES enable the syscall output-buffer hash, so a
            // replay verdict here is a content-parity claim. It was not
            // before: this line and the recorder's own setting were two
            // independent hard-coded `false`s, and they are now one
            // constant precisely so they cannot drift apart again. See its
            // doc on `RECORD_REPLAY_HASHES_IO_BUFFERS`.
            compare_io_buffers: hermit::RECORD_REPLAY_HASHES_IO_BUFFERS,
            // Disclose the time policy this path actually runs under. It is
            // the SAME constant `record_or_replay_config` uses, so the report
            // cannot describe a policy the run did not use.
            virtualize_time: hermit::RECORD_REPLAY_VIRTUALIZES_TIME,
            keep_logs: false,
            match_overridden: false,
            failed_log_retention: (!caller_owns_logs)
                .then(super::verify::default_failed_verify_log_retention),
            record_envelope: RecordEnvelope::all_records_v1(),
            caller_owns_logs,
        },
    )?;

    // Emit the machine-readable verdict (if requested) before collapsing the
    // outcome to the historical exit-code convention, so the verdict is
    // recorded whether or not the runs matched and independent of the guest's
    // own exit status.
    if let Some(path) = verify_json {
        write_verification_json(path, &outcome)?;
    }
    announce_verification_outcome(
        &outcome,
        SecondRun::Replay,
        "Success: replay matched recording.",
        "Recording output did not match replay output!",
    );
    emit_compared_guest_output(outcome.verified(), recording, replay)?;

    outcome.into_exit_status()
}

fn replay_hint_commands(id: &str, data_dir: Option<&Path>) -> [(&'static str, String); 3] {
    let data_dir = data_dir.map_or_else(String::new, |dir| {
        format!(" --data-dir={}", shell_words::quote(&dir.to_string_lossy()))
    });
    [
        (
            "To replay it to the end",
            format!("hermit replay --autopilot{data_dir} {id}"),
        ),
        (
            "To replay it under GDB for debugging",
            format!("hermit replay{data_dir} {id}"),
        ),
        (
            "To debug it from an editor or another DAP client, with stepBack",
            format!("hermit replay --dap-listen=4711{data_dir} {id}"),
        ),
    ]
}

/// The outcome of a recording and its replay that the comparison matched: the
/// recording's status, which is the terminal outcome's when both runs ended
/// with the same one, then reported as that outcome (a deadlock under Hermit's
/// model or a virtual timeout), not as a guest result.
pub(crate) fn ended_pair_outcome(
    status: ExitStatus,
    recording: Option<detcore::TerminalOutcome>,
    replay: Option<detcore::TerminalOutcome>,
) -> Result<ExitStatus, Error> {
    if let Some(outcome) = recording
        && recording == replay
        && status.code() == Some(outcome.exit_status())
    {
        return Err(Error::new(crate::app::container::SchedulerOutcome(
            outcome, None,
        )));
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_hint_offers_plain_playback_before_the_gdb_session() {
        let id = "0123456789abcdef0123456789abcdef";
        let [(plain_label, plain), (gdb_label, gdb), (dap_label, dap)] =
            replay_hint_commands(id, None);
        assert_eq!(plain, format!("hermit replay --autopilot {id}"));
        assert_eq!(plain_label, "To replay it to the end");
        assert_eq!(gdb, format!("hermit replay {id}"));
        assert!(gdb_label.contains("GDB"), "{gdb_label}");
        assert_eq!(dap, format!("hermit replay --dap-listen=4711 {id}"));
        assert!(dap_label.contains("DAP"), "{dap_label}");

        let [(_, plain), (_, gdb), (_, dap)] =
            replay_hint_commands(id, Some(Path::new("/data/my recordings")));
        assert_eq!(
            plain,
            format!("hermit replay --autopilot --data-dir='/data/my recordings' {id}")
        );
        assert_eq!(
            gdb,
            format!("hermit replay --data-dir='/data/my recordings' {id}")
        );

        // Every offered command must parse as a real `hermit replay`
        // invocation, and only the plain one may select autopilot (no GDB).
        use clap::CommandFactory;
        for (command, autopilot) in [(&plain, true), (&gdb, false), (&dap, false)] {
            let matches = crate::app::Args::command()
                .try_get_matches_from(shell_words::split(command).unwrap())
                .unwrap_or_else(|e| panic!("{command}: {e}"));
            let replay = matches.subcommand_matches("replay").expect(command);
            assert_eq!(replay.get_flag("autopilot"), autopilot, "{command}");
            assert_eq!(
                replay.get_one::<PathBuf>("data_dir"),
                Some(&PathBuf::from("/data/my recordings")),
                "{command}"
            );
        }
    }

    #[test]
    fn replay_report_is_published_before_success_is_announced() {
        let source = include_str!("record_start.rs");
        let verification = source
            .split_once("let outcome = compare_two_runs(")
            .expect("record/replay comparison")
            .1;
        let publish = verification
            .find("write_verification_json(path, &outcome)")
            .expect("verification report publication");
        let announce = verification
            .find("announce_verification_outcome(")
            .expect("verification announcement");
        assert!(publish < announce);
        // The second half of record-mode verification is a replay, so its match
        // line must use the replay wording for the time note.
        let call = &verification[announce..];
        let call = &call[..call.find(");").expect("end of announcement call")];
        assert!(call.contains("SecondRun::Replay"), "{call}");
    }

    fn start_options(env: Vec<(String, Option<String>)>) -> StartOpts {
        StartOpts {
            program: Some(PathBuf::from("/bin/true")),
            cpu_profile: Default::default(),
            auto_resolution: None,
            auto_libc_path: None,
            auto_choice: None,
            auto_log: Vec::new(),
            strict: false,
            args: Vec::new(),
            env,
            base_env: BaseEnv::Host,
            mount: Vec::new(),
            network: None,
            pinned_cpu_placement: Default::default(),
            no_pin_threads: false,
            proc: Default::default(),
            chaos: false,
            choice_tape: None,
            seed: None,
            workdir: None,
            data_dir: None,
            record_timeout: None,
            verify: false,
            verify_json: None,
            verify_strict: false,
            verify_run: None,
            verify_replay_of: None,
            gdbex: Vec::new(),
            inexact_branch_counter: || None,
        }
    }

    /// `record start --strict` refuses an inexact retired-branch counter
    /// before it records anything, on each of `main`'s three recording paths
    /// (https://github.com/rrnewton/hermit/issues/3810). The recordings would
    /// go to a fresh data directory, which must stay empty.
    #[test]
    fn strict_record_refuses_an_inexact_branch_counter_before_it_records() {
        let global = <GlobalOpts as clap::Parser>::parse_from(["hermit"]);
        let data_dir = tempfile::tempdir().unwrap();
        for path in ["record", "verify", "verify-with-gdbex"] {
            let mut options = start_options(Vec::new());
            options.strict = true;
            options.data_dir = Some(data_dir.path().to_path_buf());
            match path {
                "verify" => options.verify = true,
                "verify-with-gdbex" => options.gdbex = vec!["continue".to_string()],
                _ => {}
            }
            options.inexact_branch_counter = || Some("SpecLockMap is enabled".to_string());
            let error = options.main(&global).expect_err(path);
            assert!(
                error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some(),
                "{path}: {error:#}"
            );
            let message = error.to_string();
            for expected in [
                "--strict",
                "`ptrace` backend",
                "SpecLockMap is enabled",
                "CPU ",
                "issues/3794",
            ] {
                assert!(
                    message.contains(expected),
                    "{path}: {expected:?}: {message}"
                );
            }
        }
        assert_eq!(
            fs::read_dir(data_dir.path()).unwrap().count(),
            0,
            "a refused recording leaves nothing behind"
        );
    }

    /// Set in the child process of
    /// [`record_start_takes_hermit_cpu_profile_when_the_flag_is_absent`]:
    /// the arguments after `start`, one per line.
    const RECORD_CPU_PROFILE_ARGS_IN_CHILD: &str = "HERMIT_TEST_RECORD_CPU_PROFILE_ARGS";

    /// `record start --cpu-profile` reads HERMIT_CPU_PROFILE exactly as `hermit
    /// run` does: unset is auto, the flag wins, and a value that names no
    /// profile is refused. Each parse runs in a child process given exactly
    /// the variable under test.
    #[test]
    fn record_start_takes_hermit_cpu_profile_when_the_flag_is_absent() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        if let Some(args) = std::env::var_os(RECORD_CPU_PROFILE_ARGS_IN_CHILD) {
            let args = args.into_string().unwrap();
            let argv = ["start"]
                .into_iter()
                .chain(args.lines().filter(|arg| !arg.is_empty()))
                .chain(["/bin/true"]);
            println!();
            match <Cli as clap::Parser>::try_parse_from(argv) {
                Ok(cli) => println!("cpu-profile={}", cli.start.cpu_profile.name()),
                Err(error) => println!("refused: {:?}", error.kind()),
            }
            return;
        }

        let test = format!(
            "{}::record_start_takes_hermit_cpu_profile_when_the_flag_is_absent",
            module_path!().split_once("::").unwrap().1
        );
        let parse = |variable: Option<&str>, args: &[&str]| -> String {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", &test, "--nocapture"])
                .env(RECORD_CPU_PROFILE_ARGS_IN_CHILD, args.join("\n"))
                .env_remove("HERMIT_CPU_PROFILE")
                .env_remove("HERMIT_DATA_DIR");
            if let Some(value) = variable {
                child.env("HERMIT_CPU_PROFILE", value);
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed; 0 failed;"),
                "the child for {variable:?} {args:?} did not run exactly once: {}\n{stdout}",
                output.status,
            );
            stdout
                .lines()
                .find(|line| line.starts_with("cpu-profile=") || line.starts_with("refused: "))
                .unwrap_or_else(|| panic!("the child printed no verdict:\n{stdout}"))
                .to_owned()
        };

        assert_eq!(parse(None, &[]), "cpu-profile=auto");
        assert_eq!(parse(Some("auto"), &[]), "cpu-profile=auto");
        assert_eq!(parse(Some("x86-64-v3"), &[]), "cpu-profile=x86-64-v3");
        assert_eq!(
            parse(Some("x86-64-v3"), &["--cpu-profile=x86-64-v2"]),
            "cpu-profile=x86-64-v2"
        );
        assert_eq!(parse(Some("x86-64-v4"), &[]), "refused: InvalidValue");
    }

    /// Without `--strict`, a recording on a counter that fails Reverie's
    /// validation goes on and writes the one warning line `hermit run` writes,
    /// because its replay need not follow it. With `--strict` it is refused and
    /// writes nothing, and a counter that passed writes nothing.
    #[test]
    fn a_recording_without_strict_warns_of_an_inexact_branch_counter() {
        let ptrace = <GlobalOpts as clap::Parser>::parse_from(["hermit"]);
        let admit = |options: &StartOpts| {
            let mut lines = Vec::new();
            let result = options
                .admit_branch_counter(&ptrace, &mut |line: &str| lines.push(line.to_owned()));
            (result, lines)
        };
        let inexact: fn() -> Option<String> = || Some("SpecLockMap is enabled".to_string());
        let mut options = start_options(Vec::new());
        options.inexact_branch_counter = inexact;
        let (result, lines) = admit(&options);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            lines,
            [crate::app::run::warning_for_an_inexact_branch_counter(
                crate::app::run::CounterReader::Recording,
                inexact
            )
            .unwrap()]
        );

        options.strict = true;
        let (result, lines) = admit(&options);
        assert!(
            result.is_err_and(|error| {
                error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some()
            }),
            "--strict refuses"
        );
        assert!(lines.is_empty(), "{lines:?}");

        options.strict = false;
        options.inexact_branch_counter = || None;
        let (result, lines) = admit(&options);
        assert!(result.is_ok() && lines.is_empty(), "{lines:?}");
    }

    /// The root check judges the mounts the recording's container really
    /// installs: `caller_mount_plan` names the same caller mounts, at the same
    /// targets, in the same order around the private shared-memory filesystem,
    /// as [`StartOpts::mount_plan`], which `configured_container` installs.
    #[test]
    fn the_root_checks_plan_agrees_with_the_recordings_mount_plan() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        let source = tempfile::tempdir().unwrap();
        let src = source.path().display().to_string();
        let shm = super::super::container::GUEST_DEV_SHM;
        for flags in [
            vec![
                format!("--mount=type=bind,source={src},target=/srv/r"),
                "--mount=type=tmpfs,target=/srv/r/t".to_string(),
            ],
            vec![
                format!("--mount=type=tmpfs,target={shm}/x"),
                format!("--mount=type=bind,source={src},target=/srv/s"),
            ],
        ] {
            let mut argv = vec!["start"];
            argv.extend(flags.iter().map(String::as_str));
            argv.push("/bin/true");
            let options = <Cli as clap::Parser>::try_parse_from(&argv).unwrap().start;
            let installed: Vec<Mount> = options
                .mount_plan(Vec::new(), Vec::new())
                .unwrap()
                .into_iter()
                .map(|planned| planned.mount)
                .collect();
            super::super::container::plan_agrees_with(&options.caller_mount_plan(), &installed)
                .unwrap_or_else(|why| panic!("{flags:?}: {why}"));
            // A recording's guest gets its own devpts, as a run's does, so a
            // recording cannot leak the host's pty numbers either.
            assert!(
                installed
                    .iter()
                    .any(|mount| mount.get_target() == Path::new("/dev/pts")),
                "{flags:?}: the recording's plan mounts no private /dev/pts"
            );
        }
    }

    /// The refusal needs `--strict` and an inexact counter, including the common
    /// ptrace record path before executable-selected e9patch preprocessing.
    #[test]
    fn record_refusal_needs_strict_and_an_inexact_counter() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        let parse = |args: &[&str]| <Cli as clap::Parser>::try_parse_from(args).unwrap().start;
        let ptrace = <GlobalOpts as clap::Parser>::parse_from(["hermit"]);
        let unreachable = || -> Option<String> { panic!("the counter is not consulted") };

        let mut options = parse(&["start", "/bin/true"]);
        assert!(!options.strict);
        options.inexact_branch_counter = unreachable;
        options
            .refuse_strict_with_inexact_branch_counter(&ptrace)
            .unwrap();

        let mut options = parse(&["start", "--strict", "/bin/true"]);
        assert!(options.strict);
        options.inexact_branch_counter = || None;
        options
            .refuse_strict_with_inexact_branch_counter(&ptrace)
            .unwrap();

        options.inexact_branch_counter = || Some("SpecLockMap is enabled".to_string());
        // The refusal under test is the counter's. Auto, the parsed default
        // (or whatever HERMIT_CPU_PROFILE names), would resolve /bin/true
        // first, and where that image declares x86-64-v3 the v3 host
        // qualification would refuse before the counter is consulted (and,
        // on a host that qualifies, would leave this process's admission
        // state behind for the other tests). x86-64-v2 needs no qualification,
        // so the counter's refusal is the first one this call can reach.
        options.cpu_profile = detcore_model::cpu_profile::CpuProfile::X86_64V2;
        let refused_before_preprocessing = |options: &StartOpts| {
            let prepare_calls = std::cell::Cell::new(0);
            let prepare = |_target: &Path| -> Result<Option<PathBuf>, Error> {
                prepare_calls.set(prepare_calls.get() + 1);
                panic!("an inexact counter reached e9patch record preprocessing");
            };
            let error = options
                .main_with_preparation(
                    &ptrace,
                    RecordPreparation {
                        backend_name: "e9patch",
                        prepare: Some(&prepare),
                    },
                )
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::app::container::PolicyRefusal>()
                    .is_some(),
                "{error:#}"
            );
            assert!(error.to_string().contains("`ptrace` backend"), "{error:#}");
            assert!(
                error.to_string().contains("SpecLockMap is enabled"),
                "{error:#}"
            );
            assert_eq!(
                prepare_calls.get(),
                0,
                "a refused recording reached preprocessing"
            );
        };
        refused_before_preprocessing(&options);

        // The same refusal after auto resolves a profile, on every host: a
        // readable program that is neither an ELF image nor a script declares
        // no ISA level, so auto falls back to x86-64-v2 and calls itself again
        // with that profile, which reaches the counter's refusal. The profile
        // is set to auto explicitly, not left to HERMIT_CPU_PROFILE.
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("not-an-image");
        std::fs::write(&program, b"not an image\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut options = parse(&["start", "--strict", program.to_str().unwrap()]);
        assert!(options.strict);
        options.cpu_profile = detcore_model::cpu_profile::CpuProfile::Auto;
        options.inexact_branch_counter = || Some("SpecLockMap is enabled".to_string());
        refused_before_preprocessing(&options);
    }

    /// `record start` pins the recording and the replays it runs to one CPU
    /// unless `--no-pin-threads`, as `hermit run` does. The placement
    /// settings, which are not policy, stay accepted with it.
    #[test]
    fn record_no_pin_threads_leaves_the_recording_unpinned() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        let pins = |args: &[&str]| {
            <Cli as clap::Parser>::try_parse_from(args)
                .unwrap()
                .start
                .pins_threads()
        };
        assert!(pins(&["start", "/bin/true"]));
        assert!(!pins(&["start", "--no-pin-threads", "/bin/true"]));
        assert!(!pins(&[
            "start",
            "--no-pin-threads",
            "--pinned-cpu-dir=/srv/hermit-cpu-locks",
            "--pinned-cpu-notice=off",
            "/bin/true",
        ]));
        assert!(!pins(&[
            "start",
            "--verify",
            "--no-pin-threads",
            "/bin/true"
        ]));
    }

    /// `record start` takes `run`'s networking contract, local by default,
    /// a gdb-served replay included.
    #[test]
    fn record_networking_defaults_to_local_like_run() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        let parse = |args: &[&str]| {
            <Cli as clap::Parser>::try_parse_from(args)
                .unwrap()
                .start
                .network()
        };
        assert_eq!(parse(&["start", "/bin/true"]), NetworkingMode::Local);
        assert_eq!(
            parse(&["start", "--network", "host", "/bin/true"]),
            NetworkingMode::Host
        );
        assert_eq!(
            parse(&["start", "--verify-with-gdbex", "continue", "/bin/true"]),
            NetworkingMode::Local
        );
        assert_eq!(
            parse(&[
                "start",
                "--network",
                "host",
                "--verify-with-gdbex",
                "continue",
                "/bin/true"
            ]),
            NetworkingMode::Host
        );
        assert_eq!(
            parse(&[
                "start",
                "--verify",
                "--verify-with-gdbex",
                "continue",
                "/bin/true"
            ]),
            NetworkingMode::Local
        );
        assert_eq!(
            parse(&[
                "start",
                "--network",
                "local",
                "--verify-with-gdbex",
                "continue",
                "/bin/true"
            ]),
            NetworkingMode::Local
        );
    }

    /// `--chaos` records a chaos schedule, seeded with 0 unless `--seed` (or
    /// its `hermit run` spelling `--sched-seed`) names another; `--seed` alone
    /// is refused, since it would record the default schedule.
    #[test]
    fn record_chaos_flags_choose_the_recorded_schedule() {
        #[derive(clap::Parser)]
        struct Cli {
            #[clap(flatten)]
            start: StartOpts,
        }
        let parse = |args: &[&str]| {
            <Cli as clap::Parser>::try_parse_from(args)
                .map(|cli| cli.start.record_options().unwrap().schedule)
        };
        assert_eq!(
            parse(&["start", "/bin/true"]).unwrap(),
            hermit::RecordedSchedule::Default
        );
        assert_eq!(
            parse(&["start", "--chaos", "/bin/true"]).unwrap(),
            hermit::RecordedSchedule::Chaos { seed: 0 }
        );
        assert_eq!(
            parse(&["start", "--chaos", "--seed", "16", "/bin/true"]).unwrap(),
            hermit::RecordedSchedule::Chaos { seed: 16 }
        );
        assert_eq!(
            parse(&["start", "--chaos", "--sched-seed=3", "/bin/true"]).unwrap(),
            hermit::RecordedSchedule::Chaos { seed: 3 }
        );
        assert!(parse(&["start", "--seed", "16", "/bin/true"]).is_err());

        // A tape records the tape schedule and carries the bytes the command
        // read; a tape without --chaos, and one that cannot be read, are
        // refused before anything launches.
        let dir = tempfile::tempdir().unwrap();
        let tape = dir.path().join("tape.bin");
        fs::write(&tape, [9, 0, 200]).unwrap();
        let tape_arg = format!("--choice-tape={}", tape.display());
        assert_eq!(
            parse(&["start", "--chaos", "--seed=4", &tape_arg, "/bin/true"]).unwrap(),
            hermit::RecordedSchedule::ChaosChoiceTape {
                seed: 4,
                tape: detcore::Digest::new(&[9, 0, 200]),
            }
        );
        assert!(parse(&["start", &tape_arg, "/bin/true"]).is_err());
        let missing = <Cli as clap::Parser>::try_parse_from([
            "start",
            "--chaos",
            "--choice-tape=/nonexistent/tape.bin",
            "/bin/true",
        ])
        .unwrap();
        let refusal = missing.start.record_options().unwrap_err();
        assert!(
            format!("{refusal:#}").contains("cannot read the tape"),
            "{refusal:#}"
        );
    }

    #[test]
    fn record_guest_command_applies_explicit_environment() {
        let options = start_options(vec![("RECORD_ENV_FIXTURE".into(), Some("value".into()))]);
        let command = options.guest_command().unwrap();
        assert!(
            command
                .get_captured_envs()
                .iter()
                .any(|(name, value)| name == "RECORD_ENV_FIXTURE" && value == "value")
        );
    }

    #[test]
    fn record_guest_command_can_use_the_run_minimal_environment_and_workdir() {
        let mut options = start_options(Vec::new());
        options.base_env = BaseEnv::Minimal;
        options.workdir = Some("/test".into());
        let command = options.guest_command().unwrap();
        let env = command.get_captured_envs();
        assert_eq!(command.get_current_dir(), Some(Path::new("/test")));
        assert_eq!(
            env.get(OsStr::new("HOME")).and_then(|value| value.to_str()),
            Some("/root")
        );
        assert_eq!(
            env.get(OsStr::new("USER")).and_then(|value| value.to_str()),
            Some("root")
        );
        assert_eq!(
            env.get(OsStr::new("LOGNAME"))
                .and_then(|value| value.to_str()),
            Some("root")
        );
        assert_eq!(
            env.get(OsStr::new("HOSTNAME"))
                .and_then(|value| value.to_str()),
            Some("hermetic-container.local")
        );
        assert_eq!(
            env.get(OsStr::new("ASAN_OPTIONS"))
                .and_then(|value| value.to_str()),
            Some("detect_leaks=0")
        );
        assert!(!env.contains_key(OsStr::new("PWD")));
        assert!(!env.contains_key(OsStr::new("OLDPWD")));
    }

    #[test]
    fn record_guest_command_refuses_missing_passthrough_environment() {
        let name = "HERMIT_RECORD_MISSING_ENV_FIXTURE_5E7D2C";
        assert!(std::env::var_os(name).is_none());
        let error = match start_options(vec![(name.into(), None)]).guest_command() {
            Ok(_) => panic!("missing pass-through environment was accepted"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("not set in the host environment")
        );
    }

    // A blocked SIGALRM (e.g. inherited from the parent) would leave the alarm
    // perpetually pending and silently disable the deadline. Arming must unblock
    // SIGALRM, and dropping must restore the prior blocked state without
    // spuriously blocking a signal that started unblocked. A long timeout keeps
    // the process-wide alarm from firing during the test; the guard's Drop
    // cancels it.
    #[test]
    fn recording_deadline_manages_sigalrm_mask() {
        let sigalrm = sigalrm_set();

        // Case 1: SIGALRM starts blocked. Arm unblocks it; drop re-blocks it.
        sigalrm.thread_block().unwrap();
        assert!(SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM));
        {
            let _deadline = RecordingDeadline::arm(Duration::from_secs(3600)).unwrap();
            assert!(
                !SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM),
                "arming the deadline must unblock SIGALRM so the alarm is deliverable"
            );
        }
        assert!(
            SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM),
            "dropping the deadline must restore the inherited blocked state"
        );

        // Case 2: SIGALRM starts unblocked. Arm leaves it unblocked; drop must
        // not spuriously block it.
        sigalrm.thread_unblock().unwrap();
        assert!(!SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM));
        {
            let _deadline = RecordingDeadline::arm(Duration::from_secs(3600)).unwrap();
            assert!(!SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM));
        }
        assert!(
            !SigSet::thread_get_mask().unwrap().contains(Signal::SIGALRM),
            "dropping must not block SIGALRM when it started unblocked"
        );
    }

    #[test]
    fn static_record_preparation_uses_the_canonical_target_and_optional_overlay() {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("original");
        let alias = directory.path().join("program-alias");
        let rewritten = directory.path().join("rewritten");
        fs::write(&program, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&rewritten, b"rewritten image bytes").unwrap();
        std::os::unix::fs::symlink(&program, &alias).unwrap();
        let canonical = fs::canonicalize(&program).unwrap();
        let mut options = start_options(Vec::new());
        options.program = Some(alias);
        let calls = RefCell::new(Vec::new());
        let unchanged = |target: &Path| {
            calls.borrow_mut().push(target.to_path_buf());
            Ok(None)
        };
        assert!(
            options
                .resolve_and_prepare_record_overlay("static-test", &unchanged)
                .unwrap()
                .is_none()
        );
        let rewrite = |target: &Path| {
            calls.borrow_mut().push(target.to_path_buf());
            Ok(Some(rewritten.clone()))
        };
        let overlay = options
            .resolve_and_prepare_record_overlay("static-test", &rewrite)
            .unwrap()
            .unwrap();
        assert_eq!(overlay.target, canonical);
        assert_eq!(overlay.source, rewritten);
        assert_eq!(*calls.borrow(), vec![canonical.clone(), canonical]);
        assert_eq!(fs::read(program).unwrap(), b"#!/bin/sh\nexit 0\n");
    }

    #[test]
    fn static_record_preparation_preserves_callback_errors_without_an_overlay() {
        let options = start_options(Vec::new());
        let calls = std::cell::Cell::new(0);
        let prepare = |target: &Path| {
            assert_eq!(target, fs::canonicalize("/bin/true").unwrap());
            calls.set(calls.get() + 1);
            Err(Error::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "record preprocessor refused this actual target",
            )))
        };
        let error = options
            .resolve_and_prepare_record_overlay("static-test", &prepare)
            .unwrap_err();
        assert_eq!(calls.get(), 1);
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied,
        );
        assert_eq!(
            error.to_string(),
            "record preprocessor refused this actual target"
        );
    }

    #[test]
    fn e9patch_record_target_rejects_proc_magic_links() {
        let options = StartOpts {
            program: Some(PathBuf::from("/proc/self/exe")),
            cpu_profile: Default::default(),
            auto_resolution: None,
            auto_libc_path: None,
            auto_choice: None,
            auto_log: Vec::new(),
            strict: false,
            args: Vec::new(),
            env: Vec::new(),
            base_env: BaseEnv::Host,
            mount: Vec::new(),
            network: None,
            pinned_cpu_placement: Default::default(),
            no_pin_threads: false,
            proc: Default::default(),
            chaos: false,
            choice_tape: None,
            seed: None,
            workdir: None,
            data_dir: None,
            record_timeout: None,
            verify: false,
            verify_json: None,
            verify_strict: false,
            verify_run: None,
            verify_replay_of: None,
            gdbex: Vec::new(),
            inexact_branch_counter: || None,
        };
        let error = options.resolve_record_target("e9patch").unwrap_err();
        assert!(
            error.to_string().contains("resolves through /proc"),
            "unexpected error: {error}"
        );
        let calls = std::cell::Cell::new(0);
        let prepare = |_target: &Path| {
            calls.set(calls.get() + 1);
            Ok(None)
        };
        let error = options
            .resolve_and_prepare_record_overlay("e9patch", &prepare)
            .unwrap_err();
        assert!(error.to_string().contains("resolves through /proc"));
        assert_eq!(
            calls.get(),
            0,
            "the refused /proc target reached preprocessing"
        );
    }

    /// The completed-view mapping a recorded launch's images are read
    /// through: an exact regular-file bind maps to its source unchanged
    /// (joining the empty suffix would name `SOURCE/`, unreadable as a
    /// file - the exact02b witness in revcodex's PR 4709 review), a path
    /// under a directory bind joins its suffix, a sourceless mount hides
    /// its target, and anything else is itself. Interpreter paths go
    /// through the same mapping, so file binds of either are covered.
    #[test]
    fn mapped_launch_path_preserves_an_exact_file_bind() {
        let mut options = start_options(Vec::new());
        options.mount = vec![
            Mount::bind("/host/prog-source", "/guest/prog"),
            Mount::bind("/host/libdir", "/guest/lib"),
            Mount::new("/guest/hidden"),
        ];
        // Raw OsStr: PathBuf equality treats a trailing slash (the old
        // exact-bind bug, SOURCE/) as the same path as SOURCE.
        assert_eq!(
            options
                .mapped_launch_path(Path::new("/guest/prog"))
                .as_deref()
                .map(Path::as_os_str),
            Some(std::ffi::OsStr::new("/host/prog-source"))
        );
        assert_eq!(
            options.mapped_launch_path(Path::new("/guest/lib/ld.so")),
            Some(PathBuf::from("/host/libdir/ld.so"))
        );
        assert_eq!(options.mapped_launch_path(Path::new("/guest/hidden")), None);
        assert_eq!(
            options.mapped_launch_path(Path::new("/guest/hidden/ld.so")),
            None
        );
        assert_eq!(
            options.mapped_launch_path(Path::new("/bin/true")),
            Some(PathBuf::from("/bin/true"))
        );
    }

    /// Auto's resolution reads an image's C library, beside its glibc
    /// interpreter and through this launch's view, and asks the chooser with
    /// what it found. A program that is not an image has no C library read.
    /// An x86-64-v3 declared for that C library is recorded with its
    /// detail, names the C library in the resolution, and states the
    /// residual as a named x86-64-v3 does.
    #[test]
    fn auto_resolution_reads_the_c_library_of_an_image() {
        use detcore_model::cpu_profile::CpuProfile;
        use hermit::cpu_profile_admission::AutoChoice;
        use hermit::cpu_profile_admission::LIBC_V3_DETAIL;
        use hermit::cpu_profile_admission::ProfileChoice;
        use hermit::cpu_profile_admission::ProfileReason;
        use hermit::cpu_profile_admission::tests::isa_image;
        use hermit::cpu_profile_admission::tests::put;
        let directory = tempfile::tempdir().unwrap();
        let lib = directory.path().join("lib64");
        put(
            &lib.join("ld-linux-x86-64.so.2"),
            &isa_image(None, None, false),
        );
        put(&lib.join("libc.so.6"), &isa_image(None, Some(0b111), false));
        let program = directory.path().join("program");
        put(
            &program,
            &isa_image(Some(&lib.join("ld-linux-x86-64.so.2")), None, false),
        );
        let declared_libc = ProfileChoice {
            profile: CpuProfile::X86_64V3,
            reason: ProfileReason::Declared,
            detail: Some(LIBC_V3_DETAIL.to_owned()),
        };
        let declared = |needs| AutoChoice {
            choice: ProfileChoice {
                profile: needs,
                reason: ProfileReason::Declared,
                detail: None,
            },
            log: Vec::new(),
        };
        let options = start_options(Vec::new());
        let mut asked = None;
        let resolved = options
            .with_auto_resolved(
                &program,
                true,
                CpuProfile::X86_64V2,
                "declarations".to_owned(),
                |needs, libc_v3| {
                    asked = Some((needs, libc_v3));
                    Ok(AutoChoice {
                        choice: declared_libc.clone(),
                        log: vec!["announced".to_owned()],
                    })
                },
            )
            .unwrap();
        assert_eq!(asked, Some((CpuProfile::X86_64V2, true)));
        assert_eq!(resolved.cpu_profile, CpuProfile::X86_64V3);
        assert_eq!(resolved.cpu_profile_choice(), declared_libc);
        assert!(resolved.states_v3_residual());
        assert_eq!(resolved.auto_log, ["announced".to_owned()]);
        assert_eq!(
            resolved.auto_resolution.as_deref(),
            Some(format!("--cpu-profile auto resolved to x86-64-v3: {LIBC_V3_DETAIL}").as_str())
        );
        // A program that is not an image: its C library is not read.
        let mut asked = None;
        let resolved = options
            .with_auto_resolved(
                &program,
                false,
                CpuProfile::X86_64V2,
                "not an image".to_owned(),
                |needs, libc_v3| {
                    asked = Some((needs, libc_v3));
                    Ok(declared(needs))
                },
            )
            .unwrap();
        assert_eq!(asked, Some((CpuProfile::X86_64V2, false)));
        assert_eq!(resolved.cpu_profile, CpuProfile::X86_64V2);
        assert_eq!(resolved.auto_choice, None);
        assert!(resolved.auto_log.is_empty());
        assert_eq!(
            resolved.cpu_profile_choice().reason,
            ProfileReason::Declared
        );
        assert_eq!(
            resolved.auto_resolution.as_deref(),
            Some("--cpu-profile auto resolved to x86-64-v2: not an image")
        );
        // An interpreter named by a guest path is read where a --mount maps
        // it, and not at the host path the guest path names.
        let guest = Path::new("/hermit-test-guest-libc-view/lib64");
        let viewed = directory.path().join("viewed");
        put(
            &viewed,
            &isa_image(Some(&guest.join("ld-linux-x86-64.so.2")), None, false),
        );
        let libc_v3_seen = |options: &StartOpts| {
            let mut seen = None;
            options
                .with_auto_resolved(
                    &viewed,
                    true,
                    CpuProfile::X86_64V2,
                    String::new(),
                    |needs, libc_v3| {
                        seen = Some(libc_v3);
                        Ok(declared(needs))
                    },
                )
                .unwrap();
            seen.unwrap()
        };
        assert!(!libc_v3_seen(&options));
        let mut mounted = start_options(Vec::new());
        mounted.mount = vec![Mount::bind(&lib, guest)];
        assert!(libc_v3_seen(&mounted));
    }

    /// A verify match states x86-64-v3's residual exactly where the
    /// recording's profile is x86-64-v3: the flag is plainly that
    /// equality, so a named x86-64-v3 and a declared one (record auto
    /// never asks the host, including where only the C library
    /// declares it) state it, under `--verify` as without, and
    /// x86-64-v2 never does. The one place record start sets the flag
    /// a match reads is guarded by that predicate.
    #[test]
    fn a_recording_states_the_v3_residual_where_nothing_else_keeps_it() {
        use detcore_model::cpu_profile::CpuProfile;
        use hermit::cpu_profile_admission::ProfileChoice;
        use hermit::cpu_profile_admission::ProfileReason;
        let mut options = start_options(Vec::new());
        options.cpu_profile = CpuProfile::X86_64V3;
        assert_eq!(options.cpu_profile_choice().reason, ProfileReason::Explicit);
        assert!(options.states_v3_residual(), "named");
        options.auto_resolution = Some("--cpu-profile auto resolved to x86-64-v3".to_owned());
        assert_eq!(options.cpu_profile_choice().reason, ProfileReason::Declared);
        assert!(options.states_v3_residual(), "declared");
        options.verify = true;
        assert!(options.states_v3_residual(), "declared, under --verify");
        options.verify = false;
        options.cpu_profile = CpuProfile::X86_64V2;
        options.auto_choice = Some(ProfileChoice {
            profile: CpuProfile::X86_64V2,
            reason: ProfileReason::Hypervisor,
            detail: None,
        });
        assert!(!options.states_v3_residual(), "x86-64-v2");
        options.verify = true;
        assert!(!options.states_v3_residual(), "x86-64-v2, under --verify");
        // Split, so that this test's own text does not match.
        let source = include_str!("record_start.rs");
        let store = ["super::verify::CPU_PROFILE_V3_RAN", ".store("].concat();
        assert_eq!(source.matches(&store).count(), 1);
        let before = &source[..source.find(&store).unwrap()];
        assert!(
            before
                .trim_end()
                .ends_with("if self.states_v3_residual() {"),
            "the flag is set without asking states_v3_residual"
        );
    }
}
