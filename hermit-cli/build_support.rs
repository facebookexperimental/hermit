/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Opt-in that makes a Cargo build embed the source revision. Release builds
/// set it to `1`; regular builds leave it unset.
///
/// A regular build must not depend on Git state: an embedded revision makes
/// every commit, including a documentation-only one, rerun this script and
/// produce a different `hermit` binary, which defeats build and test caching
/// across commits.
pub const STAMP_GIT_SHA_ENV: &str = "HERMIT_STAMP_GIT_SHA";

/// The revision a build embeds when it is not stamped.
/// `src/bin/hermit/version.rs` says `source revision not embedded` for this value.
pub const UNSTAMPED_GIT_SHA: &str = "unknown";

/// The variable that carries the full commit a stamped build embeds:
/// `<40 hex digits>`, the same with `-dirty`, or [`UNSTAMPED_GIT_SHA`].
/// `hermit::build_info::source_revision` reads it, and `hermit run --audit`
/// records it as `hermit.source` in `step.json`.
pub const BUILD_GIT_COMMIT_ENV: &str = "HERMIT_BUILD_GIT_COMMIT";

/// The revision of a Git working tree, as a stamped build embeds it.
///
/// It depends only on the source: the commit `HEAD` names and whether
/// tracked files or the index differ from it. It never depends on the time,
/// the host or the checkout's path, so two clean builds of one commit embed
/// the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRevision {
    /// `git rev-parse HEAD`: 40 lowercase hex digits.
    pub commit: String,
    /// Tracked or index changes against `commit`, as `git status` reports
    /// them. Untracked output does not alter source provenance. A stamped
    /// build reruns its build script on every build ([`STAMP_RERUN_MARKER`]),
    /// so this is recomputed each time: an unstaged edit to a tracked file
    /// marks the stamp dirty, and a stamped build never claims a clean tree
    /// over an edit.
    pub dirty: bool,
}

impl GitRevision {
    /// `HERMIT_BUILD_GIT_SHA`'s form: the commit's first 12 digits, with
    /// `-dirty` when the tree was dirty.
    pub fn short(&self) -> String {
        self.with_dirty_suffix(&self.commit[..12])
    }

    /// [`BUILD_GIT_COMMIT_ENV`]'s form: all 40 digits, with `-dirty` when the
    /// tree was dirty.
    pub fn full(&self) -> String {
        self.with_dirty_suffix(&self.commit)
    }

    fn with_dirty_suffix(&self, digits: &str) -> String {
        if self.dirty {
            format!("{digits}-dirty")
        } else {
            digits.to_owned()
        }
    }
}

/// The revision to embed for the given `HERMIT_STAMP_GIT_SHA` value: `None`
/// for a regular build, the revision of `root` for a stamped one. The short
/// and the full form a build embeds both come from this one read, so they
/// always name the same commit.
///
/// Only `1` opts in, and unset, empty, or `0` opts out. Any other value is an
/// error so that a misspelled opt-in cannot quietly produce an unstamped
/// release. A stamped build outside a Git checkout is also an error rather
/// than a release that reports `unknown`.
pub fn embedded_git_revision_in(
    root: &Path,
    stamp: Option<&str>,
) -> Result<Option<GitRevision>, String> {
    match stamp {
        None | Some("" | "0") => Ok(None),
        Some("1") => match git_revision_in(root)? {
            Some(revision) => Ok(Some(revision)),
            None => Err(format!(
                "{STAMP_GIT_SHA_ENV}=1 requires a Git checkout, but `git rev-parse HEAD` failed in {}",
                root.display()
            )),
        },
        Some(other) => Err(format!(
            "{STAMP_GIT_SHA_ENV} must be 1 (stamp the revision) or unset; got {other:?}"
        )),
    }
}

/// The file a stamped build names in `cargo:rerun-if-changed` and never
/// creates, under `OUT_DIR`. Cargo reruns a build script on every build
/// while one of its watched paths is missing, so a stamped build recomputes
/// its revision, dirty flag included, every time it is built.
pub const STAMP_RERUN_MARKER: &str = "hermit-stamp-reruns-on-every-build";

/// Emit `HERMIT_BUILD_GIT_SHA`, [`BUILD_GIT_COMMIT_ENV`] and the rerun
/// triggers they need.
///
/// A regular build runs no Git command and registers no HEAD/index watch
/// for the revision, so moving HEAD or the index cannot rerun the script
/// or change the binary (the Reverie pin's separate narrow watch in
/// `reverie_pin_watch_paths` — submodule HEAD only — is the exception,
/// and it exists because the pin has no manifest left to watch). A stamped
/// build reruns this script on every build ([`STAMP_RERUN_MARKER`]), so its
/// embedded revision and dirty flag always describe the tree being built.
pub fn emit_git_revision() {
    println!("cargo:rerun-if-env-changed={STAMP_GIT_SHA_ENV}");
    let stamp = std::env::var_os(STAMP_GIT_SHA_ENV).map(|value| {
        value
            .into_string()
            .unwrap_or_else(|value| panic!("{STAMP_GIT_SHA_ENV} is not UTF-8: {value:?}"))
    });
    match embedded_git_revision_in(Path::new("."), stamp.as_deref()) {
        Ok(None) => {
            println!("cargo:rustc-env=HERMIT_BUILD_GIT_SHA={UNSTAMPED_GIT_SHA}");
            println!("cargo:rustc-env={BUILD_GIT_COMMIT_ENV}={UNSTAMPED_GIT_SHA}");
        }
        Ok(Some(revision)) => {
            println!("cargo:rustc-env=HERMIT_BUILD_GIT_SHA={}", revision.short());
            println!("cargo:rustc-env={BUILD_GIT_COMMIT_ENV}={}", revision.full());
            // Rerun on EVERY stamped build. Watching HEAD, the index and the
            // refs alone misses an unstaged edit to a tracked file, and the
            // binary would then hold the edit under a stamp that says clean.
            // The marker is never created, so Cargo always reruns this script.
            let out_dir =
                std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR for a build script");
            println!(
                "cargo:rerun-if-changed={}",
                Path::new(&out_dir).join(STAMP_RERUN_MARKER).display()
            );
            for path in git_watch_paths() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
        Err(error) => panic!("{error}"),
    }
}

/// The revision of the working tree at `root`: `Ok(None)` outside a Git
/// checkout (for example, a source tarball), and an error when `HEAD` names
/// something other than a 40-digit commit (a SHA-256 repository), which a
/// stamped build refuses rather than embed in a form no reader accepts.
pub fn git_revision_in(root: &Path) -> Result<Option<GitRevision>, String> {
    let Some(commit) = git(root, &["rev-parse", "HEAD"]) else {
        return Ok(None);
    };
    let is_full_commit = commit.len() == 40
        && commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !is_full_commit {
        return Err(format!(
            "`git rev-parse HEAD` in {} printed {commit:?}, which is not a 40-digit lowercase \
             hex commit",
            root.display()
        ));
    }
    let dirty = git(root, &["status", "--porcelain", "--untracked-files=no"])
        .map(|status| !status.is_empty())
        .unwrap_or(true);
    Ok(Some(GitRevision { commit, dirty }))
}

/// Git metadata that can change the embedded revision or dirty state. Resolve
/// these through Git so this also works from a nested crate and a worktree.
pub fn git_watch_paths() -> Vec<PathBuf> {
    git_watch_paths_in(Path::new("."))
}

pub fn git_watch_paths_in(root: &Path) -> Vec<PathBuf> {
    let mut names = vec![
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ];
    if let Some(reference) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
        names.push(reference);
    }
    let mut paths: Vec<PathBuf> = names
        .into_iter()
        .filter_map(|name| {
            git(
                root,
                &["rev-parse", "--path-format=absolute", "--git-path", &name],
            )
            .map(PathBuf::from)
            // Cargo treats a missing `rerun-if-changed` path as perpetually
            // dirty. Fresh repositories commonly have no `packed-refs`, so
            // only emit metadata paths that currently exist.
            .filter(|path| path.exists())
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// UTC build date (`YYYY-MM-DD`). Honors `SOURCE_DATE_EPOCH` for reproducible
/// builds, otherwise uses the current wall-clock time.
pub fn build_date() -> String {
    let secs = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(epoch) => epoch.trim().parse::<u64>().unwrap_or_else(|_| now_secs()),
        Err(_) => now_secs(),
    };
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Convert a count of days since the Unix epoch to a civil `(year, month, day)`
/// using Howard Hinnant's `civil_from_days` algorithm. This keeps the script
/// free of a calendar dependency.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

include!("reverie_pin.rs");
include!("reverie_gitlink.rs");

/// Package identity is independent of which backend features are declared or
/// enabled. The source manifest and its autocargo producer say `source`; the
/// registry projection must explicitly change this metadata to `registry`.
/// Missing, malformed or unknown identities refuse the build rather than
/// silently select the wrong diagnostic.
pub fn registry_build(identity: Option<&str>) -> Result<bool, String> {
    match identity {
        Some("source") => Ok(false),
        Some("registry") => Ok(true),
        other => Err(format!(
            "package.metadata.hermit.build-identity must be \"source\" or \"registry\"; got {other:?}"
        )),
    }
}

/// The Reverie revision this tree pins: the submodule checkout's HEAD.
///
/// Manifests name no revision since the path-dependency migration; the
/// checkout is what the build actually compiles (the pin checker
/// separately refuses a checkout sitting off its recorded gitlink; the
/// Eden marker, recorded gitlink, release values, and manifest reads
/// remain as fallbacks in `reverie_pin_at`). Returns
/// `unknown` rather than failing the build, because a
/// missing pin must not stop a developer compiling -- the loader treats
/// `unknown` as "cannot verify" and says so instead of asserting a match.
///
/// The crate directory comes from `CARGO_MANIFEST_DIR` as the build script
/// runs, not as it was compiled (`env!`). Checkouts that share a target
/// directory share one compiled build script, so a compile-time path names
/// whichever checkout compiled it: the binary then embeds that checkout's pin,
/// or `unknown` once it is deleted
/// (https://github.com/rrnewton/hermit/issues/3454).
pub fn reverie_pin() -> String {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(crate_dir) => reverie_pin_in(Path::new(&crate_dir)),
        None => "unknown".into(),
    }
}

/// The Reverie revision pinned by the tree containing the crate at `crate_dir`.
pub fn reverie_pin_in(crate_dir: &Path) -> String {
    let Some(root) = crate_dir.parent() else {
        return "unknown".into();
    };
    reverie_pin_at(root).unwrap_or_else(|| "unknown".into())
}

/// Files whose change can move [`reverie_pin`]'s answer, for
/// `cargo:rerun-if-changed`. Without these an incremental build keeps
/// the OLD pin after a gitlink advance (the build script does not rerun:
/// no watched file changed), so `hermit --version`, the LiteInst staging
/// comparison and its cache key all keep judging by the previous pin.
///
/// The watched set is exactly what `reverie_pin_at` reads first, and
/// deliberately narrow — not the superproject index/HEAD set
/// `git_watch_paths_in` registers for stamped revisions (watching the
/// index would rerun this script, and hermit-install's LiteInst
/// staging behind it, on every `git add`): the submodule checkout's
/// HEAD file plus its symbolic-ref target and packed-refs when HEAD
/// is a symref (a `git -C reverie pull` moves the target, not HEAD
/// itself), resolved through the submodule's own Git so linked
/// worktrees and plain nested checkouts name the real files; plus,
/// in a Sapling/Eden checkout where there is no git metadata, the
/// `reverie.submodule.txt` marker the reader reads there, and the
/// release-values file its git-less fallback reads. Staging a
/// gitlink without moving the checkout changes neither the compiled
/// sources nor the embedded pin, by design: the pin names what was
/// compiled, and the pin checker separately refuses a checkout that
/// sits off its recorded gitlink. Missing paths are never emitted
/// (Cargo treats a missing watch path as perpetually dirty).
pub fn reverie_pin_watch_paths() -> Vec<PathBuf> {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(crate_dir) => Path::new(&crate_dir)
            .parent()
            .map(reverie_pin_watch_paths_in)
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

pub fn reverie_pin_watch_paths_in(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let submodule = root.join("reverie");
    if submodule.join(".git").exists() {
        let mut names = vec!["HEAD".to_owned(), "packed-refs".to_owned()];
        if let Some(reference) = git(&submodule, &["symbolic-ref", "-q", "HEAD"]) {
            names.push(reference);
        }
        paths.extend(names.into_iter().filter_map(|name| {
            git(
                &submodule,
                &["rev-parse", "--path-format=absolute", "--git-path", &name],
            )
            .map(PathBuf::from)
            .filter(|path| path.exists())
        }));
    }
    let marker = root.join("reverie.submodule.txt");
    if marker.exists() {
        paths.push(marker);
    }
    for relative in [
        "shim/hermetic_infra/hermit/fb-only/release.bzl",
        "fb-only/release.bzl",
    ] {
        let release_values = root.join(relative);
        if release_values.exists() {
            paths.push(release_values);
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Build actual native artifacts through the existing isolated build-only root.
/// No runtime cdylib or automatic guest constructor is a host dependency.
pub fn emit_native_exec_bundle(pin: &str) {
    assert!(
        pin.len() == 40
            && pin
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "native build requires the actual full embedded Reverie pin"
    );
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .expect("missing current CLI manifest directory");
    let root = std::fs::canonicalize(manifest_dir.parent().expect("CLI has no source root"))
        .expect("canonicalize native producer source root");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("missing native OUT_DIR"));
    let target = out.join("native-producer-target");
    let profile = match std::env::var("PROFILE").as_deref() {
        Ok("debug") => "dev",
        Ok("release") => "release",
        _ => panic!("unsupported actual native Cargo profile"),
    };
    let manifest = root.join("liteinst-runtime-build/Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--locked", "--offline", "--manifest-path"])
        .arg(&manifest)
        .args([
            "--features",
            "native-exec",
            "--profile",
            profile,
            "--target-dir",
        ])
        .arg(&target)
        .env("HERMIT_NATIVE_EXEC_STAGE", &out)
        .env("HERMIT_LITEINST_REVERIE_PIN", pin)
        .env_remove("HERMIT_LITEINST_STAGE")
        .status()
        .expect("invoke real native standalone producer");
    assert!(status.success(), "real native producer failed: {status}");
    for (name, digest) in [
        ("native_exec_source.sha256", true),
        ("native_exec_bootstrap.bin", false),
        ("native_exec_bootstrap.sha256", true),
        ("native_exec_runner.bin", false),
        ("native_exec_runner.sha256", true),
        ("native_exec_runtime.bin", false),
        ("native_exec_runtime.sha256", true),
        ("native_exec_gate.sha256", true),
    ] {
        let generated = out.join(name);
        let metadata =
            std::fs::symlink_metadata(&generated).expect("native producer bundle data absent");
        assert!(
            metadata.file_type().is_file() && (!digest || metadata.len() == 32),
            "native producer bundle data has an invalid shape: {name}"
        );
    }
    let hints = out.join("native_exec_rerun_paths.txt");
    assert!(
        std::fs::metadata(&hints)
            .expect("native producer dependency hints absent")
            .len()
            <= 65536,
        "native dependency hints exceed bound"
    );
    for path in std::fs::read_to_string(hints)
        .expect("read native dependency hints")
        .lines()
    {
        assert!(
            Path::new(path).is_absolute() && !path.contains('\r') && Path::new(path).exists(),
            "native producer dependency hint differs"
        );
        println!("cargo:rerun-if-changed={path}");
    }
    for relative in [
        "liteinst-runtime-build/build.rs",
        "liteinst-runtime-build/artifact.rs",
        "liteinst-runtime-build/Cargo.toml",
        "detcore-liteinst/src/lib.rs",
        "detcore-liteinst/src/exec_initial.rs",
        "detcore-model/src/liteinst_native_exec_sources.rs",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(relative).display());
    }
}
