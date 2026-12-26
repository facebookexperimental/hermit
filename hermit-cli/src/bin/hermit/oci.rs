/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `hermit oci` — discover and run OCI images from the local image store.
//!
//! `hermit run --image <ref>` already materializes an image rootfs, and because
//! `buildah` and `podman` share one containers/storage graph root it has always
//! read the *same* store podman writes. What was missing was a way to see what
//! is in that store, to ask what hermit would do with a reference, and — most
//! importantly — to resolve a reference to a stable image **identity** before
//! anything is keyed against it.
//!
//! `hermit oci run` is deliberately a thin front over the existing `--image`
//! path. The new behavior is the resolution step: a tag is a mutable pointer, so
//! running (and caching) against the resolved image id is what makes "the file
//! inputs are pinned" true rather than aspirational.

use clap::Parser;
use hermit::Error;
use hermit::ExitStatus;

use crate::app::global_opts::GlobalOpts;
use crate::app::podman_store::PodmanStore;
use crate::app::podman_store::ResolvedImage;
use crate::app::run::RunOpts;

#[derive(Debug, Parser)]
pub struct OciOpts {
    #[clap(subcommand)]
    command: OciSubcommand,
}

#[derive(Debug, Parser)]
enum OciSubcommand {
    /// List OCI images available in the local image store.
    #[clap(name = "ls")]
    Ls(LsOpts),

    /// Show what hermit would do with an image reference.
    #[clap(name = "inspect")]
    Inspect(InspectOpts),

    /// Download an image into the local store (the only networked subcommand).
    #[clap(name = "pull")]
    Pull(PullOpts),

    /// Remove materialized rootfs caches no local image references any more.
    #[clap(name = "prune")]
    Prune(PruneOpts),

    /// Run a program deterministically against an image's filesystem.
    #[clap(name = "run", trailing_var_arg = true)]
    Run(Box<OciRunOpts>),
}

#[derive(Debug, Parser)]
struct LsOpts {
    /// Include untagged intermediate images.
    #[clap(long, short = 'a')]
    all: bool,
}

#[derive(Debug, Parser)]
struct InspectOpts {
    /// Image reference: a tag, a short or full image id, or `name@sha256:...`.
    image: String,
}

#[derive(Debug, Parser)]
struct PullOpts {
    /// Image reference to download.
    image: String,
}

#[derive(Debug, Parser)]
struct PruneOpts {
    /// List what would be removed without removing it.
    #[clap(long, short = 'n')]
    dry_run: bool,
}

#[derive(Debug, Parser)]
struct OciRunOpts {
    /// Image reference to run against. Must already be in the local store
    /// unless `--pull` is given.
    #[clap(value_name = "IMAGE")]
    image_ref: String,

    /// Download the image first if it is not already present locally.
    #[clap(long)]
    pull: bool,

    /// Options forwarded to `hermit run`, followed by the guest program.
    #[clap(flatten)]
    run: RunOpts,
}

/// Obtain the local store, turning "no podman" into an actionable error.
///
/// `hermit oci` is *about* the local store, so unlike `hermit run --image` there
/// is no meaningful fallback: say plainly what is missing.
fn require_store() -> Result<PodmanStore, Error> {
    PodmanStore::probe()?.ok_or_else(|| {
        Error::msg(
            "No local OCI image store found. `hermit oci` reads the \
             containers/storage store that podman and buildah share, so it \
             needs a rootless `podman` on PATH.",
        )
    })
}

impl OciOpts {
    /// The embedded run participates in the outer invocation's verdict stamp.
    pub(crate) fn verify_json_path(&self) -> Option<&std::path::Path> {
        match &self.command {
            OciSubcommand::Run(opts) => opts.run.verify_json_path(),
            _ => None,
        }
    }

    /// Refuse pending runtime integration before host probes or image access.
    /// The embedded run always runs from an image, so the options an
    /// image cannot run come first here too, as they do in
    /// `OciRunOpts::main`. The global backend isn't installed yet at
    /// this outer entry, so an unqualified one is caught when `main`
    /// runs the same list with the backend settled.
    pub(crate) fn refuse_unready_exec_stop(&self) -> Result<(), Error> {
        if let OciSubcommand::Run(opts) = &self.command {
            opts.run.refuse_options_an_image_cannot_run(true)?;
            opts.run.refuse_unready_exec_stop()?;
        }
        Ok(())
    }

    /// Forward the pre-psABI document note to the embedded run.
    pub(crate) fn note_pre_psabi_document(&mut self) {
        if let OciSubcommand::Run(opts) = &mut self.command {
            opts.run.note_pre_psabi_document();
        }
    }

    /// Preserve the embedded run's explicit maximum separately from its default.
    pub(crate) fn capture_max_timeslice_source(&mut self, matches: &clap::ArgMatches) {
        if let OciSubcommand::Run(opts) = &mut self.command {
            opts.run.capture_max_timeslice_source(matches);
        }
    }

    /// Whether this `hermit oci` subcommand starts a guest.
    pub(crate) fn starts_guest(&self) -> bool {
        matches!(self.command, OciSubcommand::Run(_))
    }

    /// Resolve the embedded run's omitted epoch at the same outer process
    /// boundary as a top-level `hermit run` invocation.
    pub(crate) fn capture_default_run_epoch(
        &mut self,
        capture_now: impl FnOnce() -> std::time::SystemTime,
    ) {
        if let OciSubcommand::Run(opts) = &mut self.command {
            opts.run.capture_default_epoch(capture_now);
        }
    }

    #[cfg(test)]
    pub(crate) fn run_epoch_capture_for_test(&self) -> (String, bool, bool) {
        let OciSubcommand::Run(opts) = &self.command else {
            panic!("expected oci run")
        };
        let (epoch, captured) = opts.run.epoch_capture_for_test();
        (epoch, captured, opts.run.reports_virtual_epoch_for_test())
    }

    pub fn main(&mut self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        match &mut self.command {
            OciSubcommand::Ls(opts) => opts.main(),
            OciSubcommand::Inspect(opts) => opts.main(),
            OciSubcommand::Pull(opts) => opts.main(),
            OciSubcommand::Prune(opts) => opts.main(),
            OciSubcommand::Run(opts) => opts.main(global),
        }
    }
}

impl LsOpts {
    fn main(&self) -> Result<ExitStatus, Error> {
        let store = require_store()?;
        let images = store.list(self.all)?;
        if images.is_empty() {
            // An empty store is a legitimate state, not a failure. Say where we
            // looked so the user can tell "empty" from "wrong store".
            println!("No images in the local store at {}", store.graph_root());
            return Ok(ExitStatus::SUCCESS);
        }
        println!("{:<14}  {:<48}  {:>10}", "IMAGE ID", "NAME", "SIZE");
        for image in &images {
            println!(
                "{:<14}  {:<48}  {:>10}",
                short_id(&image.id),
                image.display_name(),
                human_size(image.size),
            );
        }
        Ok(ExitStatus::SUCCESS)
    }
}

impl InspectOpts {
    fn main(&self) -> Result<ExitStatus, Error> {
        let store = require_store()?;
        let image = store.resolve(&self.image)?;
        report(&store, &image)?;
        Ok(ExitStatus::SUCCESS)
    }
}

impl PullOpts {
    fn main(&self) -> Result<ExitStatus, Error> {
        let store = require_store()?;
        let image = store.pull(&self.image)?;
        report(&store, &image)?;
        Ok(ExitStatus::SUCCESS)
    }
}

impl PruneOpts {
    fn main(&self) -> Result<ExitStatus, Error> {
        let store = require_store()?;
        let live_refs: Vec<String> = store
            .list(true)?
            .iter()
            .map(|image| image.id.clone())
            .collect();
        let store_base = crate::app::image::cache_base()?;
        let local_base = crate::app::image::local_cache_base();
        if store_base.is_none() && local_base.is_none() {
            println!("No OCI rootfs cache to prune.");
            return Ok(ExitStatus::SUCCESS);
        }
        // The store images' trees, kept live by the store's references, and
        // the local images' trees, kept live by their readiness markers; planned
        // together, so a failed scan of either removes nothing from both.
        let no_refs: &[String] = &[];
        let dirs: Vec<(&std::path::Path, &[String])> = [
            (store_base.as_deref(), &live_refs[..]),
            (local_base.as_deref(), no_refs),
        ]
        .into_iter()
        .filter_map(|(base, refs)| base.map(|base| (base, refs)))
        .collect();
        let (removed, live) = crate::app::image::prune_cache_dirs(&dirs, |path| {
            if self.dry_run {
                println!("would remove {}", path.display());
            } else {
                std::fs::remove_dir_all(path)?;
                println!("removed {}", path.display());
            }
            Ok(())
        })?;
        println!(
            "{} {} unreferenced rootfs cache(s); {} kept.",
            if self.dry_run {
                "Would remove"
            } else {
                "Removed"
            },
            removed,
            live
        );
        Ok(ExitStatus::SUCCESS)
    }
}

/// Print the resolution result and the parts of the image config that change
/// how hermit runs the guest.
fn report(store: &PodmanStore, image: &ResolvedImage) -> Result<(), Error> {
    println!("reference:  {}", image.reference);
    println!("image id:   {}", image.id);
    // A locally built image has no manifest digest until it is pushed or
    // pulled. Distinguish that from "we failed to look it up".
    println!(
        "digest:     {}",
        image
            .digest
            .as_deref()
            .unwrap_or("<none> (locally built; not pushed or pulled)")
    );
    println!("store:      {}", store.graph_root());

    let config = store.config(image)?;
    println!(
        "workdir:    {}",
        config
            .workdir
            .as_deref()
            .unwrap_or("/ (image declares none)")
    );
    if config.env.is_empty() {
        println!("env:        <none declared>");
    } else {
        println!("env:");
        for (key, value) in &config.env {
            println!("  {key}={value}");
        }
    }
    if !config.entrypoint.is_empty() {
        println!("entrypoint: {:?}", config.entrypoint);
    }
    if !config.cmd.is_empty() {
        println!(
            "cmd:        {:?}  (default program when `oci run` is given none)",
            config.cmd
        );
    }

    match store.overlay_dirs(image) {
        Ok(dirs) => {
            println!("layers:     {} (topmost first)", dirs.len());
            for dir in &dirs {
                println!("  {dir}");
            }
        }
        Err(e) => println!("layers:     <unavailable> ({e})"),
    }
    Ok(())
}

impl OciRunOpts {
    fn main(&mut self, global: &GlobalOpts) -> Result<ExitStatus, Error> {
        // Every `hermit oci run` runs from an image, so the
        // image-specific options an image cannot run are refused
        // before the store is opened or the reference resolved:
        // `--pull` would otherwise download an image for a run Hermit
        // was always going to refuse, and without it host store state
        // would decide which error the user sees. The list refuses
        // `--real-root-no-userns` first and precedes exec-stop
        // admission, as it does on every `run` path. Generic refusals
        // that validation decides later aren't covered here. The
        // backend is a global option `RunOpts::main` would install
        // only later, so it's installed before the list can judge it.
        self.run.set_backend(global.backend);
        self.run.refuse_options_an_image_cannot_run(true)?;
        self.run.refuse_unready_exec_stop()?;
        // `hermit oci run` takes its image as a positional; the inherited
        // `--image` flag would be a second, unresolved way to say the same
        // thing. Reject the ambiguity rather than silently picking one.
        if let Some(flag) = self.run.image() {
            return Err(Error::msg(format!(
                "`hermit oci run` takes the image as a positional argument; drop \
                 `--image {flag}` and pass {:?} once. `--image` on `hermit run` \
                 bypasses reference resolution, which is what `hermit oci run` \
                 exists to do.",
                self.image_ref
            )));
        }
        // A run config records a `hermit run` command line, and this run's
        // image is resolved from the store rather than given as an option, so
        // a saved config could not reproduce it.
        // An audited run's record holds the `hermit run` options it was
        // given, which this command does not capture.
        if self.run.audit_dir().is_some() {
            return Err(Error::msg(format!(
                "`hermit oci run` does not accept --audit: an audited run records the \
                 `hermit run` options it was given. Resolve the image id with `hermit oci \
                 inspect {:?}` and run `hermit run --image <ID> --audit DIR ...` instead.",
                self.image_ref
            )));
        }
        if let Some(option) = self.run.run_config_option() {
            return Err(Error::msg(format!(
                "`hermit oci run` does not accept {option}: run configs are read and written \
                 only by `hermit run`. Resolve the image id with `hermit oci inspect {:?}` and \
                 run `hermit run --image <ID> {option} ...` instead.",
                self.image_ref
            )));
        }
        // Local image inputs are `hermit run --image` material, not store
        // references; refuse them before any store (podman) access.
        match crate::app::image_source::parse_image_source(&self.image_ref) {
            crate::app::image_source::ImageSourceRef::Local { .. } => {
                return Err(Error::msg(format!(
                    "`hermit oci run` resolves references from the local podman \
                     store; {:?} is a local image input. Run it with \
                     `hermit run --image={} -- <program>` instead.",
                    self.image_ref, self.image_ref
                )));
            }
            crate::app::image_source::ImageSourceRef::BareRelative { kind, remainder } => {
                return Err(crate::app::image_source::bare_relative_error(
                    kind, &remainder,
                ));
            }
            crate::app::image_source::ImageSourceRef::StoreReference => {}
        }
        let store = require_store()?;
        // Resolution never contacts a registry unless --pull was asked for, so
        // an ordinary `hermit oci run` cannot silently download.
        let image = if self.pull {
            store.pull(&self.image_ref)?
        } else {
            store.resolve(&self.image_ref)?
        };
        tracing::info!(
            "Resolved OCI reference {} to image id {}",
            image.reference,
            image.id
        );
        // Hand the *resolved id* to the existing --image path. Passing the raw
        // reference would let a moved tag alias an older rootfs.
        self.run.set_image(image.id.clone());
        self.run.main(global)
    }
}

fn short_id(id: &str) -> &str {
    // podman's own display width for an image id.
    id.get(..12).unwrap_or(id)
}

/// Human-readable byte count, matching the decimal (MB = 10^6) convention
/// podman uses so the two tools' listings agree.
fn human_size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("kB", 1_000),
        ("B", 1),
    ];
    for (suffix, scale) in UNITS {
        if bytes >= scale {
            return if scale == 1 {
                format!("{bytes} {suffix}")
            } else {
                format!("{:.1} {suffix}", bytes as f64 / scale as f64)
            };
        }
    }
    "0 B".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_truncates_to_podman_width_without_panicking() {
        let id = "1ee23df5e47b5b7331304af929f5461f9f516f5c166c3031832d2adfd22f323c";
        assert_eq!(short_id(id), "1ee23df5e47b");
        // Never panic on an unexpectedly short id.
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
    }

    // `hermit oci run` forwards --mount/--bind into the embedded RunOpts,
    // so image mount composition is shared with `hermit run --image` by
    // construction, not reimplemented here.
    #[test]
    fn oci_run_forwards_mounts_into_run_opts() {
        let opts = OciOpts::try_parse_from([
            "oci",
            "run",
            "busybox",
            "--mount=type=tmpfs,target=/scratch",
            "--bind=/srv:/data:ro",
            "--",
            "/bin/true",
        ])
        .expect("oci run should parse mounts as run options");
        match opts.command {
            OciSubcommand::Run(run) => {
                assert_eq!(run.run.mount.len(), 1, "the --mount lands in RunOpts");
                assert_eq!(run.run.bind.len(), 1, "the --bind lands in RunOpts");
                assert!(run.run.bind[0].readonly, "the :ro spelling is carried");
            }
            other => panic!("expected the run subcommand, got {other:?}"),
        }
    }

    #[test]
    fn human_size_uses_the_decimal_convention_podman_prints() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1_500), "1.5 kB");
        assert_eq!(human_size(80_659_122), "80.7 MB");
        assert_eq!(human_size(2_500_000_000), "2.5 GB");
    }

    // `hermit oci run` must accept the same trailing guest command shape as
    // `hermit run`, with the image reference first.
    #[test]
    fn oci_run_parses_image_then_forwarded_run_args() {
        let opts = OciOpts::try_parse_from([
            "oci",
            "run",
            "restored-ubuntu:24.04",
            "--strict",
            "--",
            "/bin/echo",
            "hi",
        ])
        .expect("oci run should parse an image followed by run options");
        match opts.command {
            OciSubcommand::Run(run) => {
                assert_eq!(run.image_ref, "restored-ubuntu:24.04");
                assert!(!run.pull, "--pull must default off so run never downloads");
            }
            other => panic!("expected the run subcommand, got {other:?}"),
        }
    }

    /// `hermit oci run` refuses the image-specific options an image
    /// cannot run by name before any image store is needed, so the
    /// refusal holds on a host without one and a `--pull` doesn't
    /// download for one of those runs. A generic refusal that
    /// validation decides later can still pull first; that slice isn't
    /// covered here. No cache root is held, so reaching podman would
    /// panic in the seam.
    #[test]
    fn oci_run_refuses_the_exclusive_rewrite_before_resolving_the_image() {
        use clap::CommandFactory;
        for (mut argv, named) in [
            (
                vec!["hermit", "oci", "run", "--rewrite-exclusives"],
                "a guest run from an OCI image (--image, hermit oci run)",
            ),
            // The backend is a global option, so `oci run` has to
            // install it before it can refuse an unqualified one.
            // Dropping that `set_backend` would leave the ptrace
            // default in place, and this case would open the store and
            // panic in the seam instead of refusing by name.
            (
                vec!["hermit", "--backend=liteinst", "oci", "run", "--pull"],
                "supports the ptrace and kvm backends",
            ),
        ] {
            argv.extend([
                "example.invalid/image:tag",
                "--epoch=2000-12-31T23:59:59Z",
                "--",
                "/nonexistent-oci-guest",
            ]);
            let matches = crate::app::Args::command()
                .try_get_matches_from(&argv)
                .unwrap();
            let args = crate::app::args_from_matches_with_clock(&matches, || {
                panic!("an explicit epoch must not sample the host clock")
            })
            .unwrap();
            let crate::app::Subcommand::Oci(oci) = args.command else {
                panic!("expected oci subcommand");
            };
            let OciSubcommand::Run(mut options) = oci.command else {
                panic!("expected embedded run subcommand");
            };
            let error = options.main(&args.global).unwrap_err();
            assert!(format!("{error:#}").contains(named), "{argv:?}: {error:#}");
        }
    }

    /// `hermit oci run --pull --real-root-no-userns` is refused before
    /// the store opens, so it never downloads an image for a run Hermit
    /// was always going to refuse. The test holds no cache root, so
    /// reaching podman would panic in the test seam.
    #[test]
    fn oci_run_pull_refuses_real_root_before_the_store() {
        use clap::CommandFactory;
        for pull in [true, false] {
            let mut argv = vec!["hermit", "oci", "run"];
            if pull {
                argv.push("--pull");
            }
            argv.extend([
                "example.invalid/image:tag",
                "--real-root-no-userns",
                "--epoch=2000-12-31T23:59:59Z",
                "--",
                "/nonexistent-oci-guest",
            ]);
            let matches = crate::app::Args::command()
                .try_get_matches_from(argv)
                .unwrap();
            let args = crate::app::args_from_matches_with_clock(&matches, || {
                panic!("an explicit epoch must not sample the host clock")
            })
            .unwrap();
            let crate::app::Subcommand::Oci(oci) = args.command else {
                panic!("expected oci subcommand");
            };
            let OciSubcommand::Run(mut options) = oci.command else {
                panic!("expected embedded run subcommand");
            };
            assert_eq!(options.pull, pull);
            let error = options.main(&args.global).unwrap_err();
            assert!(
                format!("{error:#}").contains(
                    "an image run (--image, hermit oci run) is incompatible with \
                     --real-root-no-userns"
                ),
                "pull={pull}: {error:#}"
            );
        }
    }

    #[test]
    fn oci_run_forwards_maximum_source_to_timerless_config_validation() {
        use clap::CommandFactory;

        for (maximum, refuses) in [
            (None, false),
            (Some("--max-timeslice=disabled"), false),
            (Some("--max-timeslice=200000000"), true),
        ] {
            let mut argv = vec![
                "hermit",
                "--backend=liteinst",
                "oci",
                "run",
                "example.invalid/image:tag",
                "--epoch=2000-12-31T23:59:59Z",
            ];
            argv.extend(maximum);
            argv.extend(["--", "/nonexistent-oci-preemption-guest"]);
            let matches = crate::app::Args::command()
                .try_get_matches_from(argv)
                .unwrap();
            let args = crate::app::args_from_matches_with_clock(&matches, || {
                panic!("an explicit epoch must not sample the host clock")
            })
            .unwrap();
            let crate::app::Subcommand::Oci(oci) = args.command else {
                panic!("expected oci subcommand");
            };
            let OciSubcommand::Run(mut options) = oci.command else {
                panic!("expected embedded run subcommand");
            };
            // Use the same global selection RunOpts::main installs, without
            // resolving an OCI store or claiming this backend supports images.
            options.run.set_backend(args.global.backend);
            assert_eq!(options.run.global_backend_arg(), " --backend=liteinst");
            let result = options.run.validate_args();
            if refuses {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    error
                        .downcast_ref::<crate::app::container::PolicyRefusal>()
                        .is_some(),
                    "{message}"
                );
                assert!(
                    message.contains(
                        "unsupported_preemption: --backend=liteinst refuses --max-timeslice"
                    ),
                    "{message}"
                );
                assert_eq!(
                    options.run.det_opts.det_config.max_timeslice.map(u64::from),
                    Some(200_000_000)
                );
            } else {
                // The inherited maximum passes the timer check: only an
                // explicit request is refused for want of a timer. A build
                // with the in-guest runtime then refuses any maximum on
                // in-guest LiteInst, in the later in-guest check, which
                // `in_guest_trap_refuses_the_options_liteinst_refuses` covers.
                if cfg!(feature = "liteinst") && maximum.is_none() {
                    let error = result.unwrap_err();
                    let message = format!("{error:#}");
                    assert!(
                        error
                            .downcast_ref::<crate::app::container::PolicyRefusal>()
                            .is_some(),
                        "{message}"
                    );
                    assert!(
                        message.contains("pass --max-timeslice=disabled"),
                        "{message}"
                    );
                    assert!(!message.contains("unsupported_preemption"), "{message}");
                } else {
                    result.unwrap();
                }
                assert_eq!(
                    options.run.det_opts.det_config.max_timeslice.map(u64::from),
                    if maximum.is_none() {
                        Some(200_000_000)
                    } else {
                        None
                    }
                );
            }
        }
    }

    #[test]
    fn oci_ls_defaults_to_hiding_intermediate_images() {
        let opts = OciOpts::try_parse_from(["oci", "ls"]).expect("oci ls should parse");
        match opts.command {
            OciSubcommand::Ls(ls) => assert!(!ls.all),
            other => panic!("expected the ls subcommand, got {other:?}"),
        }
        let opts = OciOpts::try_parse_from(["oci", "ls", "--all"]).expect("oci ls --all");
        match opts.command {
            OciSubcommand::Ls(ls) => assert!(ls.all),
            other => panic!("expected the ls subcommand, got {other:?}"),
        }
    }
}
