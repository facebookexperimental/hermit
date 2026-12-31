// Copyright (c) Meta Platforms, Inc. and affiliates.
// All rights reserved.
//
// This source code is licensed under the BSD-style license found in the
// LICENSE file in the root directory of this source tree.

//! Prepare and verify the Cargo test executables consumed by validation.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

pub const SELECTION_ENV: &str = "NEXTEST_PREPARED_BUILD_SELECTION";
pub const REQUIRED_ENV: &str = "HERMIT_PREPARED_NEXTEST_REQUIRED";
/// Version 6 added `prepared_for` and `cargo_profile`, which `assert` reads to
/// refuse a record built in the wrong Cargo profile (see
/// [`check_prepared_cargo_profile`]).
/// Version 7 added `build_mode` and `feature_set`, the prepared-cohort key
/// consumers check before any selection lookup (see [`check_prepared_cohort`]).
const RECORD_SCHEMA: u32 = 7;
/// The prepared cohort a node consumes, attached only by the DAG generator's
/// `materialize` (absent means the default cohort). See [`PreparedCohort`].
pub const COHORT_ENV: &str = "HERMIT_PREPARED_NEXTEST_COHORT";
/// The whole-run build mode a prepared record must name. The `full`
/// producer's command interpolates the same variable for `prepare`.
pub const BUILD_MODE_ENV: &str = "HERMIT_VALIDATE_BUILD_MODE";
pub const PROJECT_ENV: &str = "HERMIT_NEXTEST_PROJECT";
pub const GUESTS_ENV: &str = "HERMIT_PREPARED_CARGO_GUESTS";
pub const LIT_GUESTS_ENV: &str = "HERMIT_PREPARED_LIT_GUESTS";
pub const CPU_WRAPPER_ENV: &str = "HERMIT_NEXTEST_CPU_WRAPPER_BIN";
const CPU_WRAPPER_PACKAGE: &str = "hermit-manifest-plan";
const CPU_WRAPPER_TARGET: &str = "nextest-cpu-wrapper";
/// Graph profiles whose CPU wrapper comes from the producer's unified build
/// (`prepare_cpu_wrapper`). Not hosted-portable: .github/workflows/ci-portable.yml
/// carries the wrapper between jobs at target/debug/nextest-cpu-wrapper, and
/// ci/check-shard-coverage.sh pins that path.
const UNIFIED_CPU_WRAPPER_PROFILES: &[&str] = &["full"];

/// One prepared-executables cohort: a set of selections built together under
/// one `(build_mode, feature_set)` key, with its own record, lock, and Cargo
/// target directory. Not the cgroup launch cohort of `nextest_cohort`.
///
/// The default cohort keeps the historical store layout (`current.json` and
/// `lock` in `target/ci/nextest-binaries`) and the checkout's default Cargo
/// target. Every other cohort lives under `cohorts/` in that store and
/// builds into its own target directory, so its producer can neither replace
/// nor block the default generation: two cohorts are live in one validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparedCohort {
    slug: Option<&'static str>,
}

pub const DEFAULT_COHORT: PreparedCohort = PreparedCohort { slug: None };
pub const NATIVE_EXEC_COHORT: PreparedCohort = PreparedCohort {
    slug: Some("native-exec"),
};
/// hermit-run's lib and bin tests with exec-stop-launcher and liteinst: the
/// only build that compiles, and so the only one that can run, the code
/// behind `cfg(all(feature = "exec-stop-launcher", feature = "liteinst"))`.
/// Its own cohort for the native-exec cohort's reason: the feature never
/// enters the default workspace union or the production binary.
pub const EXEC_STOP_LAUNCHER_COHORT: PreparedCohort = PreparedCohort {
    slug: Some("exec-stop-launcher"),
};
/// The skid-refusal ranking runs, the one build carrying Detcore's test-only
/// skid-overshoot hook. Its own cohort for the native-exec cohort's reason,
/// at higher stakes: the hook lets a guest file a skid report by naming its
/// thread, so it must never enter the default workspace union or a shipped
/// binary.
pub const SKID_REFUSAL_COHORT: PreparedCohort = PreparedCohort {
    slug: Some("skid-refusal"),
};
/// Every registered cohort, the default first, in registration order.
pub const REGISTERED_COHORTS: [PreparedCohort; 4] = [
    DEFAULT_COHORT,
    NATIVE_EXEC_COHORT,
    EXEC_STOP_LAUNCHER_COHORT,
    SKID_REFUSAL_COHORT,
];

impl PreparedCohort {
    pub fn from_slug(slug: Option<&str>) -> Result<Self, String> {
        match slug {
            None | Some("default") => Ok(DEFAULT_COHORT),
            Some("native-exec") => Ok(NATIVE_EXEC_COHORT),
            Some("exec-stop-launcher") => Ok(EXEC_STOP_LAUNCHER_COHORT),
            Some("skid-refusal") => Ok(SKID_REFUSAL_COHORT),
            Some(other) => Err(format!(
                "unknown prepared Nextest cohort {other:?}; known cohorts are the default, \"native-exec\", \"exec-stop-launcher\" and \"skid-refusal\""
            )),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        Self::from_slug(std::env::var(COHORT_ENV).ok().as_deref())
    }

    pub fn is_default(self) -> bool {
        self.slug.is_none()
    }

    /// The slug `materialize` records in [`COHORT_ENV`]; `None` (the variable
    /// stays absent) for the default cohort.
    pub fn env_value(self) -> Option<&'static str> {
        self.slug
    }

    /// The cohort's name in refusal messages.
    pub fn name(self) -> &'static str {
        self.slug.unwrap_or("default")
    }

    /// The record path inside the artifact store.
    fn record_path(self, store: &Path) -> PathBuf {
        match self.slug {
            None => store.join("current.json"),
            Some(slug) => store.join("cohorts").join(format!("{slug}.json")),
        }
    }

    /// The lock path inside the artifact store.
    fn lock_path(self, store: &Path) -> PathBuf {
        match self.slug {
            None => store.join("lock"),
            Some(slug) => store.join("cohorts").join(format!("lock.{slug}")),
        }
    }

    /// The `CARGO_TARGET_DIR` value every producer and consumer of this
    /// cohort must carry (`verify_record` compares the recorded build
    /// environment exactly). The default cohort sets none. Relative, so the
    /// same string resolves inside and outside the pinned root.
    pub fn target_dir(self) -> Option<&'static str> {
        match self.slug {
            None => None,
            Some("native-exec") => Some("target/cohort-native-exec"),
            Some("exec-stop-launcher") => Some("target/cohort-exec-stop-launcher"),
            Some("skid-refusal") => Some("target/cohort-skid-refusal"),
            Some(_) => unreachable!("from_slug admits only registered cohorts"),
        }
    }

    /// The exact `feature_set` this cohort's record must name, for a closed
    /// cohort whose selections are fixed in code. The default cohort's union
    /// is open (it grows with the graph), so `assert` recomputes it from the
    /// graph instead; `run` binds each consumer through its selection key.
    pub fn expected_feature_set(self) -> Option<&'static str> {
        match self.slug {
            None => None,
            Some("native-exec") => Some(
                "hermit-run/kvm-native-test-support,hermit-run/liteinst,hermit-run/native-exec",
            ),
            Some("exec-stop-launcher") => Some("hermit-run/exec-stop-launcher,hermit-run/liteinst"),
            Some("skid-refusal") => Some("hermit-run/rcb-overshoot-test-hook"),
            Some(_) => unreachable!("from_slug admits only registered cohorts"),
        }
    }

    /// The build mode this cohort is pinned to regardless of the run's
    /// mode, by cohort name only. Neither the native-exec nor the
    /// exec-stop-launcher cohort has Buck harvest twins (option (d)
    /// substitutes only the default cohort's detcore selections), so its
    /// binaries are Cargo-built in every run
    /// and its record stays cargo-stamped and per-binary truthful; a buck
    /// run is therefore mixed-mode, which the run record and ledger name
    /// through [`cohort_build_modes`]. The default cohort follows the run.
    pub fn pinned_build_mode(self) -> Option<&'static str> {
        match self.slug {
            None => None,
            Some("native-exec") | Some("exec-stop-launcher") | Some("skid-refusal") => {
                Some("cargo")
            }
            Some(_) => unreachable!("from_slug admits only registered cohorts"),
        }
    }

    /// The build mode this cohort's record must name in a run whose mode
    /// is `run_mode`: the cohort's pin when it has one, else the run mode.
    pub fn resolve_build_mode(self, run_mode: &str) -> &str {
        self.pinned_build_mode().unwrap_or(run_mode)
    }
}

/// Every registered cohort's resolved build mode for a run in `run_mode`,
/// as `(cohort name, build mode)` pairs in registration order. This is
/// the mixed-mode disclosure the run record and ledger carry: a buck run
/// whose native-exec cohort is pinned to cargo is named mixed, never
/// pure buck.
pub fn cohort_build_modes(run_mode: &str) -> Vec<(&'static str, String)> {
    REGISTERED_COHORTS
        .into_iter()
        .map(|cohort| {
            (
                cohort.name(),
                cohort.resolve_build_mode(run_mode).to_string(),
            )
        })
        .collect()
}

/// The cohort whose producer and consumer nodes `materialize` marks, by tag.
/// Every other node consumes the default cohort.
pub fn cohort_for_step(tag: &str) -> PreparedCohort {
    match tag {
        "build.hermit_native_exec_compile_in_pinned_root"
        | "build.hermit_native_exec_in_pinned_root"
        | "test.hermit_native_exec" => NATIVE_EXEC_COHORT,
        "build.hermit_exec_stop_launcher_compile_in_pinned_root"
        | "build.hermit_exec_stop_launcher_in_pinned_root"
        | "test.hermit_exec_stop_launcher" => EXEC_STOP_LAUNCHER_COHORT,
        "build.hermit_skid_refusal_compile_in_pinned_root"
        | "build.hermit_skid_refusal_in_pinned_root"
        | "test.skid_refusal_ranking" => SKID_REFUSAL_COHORT,
        _ => DEFAULT_COHORT,
    }
}

/// The build mode this run's prepared records must name: the whole-run
/// [`BUILD_MODE_ENV`] switch, defaulting to Cargo like the producer command.
/// `build_environment` deliberately does not capture that variable, so this
/// check is what refuses a record the other mode's producer rewrote.
pub fn expected_build_mode() -> Result<String, String> {
    match std::env::var(BUILD_MODE_ENV) {
        Ok(mode) if mode == "cargo" || mode == "buck" => Ok(mode),
        Ok(other) => Err(format!(
            "unknown {BUILD_MODE_ENV} {other:?}; expected cargo or buck"
        )),
        Err(_) => Ok("cargo".into()),
    }
}

/// The build mode `cohort`'s prepared record must name in this run: the
/// whole-run [`expected_build_mode`], overridden by the cohort's pin
/// ([`PreparedCohort::pinned_build_mode`]). Consumers check through this
/// so a buck run accepts the native-exec cohort's truthful cargo record
/// — the exemption is by cohort name only, never a general mode waive.
pub fn expected_build_mode_for(cohort: PreparedCohort) -> Result<String, String> {
    Ok(cohort
        .resolve_build_mode(&expected_build_mode()?)
        .to_string())
}

#[cfg_attr(not(buck_build), path = "../../cargo-guest-binaries.rs")]
#[cfg_attr(buck_build, path = "../mapped/ci/cargo-guest-binaries.rs")]
mod cargo_guests;

#[cfg_attr(not(buck_build), path = "../../lit-guest-binaries.rs")]
#[cfg_attr(buck_build, path = "../mapped/ci/lit-guest-binaries.rs")]
mod lit_guests;

#[cfg_attr(not(buck_build), path = "../../record-replay-workloads.rs")]
#[cfg_attr(buck_build, path = "../mapped/ci/record-replay-workloads.rs")]
pub mod record_workloads;

#[derive(Debug, Eq, PartialEq)]
pub struct Arguments {
    pub build: Vec<String>,
    pub runtime: Vec<String>,
}

/// Separate only the Cargo selectors that validation actually supports.
/// Everything following `--` belongs to the test filter, even if it resembles
/// a Cargo selector. Never reconstruct argv by joining it into shell text.
pub fn split_arguments(args: &[String]) -> Result<Arguments, String> {
    let mut result = Arguments {
        build: Vec::new(),
        runtime: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            result.runtime.extend_from_slice(&args[index..]);
            break;
        }
        match arg.as_str() {
            "--workspace"
            | "--all"
            | "--lib"
            | "--bins"
            | "--tests"
            | "--benches"
            | "--examples"
            | "--all-targets"
            | "--all-features"
            | "--no-default-features" => {
                result.build.push(arg.clone());
            }
            "-p" | "--package" | "--exclude" | "-F" | "--features" | "--bin" | "--example"
            | "--test" | "--bench" | "--target" => {
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.is_empty() && !value.starts_with('-'))
                    .ok_or_else(|| format!("Cargo selector {arg} requires a value"))?;
                result.build.extend([arg.clone(), value.clone()]);
                index += 1;
            }
            "--release" | "--cargo-profile" | "--manifest-path" | "--target-dir" => {
                return Err(format!("unrecorded Cargo build option {arg}"));
            }
            "--profile"
            | "-j"
            | "--test-threads"
            | "-E"
            | "--filter-expr"
            | "--message-format"
            | "--message-format-version"
            | "--color" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("Nextest runtime option {arg} requires a value"))?;
                result.runtime.extend([arg.clone(), value.clone()]);
                index += 1;
            }
            "--no-capture" | "--nocapture" | "--no-fail-fast" | "--fail-fast" => {
                result.runtime.push(arg.clone());
            }
            _ => {
                if [
                    "--package=",
                    "--exclude=",
                    "--features=",
                    "--bin=",
                    "--example=",
                    "--test=",
                    "--bench=",
                    "--target=",
                ]
                .iter()
                .any(|prefix| arg.starts_with(prefix))
                {
                    let (option, value) = arg.split_once('=').expect("matched equals prefix");
                    if value.is_empty() {
                        return Err(format!("Cargo selector {option} requires a value"));
                    }
                    result.build.extend([option.into(), value.into()]);
                } else if arg.starts_with("--cargo-profile=")
                    || arg.starts_with("--manifest-path=")
                    || arg.starts_with("--target-dir=")
                {
                    return Err(format!("unrecorded Cargo build option {arg}"));
                } else if ["--profile=", "--test-threads=", "--filter-expr="]
                    .iter()
                    .any(|prefix| arg.starts_with(prefix))
                    || arg.strip_prefix("-j").is_some_and(|value| {
                        !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
                    })
                {
                    result.runtime.push(arg.clone());
                } else if arg.starts_with('-') {
                    return Err(format!(
                        "unrecognized option before the test-filter separator: {arg}"
                    ));
                } else {
                    result.runtime.push(arg.clone());
                }
            }
        }
        index += 1;
    }
    Ok(result)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn selection_key(args: &[String]) -> String {
    digest(&serde_json::to_vec(args).expect("string vector is serializable"))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct FileIdentity {
    path: PathBuf,
    size: u64,
    mode: u32,
    sha256: String,
}

/// Each identity field that differs between two observations of one path, as
/// `name before -> after`.
///
/// The link count is reported but never compared on its own: adding or
/// removing a hard link also changes ctime, which is compared. Naming it tells
/// a writer that only linked or unlinked the inode apart from one that wrote
/// its bytes. A 2026-10-07 validation refused /src/target/validate/hermit as
/// "changed while hashing" without saying which field moved, which left
/// nothing to identify the writer with.
fn metadata_changes(before: &fs::Metadata, after: &fs::Metadata) -> Vec<String> {
    let time = |seconds: i64, nanoseconds: i64| format!("{seconds}.{nanoseconds:09}");
    let fields = [
        ("dev", before.dev().to_string(), after.dev().to_string()),
        ("ino", before.ino().to_string(), after.ino().to_string()),
        ("size", before.len().to_string(), after.len().to_string()),
        (
            "mode",
            format!("{:o}", before.mode()),
            format!("{:o}", after.mode()),
        ),
        (
            "mtime",
            time(before.mtime(), before.mtime_nsec()),
            time(after.mtime(), after.mtime_nsec()),
        ),
        (
            "ctime",
            time(before.ctime(), before.ctime_nsec()),
            time(after.ctime(), after.ctime_nsec()),
        ),
    ];
    let mut changed: Vec<String> = fields
        .into_iter()
        .filter(|(_, old, new)| old != new)
        .map(|(name, old, new)| format!("{name} {old} -> {new}"))
        .collect();
    if !changed.is_empty() {
        changed.push(format!("nlink {} -> {}", before.nlink(), after.nlink()));
    }
    changed
}

fn file_identity(path: &Path, executable: bool) -> Result<FileIdentity, String> {
    let before = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect prepared input {}: {error}", path.display()))?;
    if !before.is_file() || executable && before.mode() & 0o111 == 0 {
        return Err(format!(
            "prepared input is not a regular {}file: {}",
            if executable { "executable " } else { "" },
            path.display()
        ));
    }
    let mut file = fs::File::open(path)
        .map_err(|error| format!("cannot open prepared input {}: {error}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("cannot inspect open input {}: {error}", path.display()))?;
    if before.dev() != opened.dev() || before.ino() != opened.ino() {
        return Err(format!(
            "prepared input changed while opening {}",
            path.display()
        ));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0; 128 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot hash prepared input {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let after = fs::symlink_metadata(path)
        .map_err(|error| format!("prepared input disappeared {}: {error}", path.display()))?;
    let changed = metadata_changes(&before, &after);
    if !changed.is_empty() {
        return Err(format!(
            "prepared input changed while hashing {}: {}",
            path.display(),
            changed.join(", ")
        ));
    }
    Ok(FileIdentity {
        path: path.to_owned(),
        size: before.len(),
        mode: before.mode(),
        sha256: hex::encode(hasher.finalize()),
    })
}

/// Run git in `root` itself.
///
/// The preparation identity must describe the checkout this tool was pointed
/// at. An inherited `GIT_DIR` would make these reads describe the caller's
/// repository instead, and the scratch fixtures that exercise this function
/// would write into it (https://github.com/rrnewton/hermit/issues/3362).
fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let result = crate::git_environment::git_command()
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|error| format!("cannot inspect preparation source: {error}"))?;
    if !result.status.success() {
        return Err(format!(
            "cannot inspect preparation source with git {args:?}: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(result.stdout)
}

/// The parts of one root's source identity, kept in the record so a
/// stale refusal can name the root and the part that changed instead
/// of reporting one opaque hash (dh-0pw53).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SourcePart {
    head: String,
    tree: String,
    diff_sha256: String,
    untracked: Vec<(String, String, u32)>,
}

fn source_snapshot(root: &Path) -> Result<(String, SourcePart), String> {
    let mut hash = Sha256::new();
    let mut head = String::new();
    let mut tree = String::new();
    let mut diff_sha256 = String::new();
    for (index, args) in [
        &["rev-parse", "HEAD", "HEAD^{tree}"][..],
        &[
            "diff",
            "--binary",
            "--no-ext-diff",
            "--submodule=diff",
            "--no-textconv",
            "HEAD",
            "--",
        ][..],
    ]
    .iter()
    .enumerate()
    {
        let bytes = git_bytes(root, args)?;
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
        if index == 0 {
            let text =
                std::str::from_utf8(&bytes).map_err(|_| "git rev-parse output is not UTF-8")?;
            let mut lines = text.lines();
            head = lines.next().unwrap_or_default().to_string();
            tree = lines.next().unwrap_or_default().to_string();
        } else {
            diff_sha256 = hex::encode(Sha256::digest(&bytes));
        }
    }
    let untracked_bytes = git_bytes(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked = Vec::new();
    for name in untracked_bytes
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::str::from_utf8(name)
            .map_err(|_| "untracked preparation source path is not UTF-8")?;
        let identity = file_identity(&root.join(name), false)?;
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update(identity.sha256.as_bytes());
        hash.update(identity.mode.to_le_bytes());
        untracked.push((name.to_string(), identity.sha256, identity.mode));
    }
    let part = SourcePart {
        head,
        tree,
        diff_sha256,
        untracked,
    };
    Ok((hex::encode(hash.finalize()), part))
}

fn source_identity(root: &Path) -> Result<String, String> {
    Ok(source_snapshot(root)?.0)
}

/// Why CURRENT no longer matches RECORD, naming the first differing
/// root and part (dh-0pw53): HEAD, tree, tracked diff, or the first
/// added/removed/changed untracked file.
fn stale_source_detail(
    record: &PreparedRecord,
    current: &BTreeMap<PathBuf, String>,
    current_parts: &BTreeMap<PathBuf, SourcePart>,
) -> String {
    for (root, before_identity) in &record.sources {
        if current.get(root) == Some(before_identity) {
            continue;
        }
        let Some(before) = record.source_parts.get(root) else {
            return format!("source identity changed at {}", root.display());
        };
        let Some(after) = current_parts.get(root) else {
            return format!(
                "source identity changed at {}: source root is gone",
                root.display()
            );
        };
        if after.head != before.head {
            return format!(
                "source identity changed at {}: HEAD moved {}..{}",
                root.display(),
                &before.head[..before.head.len().min(12)],
                &after.head[..after.head.len().min(12)]
            );
        }
        if after.tree != before.tree {
            return format!(
                "source identity changed at {}: HEAD tree changed",
                root.display()
            );
        }
        if after.diff_sha256 != before.diff_sha256 {
            return format!(
                "source identity changed at {}: tracked diff changed",
                root.display()
            );
        }
        let before_map: BTreeMap<&str, (&str, u32)> = before
            .untracked
            .iter()
            .map(|(name, sha, mode)| (name.as_str(), (sha.as_str(), *mode)))
            .collect();
        let after_map: BTreeMap<&str, (&str, u32)> = after
            .untracked
            .iter()
            .map(|(name, sha, mode)| (name.as_str(), (sha.as_str(), *mode)))
            .collect();
        for (name, value) in &after_map {
            match before_map.get(name) {
                None => {
                    return format!(
                        "source identity changed at {}: untracked file {name} was added",
                        root.display()
                    );
                }
                Some(old) if old != value => {
                    return format!(
                        "source identity changed at {}: untracked file {name} changed",
                        root.display()
                    );
                }
                _ => {}
            }
        }
        for name in before_map.keys() {
            if !after_map.contains_key(name) {
                return format!(
                    "source identity changed at {}: untracked file {name} was removed",
                    root.display()
                );
            }
        }
        return format!("source identity changed at {}", root.display());
    }
    "source identity changed".to_string()
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read metadata {}: {error}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid metadata {}: {error}", path.display()))
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("metadata has no nonempty {key}"))
}

fn target_path(target: &Path, raw: &str) -> Result<PathBuf, String> {
    let input = Path::new(raw);
    if input
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(format!("prepared input contains a parent traversal: {raw}"));
    }
    let path = if input.is_absolute() {
        input.to_owned()
    } else {
        target.join(input)
    };
    if !path.starts_with(target) {
        return Err(format!(
            "prepared input is outside target {}: {raw}",
            target.display()
        ));
    }
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("missing prepared input {}: {error}", path.display()))?;
    if canonical != path {
        return Err(format!(
            "prepared input uses a symlink or noncanonical path: {raw}"
        ));
    }
    Ok(path)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct BinaryIdentity {
    binary_id: String,
    package_id: String,
    binary_name: String,
    kind: String,
    build_platform: String,
    executable: FileIdentity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SelectionRecord {
    build_args: Vec<String>,
    metadata: FileIdentity,
    binaries: Vec<BinaryIdentity>,
    runtime_files: Vec<FileIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PreparedRecord {
    schema: u32,
    project: Option<PreparedProject>,
    repository: PathBuf,
    target: PathBuf,
    sources: BTreeMap<PathBuf, String>,
    /// Per-root identity parts, for stale refusals that name the
    /// changed root and part (dh-0pw53). Defaulted so records
    /// written before this field still read.
    #[serde(default)]
    source_parts: BTreeMap<PathBuf, SourcePart>,
    rustc: String,
    cargo_config: BTreeMap<PathBuf, Option<FileIdentity>>,
    build_environment: BTreeMap<String, String>,
    cargo_metadata: FileIdentity,
    selections: BTreeMap<String, SelectionRecord>,
    guests: Vec<FileIdentity>,
    /// detcore/tests/lit-guests' programs, for a selection that runs lit.
    lit_guests: Vec<FileIdentity>,
    record_workloads: Option<RecordWorkloads>,
    cpu_wrapper: CpuWrapperRecord,
    /// The graph profile whose `prepare` wrote this record.
    prepared_for: String,
    /// The Cargo profile that built every recorded executable, as
    /// [`recorded_cargo_profile`] names it.
    cargo_profile: String,
    /// The whole-run build mode (`cargo` or `buck`) whose `prepare` wrote
    /// this record. Half of the cohort key; see [`PreparedCohort`].
    build_mode: String,
    /// The canonical sorted qualified feature list of this record's
    /// selections (`prepared_feature_set`); empty when none name features.
    /// The other half of the cohort key.
    feature_set: String,
}

/// A neutral second Cargo project consumes an already-produced core tool
/// cohort. It never claims the core CPU wrapper belongs to its own Cargo graph.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PreparedProject {
    descriptor: FileIdentity,
    graph: FileIdentity,
    tools_root: PathBuf,
    core_preparation: FileIdentity,
    shared_package: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectDescriptor {
    schema: u32,
    repository: PathBuf,
    graph: PathBuf,
    tools_root: PathBuf,
    shared_package: String,
}

fn project(root: &Path) -> Result<Option<PreparedProject>, String> {
    let Some(path) = std::env::var_os(PROJECT_ENV) else {
        return Ok(None);
    };
    project_at(root, &PathBuf::from(path)).map(Some)
}

fn project_at(root: &Path, path: &Path) -> Result<PreparedProject, String> {
    if !path.is_absolute() || path.canonicalize().map_err(|e| e.to_string())? != path {
        return Err("prepared project descriptor must be an explicit canonical file".into());
    }
    let descriptor = file_identity(path, false)?;
    if descriptor.size > 65536 {
        return Err("prepared project descriptor exceeds its size bound".into());
    }
    let decoded: ProjectDescriptor =
        serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if decoded.schema != 1
        || decoded.repository != root
        || decoded.shared_package.is_empty()
        || !decoded.tools_root.is_absolute()
        || decoded
            .tools_root
            .canonicalize()
            .map_err(|e| e.to_string())?
            != decoded.tools_root
        || decoded.tools_root == root
        || !decoded.graph.is_absolute()
        || decoded.graph.canonicalize().map_err(|e| e.to_string())? != decoded.graph
    {
        return Err(
            "prepared project has an unknown schema, repository, graph, or tool owner".into(),
        );
    }
    let relative = decoded
        .graph
        .strip_prefix(root)
        .map_err(|_| "prepared project graph is outside its repository")?;
    // The source identity includes the committed authored graph. A generated
    // ignored scratch DAG cannot silently supply a second preparation population.
    git_bytes(
        root,
        &[
            "ls-files",
            "--error-unmatch",
            "--",
            relative.to_str().ok_or("non-UTF-8 project graph")?,
        ],
    )?;
    let graph = file_identity(&decoded.graph, false)?;
    let core_preparation = file_identity(
        &decoded
            .tools_root
            .join("target/ci/nextest-binaries/current.json"),
        false,
    )?;
    check_identity(&descriptor, false)?;
    Ok(PreparedProject {
        descriptor,
        graph,
        tools_root: decoded.tools_root,
        core_preparation,
        shared_package: decoded.shared_package,
    })
}

fn same_core_package(
    project: &PreparedProject,
    consumer: &Value,
    core: &Value,
) -> Result<(), String> {
    fn owner(cargo: &Value, package: &str) -> Result<Vec<u8>, String> {
        let matches = cargo["packages"]
            .as_array()
            .ok_or("missing Cargo package map")?
            .iter()
            .filter(|row| row["name"].as_str() == Some(package))
            .collect::<Vec<_>>();
        if matches.len() != 1 {
            return Err("shared core package is missing or ambiguous".into());
        }
        let manifest = Path::new(string(matches[0], "manifest_path")?);
        git_bytes(
            manifest
                .parent()
                .ok_or("core package manifest has no directory")?,
            &["rev-parse", "HEAD", "HEAD^{tree}"],
        )
    }
    if owner(consumer, &project.shared_package)? != owner(core, &project.shared_package)? {
        return Err("consumer's core source pin/tree differs from its tool cohort".into());
    }
    Ok(())
}

/// A prepared project's core tool owner: its store, locked shared, and its
/// published record. It is step 1 of the global lock order, taken before the
/// project's own store; its target is locked with the project's own in step 3.
/// Consumers keep it until their Nextest child has joined. There is no
/// fallback to building a wrapper in a test node.
struct ToolOwner {
    project: PreparedProject,
    record: PreparedRecord,
    _store: LockedArtifacts,
}

impl ToolOwner {
    fn open(project: Option<PreparedProject>) -> Result<Option<Self>, String> {
        let Some(project) = project else {
            return Ok(None);
        };
        // The core tool cohort is the default cohort by construction; the
        // record check below refuses a project record in its place.
        let store = LockedArtifacts::open(&project.tools_root, false, DEFAULT_COHORT)?;
        check_identity(&project.core_preparation, false)?;
        let record = store.current()?;
        if record.schema != RECORD_SCHEMA
            || record.project.is_some()
            || record.repository != project.tools_root
        {
            return Err("tool cohort is not the original core preparation owner".into());
        }
        Ok(Some(Self {
            project,
            record,
            _store: store,
        }))
    }

    /// Check the core preparation, with its target locked (step 3).
    fn verify(&self) -> Result<(), String> {
        let (project, record) = (&self.project, &self.record);
        check_identity(&record.cargo_metadata, false)?;
        let cargo = read_json(&record.cargo_metadata.path)?;
        let target = Path::new(string(&cargo, "target_directory")?);
        if target != record.target
            || target.canonicalize().map_err(|e| e.to_string())? != target
            || record.sources != sources(&cargo, &project.tools_root)?
            || record.rustc != rustc_identity()?
        {
            return Err("core tool cohort has changed source, compiler, or Cargo target".into());
        }
        // These are the producer's recorded config inputs, not a claim that two
        // distinct Cargo projects have the same target-dir/build environment. The
        // immutable core record retains its actual original build environment;
        // the consumer's own environment is still checked by verify_record.
        for (path, identity) in &record.cargo_config {
            match identity {
                Some(identity) => check_identity(identity, false)?,
                None if !path.try_exists().map_err(|e| e.to_string())? => (),
                None => return Err("core tool cohort Cargo configuration changed".into()),
            }
        }
        verify_cpu_wrapper(record, &cargo, None)?;
        check_identity(&project.core_preparation, false)
    }
}

/// The locks of a reader of a published generation, in the global lock
/// order: the tool owner's store, ROOT's cohort store, then both targets.
struct ReaderLocks {
    owner: Option<ToolOwner>,
    artifacts: LockedArtifacts,
}

impl ReaderLocks {
    /// Steps 1 and 2. PROJECT is ROOT's prepared project, which
    /// `verify_record` requires the record to name.
    fn open(
        root: &Path,
        cohort: PreparedCohort,
        project: Option<PreparedProject>,
    ) -> Result<Self, String> {
        let owner = ToolOwner::open(project)?;
        let artifacts = LockedArtifacts::open(root, false, cohort)?;
        Ok(Self { owner, artifacts })
    }

    /// Step 3, then RECORD (and its tool owner) checked under every lock.
    fn verify(&mut self, root: &Path, record: &PreparedRecord) -> Result<Value, String> {
        self.artifacts
            .lock_targets(&record.target, self.owner.as_ref())?;
        verify_record(root, record, &self.artifacts, self.owner.as_ref())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RecordWorkload {
    name: String,
    source: FileIdentity,
    executable: FileIdentity,
    cargo_origin: Option<FileIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RecordWorkloads {
    cargo_events: FileIdentity,
    compiler: FileIdentity,
    c_flags: Vec<String>,
    workloads: Vec<RecordWorkload>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct CpuWrapperRecord {
    metadata: FileIdentity,
    executable: FileIdentity,
}

fn cpu_wrapper_artifact(
    events: &str,
    cargo: &Value,
    target: &Path,
) -> Result<FileIdentity, String> {
    let packages = cargo["packages"]
        .as_array()
        .ok_or("missing Cargo packages")?;
    let packages = packages
        .iter()
        .filter(|p| p["name"] == CPU_WRAPPER_PACKAGE)
        .collect::<Vec<_>>();
    if packages.len() != 1 {
        return Err("CPU wrapper package is missing or ambiguous".into());
    }
    let package = packages[0];
    let package_id = string(package, "id")?;
    let targets = package["targets"]
        .as_array()
        .ok_or("missing CPU wrapper targets")?;
    if targets
        .iter()
        .filter(|t| t["name"] == CPU_WRAPPER_TARGET && t["kind"] == serde_json::json!(["bin"]))
        .count()
        != 1
    {
        return Err("CPU wrapper Cargo target is missing or ambiguous".into());
    }
    let mut found = None;
    for line in events.lines() {
        let event: Value = serde_json::from_str(line)
            .map_err(|e| format!("invalid CPU wrapper Cargo event: {e}"))?;
        if event["reason"] != "compiler-artifact" || event["target"]["name"] != CPU_WRAPPER_TARGET {
            continue;
        }
        // An all-targets build (the unified selection, see prepare_cpu_wrapper)
        // also compiles the bin's own unit tests under the same target name.
        // That is not the wrapper; a build that reports no normal artifact
        // still fails below.
        if event["profile"]["test"] == true && event["package_id"] == package_id {
            continue;
        }
        if event["package_id"] != package_id
            || event["target"]["kind"] != serde_json::json!(["bin"])
            || event["profile"]["test"] != false
        {
            return Err("CPU wrapper artifact has the wrong package, target, or profile".into());
        }
        let path = target_path(target, string(&event, "executable")?)?;
        if found.replace(file_identity(&path, true)?).is_some() {
            return Err("Cargo emitted ambiguous CPU wrapper artifacts".into());
        }
    }
    found.ok_or_else(|| "Cargo did not report the normal CPU wrapper executable".into())
}

/// OWNER is the held tool owner of RECORD's project, whose target the caller
/// has locked; a core record has none.
fn verify_cpu_wrapper(
    record: &PreparedRecord,
    cargo: &Value,
    owner: Option<&ToolOwner>,
) -> Result<(), String> {
    if let Some(project) = &record.project {
        let owner = owner.ok_or("missing prepared tool owner")?;
        if owner.project != *project {
            return Err("held tool owner belongs to a different prepared project".into());
        }
        owner.verify()?;
        let core = &owner.record;
        same_core_package(project, cargo, &read_json(&core.cargo_metadata.path)?)?;
        if core.cpu_wrapper != record.cpu_wrapper {
            return Err("project CPU wrapper differs from its core tool cohort".into());
        }
        if let Some(configured) = std::env::var_os(CPU_WRAPPER_ENV) {
            if Path::new(&configured) != record.cpu_wrapper.executable.path {
                return Err("configured CPU wrapper differs from the prepared executable".into());
            }
        }
        return Ok(());
    }
    check_identity(&record.cpu_wrapper.metadata, false)?;
    let events =
        fs::read_to_string(&record.cpu_wrapper.metadata.path).map_err(|e| e.to_string())?;
    if cpu_wrapper_artifact(&events, cargo, &record.target)? != record.cpu_wrapper.executable {
        return Err("prepared CPU wrapper executable changed".into());
    }
    if let Some(configured) = std::env::var_os(CPU_WRAPPER_ENV) {
        if Path::new(&configured) != record.cpu_wrapper.executable.path {
            return Err("configured CPU wrapper differs from the prepared executable".into());
        }
    }
    Ok(())
}

/// Build the nextest CPU wrapper, reporting its artifact in DESTINATION.
///
/// With UNIFIED (the Cargo profile and unified selection of a graph profile in
/// UNIFIED_CPU_WRAPPER_PROFILES) the wrapper is built by the very command its
/// producer already ran, so every unit is fresh and Cargo only reports them. Built on its own,
/// `-p hermit-manifest-plan --bin nextest-cpu-wrapper` resolved features by
/// itself in the dev profile and recompiled the package and its Reverie
/// dependencies whenever the Reverie pin had moved, which is most runs: 25.96 s
/// of build.workspace_in_pinned_root on the critical path of dfce652d
/// (2026-10-15). See `unified_selection` for why separate selections rebuild.
fn prepare_cpu_wrapper(
    root: &Path,
    destination: &Path,
    unified: Option<(&str, &[String])>,
) -> Result<(), PreparationError> {
    let args = match unified {
        Some((cargo_profile, selection)) => {
            let mut args = ["build", "--locked", "--profile", cargo_profile]
                .map(String::from)
                .to_vec();
            args.extend(selection.iter().cloned());
            args.push("--message-format=json-render-diagnostics".into());
            args
        }
        None => [
            "build",
            "--locked",
            "--message-format=json-render-diagnostics",
            "-p",
            CPU_WRAPPER_PACKAGE,
            "--bin",
            CPU_WRAPPER_TARGET,
        ]
        .map(String::from)
        .to_vec(),
    };
    cargo_output(root, &args, destination)
}

/// The Cargo target a producer builds into, locked exclusively before any
/// build, together with its prepared project's core tool owner's target,
/// shared (step 3 of the global lock order). One operation cannot hold one
/// target both ways, so a project that builds into its core tool owner's
/// target is refused by name.
fn lock_producer_target(
    artifacts: &mut LockedArtifacts,
    cargo: &Value,
    tool_owner: Option<&ToolOwner>,
    root: &Path,
    cohort: PreparedCohort,
    operation: &str,
) -> Result<PathBuf, String> {
    let target = PathBuf::from(string(cargo, "target_directory")?);
    fs::create_dir_all(&target).map_err(|e| {
        format!(
            "cannot create the Cargo target directory {}: {e}",
            target.display()
        )
    })?;
    if !target.is_absolute() || target.canonicalize().ok().as_ref() != Some(&target) {
        return Err(format!(
            "Cargo reported a noncanonical target directory {}",
            target.display()
        ));
    }
    check_cohort_target(root, cohort, &target, operation)?;
    if let Some(owner) = tool_owner {
        if directory_key(&owner.record.target).ok() == Some(directory_key(&target)?) {
            return Err(format!(
                "{operation} refused: this prepared project builds into Cargo target {}, which is its core tool owner's target; give the project its own target",
                target.display()
            ));
        }
    }
    artifacts.lock_targets(&target, tool_owner)?;
    Ok(target)
}

/// Explicit standalone preparation. Official test consumers never call this.
///
/// It locks the Cargo target it builds into exclusively, the same
/// `TargetLock` every producer and reader of that target takes, and no
/// artifact store's lock. A build into a private target, such as each real
/// Nextest fixture case's, therefore never waits on the checkout's store
/// lock, which every outer test node holds shared for its whole run; a build
/// into a target a prepared generation uses waits for that generation's
/// producer and readers (dh-g3xj4x). Its own files live in the store
/// directory under that target.
pub fn build_cpu_wrapper(root: &Path) -> Result<PathBuf, PreparationError> {
    if std::env::var(REQUIRED_ENV).as_deref() == Ok("1") {
        return Err("an official consumer cannot build a CPU wrapper".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let metadata = ["metadata", "--locked", "--format-version", "1"].map(String::from);
    let output = cargo_command(&root, &metadata)?
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| e.to_string())?;
    cargo_status(output.status, &metadata)?;
    let reported: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid Cargo metadata: {e}"))?;
    let reported = Path::new(string(&reported, "target_directory")?);
    if !reported.is_absolute() {
        return Err(format!(
            "Cargo reported a relative target directory {}",
            reported.display()
        )
        .into());
    }
    fs::create_dir_all(reported).map_err(|e| {
        format!(
            "cannot create the Cargo target directory {}: {e}",
            reported.display()
        )
    })?;
    let target = reported.canonicalize().map_err(|e| {
        format!(
            "cannot resolve the Cargo target directory {}: {e}",
            reported.display()
        )
    })?;
    let _target = acquire_targets(&[(&target, true)])?;
    let store = target.join("ci/nextest-binaries");
    let cargo_path = store.join("standalone-cargo.json");
    cargo_output(&root, &metadata, &cargo_path)?;
    let cargo = read_json(&cargo_path)?;
    let cargo_target = Path::new(string(&cargo, "target_directory")?);
    // The lock protects only the target it lives in.
    if cargo_target.canonicalize().ok().as_deref() != Some(target.as_path()) {
        return Err(format!(
            "standalone CPU wrapper build refused: Cargo's target directory changed from {} to {} after its lock was taken",
            target.display(),
            cargo_target.display()
        )
        .into());
    }
    let events = store.join("standalone-cpu-wrapper.jsonl");
    prepare_cpu_wrapper(&root, &events, None)?;
    Ok(cpu_wrapper_artifact(
        &fs::read_to_string(events).map_err(|e| e.to_string())?,
        &cargo,
        cargo_target,
    )?
    .path)
}

pub fn cpu_wrapper(root: &Path) -> Result<PathBuf, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let cohort = PreparedCohort::from_env()?;
    let mut locks = ReaderLocks::open(&root, cohort, project(&root)?)?;
    let record = locks.artifacts.current()?;
    check_cohort_target(&root, cohort, &record.target, "prepared CPU wrapper lookup")?;
    locks.verify(&root, &record)?;
    Ok(record.cpu_wrapper.executable.path)
}

/// A comparison context for the regular calibration, after the ordinary
/// preparation checks. Other selectors retain their existing timeout path.
pub fn budget_context(
    root: &Path,
    args: &[String],
    launch: Option<&Path>,
) -> Result<String, String> {
    budget_context_with(root, args, launch, None)
}

/// The selection the Nextest budgets calibrate: the regular crates, which
/// belong to the default cohort.
const REGULAR_BUDGET_SELECTION: [&str; 9] = [
    "--workspace",
    "--exclude",
    "hermit-detcore",
    "--exclude",
    "hermit-detcore-tests",
    "--exclude",
    "hermit-run",
    "--exclude",
    "hermetic_infra_hermit_flaky-tests",
];

/// What `run` hands its budget check. A default-cohort run passes its own
/// record and Cargo metadata, whose locks it already holds. Another cohort's
/// selection needs none: the check answers it without a lock. A non-default
/// cohort running the regular selection is refused by name, because its
/// check would need the default cohort's store after this run's target.
fn budget_held<'a>(
    cohort: PreparedCohort,
    build: &[String],
    record: &'a PreparedRecord,
    cargo: &'a Value,
) -> Result<Option<(&'a PreparedRecord, &'a Value)>, String> {
    if cohort.is_default() {
        return Ok(Some((record, cargo)));
    }
    if REGULAR_BUDGET_SELECTION
        .iter()
        .copied()
        .eq(build.iter().map(String::as_str))
    {
        return Err(format!(
            "prepared Nextest run refused: cohort {} runs the regular budget selection, which belongs to the default cohort; resolve and run its budgets in a default-cohort run",
            cohort.name()
        ));
    }
    Ok(None)
}

/// HELD is the default cohort's record and its verified Cargo metadata when
/// the caller already holds their locks, as `run` of the default cohort
/// does: it may take no lock after its targets.
fn budget_context_with(
    root: &Path,
    args: &[String],
    launch: Option<&Path>,
    held: Option<(&PreparedRecord, &Value)>,
) -> Result<String, String> {
    let launch_context = match launch {
        Some(path) => crate::nextest_cohort::verify(path)?,
        None => (None, None),
    };
    let parsed = split_arguments(args)?;
    if parsed.build != REGULAR_BUDGET_SELECTION {
        return Ok("null".into());
    }
    // The regular selection belongs to the default cohort.
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let locked;
    let (record, cargo) = match held {
        Some(held) => held,
        None => {
            let mut locks = ReaderLocks::open(&root, DEFAULT_COHORT, project(&root)?)?;
            let record = locks.artifacts.current()?;
            let cargo = locks.verify(&root, &record)?;
            locked = (locks, record, cargo);
            (&locked.1, &locked.2)
        }
    };
    verify_selection(record, cargo, &parsed.build)?;
    let excluded = format!(":(exclude){}", crate::nextest_cpu::CALIBRATION_PATH);
    let tree = git_bytes(&root, &["ls-tree", "-r", "-z", "HEAD"])?;
    let mut source_hash = Sha256::new();
    for entry in tree
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let path = entry
            .splitn(2, |byte| *byte == b'\t')
            .nth(1)
            .ok_or("invalid Git tree entry")?;
        if path != crate::nextest_cpu::CALIBRATION_PATH.as_bytes() {
            source_hash.update(entry);
            source_hash.update([0]);
        }
    }
    let dirty = git_bytes(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--",
            ".",
            &excluded,
        ],
    )?;
    // Only the derived calibration table is excluded. Its own digest is bound
    // separately in the resolved map. Dirty source never activates a table.
    let source_sha256 = hex::encode(source_hash.finalize());
    let mut environment = record.build_environment.clone();
    if environment.get("CARGO_TARGET_DIR").map(Path::new) == Some(record.target.as_path()) {
        environment.insert("CARGO_TARGET_DIR".into(), "${VERIFIED_TARGET}".into());
    }
    // Cargo configuration contents remain exact. Logical placement preserves
    // precedence without equating physical executable paths across checkouts.
    let config = record
        .cargo_config
        .iter()
        .filter_map(|(path, identity)| {
            identity.as_ref().map(|identity| {
                let location = if let Ok(relative) = path.strip_prefix(&root) {
                    format!("source/{}", relative.display())
                } else if let Some(parent) = path.parent().and_then(Path::parent) {
                    match root.ancestors().position(|ancestor| ancestor == parent) {
                        Some(depth) => format!(
                            "ancestor-{depth}/{}",
                            path.file_name().unwrap().to_string_lossy()
                        ),
                        None => path.display().to_string(),
                    }
                } else {
                    path.display().to_string()
                };
                (location, identity.mode, identity.sha256.clone())
            })
        })
        .collect::<BTreeSet<_>>();
    let build = serde_json::to_vec(&(&record.rustc, &parsed.build, environment, config))
        .map_err(|e| e.to_string())?;
    let machine = fs::read_to_string("/proc/cpuinfo")
        .map_err(|e| e.to_string())?
        .lines()
        .find_map(|line| {
            line.strip_prefix("model name")
                .and_then(|value| value.split_once(':'))
                .map(|(_, value)| value.trim().to_string())
        })
        .ok_or("cannot identify calibration CPU model")?;
    let (execution_cohort, launch_proof) = launch_context;
    let context = crate::nextest_cpu::BudgetContext {
        source_sha256,
        source_clean: dirty.is_empty(),
        build_sha256: hex::encode(Sha256::digest(&build)),
        machine: format!("{}:{machine}", std::env::consts::ARCH),
        available_cpus: std::thread::available_parallelism()
            .map_err(|e| e.to_string())?
            .get() as u64,
        execution_cohort,
        launch_proof,
    };
    serde_json::to_string(&context).map_err(|e| e.to_string())
}

fn build_environment() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "RUSTFLAGS"
                    | "SOURCE_DATE_EPOCH"
                    | "CARGO_ENCODED_RUSTFLAGS"
                    | "RUSTDOCFLAGS"
                    | "RUSTC"
                    | "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "RUSTUP_TOOLCHAIN"
                    | "CARGO_BUILD_TARGET"
                    | "CARGO_TARGET_DIR"
                    | "CARGO_BUILD_BUILD_DIR"
                    | "CC"
                    | "CXX"
                    | "AR"
                    | "CFLAGS"
                    | "CXXFLAGS"
                    | "LDFLAGS"
                    | "LIBRARY_PATH"
            ) || name.starts_with("CARGO_PROFILE_")
                || (name.starts_with("CARGO_TARGET_") && name != "CARGO_TARGET_TMPDIR")
                || ["CC_", "CXX_", "AR_", "CFLAGS_", "CXXFLAGS_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

fn rustc_identity() -> Result<String, String> {
    let result = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("-vV")
        .output()
        .map_err(|error| format!("cannot identify preparation compiler: {error}"))?;
    if !result.status.success() {
        return Err("cannot identify preparation compiler".into());
    }
    String::from_utf8(result.stdout).map_err(|_| "compiler identity is not UTF-8".into())
}

fn metadata_binaries(
    metadata: &Value,
    cargo: &Value,
    target: &Path,
) -> Result<(Vec<BinaryIdentity>, Vec<FileIdentity>), String> {
    let build = metadata
        .get("rust-build-meta")
        .ok_or("Nextest metadata has no rust-build-meta")?;
    if Path::new(string(build, "target-directory")?) != target {
        return Err("Nextest metadata names a different Cargo target directory".into());
    }
    let packages = cargo
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("Cargo metadata has no package list")?;
    let mut package_ids = BTreeMap::new();
    for package in packages {
        let id = string(package, "id")?;
        if package_ids.insert(id, package).is_some() {
            return Err(format!("Cargo metadata repeats package identity {id}"));
        }
    }
    let binaries = metadata
        .get("rust-binaries")
        .and_then(Value::as_object)
        .filter(|binaries| !binaries.is_empty())
        .ok_or("Nextest metadata has no test executables")?;
    let mut result = Vec::new();
    let mut paths = BTreeSet::new();
    let mut seen_targets = BTreeSet::new();
    for (id, binary) in binaries {
        if string(binary, "binary-id")? != id {
            return Err(format!(
                "Nextest binary key disagrees with its identity: {id}"
            ));
        }
        let package_id = string(binary, "package-id")?;
        let package = package_ids
            .get(package_id)
            .ok_or_else(|| format!("Nextest binary {id} names an unknown package {package_id}"))?;
        let name = string(binary, "binary-name")?;
        let kind = string(binary, "kind")?;
        let targets = package
            .get("targets")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("Cargo package {package_id} has no targets"))?;
        if !targets.iter().any(|target| {
            target.get("name").and_then(Value::as_str) == Some(name)
                && target
                    .get("kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| {
                        kinds.iter().any(|value| value.as_str() == Some(kind))
                            || (kind == "lib"
                                && !kinds.is_empty()
                                && kinds.iter().all(|value| {
                                    matches!(
                                        value.as_str(),
                                        Some(
                                            "rlib"
                                                | "dylib"
                                                | "cdylib"
                                                | "staticlib"
                                                | "proc-macro"
                                        )
                                    )
                                }))
                    })
        }) {
            return Err(format!(
                "Nextest executable {id} is not the declared {kind} target {name} in {package_id}"
            ));
        }
        if !seen_targets.insert((package_id, name, kind, string(binary, "build-platform")?)) {
            return Err(format!(
                "Nextest metadata has ambiguous executables for {package_id} {kind} {name}"
            ));
        }
        let path = target_path(target, string(binary, "binary-path")?)?;
        if !paths.insert(path.clone()) {
            return Err(format!(
                "Nextest identities share one executable path: {}",
                path.display()
            ));
        }
        result.push(BinaryIdentity {
            binary_id: id.clone(),
            package_id: package_id.into(),
            binary_name: name.into(),
            kind: kind.into(),
            build_platform: string(binary, "build-platform")?.into(),
            executable: file_identity(&path, true)?,
        });
    }
    let mut runtime_paths = BTreeSet::new();
    for (package, files) in build
        .get("non-test-binaries")
        .and_then(Value::as_object)
        .ok_or("Nextest metadata has no non-test-binaries map")?
    {
        if !package_ids.contains_key(package.as_str()) {
            return Err(format!(
                "Nextest runtime files name unknown Cargo package {package}"
            ));
        }
        for file in files.as_array().ok_or("invalid non-test-binaries entry")? {
            runtime_paths.insert(target_path(target, string(file, "path")?)?);
        }
    }
    let runtime_files = runtime_paths
        .iter()
        .map(|path| file_identity(path, false))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((result, runtime_files))
}

type SourceMap = BTreeMap<PathBuf, String>;
type SourcePartMap = BTreeMap<PathBuf, SourcePart>;

fn sources_and_parts(cargo: &Value, root: &Path) -> Result<(SourceMap, SourcePartMap), String> {
    // One snapshot per root, never two: the identity and the parts must
    // describe the same instant. Taking them in two passes lets an
    // untracked file created (or removed) between the passes change the
    // identity while the parts agree with the record, which degraded
    // the stale refusal to a bare "source identity changed at <root>"
    // naming neither part nor path (dh-j8eb7).
    let mut sources = BTreeMap::new();
    let mut parts = BTreeMap::new();
    for root in source_roots(cargo, root)? {
        let (identity, part) = source_snapshot(&root)?;
        sources.insert(root.clone(), identity);
        parts.insert(root, part);
    }
    Ok((sources, parts))
}

fn source_roots(cargo: &Value, root: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut roots = BTreeSet::from([root.to_owned()]);
    for package in cargo["packages"]
        .as_array()
        .ok_or("Cargo packages are missing")?
    {
        // Registry sources have checksum-bound entries in Cargo.lock. Local
        // and git packages may have mutable checkouts outside this repository.
        if package["source"]
            .as_str()
            .is_some_and(|source| source.starts_with("registry+"))
        {
            continue;
        }
        let manifest = Path::new(string(package, "manifest_path")?);
        let directory = manifest.parent().ok_or("package manifest has no parent")?;
        let git_root = git_bytes(directory, &["rev-parse", "--show-toplevel"])?;
        let git_root = std::str::from_utf8(&git_root)
            .map_err(|_| "non-UTF-8 dependency root")?
            .trim();
        roots.insert(PathBuf::from(git_root));
    }
    Ok(roots)
}

fn sources(cargo: &Value, root: &Path) -> Result<BTreeMap<PathBuf, String>, String> {
    source_roots(cargo, root)?
        .into_iter()
        .map(|root| source_identity(&root).map(|identity| (root, identity)))
        .collect()
}

fn cargo_config(root: &Path) -> Result<BTreeMap<PathBuf, Option<FileIdentity>>, String> {
    let mut paths = BTreeSet::new();
    for parent in root.ancestors() {
        for name in ["config", "config.toml"] {
            paths.insert(parent.join(".cargo").join(name));
        }
    }
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")))
        .ok_or("cannot determine Cargo home")?;
    for name in ["config", "config.toml"] {
        paths.insert(home.join(name));
    }
    paths
        .into_iter()
        .map(|path| {
            let identity = match fs::symlink_metadata(&path) {
                Ok(_) => Some(file_identity(&path, false)?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(format!(
                        "cannot inspect Cargo configuration {}: {error}",
                        path.display()
                    ));
                }
            };
            Ok((path, identity))
        })
        .collect()
}

/// The preparation population comes from the committed graph, not a second
/// runtime reconstruction of the validation driver.
pub fn profile_selections(
    root: &Path,
    profile: &str,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    profile_selections_in_cohort(root, profile, DEFAULT_COHORT)
}

pub fn profile_selections_in_cohort(
    root: &Path,
    profile: &str,
    cohort: PreparedCohort,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let prepared_project = project(root)?;
    let graph_path = prepared_project
        .as_ref()
        .map(|project| project.graph.path.clone())
        .unwrap_or_else(|| root.join("ci/dag/validate.json"));
    let graph = fs::read_to_string(graph_path).map_err(|e| e.to_string())?;
    let graph = dagrun::io::dag_from_json(&graph).map_err(|e| e.to_string())?;
    config_selections_for_project(
        &graph,
        profile,
        prepared_project
            .as_ref()
            .map(|project| project.descriptor.path.as_path()),
        cohort,
    )
}

/// The default cohort's selections of `profile`: every prepared selection
/// the graph does not mark for another cohort.
pub fn config_selections(
    graph: &dagrun::model::DagConfig,
    profile: &str,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    config_selections_in_cohort(graph, profile, DEFAULT_COHORT)
}

pub fn config_selections_in_cohort(
    graph: &dagrun::model::DagConfig,
    profile: &str,
    cohort: PreparedCohort,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    config_selections_for_project(graph, profile, None, cohort)
}

fn config_selections_for_project(
    graph: &dagrun::model::DagConfig,
    profile: &str,
    project: Option<&Path>,
    cohort: PreparedCohort,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    // The full lane's workspace producer is also the producer the privileged
    // barrier verifies (`assert privileged --prepared-by full`), so the full
    // preparation population is the union of the full and privileged
    // selections. Deriving it here, from the graph's labels, keeps a
    // privileged-only node's exact Cargo selection prepared without running
    // that node in the full lane. A graph with no privileged label (unit
    // fixtures) keeps the single-label population.
    let mut labels = vec![profile.to_string()];
    if profile == "full"
        && graph
            .steps
            .iter()
            .any(|step| step.labels.iter().any(|label| label == "privileged"))
    {
        labels.push("privileged".into());
    }
    let selected = dagrun::select_steps_by_labels(graph, &labels).map_err(|e| e.to_string())?;
    let mut selections = BTreeMap::new();
    for step in selected.steps {
        if let Some(args) = step.env.get(SELECTION_ENV) {
            let owner = step.env.get(PROJECT_ENV).map(Path::new);
            if owner.is_some_and(|path| !path.is_absolute()) {
                return Err(format!(
                    "{} has a nonabsolute prepared project owner",
                    step.tag()
                ));
            }
            // The DAG still executes every selected row and enforces its full
            // dependencies. This producer compiles exactly its own Cargo
            // project's selections; a different project must provide its own
            // required preparation record rather than enter the core union.
            if owner != project {
                continue;
            }
            // Cohorts partition one project's selections the same way: this
            // producer compiles exactly its own cohort's, so a feature-gated
            // cohort never enters the default union (or the reverse). An
            // unknown slug refuses here, in every producer, not silently in
            // none of them.
            let step_cohort =
                PreparedCohort::from_slug(step.env.get(COHORT_ENV).map(String::as_str))
                    .map_err(|e| format!("{}: {e}", step.tag()))?;
            if step_cohort != cohort {
                continue;
            }
            if step.env.get(REQUIRED_ENV).map(String::as_str) != Some("1") {
                return Err(format!(
                    "{} does not require prepared executables",
                    step.tag()
                ));
            }
            let args: Vec<String> =
                serde_json::from_str(args).map_err(|e| format!("{}: {e}", step.tag()))?;
            let parsed = split_arguments(&args)?;
            if parsed.build != args || !parsed.runtime.is_empty() || args.is_empty() {
                return Err(format!(
                    "{} has an invalid prepared Cargo selection",
                    step.tag()
                ));
            }
            selections.insert(selection_key(&args), args);
        }
    }
    if selections.is_empty() {
        return Err(if cohort.is_default() {
            format!("profile {profile} has no prepared Nextest selections")
        } else {
            format!(
                "profile {profile} has no prepared Nextest selections in cohort {}",
                cohort.name()
            )
        });
    }
    Ok(selections)
}

/// One cohort's artifact store, locked shared or exclusive.
///
/// # The global lock order (dh-g3xj4x)
///
/// An operation that holds several locks at once takes them in ONE order:
///
/// 1. its prepared project's core tool owner's store, shared
///    ([`ToolOwner::open`]);
/// 2. its own cohort store, shared to read or exclusive to produce;
/// 3. every Cargo target it reads or builds, all at once, ordered by each
///    target directory's (device, inode) ([`acquire_targets`]): its own
///    target in its store's mode, and its tool owner's target shared.
///
/// It requests no lock after step 3. A thread that holds a target lock and
/// asks for any store or target lock is refused by name ("lock order
/// violated") instead of being allowed to wait. Every wait therefore happens
/// while holding only locks earlier in this order. Core stores rank before
/// project stores, because a tool owner is never itself a project. Two stores
/// of one rank are never held together. Targets are taken in ascending
/// (device, inode) order. So no chain of waits can lead back to its start. Standalone
/// preparation takes step 3 alone.
struct LockedArtifacts {
    /// The artifact store; generation staging directories live here for
    /// every cohort.
    root: PathBuf,
    /// This cohort's published record inside the store.
    record: PathBuf,
    exclusive: bool,
    _lock: fs::File,
    /// The Cargo target locks of this operation, taken by
    /// [`LockedArtifacts::lock_targets`] and held for the store lock's
    /// lifetime.
    targets: Vec<TargetLock>,
}

thread_local! {
    /// Cargo target locks this thread holds. While any is held the thread
    /// may take no further lock (the global lock order).
    static TARGETS_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The identity of an existing directory, alias-proof: two spellings of one
/// directory, through a symlink or a bind mount, have the same key.
fn directory_key(path: &Path) -> Result<(u64, u64), String> {
    let metadata = fs::metadata(path)
        .map_err(|e| format!("cannot stat Cargo target {}: {e}", path.display()))?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Take the Cargo target locks of REQUESTS (target, exclusive), the last
/// step of the global lock order: all at once, ordered by directory key. A
/// target requested twice, under any spelling, is locked once, and only if
/// both requests are shared.
fn acquire_targets(requests: &[(&Path, bool)]) -> Result<Vec<TargetLock>, String> {
    if TARGETS_HELD.get() != 0 {
        return Err(format!(
            "lock order violated: Cargo target locks for {} requested while this thread already holds one",
            requests
                .iter()
                .map(|(target, _)| target.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut ordered = requests
        .iter()
        .map(|&(target, exclusive)| Ok((directory_key(target)?, target, exclusive)))
        .collect::<Result<Vec<_>, String>>()?;
    ordered.sort_by_key(|(key, ..)| *key);
    let mut locks: Vec<TargetLock> = Vec::new();
    for (key, target, exclusive) in ordered {
        if let Some(last) = locks.last().filter(|last| last.key == key) {
            if last.exclusive || exclusive {
                return Err(format!(
                    "Cargo target {} (also requested as {}) is requested both exclusively and shared by one operation",
                    last.target.display(),
                    target.display()
                ));
            }
            continue;
        }
        locks.push(TargetLock::acquire(target, exclusive)?);
    }
    Ok(locks)
}

/// The lock of one effective Cargo target directory (dh-g3xj4x).
///
/// Every writer of a target, a producer and standalone preparation alike,
/// holds it exclusively for its whole build. Every reader of a published
/// generation holds it shared for as long as its store lock. A writer
/// therefore never rebuilds binaries beneath a reader of the same target,
/// whichever artifact store each of them uses. Writers find the target
/// Cargo itself reports, so `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and
/// `build.target-dir` all lead to it; the lock is keyed by that directory's
/// [`directory_key`], so symlink and bind-mount spellings are one target.
/// The file is `ci/nextest-binaries/target.lock` under the target, distinct
/// from every store's own lock even for the checkout's `target/`, so the two
/// kinds of lock never alias.
///
/// A TargetLock is not `Send`: [`TARGETS_HELD`] counts the locks of the
/// thread that took them, so they must be released on that thread.
struct TargetLock {
    target: PathBuf,
    /// The target directory's [`directory_key`].
    key: (u64, u64),
    exclusive: bool,
    _lock: fs::File,
    _this_thread: std::marker::PhantomData<*const ()>,
}

impl Drop for TargetLock {
    fn drop(&mut self) {
        TARGETS_HELD.set(TARGETS_HELD.get() - 1);
    }
}

impl TargetLock {
    /// TARGET must already exist; a reader never creates the target it reads.
    /// Only [`acquire_targets`] calls this, so the lock order is checked.
    fn acquire(target: &Path, exclusive: bool) -> Result<Self, String> {
        if target.canonicalize().ok().as_deref() != Some(target) {
            return Err(format!(
                "Cargo target lock key {} is not an existing canonical directory",
                target.display()
            ));
        }
        let key = directory_key(target)?;
        let directory = target.join("ci/nextest-binaries");
        fs::create_dir_all(&directory).map_err(|e| {
            format!(
                "cannot create the lock directory of Cargo target {}: {e}",
                target.display()
            )
        })?;
        let path = directory.join("target.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("cannot open Cargo target lock {}: {e}", path.display()))?;
        if unsafe {
            libc::flock(
                lock.as_raw_fd(),
                if exclusive {
                    libc::LOCK_EX
                } else {
                    libc::LOCK_SH
                },
            )
        } != 0
        {
            return Err(format!(
                "cannot lock Cargo target {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        TARGETS_HELD.set(TARGETS_HELD.get() + 1);
        Ok(Self {
            target: target.to_owned(),
            key,
            exclusive,
            _lock: lock,
            _this_thread: std::marker::PhantomData,
        })
    }
}

impl LockedArtifacts {
    fn open(root: &Path, exclusive: bool, cohort: PreparedCohort) -> Result<Self, String> {
        let root = root.join("target/ci/nextest-binaries");
        if TARGETS_HELD.get() != 0 {
            return Err(format!(
                "lock order violated: artifact store {} requested while this thread holds a Cargo target lock",
                root.display()
            ));
        }
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let record = cohort.record_path(&root);
        if let Some(parent) = record.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(cohort.lock_path(&root))
            .map_err(|e| e.to_string())?;
        // Keep this file open across verification and the entire Nextest child.
        // A later producer cannot replace a generation beneath a running test.
        if unsafe {
            libc::flock(
                lock.as_raw_fd(),
                if exclusive {
                    libc::LOCK_EX
                } else {
                    libc::LOCK_SH
                },
            )
        } != 0
        {
            return Err(format!(
                "cannot lock Nextest artifacts: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            root,
            record,
            exclusive,
            _lock: lock,
            targets: Vec::new(),
        })
    }

    /// Step 3 of the global lock order: TARGET, this store's generation's
    /// Cargo target, in the store lock's mode, and OWNER's target shared,
    /// together, for the store lock's lifetime.
    fn lock_targets(&mut self, target: &Path, owner: Option<&ToolOwner>) -> Result<(), String> {
        let mut requests = vec![(target, self.exclusive)];
        if let Some(owner) = owner {
            requests.push((owner.record.target.as_path(), false));
        }
        self.targets = acquire_targets(&requests)?;
        Ok(())
    }

    fn current(&self) -> Result<PreparedRecord, String> {
        self.record_from(self.current_value()?)
    }

    fn record_from(&self, value: Value) -> Result<PreparedRecord, String> {
        serde_json::from_value(value)
            .map_err(|e| format!("invalid prepared record {}: {e}", self.record.display()))
    }

    fn current_value(&self) -> Result<Value, String> {
        let path = self.record.clone();
        let _: FileIdentity = file_identity(&path, false)?;
        serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("invalid prepared record {}: {e}", path.display()))
    }
}

#[derive(Debug)]
pub struct PreparationError {
    pub message: String,
    pub status: u8,
}

impl From<String> for PreparationError {
    fn from(message: String) -> Self {
        Self { message, status: 2 }
    }
}
impl From<&str> for PreparationError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
impl std::fmt::Display for PreparationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

/// The Cargo width of a preparation build: the width the scheduler admitted
/// for the preparing node (dagrun delivers it through `CARGO_BUILD_JOBS`, the
/// workspace producers' jobs_env), else 8. Since the one-build change of
/// 2026-09-30 every selection compiles in the optimised `validate` profile,
/// where one large crate's code generation can use up to its 16 codegen units;
/// a fixed width of 8 made each such compile wait on half of them.
fn preparation_build_jobs() -> String {
    std::env::var("CARGO_BUILD_JOBS")
        .ok()
        .filter(|jobs| jobs.parse::<u32>().is_ok_and(|jobs| jobs > 0))
        .unwrap_or_else(|| "8".into())
}

fn cargo_output(root: &Path, args: &[String], destination: &Path) -> Result<(), PreparationError> {
    let output = fs::File::create(destination).map_err(|e| e.to_string())?;
    let status = cargo_command(root, args)?
        .stdout(output)
        .status()
        .map_err(|e| e.to_string())?;
    cargo_status(status, args)
}

fn cargo_command(root: &Path, args: &[String]) -> Result<Command, String> {
    let prepared_project = project(root)?;
    let wrapper_root = prepared_project
        .as_ref()
        .map(|project| project.tools_root.as_path())
        .unwrap_or(root);
    let mut command = Command::new(wrapper_root.join("ci/run-with-core-build.sh"));
    command
        .arg("cargo")
        .args(args)
        .env("CARGO_BUILD_JOBS", preparation_build_jobs())
        .current_dir(root);
    Ok(command)
}

fn cargo_status(status: std::process::ExitStatus, args: &[String]) -> Result<(), PreparationError> {
    if !status.success() {
        return Err(PreparationError {
            message: format!("Cargo preparation failed ({status}): {args:?}"),
            status: u8::try_from(exit_code(status)).unwrap_or(1),
        });
    }
    Ok(())
}

/// Runs each `program` (Cargo) command of `listings` (arguments, output file), which
/// must compile nothing, such as `nextest list` given both metadata files, up
/// to `jobs` at a time. Listings execute directly because no build source-pin
/// check is needed. The first failure is returned once every started listing
/// has finished.
fn listing_outputs(
    root: &Path,
    program: &std::ffi::OsStr,
    listings: &[(Vec<String>, PathBuf)],
    jobs: usize,
) -> Result<(), PreparationError> {
    let jobs = jobs.max(1);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(listings.len()) {
            scope.spawn(|| {
                while let Some((args, destination)) =
                    listings.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    if let Err(error) = listing_output(root, program, args, destination) {
                        failures
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error);
                        return;
                    }
                }
            });
        }
    });
    match failures
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_iter()
        .next()
    {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn listing_output(
    root: &Path,
    program: &std::ffi::OsStr,
    args: &[String],
    destination: &Path,
) -> Result<(), PreparationError> {
    let output = fs::File::create(destination).map_err(|e| e.to_string())?;
    let status = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdout(output)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(PreparationError {
            message: format!("Cargo listing failed ({status}): {args:?}"),
            status: u8::try_from(exit_code(status)).unwrap_or(1),
        });
    }
    Ok(())
}

fn check_identity(expected: &FileIdentity, executable: bool) -> Result<(), String> {
    let actual = file_identity(&expected.path, executable)?;
    if &actual != expected {
        return Err(format!(
            "prepared input changed: {}",
            expected.path.display()
        ));
    }
    Ok(())
}

/// ARTIFACTS must hold RECORD's Cargo target lock, and OWNER's: a record
/// checked while a writer may still change its target proves nothing.
fn verify_record(
    root: &Path,
    record: &PreparedRecord,
    artifacts: &LockedArtifacts,
    owner: Option<&ToolOwner>,
) -> Result<Value, String> {
    for target in std::iter::once(&record.target).chain(owner.map(|owner| &owner.record.target)) {
        let key = directory_key(target).ok();
        if !artifacts.targets.iter().any(|lock| Some(lock.key) == key) {
            return Err(format!(
                "prepared record checked without holding its Cargo target lock {}",
                target.display()
            ));
        }
    }
    if record.schema != RECORD_SCHEMA
        || record.repository != root
        || record.project != project(root)?
    {
        return Err("prepared record has the wrong schema or repository".into());
    }
    // Self-consistency of the cohort key: a record that names a mode no
    // producer writes, or a feature set its own selections do not derive,
    // was not published by `prepare` as read. Whether the mode is this
    // run's is `check_prepared_cohort`'s question, answered before here.
    if record.build_mode != "cargo" && record.build_mode != "buck" {
        return Err("prepared record names an unknown build mode".into());
    }
    let recorded_selections = record
        .selections
        .iter()
        .map(|(key, selection)| (key.clone(), selection.build_args.clone()))
        .collect::<BTreeMap<_, _>>();
    if prepared_feature_set(&recorded_selections)? != record.feature_set {
        return Err("prepared record feature set does not match its selections".into());
    }
    check_identity(&record.cargo_metadata, false)?;
    let cargo = read_json(&record.cargo_metadata.path)?;
    let target = Path::new(string(&cargo, "target_directory")?);
    if target != record.target || target.canonicalize().map_err(|e| e.to_string())? != target {
        return Err("prepared record has the wrong Cargo target directory".into());
    }
    let (current_sources, current_parts) = sources_and_parts(&cargo, root)?;
    if record.sources != current_sources {
        return Err(format!(
            "prepared executables are stale: {}",
            stale_source_detail(record, &current_sources, &current_parts)
        ));
    }
    if record.rustc != rustc_identity()?
        || record.build_environment != build_environment()
        || record.cargo_config != cargo_config(root)?
    {
        return Err("prepared executables are stale: compiler, Cargo configuration, or build environment changed".into());
    }
    verify_cpu_wrapper(record, &cargo, owner)?;
    Ok(cargo)
}

fn verify_selection(
    record: &PreparedRecord,
    cargo: &Value,
    args: &[String],
) -> Result<SelectionRecord, String> {
    let selected = record
        .selections
        .get(&selection_key(args))
        .ok_or_else(|| format!("no prepared executable selection for {args:?}"))?;
    if selected.build_args != args {
        return Err("prepared Cargo selection does not match its key".into());
    }
    check_identity(&selected.metadata, false)?;
    let metadata = read_json(&selected.metadata.path)?;
    let (binaries, runtime_files) = metadata_binaries(&metadata, cargo, &record.target)?;
    if selected.binaries != binaries || selected.runtime_files != runtime_files {
        return Err("prepared executable, package identity, or runtime file changed".into());
    }
    Ok(selected.clone())
}

fn verify_guests(record: &PreparedRecord) -> Result<BTreeMap<String, String>, String> {
    verify_guest_population(
        record,
        &record.guests,
        "hermit_modes",
        &cargo_guests::CARGO_GUEST_BINARIES,
        "Cargo guest",
    )
}

fn verify_lit_guests(record: &PreparedRecord) -> Result<BTreeMap<String, String>, String> {
    verify_guest_population(
        record,
        &record.lit_guests,
        "lit",
        &lit_guests::LIT_GUEST_BINARIES,
        "lit guest",
    )
}

/// GUESTS, the prepared population of the test binary TEST, by name: exactly
/// NAMES, each inside the target, when a selection runs TEST, and none when
/// none does.
fn verify_guest_population(
    record: &PreparedRecord,
    guests: &[FileIdentity],
    test: &str,
    names: &[&str],
    what: &str,
) -> Result<BTreeMap<String, String>, String> {
    if !record.selections.values().any(|selection| {
        selection
            .build_args
            .windows(2)
            .any(|args| args == ["--test", test])
    }) {
        if !guests.is_empty() {
            return Err(format!(
                "unexpected {what} records for a selection without {test}"
            ));
        }
        return Ok(BTreeMap::new());
    }
    let mut result = BTreeMap::new();
    for guest in guests {
        check_identity(guest, true)?;
        let name = guest
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("invalid guest path")?;
        if !guest.path.starts_with(&record.target)
            || result
                .insert(name.into(), guest.path.to_string_lossy().into())
                .is_some()
        {
            return Err(format!(
                "prepared {what} identities are outside the target or ambiguous"
            ));
        }
    }
    if result.keys().map(String::as_str).collect::<BTreeSet<_>>() != names.iter().copied().collect()
    {
        return Err(format!(
            "prepared {what} population differs from the {test} fixtures"
        ));
    }
    Ok(result)
}

fn guest_executables(
    events: &str,
    cargo: &Value,
    target: &Path,
) -> Result<Vec<FileIdentity>, String> {
    package_executables(
        events,
        cargo,
        target,
        "hermetic_infra_hermit_tests",
        &cargo_guests::CARGO_GUEST_BINARIES,
    )
}

/// The executables of NAMES, binaries of PACKAGE, from Cargo's JSON EVENTS:
/// each reported exactly once, as a non-test bin inside TARGET.
fn package_executables(
    events: &str,
    cargo: &Value,
    target: &Path,
    package_name: &str,
    names: &[&str],
) -> Result<Vec<FileIdentity>, String> {
    let package = cargo["packages"]
        .as_array()
        .ok_or("missing Cargo packages")?
        .iter()
        .filter(|package| package["name"].as_str() == Some(package_name))
        .collect::<Vec<_>>();
    if package.len() != 1 {
        return Err(format!(
            "guest package {package_name} is missing or ambiguous"
        ));
    }
    let package = string(package[0], "id")?;
    let mut by_name = BTreeMap::<String, PathBuf>::new();
    for line in events.lines() {
        let event: Value =
            serde_json::from_str(line).map_err(|e| format!("invalid Cargo guest event: {e}"))?;
        if event["reason"] != "compiler-artifact"
            || event["package_id"] != package
            || event["executable"].is_null()
        {
            continue;
        }
        let name = string(&event["target"], "name")?;
        if !names.contains(&name) {
            continue;
        }
        if event["target"]["kind"] != serde_json::json!(["bin"])
            || event["profile"]["test"] != false
        {
            return Err(format!("Cargo guest {name} has the wrong target/profile"));
        }
        let path = target_path(target, string(&event, "executable")?)?;
        if by_name.insert(name.into(), path).is_some() {
            return Err(format!("Cargo emitted ambiguous guest {name}"));
        }
    }
    if by_name.keys().map(String::as_str).collect::<BTreeSet<_>>()
        != names.iter().copied().collect()
    {
        return Err(format!(
            "Cargo did not report all {} {package_name} guest executables",
            names.len()
        ));
    }
    by_name
        .values()
        .map(|path| file_identity(path, true))
        .collect()
}

/// Whether `prepare` of `profile` in `cohort` builds the guest programs
/// (`recorded_compiles::TEST_GUESTS_ARGV`): [`selections_build_guests`] of
/// its selections as the graph records them, the predicate `prepare` itself
/// calls.
pub(crate) fn prepare_builds_guests(
    graph: &dagrun::model::DagConfig,
    profile: &str,
    cohort: PreparedCohort,
) -> Result<bool, String> {
    Ok(selections_build_guests(&config_selections_in_cohort(
        graph, profile, cohort,
    )?))
}

/// The one predicate for whether a `prepare` of `selections` builds the guest
/// programs: when they include the hermit_modes or record_replay tests.
fn selections_build_guests(selections: &BTreeMap<String, Vec<String>>) -> bool {
    has_test_selection(selections.values(), "hermit_modes")
        || has_test_selection(selections.values(), "record_replay")
}

fn has_test_selection<'a>(selections: impl Iterator<Item = &'a Vec<String>>, name: &str) -> bool {
    selections
        .into_iter()
        .any(|args| args.windows(2).any(|args| args == ["--test", name]))
}

// An explicit target override also owns retained executables. Metadata and the
// preparation lock remain source-local. Preserve the old default when no
// nonempty override was recorded, including targets selected only by Cargo config.
fn record_workload_directory(
    generation: &Path,
    target: &Path,
    cargo_target: Option<&str>,
) -> Result<PathBuf, String> {
    if !cargo_target.is_some_and(|value| !value.is_empty()) {
        return Ok(generation.join("record-workloads"));
    }
    Ok(target
        .join("ci/nextest-binaries")
        .join(
            generation
                .file_name()
                .ok_or("missing prepared generation name")?,
        )
        .join("record-workloads"))
}

fn prepare_record_workloads(
    root: &Path,
    generation: &Path,
    cargo: &Value,
    target: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<RecordWorkloads, PreparationError> {
    let directory = record_workload_directory(
        generation,
        target,
        environment.get("CARGO_TARGET_DIR").map(String::as_str),
    )?;
    fs::create_dir_all(directory.parent().expect("record workloads have a parent"))
        .map_err(|e| e.to_string())?;
    fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let compiler = file_identity(&record_workloads::c_compiler()?, true)?;
    let cargo_events = file_identity(&generation.join("guests.jsonl"), false)?;
    let rust = record_workloads::cargo_executables(
        &fs::read_to_string(&cargo_events.path).map_err(|e| e.to_string())?,
        cargo,
        root,
        target,
    )?;
    let origins = rust
        .iter()
        .map(|(name, path)| Ok((name.clone(), file_identity(path, true)?)))
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let mut paths = record_workloads::compile_c_workloads(root, &directory, &compiler.path)
        .map_err(|error| PreparationError {
            message: error.message,
            status: error.status,
        })?;
    paths.extend(record_workloads::copy_cargo_workloads(rust, &directory)?);
    let workloads = paths
        .into_iter()
        .map(|(name, path)| {
            let source =
                record_workloads::source(&name).ok_or("unexpected record workload alias")?;
            Ok(RecordWorkload {
                source: file_identity(&root.join(source), false)?,
                executable: file_identity(&path, true)?,
                cargo_origin: origins.get(&name).cloned(),
                name,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(RecordWorkloads {
        compiler,
        cargo_events,
        workloads,
        c_flags: record_workloads::C_FLAGS.map(String::from).into(),
    })
}

fn verify_record_workloads(
    record: &PreparedRecord,
    cargo: &Value,
) -> Result<Option<String>, String> {
    let selected = has_test_selection(
        record.selections.values().map(|s| &s.build_args),
        "record_replay",
    );
    let Some(workloads) = &record.record_workloads else {
        return if selected {
            Err("selected record_replay has no prepared workload population".into())
        } else {
            Ok(None)
        };
    };
    if !selected {
        return Err("unexpected record workloads for a selection without record_replay".into());
    }
    let generation = record
        .cargo_metadata
        .path
        .parent()
        .ok_or("missing prepared generation")?;
    let directory = record_workload_directory(
        generation,
        &record.target,
        record
            .build_environment
            .get("CARGO_TARGET_DIR")
            .map(String::as_str),
    )?;
    if workloads.cargo_events.path != generation.join("guests.jsonl") {
        return Err("record workload Cargo events are outside the selected generation".into());
    }
    check_identity(&workloads.cargo_events, false)?;
    let rust = record_workloads::cargo_executables(
        &fs::read_to_string(&workloads.cargo_events.path).map_err(|e| e.to_string())?,
        cargo,
        &record.repository,
        &record.target,
    )?;
    if workloads.compiler.path != record_workloads::c_compiler()?
        || workloads.c_flags != record_workloads::C_FLAGS
    {
        return Err("record workload C compiler or recipe changed".into());
    }
    check_identity(&workloads.compiler, true)?;
    let mut prepared = BTreeMap::new();
    for workload in &workloads.workloads {
        let source =
            record_workloads::source(&workload.name).ok_or("unknown record workload alias")?;
        if workload.source.path != record.repository.join(source)
            || workload.executable.path != directory.join(&workload.name)
        {
            return Err(
                "record workload source or retained path differs from its declared alias".into(),
            );
        }
        record_workloads::executable(&workload.executable.path, &directory)?;
        check_identity(&workload.source, false)?;
        check_identity(&workload.executable, true)?;
        match (rust.get(&workload.name), &workload.cargo_origin) {
            (Some(path), Some(origin)) if path == &origin.path => {
                check_identity(origin, true)?;
                if origin.sha256 != workload.executable.sha256
                    || origin.size != workload.executable.size
                    || origin.mode != workload.executable.mode
                {
                    return Err(
                        "retained record workload differs from Cargo's actual artifact".into(),
                    );
                }
            }
            (None, None) => {}
            _ => return Err("record workload Cargo origin differs from compiler metadata".into()),
        }
        // The SHA256 `check_identity` has just compared with the bytes.
        let workload_prepared = record_workloads::Prepared {
            path: workload.executable.path.clone(),
            sha256: workload.executable.sha256.clone(),
        };
        if prepared
            .insert(workload.name.clone(), workload_prepared)
            .is_some()
        {
            return Err("duplicate prepared record workload alias".into());
        }
    }
    record_workloads::prepared_envelope(&prepared).map(Some)
}

/// The Cargo profile that compiles a graph profile's prepared test executables.
///
/// The full and portable validations, and the hosted-portable twins of their
/// nodes, build every test executable in the `validate` profile (Cargo.toml),
/// the same profile as their one Hermit binary, so the executables share its
/// compilation. The focused graph profiles keep their own builds in Cargo's
/// default test profile.
pub fn cargo_profile_for(graph_profile: &str) -> Option<&'static str> {
    match graph_profile {
        "full" | "hosted-portable" => Some("validate"),
        _ => None,
    }
}

/// The Cargo profile `prepare` builds a graph profile's executables in: the
/// profile's own [`cargo_profile_for`], except that a neutral second Cargo
/// project always lists its selections in Cargo's default test profile.
fn build_cargo_profile(graph_profile: &str, project: bool) -> Option<&'static str> {
    if project {
        None
    } else {
        cargo_profile_for(graph_profile)
    }
}

/// The name a prepared record gives the Cargo profile that built it.
/// `--cargo-profile` absent means Cargo's default test profile, whose
/// executables are under `target/debug`; the record calls that `dev`.
pub fn recorded_cargo_profile(cargo_profile: Option<&str>) -> &str {
    cargo_profile.unwrap_or("dev")
}

/// Refuse a prepared record that `assert` must not accept for `producer`.
///
/// `record` is the raw prepared record (`target/ci/nextest-binaries/current.json`)
/// and `producer` the graph profile whose `prepare` the asserting lane depends on.
/// The record must name the Cargo profile `prepare producer` builds in. The
/// shared record is rewritten by whichever producer ran last, so a focused lane's
/// `prepare privileged` (dev profile) can leave a dev record behind for a later
/// full-lane consumer that expects validate-profile executables; every
/// selection is still present, so only the profile tells them apart.
///
/// A record older than schema 6 names no profile and is refused rather than
/// guessed from its executable paths: a path under `target/<dir>/` names a Cargo
/// output directory, not a profile (the default test profile writes
/// `target/debug`, and a custom target directory moves the prefix), and the
/// remedy, rerunning the producer, costs only that producer's run.
///
/// `selections` is the asserted selection profile and `producer_nodes` the
/// graph nodes that run `prepare producer`; both only shape the message.
pub fn check_prepared_cargo_profile(
    record: &Value,
    selections: &str,
    producer: &str,
    project: bool,
    producer_nodes: &[String],
) -> Result<(), String> {
    let expected = recorded_cargo_profile(build_cargo_profile(producer, project));
    let command = if selections == producer {
        format!("assert {selections}")
    } else {
        format!("assert {selections} --prepared-by {producer}")
    };
    let remedy = if producer_nodes.is_empty() {
        format!(
            "Rerun `./ci/nextest-binaries.rs prepare {producer}` in this checkout after the {producer} lane's build, then rerun this step."
        )
    } else {
        format!(
            "Rerun the {producer} lane's producer ({}), which runs `./ci/nextest-binaries.rs prepare {producer}`, or run that command in this checkout after the lane's build, then rerun this step.",
            producer_nodes.join(", ")
        )
    };
    let schema = record.get("schema").and_then(Value::as_u64);
    if schema != Some(u64::from(RECORD_SCHEMA)) {
        let found = schema.map_or_else(
            || "has no schema".to_string(),
            |schema| format!("is schema {schema}"),
        );
        return Err(format!(
            "{command} refused: the prepared record {found}, not schema {RECORD_SCHEMA}, so it does not name the Cargo profile that built its executables, and the {producer} lane expects Cargo profile {expected}. {remedy}"
        ));
    }
    let named = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{command} refused: the prepared record has no {key}. {remedy}"))
    };
    let found = named("cargo_profile")?;
    let prepared_for = named("prepared_for")?;
    if found != expected {
        return Err(format!(
            "{command} refused: the prepared executables were built in Cargo profile {found} by `prepare {prepared_for}`, but the {producer} lane expects Cargo profile {expected}. The record is shared, and another lane's producer rewrote it after the {producer} lane's. {remedy}"
        ));
    }
    Ok(())
}

/// Refuse when Cargo's effective target is not the cohort's declared one.
///
/// The declaration is what keeps cohorts' artifacts apart; the wrapper in
/// the pinned root historically overrode it with the default target, so a
/// record could verify against the very target another cohort owned.
/// Checking the declaration here (producer, from Cargo's own report) and
/// on every consumer read means a wrapper or payload that drops the
/// declaration fails by name instead of silently sharing artifacts. The
/// default cohort declares no target and keeps its historical behavior.
fn check_cohort_target(
    root: &Path,
    cohort: PreparedCohort,
    actual: &Path,
    context: &str,
) -> Result<(), String> {
    let Some(declared) = cohort.target_dir() else {
        return Ok(());
    };
    let expected = root.join(declared);
    if actual != expected {
        return Err(format!(
            "{context} refused: cohort {} declares Cargo target {declared:?} ({} under this checkout), but Cargo reports {}; the declaration was overridden before Cargo ran, so this run would share artifacts with another cohort. Rerun with the cohort target in force (the pinned wrapper translates the declaration; a payload must not re-export the default target).",
            cohort.name(),
            expected.display(),
            actual.display()
        ));
    }
    Ok(())
}

/// Refuse a prepared record whose cohort key is not this run's.
///
/// `record` is the raw record of `cohort`'s store file, read before any
/// selection lookup so a refusal names the cohort mismatch (and its
/// re-prepare remedy), never a missing selection. The record must be
/// schema 7, name `expected_mode` as its `build_mode`, and, when
/// `expected_feature_set` is given (a closed cohort's constant, or the
/// default union `assert` recomputed from the graph), name exactly it as
/// its `feature_set`. A pre-7 record names neither field and is refused
/// rather than guessed, like the Cargo profile before schema 6.
pub fn check_prepared_cohort(
    record: &Value,
    context: &str,
    cohort: PreparedCohort,
    expected_mode: &str,
    expected_feature_set: Option<&str>,
) -> Result<(), String> {
    let prepared_for = record
        .get("prepared_for")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let remedy = match (prepared_for, cohort.env_value()) {
        (Some(producer), Some(slug)) => format!(
            "Rerun `./ci/nextest-binaries.rs prepare {producer} --cohort {slug}` in this checkout in {expected_mode} mode, then rerun this step."
        ),
        (Some(producer), None) => format!(
            "Rerun `./ci/nextest-binaries.rs prepare {producer}` in this checkout in {expected_mode} mode, then rerun this step."
        ),
        _ => format!(
            "Rerun the {} cohort's producer in this checkout in {expected_mode} mode, then rerun this step.",
            cohort.name()
        ),
    };
    let schema = record.get("schema").and_then(Value::as_u64);
    if schema != Some(u64::from(RECORD_SCHEMA)) {
        let found = schema.map_or_else(
            || "has no schema".to_string(),
            |schema| format!("is schema {schema}"),
        );
        return Err(format!(
            "{context} refused: the prepared record {found}, not schema {RECORD_SCHEMA}, so it does not name the build mode or feature set that built its executables. {remedy}"
        ));
    }
    let named = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{context} refused: the prepared record has no {key}. {remedy}"))
    };
    let found_mode = named("build_mode")?;
    if found_mode != "cargo" && found_mode != "buck" {
        return Err(format!(
            "{context} refused: the prepared record names unknown build mode {found_mode:?}. {remedy}"
        ));
    }
    if found_mode != expected_mode {
        return Err(format!(
            "{context} refused: the prepared executables were prepared in {found_mode} build mode, but this run is in {expected_mode} mode ({BUILD_MODE_ENV}). The {} cohort's record is shared between modes, and the other mode's producer rewrote it last. {remedy}",
            cohort.name()
        ));
    }
    let found_features = named("feature_set")?;
    if let Some(expected) = expected_feature_set {
        if found_features != expected {
            return Err(format!(
                "{context} refused: the prepared executables were built with feature set {found_features:?}, but cohort {} requires {expected:?}. {remedy}",
                cohort.name()
            ));
        }
    }
    Ok(())
}

/// The graph nodes in `producer`'s lane that run `prepare producer`, read from
/// the committed graph for an `assert` refusal message. A graph that cannot be
/// read yields no names; the refusal then names only the command.
fn producer_nodes(root: &Path, producer: &str, cohort: PreparedCohort) -> Vec<String> {
    let graph_path = match project(root) {
        Ok(Some(project)) => project.graph.path,
        Ok(None) => root.join("ci/dag/validate.json"),
        Err(_) => return vec![],
    };
    let Some(graph) = fs::read_to_string(graph_path)
        .ok()
        .and_then(|graph| dagrun::io::dag_from_json(&graph).ok())
    else {
        return vec![];
    };
    let Ok(selected) = dagrun::select_steps_by_labels(&graph, &[producer.into()]) else {
        return vec![];
    };
    let marker = format!("./ci/nextest-binaries.rs prepare {producer}");
    selected
        .steps
        .iter()
        .filter(|step| {
            // A cohort producer's command carries its `--cohort` flag; the
            // default producer's never does. The remedy names only the
            // nodes that prepare the asserted cohort.
            let prepares_cohort = match cohort.env_value() {
                Some(slug) => step.cmd.contains(&format!("--cohort {slug}")),
                None => !step.cmd.contains("--cohort "),
            };
            prepares_cohort
                && step.cmd.match_indices(&marker).any(|(at, _)| {
                    !step.cmd[at + marker.len()..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                })
        })
        .map(|step| step.tag())
        .collect()
}

/// Whether `prepare` compiles this profile's selections as one unified listing.
///
/// Only the validate-profile graph profiles do: their producers build the whole
/// workspace with the unified features first, so the listing compiles nothing.
/// The other profiles' producers build far less (a dev `-p hermit-run --bin hermit`
/// in the privileged lane, under a 120-second cap), and a whole-workspace
/// listing there would compile every test target of every member; they keep
/// one listing per selection.
pub fn unifies(graph_profile: &str) -> bool {
    cargo_profile_for(graph_profile).is_some()
}

/// One Cargo listing `prepare` runs: its selectors, and the keys of the
/// selections whose metadata is taken from it.
type Listing = (Vec<String>, Vec<String>);

/// The Cargo listings `prepare` runs for a profile.
fn listings(
    graph_profile: &str,
    selections: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<Listing>, String> {
    if unifies(graph_profile) {
        return Ok(vec![(
            unified_selection(selections)?,
            selections.keys().cloned().collect(),
        )]);
    }
    Ok(selections
        .iter()
        .map(|(key, args)| (args.clone(), vec![key.clone()]))
        .collect())
}

/// Every feature the selections name, qualified by its selection's sole
/// package: the qualification [`unified_selection`] unions under, shared
/// with the record's `feature_set` so producer, `assert`, and the record
/// can never derive different sets from the same selections.
fn qualified_features(
    selections: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeSet<String>, String> {
    let mut features = BTreeSet::new();
    for selection in selections.values() {
        let parsed = CargoSelection::parse(selection)?;
        if parsed.unqualified_features.is_empty() {
            continue;
        }
        let [package] = parsed.packages.as_slice() else {
            return Err(format!(
                "{selection:?} names features without naming exactly one package, so the union cannot qualify them"
            ));
        };
        features.extend(
            parsed
                .unqualified_features
                .iter()
                .map(|feature| format!("{package}/{feature}")),
        );
    }
    Ok(features)
}

/// The canonical `feature_set` a record prepared from `selections` names:
/// the `qualified_features` output sorted and comma-joined, empty when no
/// selection names features.
pub fn prepared_feature_set(selections: &BTreeMap<String, Vec<String>>) -> Result<String, String> {
    Ok(qualified_features(selections)?
        .into_iter()
        .collect::<Vec<_>>()
        .join(","))
}

/// The one Cargo selection that compiles every prepared selection of a profile.
///
/// Separate Cargo invocations resolve dependency features separately, so each
/// one rebuilt the shared crates it resolved differently and relinked the
/// unhashed `hermit` executable, and every later selection whose tests depend on
/// that executable then rebuilt too. At d44bbbb79acd the sixteen `full`
/// selections took about 520 of the producer's 830 seconds that way. One
/// selection is its own union. Several are compiled as the whole workspace with
/// all targets and the union of their package-qualified features, which is also
/// exactly the workspace build the validate-profile producers run first (see
/// [`unifies`]), so preparation then compiles nothing new.
pub fn unified_selection(
    selections: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<String>, String> {
    let mut values = selections.values();
    match (values.next(), values.next()) {
        (None, _) => return Err("there is no prepared selection to unify".into()),
        (Some(only), None) => return Ok(only.clone()),
        _ => {}
    }
    let features = qualified_features(selections)?;
    // The first-party installer is a workspace member. Extension payloads
    // have their own producers and never enter this feature union.
    let mut union = vec!["--workspace".to_string(), "--all-targets".to_string()];
    if !features.is_empty() {
        union.push("--features".into());
        union.push(features.into_iter().collect::<Vec<_>>().join(","));
    }
    Ok(union)
}

/// The Cargo selection a unifying profile's producer builds before preparing
/// it: the profile's unified selection. [`unified_prebuild_command`] formats
/// the build from exactly this value, and the graph's build records
/// (`nextest_build_selections::BUILD_RECORDS_ENV`) record it.
pub fn unified_build_selection(
    cfg: &dagrun::model::DagConfig,
    profile: &str,
) -> Result<Vec<String>, String> {
    if !unifies(profile) {
        return Err(format!(
            "profile {profile} lists each selection separately and has no unified workspace build"
        ));
    }
    unified_selection(&config_selections(cfg, profile)?)
}

/// The Cargo selections `prepare` lists for one profile's cohort, in the
/// order it lists them. A unifying profile ([`unifies`]) lists its one
/// unified selection; any other profile lists each prepared selection
/// separately.
pub fn prepared_listing_selections(
    cfg: &dagrun::model::DagConfig,
    profile: &str,
    cohort: PreparedCohort,
) -> Result<Vec<Vec<String>>, String> {
    Ok(
        listings(profile, &config_selections_in_cohort(cfg, profile, cohort)?)?
            .into_iter()
            .map(|(selectors, _)| selectors)
            .collect(),
    )
}

/// The workspace build a producer of a unifying profile runs immediately before
/// preparing it: exactly the profile's unified selection, so preparation
/// compiles nothing it did not already build (see [`unified_selection`]).
pub fn unified_prebuild_command(
    cfg: &dagrun::model::DagConfig,
    profile: &str,
) -> Result<String, String> {
    Ok(format!(
        "{} && {}",
        unified_build_command(cfg, profile)?,
        unified_prepare_command(profile)
    ))
}

/// What a unifying profile's producer runs after its unified workspace build
/// ([`unified_prebuild_command`]): `prepare` of the profile, then the LiteInst
/// staging. The pinned-root workspace prepare node runs exactly this after the
/// rust-script environment.
pub fn unified_prepare_command(profile: &str) -> String {
    // Only the full producer carries the Reverie build-mode segment; the
    // hosted twin's derivation strips it (its profile has no Buck build).
    let build_mode = if profile == "full" {
        " --build-mode \"${HERMIT_VALIDATE_BUILD_MODE:-cargo}\""
    } else {
        ""
    };
    format!(
        "./ci/nextest-binaries.rs prepare {profile}{build_mode} && target/validate/stage-detcore-liteinst --source-copy target"
    )
}

/// The unified workspace build alone, as [`unified_prebuild_command`] starts:
/// `cargo build --locked`, the profile's Cargo profile, then the profile's
/// unified selection ([`unified_build_selection`]), shell-quoted, so the shell
/// hands Cargo exactly the recorded argv, argument boundaries included.
pub fn unified_build_command(
    cfg: &dagrun::model::DagConfig,
    profile: &str,
) -> Result<String, String> {
    let unified = unified_build_selection(cfg, profile)?;
    let cargo_profile = cargo_profile_for(profile)
        .map(|name| format!(" --profile {name}"))
        .unwrap_or_default();
    Ok(format!(
        "cargo build --locked{cargo_profile} {}",
        shell_words::join(&unified)
    ))
}

/// The exact payload a non-default cohort's prepare node runs: prepare the
/// cohort, then assert the published record, so every consumer's ancestry
/// contains the cohort check by construction. A cohort with a pinned build
/// mode ([`PreparedCohort::pinned_build_mode`]) prepares in that literal
/// mode in every run — its binaries never come from the Buck harvest, so
/// forwarding the run's mode would either refuse (buck) or mislabel the
/// record; an unpinned cohort forwards the run's mode. The cohort's
/// compile node built its test executables first (the prepare listings
/// then compile only the test harnesses), mirroring the workspace
/// compile/prepare split without the unified workspace build: a cohort
/// selection must never widen to the workspace union.
pub fn cohort_prepare_command(profile: &str, cohort: PreparedCohort) -> Result<String, String> {
    let Some(slug) = cohort.env_value() else {
        return Err("the default cohort has no cohort prepare command".into());
    };
    if !unifies(profile) {
        return Err(format!(
            "profile {profile} lists each selection separately and has no cohort prepare command"
        ));
    }
    let build_mode = match cohort.pinned_build_mode() {
        Some(pinned) => pinned.to_string(),
        None => "\"${HERMIT_VALIDATE_BUILD_MODE:-cargo}\"".to_string(),
    };
    Ok(format!(
        "./ci/nextest-binaries.rs prepare {profile} --build-mode {build_mode} --cohort {slug} && ./ci/nextest-binaries.rs assert {profile} --cohort {slug}"
    ))
}

/// The Cargo package and target selectors of one prepared selection. Only the
/// selectors the committed graph uses are accepted; anything else is refused
/// rather than approximated, because a wrong membership would run a different
/// set of test executables under an unchanged name.
#[derive(Debug, Default, Eq, PartialEq)]
struct CargoSelection {
    workspace: bool,
    packages: Vec<String>,
    excluded: Vec<String>,
    unqualified_features: Vec<String>,
    all_features: bool,
    lib: bool,
    bins: bool,
    tests: bool,
    all_targets: bool,
    named_tests: Vec<String>,
    named_bins: Vec<String>,
}

/// Whether `value` is a selector value this parser supports: not empty, not
/// an option (no leading `-`), and only name characters. A package spec may
/// also carry `@version` (`.` and `+` included) and Cargo's glob characters,
/// which `implied_binaries_selection` refuses by name.
fn supported_selector_value(flag: &str, value: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !value.is_empty()
        && !value.starts_with('-')
        && match flag {
            "-p" | "--package" | "--exclude" => value
                .chars()
                .all(|c| name(c) || matches!(c, '@' | '.' | '+' | '*' | '?' | '[' | ']')),
            _ => value.chars().all(name),
        }
}

/// A feature name this parser supports: name characters, optionally qualified
/// by one package (`package/feature`), never an option.
fn supported_feature(feature: &str) -> bool {
    let name = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    match feature.split_once('/') {
        Some((package, feature)) => name(package) && name(feature),
        None => name(feature),
    }
}

/// Admit `argv` as a build record's Cargo selection: exactly the package,
/// target and feature selectors [`CargoSelection`] supports, package-qualified
/// features included. Anything else, an option that changes where or how
/// Cargo builds (`--target-dir`, `--manifest-path`, `--config`, `--profile`,
/// `--release`, `--target`, `-Z`), one that compiles nothing (`--help`), or a
/// value that is an option or has other characters, is refused. Every record
/// the generator emits passes through here, so the gate  only
/// ever checks a selection, in its own target and in the profile its mode
/// names.
pub(crate) fn admit_record_selection(argv: &[String]) -> Result<(), String> {
    CargoSelection::parse_in(argv, true, SelectionDomain::Record).map(|_| ())
}

/// Which selections [`CargoSelection`] admits. A prepared selection (what
/// Nextest lists and the unified build reproduces) admits no named binary and
/// no `--all-features`; a build record also admits those two selectors,
/// which the authored compiles name (`--bin hermit`, lint.clippy's
/// `--all-features`). Everything else is the same parser and the same values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionDomain {
    Prepared,
    Record,
}

impl CargoSelection {
    fn parse(args: &[String]) -> Result<Self, String> {
        Self::parse_with(args, false)
    }

    /// As [`Self::parse`]; `qualified_features` also accepts package-qualified
    /// feature names, for callers that read only the package and target
    /// selectors (features never change which targets are selected).
    fn parse_with(args: &[String], qualified_features: bool) -> Result<Self, String> {
        Self::parse_in(args, qualified_features, SelectionDomain::Prepared)
    }

    fn parse_in(
        args: &[String],
        qualified_features: bool,
        domain: SelectionDomain,
    ) -> Result<Self, String> {
        let record = domain == SelectionDomain::Record;
        let mut parsed = Self::default();
        let mut index = 0;
        while index < args.len() {
            let value = || {
                let flag = args[index].as_str();
                let value = args
                    .get(index + 1)
                    .cloned()
                    .ok_or_else(|| format!("{args:?}: {flag} has no value"))?;
                if flag == "-F" || flag == "--features" || supported_selector_value(flag, &value) {
                    Ok(value)
                } else {
                    Err(format!(
                        "{args:?}: {value:?} is not a supported value for {flag}"
                    ))
                }
            };
            match args[index].as_str() {
                "--workspace" | "--all" => parsed.workspace = true,
                "--lib" => parsed.lib = true,
                "--bins" => parsed.bins = true,
                "--tests" => parsed.tests = true,
                "--all-targets" => parsed.all_targets = true,
                "--all-features" if record => parsed.all_features = true,
                "-p" | "--package" => {
                    parsed.packages.push(value()?);
                    index += 1;
                }
                "--exclude" => {
                    parsed.excluded.push(value()?);
                    index += 1;
                }
                "--test" => {
                    parsed.named_tests.push(value()?);
                    index += 1;
                }
                "--bin" if record => {
                    parsed.named_bins.push(value()?);
                    index += 1;
                }
                "-F" | "--features" => {
                    let features = value()?;
                    if features.split([',', ' ']).all(|f| f.is_empty()) {
                        return Err(format!("{args:?}: {features:?} names no feature"));
                    }
                    for feature in features.split([',', ' ']).filter(|f| !f.is_empty()) {
                        if !supported_feature(feature) {
                            return Err(format!(
                                "{args:?}: {feature:?} is not a supported feature name"
                            ));
                        }
                        if feature.contains('/') && !qualified_features {
                            return Err(format!(
                                "{args:?}: package-qualified feature {feature} is not a supported prepared selector"
                            ));
                        }
                        parsed.unqualified_features.push(feature.into());
                    }
                    index += 1;
                }
                other => {
                    return Err(format!(
                        "{args:?}: {other} is not a supported {} Cargo selector",
                        if record { "record" } else { "prepared" }
                    ));
                }
            }
            index += 1;
        }
        if parsed.workspace == !parsed.packages.is_empty() {
            return Err(format!(
                "{args:?}: a prepared selection names either --workspace or packages, not both or neither"
            ));
        }
        if !parsed.workspace && !parsed.excluded.is_empty() {
            return Err(format!("{args:?}: --exclude requires --workspace"));
        }
        Ok(parsed)
    }

    fn selects_package(&self, name: &str) -> bool {
        if self.workspace {
            !self.excluded.iter().any(|excluded| excluded == name)
        } else {
            self.packages.iter().any(|package| package == name)
        }
    }

    /// Cargo's target selection for `cargo test`: with no target selector,
    /// every target whose manifest `test` flag is set; `--tests` means the same
    /// set explicitly; `--lib`, `--bins` and `--test NAME` add their kinds.
    fn selects_target(&self, kind: &str, name: &str, tested_by_default: bool) -> bool {
        let explicit = self.lib
            || self.bins
            || self.tests
            || self.all_targets
            || !self.named_tests.is_empty()
            || !self.named_bins.is_empty();
        if (!explicit || self.tests) && tested_by_default {
            return true;
        }
        self.all_targets
            || (self.lib && matches!(kind, "lib" | "proc-macro"))
            || (self.bins && kind == "bin")
            || (kind == "bin" && self.named_bins.iter().any(|bin| bin == name))
            || (kind == "test" && self.named_tests.iter().any(|test| test == name))
    }
}

/// The selection of the normal-mode binaries compilation that a Nextest
/// listing of `args` implies and no other record already compiles, or None.
/// For each integration test a listing compiles, Cargo also builds that
/// package's binaries in normal mode (for `CARGO_BIN_EXE_*`), with the
/// listing's features and with its dev-dependencies active.
/// - `--test NAME` with one package names integration targets of that package
///   that must exist (Cargo refuses a missing one), so the implied selection
///   is the listing's args with `--bins` (kept, not repeated, when the
///   listing already selects it): checked in normal mode, it compiles that
///   package's binaries with the listing's features and dev-dependency
///   resolution (`--bins` filters out a binary whose required features are
///   off, as Cargo does for the listing). Named tests across several packages
///   (or `--workspace`) are refused: which package owns each test is target
///   membership not represented here.
/// - `--all-targets` selects integration targets by kind, so whether a
///   package has one is resolved target membership, which this selection does
///   not represent. Its implied binaries are compiled when the same producer
///   records a build of exactly this selection (`producer_build`): that build
///   compiles every normal-mode binary of the selection with the same features
///   and dev-dependency resolution, a superset of the implied ones. Otherwise
///   it is refused.
/// - `--tests`, or no target selector (Cargo's default test selection), also
///   select integration targets by kind, and are refused until target
///   membership is represented; a listing can name its tests with `--test`.
/// - Only `--lib` and `--bins`: no integration test, no implied binaries.
///
/// Parsed by [`CargoSelection`], so any selector form it does not support is
/// refused, never approximated.
pub(crate) fn implied_binaries_selection(
    args: &[String],
    producer_build: Option<&[String]>,
) -> Result<Option<Vec<String>>, String> {
    let selection = CargoSelection::parse_with(args, true)?;
    if selection.all_targets {
        return if producer_build == Some(args) {
            Ok(None)
        } else {
            Err(format!(
                "{args:?}: --all-targets selects integration tests by kind, so the normal-mode binaries it implies depend on target membership this producer does not represent; record a build of exactly this selection beside the listing, or name the tests with --test"
            ))
        };
    }
    if !selection.named_tests.is_empty() {
        // `--bins` selects the binaries of every selected package, but only
        // the packages that own a named test build theirs; with one package
        // that is exactly it, with more the owner of each test is target
        // membership this selection does not represent.
        if selection.workspace || selection.packages.len() != 1 {
            return Err(format!(
                "{args:?}: named integration tests across several packages imply the normal-mode binaries of only the packages that own them, which this producer does not represent; list each package's tests separately"
            ));
        }
        // One `-p` operand is one package only when it is not a Cargo glob
        // pattern (`*`, `?`, `[`, `]`), which may match several.
        if selection.packages[0].contains(['*', '?', '[', ']']) {
            return Err(format!(
                "{args:?}: the package selector {:?} is a Cargo glob pattern, which may select several packages; name the package",
                selection.packages[0]
            ));
        }
        let mut implied = args.to_vec();
        if !selection.bins {
            implied.push("--bins".into());
        }
        return Ok(Some(implied));
    }
    if selection.tests || !(selection.lib || selection.bins) {
        return Err(format!(
            "{args:?}: --tests, or no target selector, selects integration tests by kind, so the normal-mode binaries it implies depend on target membership this producer does not represent; name the tests with --test"
        ));
    }
    Ok(None)
}

/// A listing of exactly one selection must hand that selection every
/// executable Cargo listed for it; a smaller subset means the matcher and
/// Cargo disagree about the selection's targets.
fn require_listing_kept(
    listing: &[String],
    selection: &[String],
    listed: &Value,
    metadata: &Value,
) -> Result<(), String> {
    let count = |value: &Value| value["rust-binaries"].as_object().map(|b| b.len());
    if selection == listing && count(metadata) != count(listed) {
        return Err(format!(
            "the prepared subset of {listing:?} drops executables Cargo listed for it"
        ));
    }
    Ok(())
}

/// The nextest kind of a Cargo target: every library crate type is `lib`.
fn target_kind(target: &Value) -> Result<&'static str, String> {
    let kinds = target
        .get("kind")
        .and_then(Value::as_array)
        .ok_or("Cargo target has no kind")?;
    let has = |wanted: &str| kinds.iter().any(|kind| kind.as_str() == Some(wanted));
    Ok(if has("bin") {
        "bin"
    } else if has("test") {
        "test"
    } else if has("bench") {
        "bench"
    } else if has("example") {
        "example"
    } else if has("custom-build") {
        "custom-build"
    } else {
        "lib"
    })
}

/// The binaries-metadata of one selection, taken from the unified build's.
///
/// Every executable of the unified listing whose package and target the
/// selection names is kept; runtime files are kept for the selected packages.
/// A selection that would receive no executable, or a named test target that no
/// selected package has, is refused: Cargo refuses the second, and a prepared
/// record never holds an empty selection.
fn selection_metadata(unified: &Value, cargo: &Value, args: &[String]) -> Result<Value, String> {
    let selection = CargoSelection::parse(args)?;
    let members = cargo
        .get("workspace_members")
        .and_then(Value::as_array)
        .ok_or("Cargo metadata has no workspace members")?
        .iter()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    let mut selected_packages = BTreeMap::new();
    for package in cargo
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("Cargo metadata has no package list")?
    {
        let id = string(package, "id")?;
        if members.contains(id) && selection.selects_package(string(package, "name")?) {
            selected_packages.insert(id.to_string(), package);
        }
    }
    let member_names = cargo["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|package| {
            package["id"]
                .as_str()
                .is_some_and(|id| members.contains(id))
        })
        .map(|package| string(package, "name"))
        .collect::<Result<BTreeSet<_>, _>>()?;
    // Cargo refuses an unknown `-p` package; an unknown `--exclude` is only a
    // warning there, so it is accepted here too.
    if let Some(name) = selection
        .packages
        .iter()
        .find(|name| !member_names.contains(name.as_str()))
    {
        return Err(format!(
            "{args:?}: package {name} is not a workspace member"
        ));
    }
    let mut result = unified.clone();
    let binaries = result
        .get_mut("rust-binaries")
        .and_then(Value::as_object_mut)
        .ok_or("unified Nextest metadata has no rust-binaries")?;
    let mut matched_tests = BTreeSet::new();
    let mut kept = serde_json::Map::new();
    for (id, binary) in std::mem::take(binaries) {
        let Some(package) = selected_packages.get(string(&binary, "package-id")?) else {
            continue;
        };
        let name = string(&binary, "binary-name")?;
        let kind = string(&binary, "kind")?;
        let target = package
            .get("targets")
            .and_then(Value::as_array)
            .ok_or("Cargo package has no targets")?
            .iter()
            .find(|target| {
                target.get("name").and_then(Value::as_str) == Some(name)
                    && target_kind(target).is_ok_and(|candidate| {
                        candidate == kind || (candidate == "lib" && kind == "proc-macro")
                    })
            })
            .ok_or_else(|| format!("unified executable {id} has no Cargo target"))?;
        let tested = target.get("test").and_then(Value::as_bool).unwrap_or(false);
        if selection.selects_target(kind, name, tested) {
            if kind == "test" {
                matched_tests.insert(name.to_string());
            }
            kept.insert(id, binary);
        }
    }
    if let Some(missing) = selection
        .named_tests
        .iter()
        .find(|test| !matched_tests.contains(test.as_str()))
    {
        return Err(format!(
            "{args:?}: no selected package has test target {missing}"
        ));
    }
    if kept.is_empty() {
        return Err(format!(
            "{args:?} selects no executable of the unified build"
        ));
    }
    *binaries = kept;
    let runtime = result
        .get_mut("rust-build-meta")
        .and_then(|build| build.get_mut("non-test-binaries"))
        .and_then(Value::as_object_mut)
        .ok_or("unified Nextest metadata has no non-test-binaries map")?;
    runtime.retain(|package, _| selected_packages.contains_key(package));
    Ok(result)
}

/// Repoint matched selection binaries at buck-harvested files. The
/// harvest script's default placement is buck-harvest-only (Cargo's
/// target files are never written; overwriting a Cargo counterpart
/// exists only behind the script's explicit legacy opt-in, which
/// apply_harvest refuses). Fails closed when the manifest is missing.
fn substitute_harvested_binaries(
    root: &Path,
    generation: &Path,
    selections: &mut BTreeMap<String, SelectionRecord>,
) -> Result<(), PreparationError> {
    // Route (ii): the harvest runs in the host step (build.reverie_buck),
    // which has DotSlash/reindeer access; prepare inside the pinned root
    // never spawns it and stays network-free. Prepare reads ONLY the
    // declared manifest and buck-harvest directory, verifying every file's
    // sha256 against the manifest and refusing missing, mismatched, or
    // extra files by name.
    let manifest_path = root.join("target/validate/harvested-files.json");
    let manifest = read_json(&manifest_path).map_err(|error| {
        format!(
            "buck mode requires the declared harvest manifest {} (produced by build.reverie_buck on the host): {error}",
            manifest_path.display()
        )
    })?;
    verify_harvest_manifest(&manifest, root)?;
    apply_harvest(&manifest, root, generation, selections)
}

/// Verify the declared harvest input against the manifest: every named
/// file exists with the recorded sha256, and buck-harvest/ contains
/// nothing extra.
fn verify_harvest_manifest(manifest: &Value, root: &Path) -> Result<(), PreparationError> {
    let files = manifest
        .get("files")
        .and_then(Value::as_array)
        .ok_or("harvest manifest has no files")?;
    let harvest_dir = root.join("target/validate/buck-harvest");
    let mut expected: BTreeSet<PathBuf> = BTreeSet::new();
    let mut check = |harvested_to: &str, sha256: &str| -> Result<(), PreparationError> {
        let path = root.join(harvested_to);
        if !path.is_file() {
            return Err(format!("harvested file is missing: {harvested_to}").into());
        }
        let identity = file_identity(&path, false)?;
        if identity.sha256 != sha256 {
            return Err(format!("harvested file hash mismatch: {harvested_to}").into());
        }
        expected.insert(path);
        Ok(())
    };
    for file in files {
        check(string(file, "harvested_to")?, string(file, "sha256")?)?;
    }
    let mut actual: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in fs::read_dir(&harvest_dir).map_err(|error| error.to_string())? {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path.is_file() {
            actual.insert(path);
        }
    }
    if actual != expected {
        let extra: Vec<_> = actual.difference(&expected).collect();
        return Err(format!("buck-harvest contains undeclared file(s): {extra:?}").into());
    }
    Ok(())
}

/// Enumerate one test binary's case names (`--list`, libtest format).
fn listed_case_names(binary: &Path) -> Result<BTreeSet<String>, String> {
    let output = std::process::Command::new(binary)
        .arg("--list")
        .output()
        .map_err(|error| format!("could not list {}: {error}", binary.display()))?;
    if !output.status.success() {
        return Err(format!(
            "listing {} failed with {}",
            binary.display(),
            output.status
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| format!("listing {} is not UTF-8", binary.display()))?;
    Ok(text
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_string)
        .collect())
}

/// The substitution half of [`substitute_harvested_binaries`], split out so
/// it can be tested without buck2: repoint, rehash, patch metadata.
fn apply_harvest(
    manifest: &Value,
    root: &Path,
    generation: &Path,
    selections: &mut BTreeMap<String, SelectionRecord>,
) -> Result<(), PreparationError> {
    let files = manifest
        .get("files")
        .and_then(Value::as_array)
        .ok_or("harvest manifest has no files")?;
    let mut harvested: BTreeMap<String, PathBuf> = BTreeMap::new();
    for file in files {
        let name = string(file, "name")?;
        let harvested_to = string(file, "harvested_to")?;
        // Placement provenance is refused, not trusted: any manifest entry
        // placed over a Cargo file, or landing outside buck-harvest/, is
        // not a buck-harvest consumption record.
        if file
            .get("placed_over_cargo")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || !harvested_to.starts_with("target/validate/buck-harvest/")
        {
            return Err(format!(
                "harvest manifest entry for {name} was placed over Cargo or outside buck-harvest: {harvested_to}"
            )
            .into());
        }
        harvested.insert(name.to_string(), root.join(harvested_to));
    }
    if harvested.is_empty() {
        return Err("harvest manifest names no files".into());
    }
    let mut matched_names: BTreeSet<String> = BTreeSet::new();
    for (key, record) in selections.iter_mut() {
        let metadata_path = generation.join(format!("{key}.json"));
        let mut metadata = read_json(&metadata_path)?;
        let mut patched = false;
        for binary in &record.binaries {
            let Some(buck_path) = harvested.get(&binary.binary_name) else {
                continue;
            };
            if !buck_path.is_file() {
                return Err(format!(
                    "harvested binary for {} is missing: {}",
                    binary.binary_name,
                    buck_path.display()
                )
                .into());
            }
            // Per-target case-set equality with the Cargo twin (names and
            // count): a Buck binary enumerating fewer cases refuses here,
            // in prepare, not in an external comparison.
            let cargo_cases = listed_case_names(&binary.executable.path)?;
            let buck_cases = listed_case_names(buck_path)?;
            if cargo_cases != buck_cases {
                return Err(format!(
                    "buck case set for {} differs from its Cargo twin: cargo-only={:?} buck-only={:?}",
                    binary.binary_name,
                    cargo_cases.difference(&buck_cases).collect::<Vec<_>>(),
                    buck_cases.difference(&cargo_cases).collect::<Vec<_>>(),
                )
                .into());
            }
            let binaries = metadata
                .get_mut("rust-binaries")
                .and_then(Value::as_object_mut)
                .ok_or("Nextest metadata has no rust-binaries")?;
            let entry = binaries
                .get_mut(&binary.binary_id)
                .ok_or_else(|| format!("Nextest metadata lost binary {}", binary.binary_id))?;
            entry["binary-path"] = Value::String(buck_path.display().to_string());
            matched_names.insert(binary.binary_name.clone());
            patched = true;
        }
        if patched {
            // Repoint the recorded binary identities at the Buck bytes
            // (metadata_binaries in verify_selection recomputes these from
            // the patched metadata, so record and metadata must agree).
            // Runtime files are untouched: the detcore binaries are
            // statically linked (static_pic) and load no sibling library.
            for binary in &mut record.binaries {
                if let Some(buck_path) = harvested.get(&binary.binary_name) {
                    binary.executable = file_identity(buck_path, true)?;
                }
            }
            fs::write(
                &metadata_path,
                serde_json::to_vec(&metadata).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            record.metadata = file_identity(&metadata_path, false)?;
        }
    }
    // Exact name-set refusal: a manifest entry matching no selection
    // binary (a drifted stem) must not silently stay Cargo in a buck run.
    let manifest_names: BTreeSet<String> = harvested.keys().cloned().collect();
    if matched_names != manifest_names {
        return Err(format!(
            "buck harvest name set differs from selection binaries: unmatched={:?}",
            manifest_names
                .difference(&matched_names)
                .collect::<Vec<_>>()
        )
        .into());
    }
    if matched_names.is_empty() {
        return Err(
            "buck mode harvested no binary any selection records; refusing a Cargo record".into(),
        );
    }
    eprintln!(
        "buck prepare: substituted {} harvested binaries",
        matched_names.len()
    );
    Ok(())
}

pub fn prepare(
    root: &Path,
    profile: &str,
    build_mode: &str,
    cohort: PreparedCohort,
) -> Result<(), PreparationError> {
    if !matches!(build_mode, "cargo" | "buck") {
        return Err(PreparationError::from(format!(
            "unknown build mode {build_mode:?} in nextest prepare: cargo and buck are the supported build modes"
        )));
    }
    // The buck harvest names only the default cohort's detcore selections;
    // no non-default cohort has harvest twins. Refuse by name rather than
    // skip the substitution, which would publish a Cargo record under a
    // buck build_mode. A pinned cohort's producer passes its literal mode
    // (see cohort_prepare_command), so reaching here with buck means a
    // caller forwarded the run mode past the pin.
    if build_mode == "buck" && !cohort.is_default() {
        return Err(PreparationError::from(format!(
            "buck build mode prepares only the default cohort; cohort {} has no buck harvest and prepares in its pinned {} mode",
            cohort.name(),
            cohort.pinned_build_mode().unwrap_or("cargo")
        )));
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let prepared_project = project(&root)?;
    if prepared_project.is_some() && !cohort.is_default() {
        return Err(PreparationError::from(
            "a prepared project prepares only the default cohort".to_string(),
        ));
    }
    let tool_owner = ToolOwner::open(prepared_project.clone())?;
    let selections = profile_selections_in_cohort(&root, profile, cohort)?;
    let feature_set = prepared_feature_set(&selections)?;
    if let Some(expected) = cohort.expected_feature_set() {
        if feature_set != expected {
            return Err(PreparationError::from(format!(
                "cohort {} selections derive feature set {feature_set:?}, but the cohort requires {expected:?}; update the selection and the cohort table together",
                cohort.name()
            )));
        }
    }
    // Each extension selection is listed in its own Cargo project. Core
    // workspace union/installer requirements remain the unchanged core path.
    let cargo_profile = build_cargo_profile(profile, prepared_project.is_some());
    let mut artifacts = LockedArtifacts::open(&root, true, cohort)?;
    let generation = artifacts.root.join(format!(
        "generation-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    ));
    fs::create_dir(&generation).map_err(|e| e.to_string())?;
    let cargo_path = generation.join("cargo.json");
    cargo_output(
        &root,
        &[
            "metadata".into(),
            "--format-version".into(),
            "1".into(),
            "--locked".into(),
        ],
        &cargo_path,
    )?;
    let cargo = read_json(&cargo_path)?;
    let (before_sources, before_source_parts) = sources_and_parts(&cargo, &root)?;
    let before_rustc = rustc_identity()?;
    let before_environment = build_environment();
    let before_config = cargo_config(&root)?;
    let target = lock_producer_target(
        &mut artifacts,
        &cargo,
        tool_owner.as_ref(),
        &root,
        cohort,
        &format!("prepare {profile}"),
    )?;
    if let Some(owner) = &tool_owner {
        owner.verify()?;
        same_core_package(
            &owner.project,
            &cargo,
            &read_json(&owner.record.cargo_metadata.path)?,
        )?;
    }
    // A validate-profile profile compiles every selection in ONE listing; the
    // others list each selection by itself. Either way each selection's
    // binaries-metadata is the part of its listing that its Cargo selectors
    // name, and a listing of one selection must keep every executable Cargo
    // listed for it, which checks the matcher against Cargo on every run.
    let planned_listings = if prepared_project.is_some() {
        selections
            .iter()
            .map(|(key, args)| (args.clone(), vec![key.clone()]))
            .collect::<Vec<_>>()
    } else {
        listings(profile, &selections)?
    };
    for (index, (listing, keys)) in planned_listings.into_iter().enumerate() {
        let mut args = vec![
            "nextest".into(),
            "list".into(),
            "--locked".into(),
            "--message-format".into(),
            "json".into(),
            "--list-type".into(),
            "binaries-only".into(),
        ];
        if let Some(cargo_profile) = cargo_profile {
            args.extend(["--cargo-profile".into(), cargo_profile.into()]);
        }
        args.extend(listing.iter().cloned());
        let listing_path = generation.join(format!("listing-{index}.json"));
        cargo_output(&root, &args, &listing_path)?;
        let listed = read_json(&listing_path)?;
        for key in keys {
            let metadata = selection_metadata(&listed, &cargo, &selections[&key])?;
            require_listing_kept(&listing, &selections[&key], &listed, &metadata)?;
            fs::write(
                generation.join(format!("{key}.json")),
                serde_json::to_vec(&metadata).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
    }
    let needs_guests = has_test_selection(selections.values(), "hermit_modes");
    let needs_record_workloads = has_test_selection(selections.values(), "record_replay");
    let guest_path = generation.join("guests.jsonl");
    // The same predicate the producer's guest build record derives from
    // (prepare_builds_guests).
    if selections_build_guests(&selections) {
        let mut args = ["build", "--locked"].map(String::from).to_vec();
        if let Some(cargo_profile) = cargo_profile {
            args.extend(["--profile".into(), cargo_profile.into()]);
        }
        // The same typed selection the producer's build record names
        // (prepare_builds_guests).
        args.extend(
            crate::recorded_compiles::TEST_GUESTS_ARGV
                .iter()
                .map(|word| (*word).to_owned()),
        );
        args.push("--message-format=json".into());
        cargo_output(&root, &args, &guest_path)?;
    }
    let needs_lit_guests = has_test_selection(selections.values(), "lit");
    let lit_guest_path = generation.join("lit-guests.jsonl");
    if needs_lit_guests {
        let mut args = ["build", "--locked"].map(String::from).to_vec();
        if let Some(cargo_profile) = cargo_profile {
            args.extend(["--profile".into(), cargo_profile.into()]);
        }
        args.extend(
            [
                "-p",
                lit_guests::LIT_GUEST_PACKAGE,
                "--bins",
                "--message-format=json",
            ]
            .map(String::from),
        );
        cargo_output(&root, &args, &lit_guest_path)?;
    }
    let cpu_wrapper_path = generation.join("cpu-wrapper.jsonl");
    // Only a whole-workspace unified selection builds the wrapper's bin; a
    // profile with a single selection is its own union and may not.
    let unified = match cargo_profile {
        Some(cargo_profile)
            if unifies(profile) && UNIFIED_CPU_WRAPPER_PROFILES.contains(&profile) =>
        {
            let selection = unified_selection(&selections)?;
            selection
                .iter()
                .any(|arg| arg == "--workspace")
                .then_some((cargo_profile, selection))
        }
        _ => None,
    };
    if prepared_project.is_none() {
        prepare_cpu_wrapper(
            &root,
            &cpu_wrapper_path,
            unified
                .as_ref()
                .map(|(cargo_profile, selection)| (*cargo_profile, selection.as_slice())),
        )?;
    }
    let cpu_wrapper = match &tool_owner {
        Some(tool_owner) => tool_owner.record.cpu_wrapper.clone(),
        None => CpuWrapperRecord {
            executable: cpu_wrapper_artifact(
                &fs::read_to_string(&cpu_wrapper_path).map_err(|e| e.to_string())?,
                &cargo,
                &target,
            )?,
            metadata: file_identity(&cpu_wrapper_path, false)?,
        },
    };
    // Hash only after every Cargo selection has completed. Shared paths may be
    // rebuilt by another selection; every published record names the final files.
    let mut recorded_selections = BTreeMap::new();
    let mut listings = Vec::new();
    for (key, build_args) in selections {
        let path = generation.join(format!("{key}.json"));
        let (binaries, runtime_files) = metadata_binaries(&read_json(&path)?, &cargo, &target)?;
        let metadata = file_identity(&path, false)?;
        let args = [
            "nextest",
            "list",
            "--cargo-metadata",
            cargo_path.to_str().ok_or("non-UTF-8 Cargo metadata path")?,
            "--binaries-metadata",
            path.to_str().ok_or("non-UTF-8 Nextest metadata path")?,
            "--message-format",
            "json",
        ]
        .map(String::from);
        listings.push((args.to_vec(), generation.join(format!("{key}.tests.json"))));
        recorded_selections.insert(
            key,
            SelectionRecord {
                build_args,
                metadata,
                binaries,
                runtime_files,
            },
        );
    }
    // In buck build mode, prepare consumes the buck-harvest directly. The
    // harvest script buck-builds Hermit's own detcore test targets and
    // writes target/validate/harvested-files.json; matched selection
    // binaries (the test.detcore_* selections) are repointed at the
    // harvested files in buck-harvest/ (Cargo's target files are never
    // overwritten), their identities rehashed, and their selection
    // metadata patched so the listing below enumerates the Buck
    // binaries' own cases. Exact name-set and Cargo-twin case-set
    // equality are enforced inside the substitution.
    if build_mode == "buck" {
        substitute_harvested_binaries(&root, &generation, &mut recorded_selections)?;
    }
    // Nextest itself must accept every complete metadata pair after the final
    // build; this enumerates tests and never invokes the compiler.
    listing_outputs(
        &root,
        "cargo".as_ref(),
        &listings,
        preparation_build_jobs().parse::<usize>().unwrap_or(1),
    )?;
    let guests = if needs_guests {
        guest_executables(
            &fs::read_to_string(&guest_path).map_err(|e| e.to_string())?,
            &cargo,
            &target,
        )?
    } else {
        vec![]
    };
    let lit_guests = if needs_lit_guests {
        package_executables(
            &fs::read_to_string(&lit_guest_path).map_err(|e| e.to_string())?,
            &cargo,
            &target,
            lit_guests::LIT_GUEST_PACKAGE,
            &lit_guests::LIT_GUEST_BINARIES,
        )?
    } else {
        vec![]
    };
    let record_workloads = if needs_record_workloads {
        Some(prepare_record_workloads(
            &root,
            &generation,
            &cargo,
            &target,
            &before_environment,
        )?)
    } else {
        None
    };
    let record = PreparedRecord {
        schema: RECORD_SCHEMA,
        project: prepared_project,
        repository: root.clone(),
        target: target.clone(),
        sources: before_sources,
        source_parts: before_source_parts,
        rustc: before_rustc,
        cargo_config: before_config,
        build_environment: before_environment,
        cargo_metadata: file_identity(&cargo_path, false)?,
        selections: recorded_selections,
        guests,
        lit_guests,
        record_workloads,
        cpu_wrapper,
        prepared_for: profile.to_string(),
        cargo_profile: recorded_cargo_profile(cargo_profile).to_string(),
        build_mode: build_mode.to_string(),
        feature_set,
    };
    let checked_cargo = verify_record(&root, &record, &artifacts, tool_owner.as_ref())?;
    for selection in record.selections.values() {
        verify_selection(&record, &checked_cargo, &selection.build_args)?;
    }
    verify_guests(&record)?;
    verify_lit_guests(&record)?;
    verify_record_workloads(&record, &checked_cargo)?;
    let staging = generation.join("record.json");
    fs::write(
        &staging,
        serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    // A single rename publishes all selections together. Failure leaves the
    // previous record in place; it remains usable only while its recorded
    // inputs still match, since earlier Cargo commands may have changed them.
    fs::rename(staging, &artifacts.record).map_err(|e| e.to_string())?;
    eprintln!(
        "prepared-nextest: published {} selections, {} hermit_modes Cargo guests, {} lit guests and {} record workloads for {profile} in Cargo profile {} ({} mode, {} cohort)",
        record.selections.len(),
        record.guests.len(),
        record.lit_guests.len(),
        record
            .record_workloads
            .as_ref()
            .map_or(0, |w| w.workloads.len()),
        record.cargo_profile,
        record.build_mode,
        cohort.name(),
    );
    Ok(())
}

/// The BudgetContext field names whose values differ between the resolved
/// map and a fresh computation, for the context-changed refusal. Naming the
/// field turns a bare "resolve again" into a diagnosis (a cpuset change, a
/// dirtied tree, a refreshed prepared record each point at a different owner).
fn changed_context_fields(
    resolved: &crate::nextest_cpu::BudgetContext,
    actual: Option<&crate::nextest_cpu::BudgetContext>,
) -> String {
    let Some(actual) = actual else {
        return "context now absent".into();
    };
    let resolved = serde_json::to_value(resolved).unwrap_or_default();
    let actual = serde_json::to_value(actual).unwrap_or_default();
    let (Some(resolved), Some(actual)) = (resolved.as_object(), actual.as_object()) else {
        return "context".into();
    };
    let fields: Vec<&str> = resolved
        .keys()
        .chain(actual.keys())
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|field| resolved.get(*field) != actual.get(*field))
        .collect();
    if fields.is_empty() {
        "context".into()
    } else {
        fields.join(", ")
    }
}

pub fn run(
    root: &Path,
    operation: &str,
    config: Option<&Path>,
    args: &[String],
    launch: Option<&Path>,
    budget_map: Option<(&Path, &str)>,
) -> Result<i32, String> {
    if !matches!(operation, "run" | "list") {
        return Err(format!("unsupported Nextest operation {operation}"));
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let parsed = split_arguments(args)?;
    if let Ok(declared) = std::env::var(SELECTION_ENV) {
        let declared: Vec<String> =
            serde_json::from_str(&declared).map_err(|e| format!("invalid {SELECTION_ENV}: {e}"))?;
        if declared != parsed.build {
            return Err("actual Cargo selectors differ from the committed node's selection".into());
        }
    } else if std::env::var(REQUIRED_ENV).as_deref() == Ok("1") {
        return Err(format!("official Nextest consumer has no {SELECTION_ENV}"));
    }
    let cohort = PreparedCohort::from_env()?;
    // The tool owner's locks are held through the Nextest child too.
    let mut locks = ReaderLocks::open(&root, cohort, project(&root)?)?;
    // Refuse a record from the wrong mode or feature set before any
    // selection lookup, so the refusal names the cohort mismatch.
    let value = locks.artifacts.current_value()?;
    check_prepared_cohort(
        &value,
        &format!("prepared Nextest {operation}"),
        cohort,
        &expected_build_mode_for(cohort)?,
        cohort.expected_feature_set(),
    )?;
    let record = locks.artifacts.record_from(value)?;
    check_cohort_target(
        &root,
        cohort,
        &record.target,
        &format!("prepared Nextest {operation}"),
    )?;
    let cargo = locks.verify(&root, &record)?;
    let selection = verify_selection(&record, &cargo, &parsed.build)?;
    let guests = verify_guests(&record)?;
    let lit_guests = verify_lit_guests(&record)?;
    let record_workloads = verify_record_workloads(&record, &cargo)?;
    if budget_map.is_none() {
        if let Some(path) = launch {
            crate::nextest_cohort::verify(path)?;
        }
    }
    if let Some((path, digest)) = budget_map {
        if operation != "run" {
            return Err("resolved budgets bind a run, not an inventory query".into());
        }
        let file =
            fs::File::open(path).map_err(|e| format!("cannot read resolved run budgets: {e}"))?;
        let mut bytes = Vec::new();
        file.take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err("resolved run budget map exceeds its size bound".into());
        }
        if hex::encode(Sha256::digest(&bytes)) != digest {
            return Err("resolved Nextest budget map changed before execution".into());
        }
        let map: crate::nextest_cpu::ResolvedBudgets =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        map.validate()?;
        let actual: Option<crate::nextest_cpu::BudgetContext> =
            serde_json::from_str(&budget_context_with(
                &root,
                args,
                launch,
                budget_held(cohort, &parsed.build, &record, &cargo)?,
            )?)
            .map_err(|e| e.to_string())?;
        if actual.as_ref() != Some(&map.context) {
            return Err(format!(
                "Nextest source/build/launch context changed after budget resolution ({}); resolve again before running",
                changed_context_fields(&map.context, actual.as_ref()),
            ));
        }
    }
    let mut command = Command::new("cargo");
    command.arg("nextest");
    if let Some(config) = config {
        command.arg("--config-file").arg(config);
    }
    command
        .arg(operation)
        .arg("--cargo-metadata")
        .arg(&record.cargo_metadata.path)
        .arg("--binaries-metadata")
        .arg(&selection.metadata.path)
        .args(&parsed.runtime)
        .env(
            GUESTS_ENV,
            serde_json::to_string(&guests).map_err(|e| e.to_string())?,
        )
        .env(
            LIT_GUESTS_ENV,
            serde_json::to_string(&lit_guests).map_err(|e| e.to_string())?,
        )
        .current_dir(&root);
    // Never inherit an unverified population from the caller's environment.
    command.env_remove(record_workloads::PREPARED_ENV);
    if let Some(workloads) = record_workloads {
        command.env(record_workloads::PREPARED_ENV, workloads);
    }
    let status = command
        .status()
        .map_err(|e| format!("cannot run prepared Nextest: {e}"))?;
    // Keep the shared lock until the child has joined. Preserve Nextest's
    // status; a refusal never becomes an empty or successful test report.
    drop(locks);
    Ok(exit_code(status))
}

/// Verify that the prepared record holds `profile`'s selections, unchanged, as
/// built by `producer`'s `prepare` (by default `profile`'s own) in the Cargo
/// profile that producer builds in, in this run's build mode and `cohort`'s
/// feature set.
pub fn assert_profile(
    root: &Path,
    profile: &str,
    producer: Option<&str>,
    cohort: PreparedCohort,
) -> Result<(), String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let producer = producer.unwrap_or(profile);
    // Refuse an unknown producer before reading the record. The producer's
    // selections also derive the expected feature set for an open cohort:
    // the same qualification `prepare` recorded, recomputed from the graph.
    let producer_selections = profile_selections_in_cohort(&root, producer, cohort)?;
    let expected_feature_set = match cohort.expected_feature_set() {
        Some(expected) => expected.to_string(),
        None => prepared_feature_set(&producer_selections)?,
    };
    let mut locks = ReaderLocks::open(&root, cohort, project(&root)?)?;
    // Read the profile from the raw record first: a record from before schema
    // 6 does not deserialize, and its refusal must still say what to rerun.
    let value = locks.artifacts.current_value()?;
    check_prepared_cargo_profile(
        &value,
        profile,
        producer,
        project(&root)?.is_some(),
        &producer_nodes(&root, producer, cohort),
    )?;
    check_prepared_cohort(
        &value,
        &if profile == producer {
            format!("assert {profile}")
        } else {
            format!("assert {profile} --prepared-by {producer}")
        },
        cohort,
        &expected_build_mode_for(cohort)?,
        Some(&expected_feature_set),
    )?;
    let record = locks.artifacts.record_from(value)?;
    check_cohort_target(
        &root,
        cohort,
        &record.target,
        &if profile == producer {
            format!("assert {profile}")
        } else {
            format!("assert {profile} --prepared-by {producer}")
        },
    )?;
    let cargo = locks.verify(&root, &record)?;
    for args in profile_selections_in_cohort(&root, profile, cohort)?.values() {
        verify_selection(&record, &cargo, args)?;
    }
    verify_guests(&record)?;
    verify_lit_guests(&record)?;
    verify_record_workloads(&record, &cargo)?;
    Ok(())
}

pub fn executable(root: &Path, package: &str, name: &str) -> Result<PathBuf, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let cohort = PreparedCohort::from_env()?;
    let mut locks = ReaderLocks::open(&root, cohort, project(&root)?)?;
    let value = locks.artifacts.current_value()?;
    check_prepared_cohort(
        &value,
        "prepared executable lookup",
        cohort,
        &expected_build_mode_for(cohort)?,
        cohort.expected_feature_set(),
    )?;
    let record = locks.artifacts.record_from(value)?;
    check_cohort_target(&root, cohort, &record.target, "prepared executable lookup")?;
    let cargo = locks.verify(&root, &record)?;
    let ids = cargo["packages"]
        .as_array()
        .ok_or("missing Cargo packages")?
        .iter()
        .filter(|item| item["name"].as_str() == Some(package))
        .map(|item| string(item, "id"))
        .collect::<Result<BTreeSet<_>, _>>()?;
    if ids.len() != 1 {
        return Err(format!(
            "prepared package {package} is missing or ambiguous"
        ));
    }
    let required_selection = if std::env::var(REQUIRED_ENV).as_deref() == Ok("1") {
        let raw = std::env::var(SELECTION_ENV)
            .map_err(|_| "prepared executable lookup has no declared build selection")?;
        let args: Vec<String> = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid executable build selection: {e}"))?;
        Some(verify_selection(&record, &cargo, &args)?)
    } else {
        None
    };
    let selections = match required_selection.as_ref() {
        Some(selection) => vec![selection],
        None => record.selections.values().collect(),
    };
    let mut matches = BTreeSet::new();
    for selection in selections {
        for binary in &selection.binaries {
            if ids.contains(binary.package_id.as_str())
                && binary.binary_name == name
                && binary.kind == "test"
            {
                verify_selection(&record, &cargo, &selection.build_args)?;
                matches.insert(binary.executable.path.clone());
            }
        }
    }
    if matches.len() != 1 {
        return Err(format!(
            "expected one prepared {package} test target {name}, found {}",
            matches.len()
        ));
    }
    Ok(matches.into_iter().next().unwrap())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use super::*;
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn selections(texts: &[&str]) -> BTreeMap<String, Vec<String>> {
        texts
            .iter()
            .map(|text| (selection_key(&args(text)), args(text)))
            .collect()
    }

    #[test]
    fn listings_run_concurrently_without_the_budget_wrapper_and_report_a_failure() {
        let root = std::env::temp_dir().join(format!(
            "hermit-prepared-listings-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        // A stand-in for Cargo: it records how many listings overlap, prints
        // its arguments as the listing, and fails on request.
        let program = root.join("cargo");
        crate::exec_safe_fs::write_executable(
            &program,
            "#!/bin/sh\n\
             mkdir \"$PWD/running.$$\"\n\
             sleep 0.3\n\
             ls -d \"$PWD\"/running.* | wc -l >> \"$PWD/overlap\"\n\
             rmdir \"$PWD/running.$$\"\n\
             echo \"$@\"\n\
             [ \"$1\" != fail ]\n",
            0o755,
        )
        .unwrap();
        let listings: Vec<_> = (0..4)
            .map(|index| {
                (
                    args(&format!("nextest list {index}")),
                    root.join(format!("{index}.json")),
                )
            })
            .collect();
        listing_outputs(&root, program.as_os_str(), &listings, 4).unwrap();
        for index in 0..4 {
            assert_eq!(
                fs::read_to_string(root.join(format!("{index}.json"))).unwrap(),
                format!("nextest list {index}\n")
            );
        }
        let overlap = fs::read_to_string(root.join("overlap")).unwrap();
        assert!(
            overlap
                .lines()
                .any(|line| line.trim().parse::<u32>().unwrap() > 1),
            "the listings never overlapped: {overlap:?}"
        );
        let failing = vec![(args("fail now"), root.join("fail.json"))];
        let error = listing_outputs(&root, program.as_os_str(), &failing, 4).unwrap_err();
        assert!(
            error.message.contains("Cargo listing failed"),
            "{}",
            error.message
        );
        assert_eq!(error.status, 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_changed_prepared_input_names_each_field_that_moved() {
        let root = std::env::temp_dir().join(format!(
            "hermit-prepared-input-change-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("one"), "1").unwrap();
        fs::write(root.join("two"), "22").unwrap();
        let one = fs::symlink_metadata(root.join("one")).unwrap();
        let two = fs::symlink_metadata(root.join("two")).unwrap();

        assert!(metadata_changes(&one, &one).is_empty());
        let changed = metadata_changes(&one, &two);
        assert_eq!(
            changed[..2],
            [
                format!("ino {} -> {}", one.ino(), two.ino()),
                "size 1 -> 2".to_string(),
            ]
        );
        assert!(!changed.iter().any(|field| field.starts_with("mode ")));
        assert_eq!(changed.last().unwrap(), "nlink 1 -> 1");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn harvest_manifest_verification_refuses_tampered_missing_and_extra() {
        let root = std::env::temp_dir().join(format!(
            "harvest-verify-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let dir = root.join("target/validate/buck-harvest");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tests_misc");
        std::fs::write(&file, b"buck bytes").unwrap();
        let sha = hex::encode(Sha256::digest(b"buck bytes"));
        let manifest = serde_json::json!({
            "files": [{
                "name": "tests_misc",
                "harvested_to": "target/validate/buck-harvest/tests_misc",
                "sha256": sha,
            }]
        });
        verify_harvest_manifest(&manifest, &root).unwrap();
        // Tampered bytes refuse by name.
        std::fs::write(&file, b"tampered").unwrap();
        let error = verify_harvest_manifest(&manifest, &root).unwrap_err();
        assert!(error.to_string().contains("hash mismatch"), "{error}");
        std::fs::write(&file, b"buck bytes").unwrap();
        // An undeclared extra file refuses.
        std::fs::write(dir.join("stray"), b"stray").unwrap();
        let error = verify_harvest_manifest(&manifest, &root).unwrap_err();
        assert!(error.to_string().contains("undeclared"), "{error}");
        std::fs::remove_file(dir.join("stray")).unwrap();
        // A missing file refuses by name.
        std::fs::remove_file(&file).unwrap();
        let error = verify_harvest_manifest(&manifest, &root).unwrap_err();
        assert!(error.to_string().contains("missing"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Graph-derived buck-consumer test (dh-iz46e): the harvest target
    /// set, the authored per-step Cargo selections, and the committed
    /// full-profile preparation population must name the SAME three
    /// detcore test binaries. Every fact is read from the committed
    /// graph, the for_step table, or the harvest script itself, so
    /// removing the build.reverie_buck node, a test.detcore_* node, or
    /// a for_step arm fails here instead of silently reverting the buck
    /// run's detcore selections to Cargo bytes under a buck label.
    #[test]
    fn buck_harvest_targets_are_the_committed_detcore_selections() {
        let root = repository_root();
        // tag -> (Cargo test target, buck target name). The harvested
        // name apply_harvest matches on is the Cargo test-binary stem,
        // which for these targets equals both names.
        let detcore = [
            ("test.detcore_misc", "tests_misc"),
            ("test.detcore_parallel", "tests_parallelism"),
            ("test.detcore_time", "tests_time"),
        ];
        // (1) Each for_step arm still authors the one-test Cargo
        // selection for its node.
        for (tag, test) in detcore {
            let selection = crate::nextest_build_selections::for_step(tag)
                .unwrap_or_else(|| panic!("{tag} lost its for_step build selection"));
            assert_eq!(
                selection,
                ["-p", "hermit-detcore-tests", "--test", test].as_slice(),
                "{tag}"
            );
        }
        // (2) The committed full profile prepares exactly those
        // selections (fails when a test.detcore_* node disappears from
        // the generated graph).
        let full = profile_selections(&root, "full").unwrap();
        for (tag, test) in detcore {
            let want = args(&format!("-p hermit-detcore-tests --test {test}"));
            assert!(
                full.values().any(|selection| *selection == want),
                "full profile no longer prepares {tag}'s selection {want:?}"
            );
        }
        // (3) The committed graph still carries the host harvest node.
        let graph = fs::read_to_string(root.join("ci/dag/validate.json")).unwrap();
        let graph = dagrun::io::dag_from_json(&graph).unwrap();
        assert!(
            graph
                .steps
                .iter()
                .any(|step| step.tag() == "build.reverie_buck"),
            "build.reverie_buck disappeared from the committed graph"
        );
        // (4) The harvest script builds exactly the buck twins of those
        // selections, under the names apply_harvest matches.
        let script = fs::read_to_string(root.join("ci/harvest-reverie-buck.sh")).unwrap();
        let mut harvested: BTreeSet<(String, String)> = BTreeSet::new();
        for line in script.lines() {
            let line = line.trim().trim_matches('"');
            if let Some((target, name)) = line.rsplit_once('|') {
                if target.starts_with("hermit//") {
                    harvested.insert((target.to_string(), name.to_string()));
                }
            }
        }
        let want: BTreeSet<(String, String)> = detcore
            .iter()
            .map(|(_, test)| (format!("hermit//detcore:{test}"), test.to_string()))
            .collect();
        assert_eq!(
            harvested, want,
            "harvest TARGETS drifted from the detcore selections"
        );
    }

    /// One harvest fixture: a Cargo twin and a Buck twin as `--list`
    /// scripts, one selection recording the Cargo twin, and a manifest
    /// naming the Buck twin (plus any extra manifest-only names).
    fn harvest_fixture(
        cargo_cases: &[&str],
        buck_cases: &[&str],
        extra_manifest_names: &[&str],
    ) -> (PathBuf, PathBuf, Value, BTreeMap<String, SelectionRecord>) {
        fn listing_script(path: &Path, cases: &[&str]) {
            let mut body = "#!/bin/sh\n".to_string();
            for case in cases {
                body.push_str(&format!("printf '%s: test\\n' '{case}'\n"));
            }
            crate::exec_safe_fs::write_executable(path, body, 0o755).unwrap();
        }
        let root = std::env::temp_dir().join(format!(
            "harvest-cases-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let harvest_dir = root.join("target/validate/buck-harvest");
        fs::create_dir_all(&harvest_dir).unwrap();
        let generation = root.join("generation");
        fs::create_dir_all(&generation).unwrap();
        let cargo_bin = root.join("cargo-tests_misc");
        listing_script(&cargo_bin, cargo_cases);
        let buck_bin = harvest_dir.join("tests_misc");
        listing_script(&buck_bin, buck_cases);
        let metadata_path = generation.join("sel.json");
        fs::write(
            &metadata_path,
            serde_json::to_vec(&serde_json::json!({
                "rust-binaries": {"tests_misc-id": {"binary-path": cargo_bin.display().to_string()}}
            }))
            .unwrap(),
        )
        .unwrap();
        let mut files = vec![serde_json::json!({
            "name": "tests_misc",
            "harvested_to": "target/validate/buck-harvest/tests_misc",
            "sha256": "unused-by-apply-harvest",
        })];
        for name in extra_manifest_names {
            listing_script(&harvest_dir.join(name), &["orphan_case"]);
            files.push(serde_json::json!({
                "name": name,
                "harvested_to": format!("target/validate/buck-harvest/{name}"),
                "sha256": "unused-by-apply-harvest",
            }));
        }
        let manifest = serde_json::json!({"files": files});
        let selection = SelectionRecord {
            build_args: args("-p hermit-detcore-tests --test tests_misc"),
            metadata: file_identity(&metadata_path, false).unwrap(),
            binaries: vec![BinaryIdentity {
                binary_id: "tests_misc-id".into(),
                package_id: "hermit-detcore-tests".into(),
                binary_name: "tests_misc".into(),
                kind: "test".into(),
                build_platform: "target".into(),
                executable: file_identity(&cargo_bin, true).unwrap(),
            }],
            runtime_files: vec![],
        };
        let selections = BTreeMap::from([("sel".to_string(), selection)]);
        (root, generation, manifest, selections)
    }

    /// Violating cases for the harvest safety property: a Buck build that
    /// silently skips, adds, or renames tests must refuse in prepare, and
    /// a manifest entry no selection records must refuse instead of
    /// staying Cargo under a buck label. Each arm is bracketed by the
    /// identical-set control, which must substitute.
    #[test]
    fn apply_harvest_refuses_case_set_and_name_set_violations() {
        // Control: identical case sets substitute and repoint.
        let (root, generation, manifest, mut selections) =
            harvest_fixture(&["alpha", "beta"], &["alpha", "beta"], &[]);
        apply_harvest(&manifest, &root, &generation, &mut selections).unwrap();
        assert!(
            selections["sel"].binaries[0]
                .executable
                .path
                .ends_with("target/validate/buck-harvest/tests_misc"),
            "control did not substitute the Buck binary"
        );
        fs::remove_dir_all(&root).unwrap();

        // (a) Missing a test, (b) an extra test, (c) a renamed test,
        // (d) equal totals with different identities: all refuse with
        // the differing names in the message.
        for (label, buck_cases, expect) in [
            ("missing", &["alpha"][..], "cargo-only=[\"beta\"]"),
            (
                "extra",
                &["alpha", "beta", "gamma"][..],
                "buck-only=[\"gamma\"]",
            ),
            (
                "renamed",
                &["alpha", "renamed"][..],
                "cargo-only=[\"beta\"]",
            ),
            (
                "disjoint",
                &["xray", "yankee"][..],
                "buck-only=[\"xray\", \"yankee\"]",
            ),
        ] {
            let (root, generation, manifest, mut selections) =
                harvest_fixture(&["alpha", "beta"], buck_cases, &[]);
            let error = apply_harvest(&manifest, &root, &generation, &mut selections).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("buck case set for tests_misc differs"),
                "{label}: {error}"
            );
            assert!(error.to_string().contains(expect), "{label}: {error}");
            // The recorded identity still names the Cargo bytes: the
            // refusal happens before any repointing of this binary.
            assert!(
                selections["sel"].binaries[0]
                    .executable
                    .path
                    .ends_with("cargo-tests_misc"),
                "{label}: refusal left a substituted identity behind"
            );
            fs::remove_dir_all(&root).unwrap();
        }

        // Name-set: a manifest entry matching no selection binary
        // refuses even when the matched binary's cases are identical.
        let (root, generation, manifest, mut selections) =
            harvest_fixture(&["alpha", "beta"], &["alpha", "beta"], &["tests_time"]);
        let error = apply_harvest(&manifest, &root, &generation, &mut selections).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("buck harvest name set differs from selection binaries"),
            "{error}"
        );
        assert!(error.to_string().contains("tests_time"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn one_selection_is_its_own_union() {
        let only = selections(&["-p hermit-detcore --lib"]);
        assert_eq!(
            unified_selection(&only).unwrap(),
            args("-p hermit-detcore --lib")
        );
        let featured = selections(&["-p hermit-run --features liteinst --lib --bins"]);
        assert_eq!(
            unified_selection(&featured).unwrap(),
            args("-p hermit-run --features liteinst --lib --bins")
        );
    }

    #[test]
    fn several_selections_unify_to_the_workspace_with_qualified_features() {
        let several = selections(&[
            "-p hermit-run --features liteinst,kvm-native-test-support --lib --bins",
            "-p hermit-detcore-tests --test tests_misc",
            "-p hermit-run --features liteinst,kvm-execution-tests --lib --test cli",
            "--workspace --exclude hermit-run",
        ]);
        assert_eq!(
            unified_selection(&several).unwrap(),
            args(
                "--workspace --all-targets --features hermit-run/kvm-execution-tests,hermit-run/kvm-native-test-support,hermit-run/liteinst"
            )
        );
        let unfeatured = selections(&["-p a --lib", "-p b --test t"]);
        assert_eq!(
            unified_selection(&unfeatured).unwrap(),
            args("--workspace --all-targets")
        );
        let core = selections(&[
            "-p hermit-run --features kvm-native-test-support --lib --bins",
            "-p hermit-detcore-tests --test tests_misc",
        ]);
        assert_eq!(
            unified_selection(&core).unwrap(),
            args("--workspace --all-targets --features hermit-run/kvm-native-test-support")
        );
        let unrelated = selections(&[
            "-p another-package --features third-party-backends --lib",
            "-p hermit-run --lib --bins",
        ]);
        assert_eq!(
            unified_selection(&unrelated).unwrap(),
            args("--workspace --all-targets --features another-package/third-party-backends")
        );
    }

    #[test]
    fn only_validate_profile_profiles_unify_their_listing() {
        let several = selections(&[
            "-p hermit-detcore-tests --test tests_misc",
            "-p hermit-run --features liteinst --test hermit_modes",
        ]);
        for profile in ["full", "hosted-portable"] {
            let plan = listings(profile, &several).unwrap();
            assert_eq!(plan.len(), 1, "{profile}");
            assert_eq!(plan[0].0, unified_selection(&several).unwrap());
            assert_eq!(
                plan[0].0,
                args("--workspace --all-targets --features hermit-run/liteinst"),
                "{profile} must build the full installer with the CLI"
            );
            assert_eq!(plan[0].1.len(), 2);
        }
        // The dev-profile producers build far less than the workspace, so
        // each of their selections keeps a listing of its own.
        for profile in ["privileged", "super", "quick"] {
            let plan = listings(profile, &several).unwrap();
            assert_eq!(plan.len(), 2, "{profile}");
            for (listing, keys) in plan {
                assert_eq!(keys, [selection_key(&listing)]);
            }
            assert!(!unifies(profile));
        }
    }

    #[test]
    fn a_union_refuses_what_it_cannot_reproduce_exactly() {
        for refused in [
            "--workspace --features third-party-backends",
            "-p a -p b --features f",
            "-p a --features b/f",
            "-p a --release",
            "-p a --bin one",
            "-p a --all-features",
            "--lib",
            "-p a --workspace",
            "-p a --exclude b",
        ] {
            let pair = selections(&[refused, "-p z --lib"]);
            assert!(unified_selection(&pair).is_err(), "{refused} was unified");
        }
        assert!(unified_selection(&BTreeMap::new()).is_err());
    }

    /// Two members: `a` has a library, a tested and an untested binary and two
    /// integration tests; `b` has a library and an integration test named like
    /// one of `a`'s. The unified listing names every one of them.
    fn membership_fixture() -> (Value, Value) {
        let target = |name: &str, kind: &str, test: bool| serde_json::json!({"name": name, "kind": [kind], "test": test});
        let cargo = serde_json::json!({
            "workspace_members": ["id-a", "id-b", "id-pm"],
            "packages": [
                {"name": "a", "id": "id-a", "targets": [
                    target("a", "lib", true), target("tool", "bin", true),
                    target("guest", "bin", false), target("t1", "test", true),
                    target("t2", "test", true), target("build-script-build", "custom-build", false)
                ]},
                {"name": "b", "id": "id-b", "targets": [
                    target("b", "lib", true), target("t1", "test", true)
                ]},
                {"name": "pm", "id": "id-pm", "targets": [target("pm", "proc-macro", true)]},
                {"name": "dep", "id": "id-dep", "targets": [target("dep", "lib", true)]}
            ]
        });
        let binary = |id: &str, package: &str, name: &str, kind: &str| {
            (
                id.to_string(),
                serde_json::json!({"binary-id": id, "package-id": package,
                    "binary-name": name, "kind": kind, "build-platform": "target",
                    "binary-path": format!("/target/{id}")}),
            )
        };
        let binaries = [
            binary("a", "id-a", "a", "lib"),
            binary("a::bin/tool", "id-a", "tool", "bin"),
            binary("a::bin/guest", "id-a", "guest", "bin"),
            binary("a::t1", "id-a", "t1", "test"),
            binary("a::t2", "id-a", "t2", "test"),
            binary("b", "id-b", "b", "lib"),
            binary("b::t1", "id-b", "t1", "test"),
            binary("pm", "id-pm", "pm", "proc-macro"),
        ]
        .into_iter()
        .collect::<serde_json::Map<_, _>>();
        let unified = serde_json::json!({
            "rust-build-meta": {"target-directory": "/target",
                "non-test-binaries": {"id-a": [{"name": "tool", "path": "/target/tool"}],
                                      "id-b": [{"name": "bb", "path": "/target/bb"}]}},
            "rust-binaries": binaries
        });
        (unified, cargo)
    }

    fn members(unified: &Value, cargo: &Value, selection: &str) -> Result<Vec<String>, String> {
        let metadata = selection_metadata(unified, cargo, &args(selection))?;
        Ok(metadata["rust-binaries"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect())
    }

    #[test]
    fn selection_membership_follows_cargo_target_selection() {
        let (unified, cargo) = membership_fixture();
        let cases: &[(&str, &[&str])] = &[
            ("-p a --lib", &["a"]),
            ("-p pm --lib", &["pm"]),
            ("--workspace --exclude a --exclude b", &["pm"]),
            ("-p a --test t1", &["a::t1"]),
            ("-p a -p b --test t1", &["a::t1", "b::t1"]),
            ("-p a --bins", &["a::bin/guest", "a::bin/tool"]),
            ("-p a --lib --bins", &["a", "a::bin/guest", "a::bin/tool"]),
            // No target selector: every target whose manifest `test` flag is
            // set, so the untested guest binary is not a member.
            (
                "--workspace --exclude b --exclude pm",
                &["a", "a::bin/tool", "a::t1", "a::t2"],
            ),
            ("-p a --tests", &["a", "a::bin/tool", "a::t1", "a::t2"]),
            (
                "--workspace --all-targets --exclude pm",
                &[
                    "a",
                    "a::bin/guest",
                    "a::bin/tool",
                    "a::t1",
                    "a::t2",
                    "b",
                    "b::t1",
                ],
            ),
        ];
        for (selection, expected) in cases {
            assert_eq!(
                members(&unified, &cargo, selection).unwrap(),
                expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{selection}"
            );
        }
        let runtime = selection_metadata(&unified, &cargo, &args("-p a --lib")).unwrap();
        assert_eq!(
            runtime["rust-build-meta"]["non-test-binaries"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["id-a"]
        );
    }

    #[test]
    fn a_one_selection_listing_must_keep_every_executable_cargo_listed() {
        let (unified, cargo) = membership_fixture();
        let all = args("--workspace --all-targets");
        let kept = selection_metadata(&unified, &cargo, &all).unwrap();
        require_listing_kept(&all, &all, &unified, &kept).unwrap();
        // The matcher keeping less than Cargo listed is a disagreement.
        let lib = args("-p a --lib");
        let fewer = selection_metadata(&unified, &cargo, &lib).unwrap();
        let error = require_listing_kept(&lib, &lib, &unified, &fewer).unwrap_err();
        assert!(error.contains("drops executables Cargo listed"), "{error}");
        // A subset of a unified listing is expected and not checked here.
        require_listing_kept(&all, &lib, &unified, &fewer).unwrap();
    }

    #[test]
    fn selection_membership_refuses_an_empty_or_unknown_selection() {
        let (unified, cargo) = membership_fixture();
        for refused in [
            "-p a --test missing",
            "-p b --bins",
            "-p dep --lib",
            "-p nonexistent --lib",
        ] {
            assert!(
                members(&unified, &cargo, refused).is_err(),
                "{refused} was accepted"
            );
        }
    }

    struct Fixture {
        root: PathBuf,
        target: PathBuf,
        cargo: Value,
        metadata: Value,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "hermit-prepared-nextest-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let target = root.join("custom-target");
            fs::create_dir(&target).unwrap();
            let executable = target.join("fixture-test");
            crate::exec_safe_fs::write_executable(&executable, "#!/bin/sh\nexit 0\n", 0o755)
                .unwrap();
            let package = format!("path+file://{}#fixture@1.0.0", root.display());
            let cargo = serde_json::json!({"target_directory": target, "packages": [{
                "name": "fixture", "id": package, "source": null,
                "manifest_path": root.join("Cargo.toml"),
                "targets": [{"name": "fixture", "kind": ["lib"]}]
            }]});
            let metadata = serde_json::json!({"rust-build-meta": {
                "target-directory": target, "non-test-binaries": {}
            }, "rust-binaries": {"fixture": {
                "binary-id": "fixture", "package-id": package, "binary-name": "fixture",
                "kind": "lib", "build-platform": "target", "binary-path": executable
            }}});
            Self {
                root,
                target,
                cargo,
                metadata,
            }
        }
        fn selection(&self) -> (PreparedRecord, Vec<String>) {
            let path = self.root.join("nextest.json");
            fs::write(&path, serde_json::to_vec(&self.metadata).unwrap()).unwrap();
            let (binaries, runtime_files) =
                metadata_binaries(&self.metadata, &self.cargo, &self.target).unwrap();
            let args = vec!["-p".into(), "fixture".into(), "--lib".into()];
            let selected = SelectionRecord {
                build_args: args.clone(),
                metadata: file_identity(&path, false).unwrap(),
                binaries,
                runtime_files,
            };
            let cargo = self.root.join("cargo.json");
            fs::write(&cargo, serde_json::to_vec(&self.cargo).unwrap()).unwrap();
            let cpu_wrapper = self.cpu_wrapper();
            (
                PreparedRecord {
                    schema: RECORD_SCHEMA,
                    project: None,
                    repository: self.root.clone(),
                    target: self.target.clone(),
                    sources: BTreeMap::new(),
                    source_parts: BTreeMap::new(),
                    rustc: String::new(),
                    cargo_config: BTreeMap::new(),
                    build_environment: BTreeMap::new(),
                    cargo_metadata: file_identity(&cargo, false).unwrap(),
                    selections: BTreeMap::from([(selection_key(&args), selected)]),
                    guests: vec![],
                    lit_guests: vec![],
                    record_workloads: None,
                    cpu_wrapper,
                    prepared_for: "fixture".into(),
                    cargo_profile: "dev".into(),
                    build_mode: "cargo".into(),
                    feature_set: String::new(),
                },
                args,
            )
        }

        fn cpu_wrapper(&self) -> CpuWrapperRecord {
            let executable = self.target.join(CPU_WRAPPER_TARGET);
            crate::exec_safe_fs::write_executable(&executable, "#!/bin/sh\nexit 0\n", 0o755)
                .unwrap();
            let metadata = self.root.join("cpu-wrapper.jsonl");
            fs::write(
                &metadata,
                serde_json::to_vec(&serde_json::json!({
                    "reason": "compiler-artifact", "package_id": "wrapper-package",
                    "target": {"name": CPU_WRAPPER_TARGET, "kind": ["bin"]},
                    "profile": {"test": false}, "executable": executable,
                }))
                .unwrap(),
            )
            .unwrap();
            CpuWrapperRecord {
                metadata: file_identity(&metadata, false).unwrap(),
                executable: file_identity(&executable, true).unwrap(),
            }
        }

        fn wrapper_cargo(&self) -> Value {
            let mut cargo = self.cargo.clone();
            cargo["packages"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "name": CPU_WRAPPER_PACKAGE, "id": "wrapper-package",
                    "targets": [{"name": CPU_WRAPPER_TARGET, "kind": ["bin"]}],
                }));
            cargo
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).into()).collect()
    }

    fn record_fixture(fixture: &Fixture) -> (PreparedRecord, Value) {
        let (mut record, _) = fixture.selection();
        record.selections.values_mut().next().unwrap().build_args =
            argv(&["-p", "hermit-run", "--test", "record_replay"]);
        record.build_environment.insert(
            "CARGO_TARGET_DIR".into(),
            fixture.target.to_str().unwrap().into(),
        );
        let directory = fixture
            .target
            .join("ci/nextest-binaries")
            .join(fixture.root.file_name().unwrap())
            .join("record-workloads");
        fs::create_dir_all(directory.parent().unwrap()).unwrap();
        fs::create_dir(&directory).unwrap();
        let mut targets = Vec::new();
        let mut events = Vec::new();
        let mut workloads = Vec::new();
        for name in record_workloads::names() {
            let source = fixture.root.join(record_workloads::source(name).unwrap());
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, "source witness\n").unwrap();
            let path = directory.join(name);
            crate::exec_safe_fs::write_executable(&path, "#!/bin/sh\nexit 0\n", 0o755).unwrap();
            let cargo_origin = if let Some((_, target, _)) = record_workloads::RUST_SOURCES
                .into_iter()
                .find(|(alias, _, _)| *alias == name)
            {
                let origin = fixture.target.join(target);
                crate::exec_safe_fs::copy(&path, &origin).unwrap();
                let target =
                    serde_json::json!({"name": target, "kind": ["bin"], "src_path": source});
                targets.push(target.clone());
                events.push(serde_json::json!({"reason":"compiler-artifact", "package_id":"record-package", "target":target, "profile":{"test":false}, "executable":origin}));
                Some(file_identity(&origin, true).unwrap())
            } else {
                None
            };
            workloads.push(RecordWorkload {
                name: name.into(),
                source: file_identity(&source, false).unwrap(),
                executable: file_identity(&path, true).unwrap(),
                cargo_origin,
            });
        }
        events.push(serde_json::json!({"reason":"build-finished", "success":true}));
        let events_path = fixture.root.join("guests.jsonl");
        fs::write(
            &events_path,
            events
                .iter()
                .map(|event| format!("{event}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let mut cargo = fixture.cargo.clone();
        cargo["packages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name":record_workloads::PACKAGE, "id":"record-package", "source":null,
                "manifest_path":fixture.root.join("tests/Cargo.toml"), "targets":targets,
            }));
        record.record_workloads = Some(RecordWorkloads {
            cargo_events: file_identity(&events_path, false).unwrap(),
            compiler: file_identity(&record_workloads::c_compiler().unwrap(), true).unwrap(),
            c_flags: record_workloads::C_FLAGS.map(String::from).into(),
            workloads,
        });
        (record, cargo)
    }

    #[test]
    fn record_workload_verified_producer_envelope_reaches_the_complete_consumer() {
        assert_eq!(
            record_workloads::names().collect::<BTreeSet<_>>().len(),
            record_workloads::WORKLOAD_COUNT,
            "catalog workload names must be unique"
        );
        let fixture = Fixture::new();
        let (record, cargo) = record_fixture(&fixture);
        let raw = verify_record_workloads(&record, &cargo).unwrap().unwrap();
        let population = record_workloads::consume_prepared(true, Some(&raw))
            .unwrap()
            .unwrap();
        // The catalog in ci/record-replay-workloads.rs owns the population,
        // so derive its size from the catalog rather than typing it again
        // here: a hand-typed copy turns this test red whenever a change adds
        // a workload properly. This test alone can't catch a catalog loss,
        // since consume_prepared builds its population from names(). The
        // refusals in prepared_envelope and consume_prepared catch losses
        // in transit, the record/replay cases catch catalog losses by taking
        // each name literally, and the witnesses below pin the names no
        // running case covers.
        assert_eq!(population.len(), record_workloads::WORKLOAD_COUNT);
        assert!(
            population
                .iter()
                .any(|workload| workload.name == "c_record_replay_shared_mappings"),
            "the shared-mapping workload must reach the prepared consumer"
        );
        assert!(
            population
                .iter()
                .any(|workload| workload.name == "c_record_replay_thread_reopen_flock"),
            "the thread-reopen flock workload must reach the prepared consumer"
        );
        assert_eq!(
            record_workloads::source("c_record_replay_thread_reopen_flock"),
            Some("tests/c/record_replay_thread_reopen_flock.c")
        );
        assert!(
            population
                .iter()
                .any(|workload| workload.name == "c_record_replay_choice_tape_blocking"),
            "the choice-tape blocking workload must reach the prepared consumer"
        );
        assert_eq!(
            record_workloads::source("c_record_replay_choice_tape_blocking"),
            Some("tests/c/record_replay_choice_tape_blocking.c")
        );
        // Its only record/replay case is ignored, so nothing else in the
        // exported tree would notice this workload leaving the catalog.
        assert!(
            population
                .iter()
                .any(|workload| workload.name == "rustbin_futex_and_print"),
            "the futex-and-print workload must reach the prepared consumer"
        );
        assert_eq!(
            record_workloads::source("rustbin_futex_and_print"),
            Some("tests/rust/futex_and_print.rs")
        );
        assert_eq!(
            population.iter().map(|w| w.name).collect::<BTreeSet<_>>(),
            record_workloads::names().collect()
        );
        assert_eq!(
            population
                .iter()
                .find(|w| w.name == "rs_clock_gettime")
                .unwrap()
                .path,
            fixture
                .target
                .join("ci/nextest-binaries")
                .join(fixture.root.file_name().unwrap())
                .join("record-workloads/rs_clock_gettime")
        );
        assert!(!fixture.root.join("record-workloads").exists());
        for cargo_target in [None, Some("")] {
            assert_eq!(
                record_workload_directory(&fixture.root, &fixture.target, cargo_target).unwrap(),
                fixture.root.join("record-workloads")
            );
        }
        assert!(record.guests.is_empty());
        assert_eq!(cargo_guests::CARGO_GUEST_BINARIES.len(), 21);
    }

    #[test]
    fn record_workload_selection_and_population_are_required_without_defaults() {
        let fixture = Fixture::new();
        let (record, cargo) = record_fixture(&fixture);
        let mut missing = record.clone();
        missing.record_workloads = None;
        assert!(
            verify_record_workloads(&missing, &cargo)
                .unwrap_err()
                .contains("no prepared")
        );
        let mut unselected = record.clone();
        unselected.selections.clear();
        assert!(
            verify_record_workloads(&unselected, &cargo)
                .unwrap_err()
                .contains("without record_replay")
        );
        for duplicate in [false, true] {
            let mut changed = record.clone();
            let workloads = &mut changed.record_workloads.as_mut().unwrap().workloads;
            if duplicate {
                workloads.push(workloads[0].clone());
            } else {
                workloads.pop();
            }
            assert!(verify_record_workloads(&changed, &cargo).is_err());
        }
        let mut old_schema = record.clone();
        old_schema.schema = 2;
        old_schema.target = old_schema.target.canonicalize().unwrap();
        let unlocked = LockedArtifacts::open(&fixture.root, false, DEFAULT_COHORT).unwrap();
        assert!(
            verify_record(&fixture.root, &old_schema, &unlocked, None)
                .unwrap_err()
                .contains("checked without holding its Cargo target lock")
        );
        drop(unlocked);
        // A project record also needs its tool owner's target lock held.
        let owner_target = fixture.root.join("owner-target");
        fs::create_dir_all(&owner_target).unwrap();
        let owner_target = owner_target.canonicalize().unwrap();
        let (core, project) = published_core(&owner_target);
        let owner = ToolOwner::open(Some(project)).unwrap().unwrap();
        let mut held = LockedArtifacts::open(&fixture.root, false, DEFAULT_COHORT).unwrap();
        held.lock_targets(&old_schema.target, None).unwrap();
        let unheld_owner =
            verify_record(&fixture.root, &old_schema, &held, Some(&owner)).unwrap_err();
        assert!(
            unheld_owner.contains(&format!(
                "checked without holding its Cargo target lock {}",
                owner_target.display()
            )),
            "{unheld_owner}"
        );
        assert!(
            verify_record(&fixture.root, &old_schema, &held, None)
                .unwrap_err()
                .contains("schema")
        );
        drop(held);
        drop(owner);
        fs::remove_dir_all(&core.root).unwrap();
    }

    #[test]
    fn record_workload_refuses_recipe_source_origin_and_retained_artifact_changes() {
        let fixture = Fixture::new();
        let (record, cargo) = record_fixture(&fixture);
        let mut changed = record.clone();
        changed.record_workloads.as_mut().unwrap().c_flags[0] = "-O2".into();
        assert!(verify_record_workloads(&changed, &cargo).is_err());
        let mut changed = record.clone();
        changed.record_workloads.as_mut().unwrap().compiler.sha256 = "wrong".into();
        assert!(verify_record_workloads(&changed, &cargo).is_err());
        let mut changed = record.clone();
        changed.record_workloads.as_mut().unwrap().workloads[0]
            .source
            .path = fixture.root.join("wrong.c");
        assert!(verify_record_workloads(&changed, &cargo).is_err());
        let mut changed = record.clone();
        changed.record_workloads.as_mut().unwrap().workloads[0]
            .executable
            .path = fixture.target.join("outside-generation");
        assert!(verify_record_workloads(&changed, &cargo).is_err());
        let mut changed = record.clone();
        let workload = &mut changed.record_workloads.as_mut().unwrap().workloads[0];
        workload.executable.path = fixture.root.join("record-workloads").join(&workload.name);
        assert!(
            verify_record_workloads(&changed, &cargo)
                .unwrap_err()
                .contains("retained path differs")
        );
        let mut changed = record.clone();
        changed
            .record_workloads
            .as_mut()
            .unwrap()
            .workloads
            .iter_mut()
            .find(|w| w.cargo_origin.is_some())
            .unwrap()
            .cargo_origin = None;
        assert!(verify_record_workloads(&changed, &cargo).is_err());
        let original = &record.record_workloads.as_ref().unwrap().workloads[0].executable;
        fs::write(&original.path, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(
            verify_record_workloads(&record, &cargo)
                .unwrap_err()
                .contains("changed")
        );
    }

    #[test]
    fn record_workload_generation_lock_remains_held_until_consumer_returns() {
        let fixture = Fixture::new();
        let consumer = LockedArtifacts::open(&fixture.root, false, DEFAULT_COHORT).unwrap();
        let competing = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(consumer.root.join("lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(competing.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EWOULDBLOCK)
        );
        let root = fixture.root.clone();
        let (starting_tx, starting_rx) = std::sync::mpsc::channel();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            starting_tx.send(()).unwrap();
            let _lock = LockedArtifacts::open(&root, true, DEFAULT_COHORT).unwrap();
            locked_tx.send(()).unwrap();
        });
        starting_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(matches!(
            locked_rx.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(consumer);
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        producer.join().unwrap();
    }

    #[test]
    fn nextest_runtime_profile_and_literal_filter_arguments_are_preserved() {
        let parsed = split_arguments(&argv(&[
            "--profile",
            "ci",
            "-p",
            "hermit-run",
            "--features",
            "third-party-backends",
            "--test",
            "cli",
            "-j",
            "1",
            "-E",
            "test(/a b/)",
            "--",
            "--ignored",
            "--test",
            "literal;$(false)",
        ]))
        .unwrap();
        assert_eq!(
            parsed.build,
            argv(&[
                "-p",
                "hermit-run",
                "--features",
                "third-party-backends",
                "--test",
                "cli"
            ])
        );
        assert_eq!(
            parsed.runtime,
            argv(&[
                "--profile",
                "ci",
                "-j",
                "1",
                "-E",
                "test(/a b/)",
                "--",
                "--ignored",
                "--test",
                "literal;$(false)"
            ])
        );
        assert!(split_arguments(&argv(&["--cargo-profile", "ci"])).is_err());
        assert!(split_arguments(&argv(&["--release"])).is_err());
    }

    #[test]
    fn prepared_cpu_wrapper_requires_exact_normal_package_target_and_unique_artifact() {
        let f = Fixture::new();
        let wrapper = f.cpu_wrapper();
        let cargo = f.wrapper_cargo();
        let events = fs::read_to_string(&wrapper.metadata.path).unwrap();
        assert_eq!(
            cpu_wrapper_artifact(&events, &cargo, &f.target).unwrap(),
            wrapper.executable
        );
        for (field, value) in [
            ("package_id", serde_json::json!("another-package")),
            (
                "target",
                serde_json::json!({"name": CPU_WRAPPER_TARGET, "kind": ["test"]}),
            ),
            ("profile", serde_json::json!({"test": true})),
            ("executable", Value::Null),
        ] {
            let mut event: Value = serde_json::from_str(&events).unwrap();
            event[field] = value;
            assert!(
                cpu_wrapper_artifact(&event.to_string(), &cargo, &f.target).is_err(),
                "accepted {field}"
            );
        }
        for bad in [
            String::new(),
            "not JSON".into(),
            format!("{events}\n{events}\n"),
        ] {
            assert!(cpu_wrapper_artifact(&bad, &cargo, &f.target).is_err());
        }
        // An all-targets build also reports the bin's own unit-test build
        // under the target name; the normal executable is still the one taken.
        let mut unit_test: Value = serde_json::from_str(&events).unwrap();
        unit_test["profile"] = serde_json::json!({"test": true});
        unit_test["executable"] = serde_json::json!(f.target.join("deps/nextest_cpu_wrapper-0123"));
        for listing in [
            format!("{unit_test}\n{events}\n"),
            format!("{events}\n{unit_test}\n"),
        ] {
            assert_eq!(
                cpu_wrapper_artifact(&listing, &cargo, &f.target).unwrap(),
                wrapper.executable
            );
        }
        assert!(cpu_wrapper_artifact(&unit_test.to_string(), &cargo, &f.target).is_err());
        let mut ambiguous = cargo.clone();
        ambiguous["packages"]
            .as_array_mut()
            .unwrap()
            .push(cargo["packages"][1].clone());
        assert!(cpu_wrapper_artifact(&events, &ambiguous, &f.target).is_err());
        assert!(cpu_wrapper_artifact(&events, &cargo, &f.root.join("other-target")).is_err());
    }

    #[test]
    fn prepared_cpu_wrapper_refuses_missing_stale_and_nonexecutable_bytes_without_rebuilding() {
        for mode in ["metadata", "binary", "changed", "mode"] {
            let f = Fixture::new();
            let (record, _) = f.selection();
            let cargo = f.wrapper_cargo();
            assert!(verify_cpu_wrapper(&record, &cargo, None).is_ok());
            match mode {
                "metadata" => fs::remove_file(&record.cpu_wrapper.metadata.path).unwrap(),
                "binary" => fs::remove_file(&record.cpu_wrapper.executable.path).unwrap(),
                "changed" => {
                    fs::write(&record.cpu_wrapper.executable.path, "#!/bin/sh\nexit 23\n").unwrap()
                }
                "mode" => fs::set_permissions(
                    &record.cpu_wrapper.executable.path,
                    fs::Permissions::from_mode(0o644),
                )
                .unwrap(),
                _ => unreachable!(),
            }
            assert!(
                verify_cpu_wrapper(&record, &cargo, None).is_err(),
                "accepted {mode}"
            );
        }
    }

    #[test]
    fn prepared_cpu_wrapper_cannot_be_omitted_from_a_record() {
        let f = Fixture::new();
        let (record, _) = f.selection();
        let mut value = serde_json::to_value(record).unwrap();
        value.as_object_mut().unwrap().remove("cpu_wrapper");
        assert!(serde_json::from_value::<PreparedRecord>(value).is_err());
    }

    #[test]
    fn unknown_or_incomplete_build_options_cannot_fall_through_to_runtime() {
        for args in [
            vec!["--features"],
            vec!["--features", "--lib"],
            vec!["--test="],
            vec!["--future-build-setting"],
            vec!["--config", "build.target='other'"],
            vec!["--manifest-path=other/Cargo.toml"],
            vec!["--target-dir", "/other"],
        ] {
            assert!(split_arguments(&argv(&args)).is_err(), "accepted {args:?}");
        }
        assert_eq!(
            split_arguments(&argv(&["--target=x86_64-unknown-linux-gnu", "--lib"]))
                .unwrap()
                .build,
            argv(&["--target", "x86_64-unknown-linux-gnu", "--lib"])
        );
    }

    #[test]
    fn prepared_executable_bytes_are_checked_even_at_the_same_path() {
        let f = Fixture::new();
        let (record, args) = f.selection();
        assert!(verify_selection(&record, &f.cargo, &args).is_ok());
        fs::write(f.target.join("fixture-test"), "#!/bin/sh\nexit 1\n").unwrap();
        assert!(
            verify_selection(&record, &f.cargo, &args)
                .unwrap_err()
                .contains("changed")
        );
    }

    #[test]
    fn missing_metadata_missing_binary_and_wrong_target_all_refuse() {
        for mode in ["metadata", "binary", "target"] {
            let f = Fixture::new();
            let (mut record, args) = f.selection();
            match mode {
                "metadata" => {
                    fs::remove_file(&record.selections[&selection_key(&args)].metadata.path)
                        .unwrap()
                }
                "binary" => fs::remove_file(f.target.join("fixture-test")).unwrap(),
                "target" => record.target = f.root.join("unrelated-target"),
                _ => unreachable!(),
            }
            assert!(
                verify_selection(&record, &f.cargo, &args).is_err(),
                "accepted {mode}"
            );
        }
    }

    #[test]
    fn metadata_cannot_substitute_another_package_or_executable_identity() {
        let f = Fixture::new();
        for field in ["package-id", "binary-id", "binary-name", "kind"] {
            let mut metadata = f.metadata.clone();
            metadata["rust-binaries"]["fixture"][field] = "other".into();
            assert!(
                metadata_binaries(&metadata, &f.cargo, &f.target).is_err(),
                "accepted changed {field}"
            );
        }
        let mut metadata = f.metadata.clone();
        metadata["rust-binaries"]["other"] = metadata["rust-binaries"]["fixture"].clone();
        metadata["rust-binaries"]["other"]["binary-id"] = "other".into();
        assert!(
            metadata_binaries(&metadata, &f.cargo, &f.target)
                .unwrap_err()
                .contains("ambiguous executables")
        );
    }

    #[test]
    fn library_crate_types_preserve_the_exact_package_and_target_identity() {
        let mut fixture = Fixture::new();
        // Cargo reports this real detcore-dbt shape as cdylib+rlib; Nextest
        // correctly describes its test harness as a library test executable.
        fixture.cargo["packages"][0]["targets"][0]["kind"] = serde_json::json!(["cdylib", "rlib"]);
        assert!(metadata_binaries(&fixture.metadata, &fixture.cargo, &fixture.target).is_ok());
        fixture.cargo["packages"][0]["targets"][0]["name"] = "another_library".into();
        assert!(metadata_binaries(&fixture.metadata, &fixture.cargo, &fixture.target).is_err());
        fixture.cargo["packages"][0]["targets"][0]["name"] = "fixture".into();
        fixture.cargo["packages"][0]["targets"][0]["kind"] = serde_json::json!(["custom-build"]);
        assert!(metadata_binaries(&fixture.metadata, &fixture.cargo, &fixture.target).is_err());
    }

    #[test]
    fn a_second_build_selection_must_have_its_own_record() {
        let f = Fixture::new();
        let (mut record, args) = f.selection();
        let other = argv(&["-p", "fixture", "--lib", "--all-features"]);
        assert!(verify_selection(&record, &f.cargo, &other).is_err());
        let mut selected = record.selections[&selection_key(&args)].clone();
        selected.build_args = other.clone();
        record.selections.insert(selection_key(&other), selected);
        assert!(verify_selection(&record, &f.cargo, &args).is_ok());
        assert!(verify_selection(&record, &f.cargo, &other).is_ok());
        record
            .selections
            .get_mut(&selection_key(&other))
            .unwrap()
            .build_args = args;
        assert!(verify_selection(&record, &f.cargo, &other).is_err());
    }

    #[test]
    fn symlink_or_nonexecutable_artifacts_are_refused() {
        let f = Fixture::new();
        let binary = f.target.join("fixture-test");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(metadata_binaries(&f.metadata, &f.cargo, &f.target).is_err());
        fs::rename(&binary, f.target.join("real-test")).unwrap();
        std::os::unix::fs::symlink(f.target.join("real-test"), &binary).unwrap();
        assert!(metadata_binaries(&f.metadata, &f.cargo, &f.target).is_err());
    }

    #[test]
    fn project_descriptor_binds_root_tracked_graph_and_original_tool_record() {
        let f = Fixture::new();
        let tools = Fixture::new();
        fs::write(f.root.join("graph.json"), "{\"steps\":[]}").unwrap();
        git_bytes(&f.root, &["init", "-q"]).unwrap();
        git_bytes(&f.root, &["add", "graph.json"]).unwrap();
        let preparation = tools.root.join("target/ci/nextest-binaries/current.json");
        fs::create_dir_all(preparation.parent().unwrap()).unwrap();
        fs::write(&preparation, "original fixture record").unwrap();
        let path = f.root.join("project.json");
        let mut descriptor = serde_json::json!({"schema":1,"repository":f.root,"graph":f.root.join("graph.json"),"tools_root":tools.root,"shared_package":"fixture"});
        fs::write(&path, serde_json::to_vec(&descriptor).unwrap()).unwrap();
        let actual = project_at(&f.root, &path).unwrap();
        assert_eq!(actual.graph.path, f.root.join("graph.json"));
        fs::write(&preparation, "changed fixture record").unwrap();
        assert!(ToolOwner::open(Some(actual.clone())).is_err());
        descriptor["repository"] = serde_json::json!(tools.root);
        fs::write(&path, serde_json::to_vec(&descriptor).unwrap()).unwrap();
        assert!(project_at(&f.root, &path).is_err());
        descriptor["repository"] = serde_json::json!(f.root);
        fs::write(f.root.join("untracked.json"), "{}").unwrap();
        descriptor["graph"] = serde_json::json!(f.root.join("untracked.json"));
        fs::write(&path, serde_json::to_vec(&descriptor).unwrap()).unwrap();
        assert!(project_at(&f.root, &path).is_err());
    }

    #[test]
    fn project_binding_never_makes_unrecorded_build_options_or_a_missing_core_package_valid() {
        for option in [
            "--manifest-path",
            "--target-dir",
            "--release",
            "--cargo-profile",
        ] {
            assert!(split_arguments(&argv(&[option, "/different-project"])).is_err());
        }
        let f = Fixture::new();
        let identity = file_identity(&f.root.join("cargo.json"), false);
        assert!(identity.is_err());
        let (record, _) = f.selection();
        let project = PreparedProject {
            descriptor: record.cargo_metadata.clone(),
            graph: record.cargo_metadata.clone(),
            tools_root: f.root.clone(),
            core_preparation: record.cargo_metadata.clone(),
            shared_package: "unprovided-core-owner".into(),
        };
        assert!(same_core_package(&project, &f.cargo, &f.cargo).is_err());
        assert!(ToolOwner::open(Some(project.clone())).is_err());
        let mut graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let mut step = graph
            .steps
            .iter()
            .find(|step| step.env.contains_key(SELECTION_ENV))
            .unwrap()
            .clone();
        step.deps.clear();
        step.labels = vec!["full".into()];
        let owner = Path::new("/extension/ci/project.json");
        step.env
            .insert(PROJECT_ENV.into(), owner.to_str().unwrap().into());
        graph.steps = vec![step];
        assert!(config_selections(&graph, "full").is_err());
        assert!(config_selections_for_project(&graph, "full", Some(owner), DEFAULT_COHORT).is_ok());
        assert!(
            config_selections_for_project(
                &graph,
                "full",
                Some(Path::new("/different/project.json")),
                DEFAULT_COHORT
            )
            .is_err()
        );
        graph.steps[0].env.remove(REQUIRED_ENV);
        assert!(
            config_selections_for_project(&graph, "full", Some(owner), DEFAULT_COHORT).is_err()
        );
        graph.steps[0]
            .env
            .insert(PROJECT_ENV.into(), "relative/project.json".into());
        assert!(
            config_selections_for_project(&graph, "full", Some(owner), DEFAULT_COHORT).is_err()
        );
    }

    #[test]
    fn changed_tracked_and_untracked_sources_change_the_identity() {
        let f = Fixture::new();
        fs::write(f.root.join(".gitignore"), "custom-target/\n").unwrap();
        fs::write(f.root.join("Cargo.toml"), "[package]\nname='fixture'\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "Cargo.toml", ".gitignore"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            git_bytes(&f.root, &args).unwrap();
        }
        let before = sources(&f.cargo, &f.root).unwrap();
        fs::write(f.root.join("Cargo.toml"), "[package]\nname='changed'\n").unwrap();
        assert_ne!(sources(&f.cargo, &f.root).unwrap(), before);
        git_bytes(&f.root, &["checkout", "--", "Cargo.toml"]).unwrap();
        assert_eq!(sources(&f.cargo, &f.root).unwrap(), before);
        fs::write(f.root.join("new-build-input"), "changed").unwrap();
        assert_ne!(sources(&f.cargo, &f.root).unwrap(), before);
        fs::remove_file(f.root.join("new-build-input")).unwrap();
        assert_eq!(sources(&f.cargo, &f.root).unwrap(), before);
        // Hermit's build script embeds HEAD even when an empty commit leaves
        // the complete source tree unchanged.
        git_bytes(
            &f.root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "same tree, different build identity",
            ],
        )
        .unwrap();
        assert_ne!(sources(&f.cargo, &f.root).unwrap(), before);
    }

    /// The race from dh-0pw53: a root mutated between the record and
    /// its verification must be named, with the differing part, so the
    /// writer can be found from the refusal alone. Without the parts
    /// in the record this detail cannot be produced.
    #[test]
    fn stale_source_detail_names_the_root_and_the_part() {
        let root = PathBuf::from("/fixture/root");
        let part = |head: &str, diff: &str, untracked: Vec<(String, String, u32)>| SourcePart {
            head: head.into(),
            tree: "tree".into(),
            diff_sha256: diff.into(),
            untracked,
        };
        let base = part("aaaa1111", "diff", vec![]);
        let record = PreparedRecord {
            schema: RECORD_SCHEMA,
            project: None,
            repository: root.clone(),
            target: root.clone(),
            sources: BTreeMap::from([(root.clone(), "identity".into())]),
            source_parts: BTreeMap::from([(root.clone(), base.clone())]),
            rustc: String::new(),
            cargo_config: BTreeMap::new(),
            build_environment: BTreeMap::new(),
            cargo_metadata: FileIdentity {
                path: root.join("cargo.json"),
                size: 0,
                mode: 0,
                sha256: String::new(),
            },
            selections: BTreeMap::new(),
            guests: vec![],
            lit_guests: vec![],
            record_workloads: None,
            cpu_wrapper: CpuWrapperRecord {
                metadata: FileIdentity {
                    path: root.join("wrapper.json"),
                    size: 0,
                    mode: 0,
                    sha256: String::new(),
                },
                executable: FileIdentity {
                    path: root.join("wrapper"),
                    size: 0,
                    mode: 0,
                    sha256: String::new(),
                },
            },
            prepared_for: "fixture".into(),
            cargo_profile: "dev".into(),
            build_mode: "cargo".into(),
            feature_set: String::new(),
        };
        let current = BTreeMap::from([(root.clone(), "changed".to_string())]);
        let detail = |after: SourcePart| {
            stale_source_detail(&record, &current, &BTreeMap::from([(root.clone(), after)]))
        };
        assert!(
            detail(part("bbbb2222", "diff", vec![])).contains("HEAD moved"),
            "HEAD change not named"
        );
        assert!(
            detail(part("aaaa1111", "other", vec![])).contains("tracked diff changed"),
            "diff change not named"
        );
        let added = detail(part(
            "aaaa1111",
            "diff",
            vec![(".hermit-verify-summary-x".into(), "sha".into(), 0o644)],
        ));
        assert!(
            added.contains("/fixture/root")
                && added.contains("untracked file .hermit-verify-summary-x was added"),
            "untracked addition not named: {added}"
        );
        let removed = stale_source_detail(
            &PreparedRecord {
                source_parts: BTreeMap::from([(
                    root.clone(),
                    part(
                        "aaaa1111",
                        "diff",
                        vec![("gone".into(), "sha".into(), 0o644)],
                    ),
                )]),
                ..record.clone()
            },
            &current,
            &BTreeMap::from([(root.clone(), base)]),
        );
        assert!(
            removed.contains("untracked file gone was removed"),
            "untracked removal not named: {removed}"
        );
    }

    /// The v7 shape behind dh-j8eb7: a test in a sibling node creates an
    /// untracked directory inside the source root and removes it again
    /// (property_snapshot's hermit-test-relative-copies-<pid>/). If the
    /// identity and the parts of one verification come from two different
    /// snapshots of that root, the refusal degrades to a bare "source
    /// identity changed at <root>" naming neither part nor path, even
    /// though the landed detail code could have named the file. Every
    /// mismatch observed while the directory churns must name it.
    #[test]
    fn stale_detail_names_a_created_then_removed_untracked_directory() {
        let f = Fixture::new();
        fs::write(f.root.join(".gitignore"), "custom-target/\n").unwrap();
        fs::write(f.root.join("Cargo.toml"), "[package]\nname='fixture'\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "Cargo.toml", ".gitignore"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            git_bytes(&f.root, &args).unwrap();
        }
        let (mut record, _) = f.selection();
        let transient = f.root.join("hermit-test-relative-copies-1762");
        let transient_file = "hermit-test-relative-copies-1762/u:object_r:test_prop:s0";
        fs::create_dir(&transient).unwrap();
        fs::write(transient.join("u:object_r:test_prop:s0"), "snapshot").unwrap();
        let (before_sources, before_parts) = sources_and_parts(&f.cargo, &f.root).unwrap();
        assert!(
            before_parts[&f.root]
                .untracked
                .iter()
                .any(|(name, _, _)| name == transient_file),
            "fixture snapshot missed the transient file: {:?}",
            before_parts[&f.root].untracked
        );
        record.sources = before_sources;
        record.source_parts = before_parts;
        fs::remove_dir_all(&transient).unwrap();
        let (current_sources, current_parts) = sources_and_parts(&f.cargo, &f.root).unwrap();
        assert_ne!(record.sources, current_sources);
        let removed = stale_source_detail(&record, &current_sources, &current_parts);
        assert!(
            removed.contains(&f.root.display().to_string())
                && removed.contains(&format!("untracked file {transient_file} was removed")),
            "created-then-removed directory not named: {removed}"
        );
        // Churn the directory while snapshots are taken: any pair whose
        // identity disagrees with the record must still name the file,
        // never degrade to the bare root-only refusal.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn_root = f.root.clone();
        let churn_stop = stop.clone();
        let churn = std::thread::spawn(move || {
            let dir = churn_root.join("hermit-test-relative-copies-1762");
            while !churn_stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = fs::create_dir(&dir);
                let _ = fs::write(dir.join("u:object_r:test_prop:s0"), "snapshot");
                std::thread::sleep(std::time::Duration::from_millis(250));
                let _ = fs::remove_dir_all(&dir);
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        });
        let mut mismatches = 0;
        for _ in 0..160 {
            let Ok((sources, parts)) = sources_and_parts(&f.cargo, &f.root) else {
                continue;
            };
            if sources == record.sources {
                continue;
            }
            mismatches += 1;
            let detail = stale_source_detail(&record, &sources, &parts);
            assert!(
                detail.contains(&format!("untracked file {transient_file}")),
                "churned snapshot degraded to a bare refusal: {detail}"
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        churn.join().unwrap();
        assert!(mismatches > 0, "churn never changed a snapshot identity");
    }

    /// A disposable run summary must not move source identity, and a stray one
    /// still must.
    ///
    /// Validate run 1819 on hermit main ba3bfc9767 failed 26 nodes, 20 of them
    /// because `hermit run` wrote `.hermit-verify-summary-*` into the checkout
    /// root. This enumeration counts untracked, non-ignored files, so creating
    /// and dropping one during a run changed the identity under the prepared
    /// executables: 13 nodes refused "prepared executables are stale: source
    /// identity changed" and 6 more could not read a path that had vanished
    /// between enumeration and hashing. None of them ran a single test.
    ///
    /// The repair moves those summaries into `ignored/`, whose .gitignore entry
    /// already says everything under it "is disposable and must not taint
    /// source provenance". The SECOND HALF OF THIS TEST IS THE POINT: the fix
    /// must not be an exemption for the name. `scripts/validate.rs`
    /// checkout_attribution_bracket exists because run 1573 leaked these same
    /// files and its stated property is "No pathname is excused" -- so a stray
    /// summary anywhere the scanner still looks has to keep changing the
    /// identity, exactly as any other untracked file does.
    #[test]
    fn a_disposable_run_summary_is_not_source_but_a_stray_one_still_is() {
        let f = Fixture::new();
        fs::write(f.root.join(".gitignore"), "ignored/\n").unwrap();
        fs::write(f.root.join("Cargo.toml"), "[package]\nname='fixture'\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "Cargo.toml", ".gitignore"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            git_bytes(&f.root, &args).unwrap();
        }
        let before = sources(&f.cargo, &f.root).unwrap();

        // Positive: the summary where the repair puts it is invisible to source
        // accounting, both while it exists and after it is dropped. Either
        // transition is what refused the twenty nodes.
        let disposable = f.root.join("ignored");
        fs::create_dir_all(&disposable).unwrap();
        let summary = disposable.join(".hermit-verify-summary-fixture");
        fs::write(&summary, "summary").unwrap();
        assert_eq!(
            sources(&f.cargo, &f.root).unwrap(),
            before,
            "a disposable run summary tainted source identity"
        );
        fs::remove_file(&summary).unwrap();
        assert_eq!(
            sources(&f.cargo, &f.root).unwrap(),
            before,
            "dropping a disposable run summary tainted source identity"
        );

        // Negative, and it must stay this way: the same file name in the
        // scanned tree is still an untracked source. A repair that made this
        // pass too would have excused the pathname instead of moving the file.
        let stray = f.root.join(".hermit-verify-summary-fixture");
        fs::write(&stray, "summary").unwrap();
        assert_ne!(
            sources(&f.cargo, &f.root).unwrap(),
            before,
            "a stray summary in the scanned tree was excused rather than counted"
        );
        fs::remove_file(&stray).unwrap();
        assert_eq!(sources(&f.cargo, &f.root).unwrap(), before);
    }

    /// Resolve this repository's root the way git does, not by guessing.
    ///
    /// ⚠️ AN EARLIER VERSION TOOK THE FIRST ANCESTOR HOLDING A `.gitignore`.
    /// Adding `ci/.gitignore` — an ordinary thing to do — would have silently
    /// redirected every assertion below to that file instead, and they would
    /// all still have passed. Resolving by `.git` and then cross-checking
    /// against git's own answer removes the guess.
    fn repository_root() -> PathBuf {
        let candidate = crate::compiled_manifest_dir!()
            .ancestors()
            .find(|candidate| candidate.join(".git").exists())
            .expect("locating the repository root by .git")
            .to_path_buf();
        let output = crate::git_environment::git_command()
            .arg("-C")
            .arg(&candidate)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .expect("asking git for the work-tree root");
        assert!(
            output.status.success(),
            "git could not resolve the work tree"
        );
        let toplevel = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        assert_eq!(
            candidate.canonicalize().unwrap(),
            toplevel.canonicalize().unwrap(),
            "the resolved root disagrees with git's own"
        );
        candidate
    }

    fn is_ignored(root: &Path, relative: &str) -> bool {
        crate::git_environment::git_command()
            .arg("-C")
            .arg(root)
            .args(["check-ignore", "-q", relative])
            .status()
            .expect("running git check-ignore")
            .success()
    }

    /// This repository must ACTUALLY ignore `ignored/`, and must not exempt a
    /// run summary by name.
    ///
    /// ⚠️ TWO GAPS THIS CLOSES, BOTH FOUND BY A REVIEWER OF PR 3026. The
    /// fixture-based test above writes its own `.gitignore`, so it proves the
    /// mechanism and says nothing about this repository's configuration. And
    /// the earlier version of this test asserted only the ABSENCE of a by-name
    /// exemption. Between them, deleting `/ignored/` from the real file left
    /// both passing while the fix silently stopped working — the summaries
    /// would go back to being counted as prepared source.
    ///
    /// So this asks git rather than reading the file: `git check-ignore` is the
    /// same judgement `git ls-files --others --exclude-standard` makes, so it
    /// cannot drift from how the rule is spelled.
    #[test]
    fn the_repository_really_ignores_the_disposable_directory() {
        let root = repository_root();

        assert!(
            is_ignored(&root, "ignored/.hermit-verify-summary-probe"),
            "{}/.gitignore no longer ignores ignored/, so run summaries written \
             there are counted as prepared source again",
            root.display()
        );

        // Control: the check must discriminate. A tracked source path is not
        // ignored, so a version of `is_ignored` that answered yes to everything
        // would fail here.
        assert!(
            !is_ignored(&root, "ci/manifest-plan/src/nextest_binaries.rs"),
            "the ignore check answered yes for a tracked source file, so it is \
             not measuring anything"
        );

        // And the name itself must still not be exempted anywhere, so a stray
        // summary outside ignored/ keeps moving the identity.
        let text = fs::read_to_string(root.join(".gitignore")).expect("reading .gitignore");
        for line in text.lines() {
            let rule = line.split('#').next().unwrap_or_default().trim();
            assert!(
                !rule.contains("hermit-verify-summary")
                    && !rule.contains("hermit-backend-engagement-summary"),
                "{}/.gitignore exempts a run summary by name ({rule:?}); move the file into \
                 ignored/ instead of hiding it from source accounting",
                root.display()
            );
        }
        assert!(
            !is_ignored(&root, ".hermit-verify-summary-probe"),
            "a stray summary in the repository root is ignored, so a leak there \
             would no longer be visible to source accounting"
        );
    }

    /// The git repository-location variables this regression exports into a
    /// child test run. Listed here rather than borrowed from the code under
    /// test, so that shrinking the production list cannot also shrink the test.
    const INHERITED_LOCATION_VARIABLES: [&str; 8] = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ];

    /// Git for this regression's own bookkeeping: never steered by the
    /// environment the test itself was started in.
    fn bookkeeping_command(directory: &Path) -> Command {
        let mut command = Command::new("git");
        for name in INHERITED_LOCATION_VARIABLES {
            command.env_remove(name);
        }
        command.current_dir(directory);
        command
    }

    fn bookkeeping_git(directory: &Path, args: &[&str]) -> Vec<u8> {
        let output = bookkeeping_command(directory)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .expect("running bookkeeping git");
        assert!(
            output.status.success(),
            "bookkeeping git {args:?} in {} failed: {}",
            directory.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// A disposable repository standing in for the one `git rebase --exec` or a
    /// hook would name. It has a linked worktree because that is the incident's
    /// shape: `GIT_DIR` naming `.git/worktrees/<name>`, a directory not called
    /// `.git`, is what made `git init` record `core.bare = true` in the shared
    /// configuration and break every work-tree command in the main checkout.
    struct Throwaway {
        root: PathBuf,
        main: PathBuf,
        linked: PathBuf,
        linked_git_dir: PathBuf,
    }

    impl Throwaway {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "hermit-git-location-throwaway-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let main = root.join("main");
            let linked = root.join("linked");
            fs::create_dir_all(&main).unwrap();
            bookkeeping_git(&main, &["init", "-q"]);
            fs::write(main.join("tracked"), "throwaway\n").unwrap();
            bookkeeping_git(&main, &["add", "tracked"]);
            bookkeeping_git(&main, &["commit", "-qm", "throwaway"]);
            bookkeeping_git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    linked.to_str().unwrap(),
                ],
            );
            let linked_git_dir = PathBuf::from(
                String::from_utf8(bookkeeping_git(
                    &linked,
                    &["rev-parse", "--absolute-git-dir"],
                ))
                .unwrap()
                .trim(),
            );
            assert_ne!(
                linked_git_dir.file_name().unwrap(),
                ".git",
                "the throwaway must reproduce a GIT_DIR that is not named .git"
            );
            Self {
                root,
                main,
                linked,
                linked_git_dir,
            }
        }

        /// HEAD, every ref, both indexes and the configuration, byte for byte,
        /// plus git's own reading of core.bare and of each HEAD.
        fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
            let mut state = BTreeMap::new();
            let common = self.main.join(".git");
            let mut files = vec![
                common.join("HEAD"),
                common.join("config"),
                common.join("index"),
                common.join("packed-refs"),
                self.linked_git_dir.join("HEAD"),
                self.linked_git_dir.join("index"),
                self.linked_git_dir.join("config.worktree"),
                self.linked.join(".git"),
            ];
            let mut pending = vec![common.join("refs")];
            while let Some(directory) = pending.pop() {
                for entry in fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        files.push(path);
                    }
                }
            }
            for file in files {
                let key = file.strip_prefix(&self.root).unwrap().display().to_string();
                match fs::read(&file) {
                    Ok(bytes) => state.insert(key, bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        state.insert(key, b"<absent>".to_vec())
                    }
                    Err(error) => panic!("reading {}: {error}", file.display()),
                };
            }
            // Absent, false and true must all stay distinguishable, so this
            // records the exit status as well as the value.
            let bare = bookkeeping_command(&self.main)
                .args(["config", "--get", "core.bare"])
                .output()
                .unwrap();
            state.insert(
                "git config --get core.bare".into(),
                format!(
                    "{:?} {}",
                    bare.status.code(),
                    String::from_utf8_lossy(&bare.stdout)
                )
                .into_bytes(),
            );
            for (label, directory) in [("main", &self.main), ("linked", &self.linked)] {
                state.insert(
                    format!("{label}: git rev-parse HEAD"),
                    bookkeeping_git(directory, &["rev-parse", "HEAD"]),
                );
            }
            state.insert(
                "git for-each-ref".into(),
                bookkeeping_git(&self.main, &["for-each-ref"]),
            );
            state
        }
    }

    impl Drop for Throwaway {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// https://github.com/rrnewton/hermit/issues/3362: this module's
    /// scratch-repository tests, and the helpers that ask git about this
    /// checkout, must not act on a repository named by an inherited Git
    /// location variable.
    ///
    /// `git rebase --exec` exports `GIT_DIR` to the commands it runs, and hooks
    /// get `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`. On hermit main
    /// 6be37a833d a `cargo test -p hermit-manifest-plan --lib` run under
    /// `rebase --exec` committed six "fixture" commits onto a real worktree
    /// and set `core.bare = true` in the shared hermit configuration for five
    /// minutes.
    ///
    /// Each case re-runs the representative tests in a child process of this
    /// test binary with one variable, or the `GIT_WORK_TREE` and
    /// `GIT_INDEX_FILE` pair that hooks get together, pointing into a
    /// throwaway repository. It then requires both that the child passed and
    /// that the throwaway is byte-identical afterwards. The environment goes
    /// to the child only; this process never exports it, so concurrently
    /// running tests are unaffected.
    #[test]
    fn changed_context_fields_name_only_the_differing_fields() {
        let resolved = crate::nextest_cpu::BudgetContext {
            source_sha256: "a".into(),
            source_clean: true,
            build_sha256: "b".into(),
            machine: "x86_64:test".into(),
            available_cpus: 8,
            execution_cohort: None,
            launch_proof: None,
        };
        let mut actual = resolved.clone();
        assert_eq!(changed_context_fields(&resolved, Some(&actual)), "context");
        actual.available_cpus = 4;
        actual.source_clean = false;
        assert_eq!(
            changed_context_fields(&resolved, Some(&actual)),
            "available_cpus, source_clean",
        );
        assert_eq!(
            changed_context_fields(&resolved, None),
            "context now absent"
        );
    }

    #[test]
    fn scratch_repository_tests_ignore_inherited_git_location_variables() {
        const CHILD_TESTS: [&str; 3] = [
            "nextest_binaries::tests::changed_tracked_and_untracked_sources_change_the_identity",
            "nextest_binaries::tests::a_disposable_run_summary_is_not_source_but_a_stray_one_still_is",
            "nextest_binaries::tests::the_repository_really_ignores_the_disposable_directory",
        ];
        // An unrelated repository, used only to prove that each variable
        // really reaches git in the child's environment. Without this control
        // a misspelled variable would make every case pass vacuously.
        let probe = Throwaway::new();
        type CaseValue = fn(&Throwaway) -> PathBuf;
        let variables: [(&str, CaseValue, &[&str]); 3] = [
            (
                "GIT_DIR",
                |throwaway| throwaway.linked_git_dir.clone(),
                &["rev-parse", "--absolute-git-dir"],
            ),
            (
                "GIT_WORK_TREE",
                |throwaway| throwaway.linked.clone(),
                &["rev-parse", "--show-toplevel"],
            ),
            (
                "GIT_INDEX_FILE",
                |throwaway| throwaway.linked_git_dir.join("index"),
                &["rev-parse", "--git-path", "index"],
            ),
        ];
        // Each variable alone, then the pair that hooks get together.
        let cases: [&[&str]; 4] = [
            &["GIT_DIR"],
            &["GIT_WORK_TREE"],
            &["GIT_INDEX_FILE"],
            &["GIT_WORK_TREE", "GIT_INDEX_FILE"],
        ];
        // Every case runs before anything is asserted, so a failure names
        // each variable that still leaks rather than only the first. Each case
        // gets its own throwaway, so one case's damage cannot hide another's.
        let mut failures = Vec::new();
        for names in cases {
            let throwaway = Throwaway::new();
            let mut inherited = Vec::new();
            for name in names {
                let (_, value, control) = variables
                    .iter()
                    .find(|(variable, _, _)| variable == name)
                    .expect("every case names a listed variable");
                let value = value(&throwaway);
                let live = bookkeeping_command(&probe.main)
                    .env(name, &value)
                    .args(*control)
                    .output()
                    .unwrap();
                let answer = PathBuf::from(String::from_utf8_lossy(&live.stdout).trim());
                assert_eq!(
                    answer.canonicalize().ok(),
                    value.canonicalize().ok(),
                    "control: {name} did not steer an unisolated git; stderr: {}",
                    String::from_utf8_lossy(&live.stderr)
                );
                inherited.push((*name, value));
            }
            let described = inherited
                .iter()
                .map(|(name, value)| format!("{name}={}", value.display()))
                .collect::<Vec<_>>()
                .join(" ");

            let before = throwaway.snapshot();
            let mut child = Command::new(std::env::current_exe().unwrap());
            for other in INHERITED_LOCATION_VARIABLES {
                child.env_remove(other);
            }
            let output = child
                .envs(inherited.iter().map(|(name, value)| (*name, value)))
                .args(["--exact", "--test-threads=1"])
                .args(CHILD_TESTS)
                .output()
                .expect("re-running this test binary");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let after = throwaway.snapshot();
            let show = |bytes: Option<&Vec<u8>>| match bytes {
                None => "<missing>".to_string(),
                Some(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => format!("{text:?}"),
                    Err(_) => format!(
                        "{} bytes sha256 {}",
                        bytes.len(),
                        hex::encode(Sha256::digest(bytes))
                    ),
                },
            };
            let changed: Vec<_> = before
                .keys()
                .chain(after.keys())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter(|key| before.get(*key) != after.get(*key))
                .map(|key| {
                    format!(
                        "  {key}: {} -> {}",
                        show(before.get(key)),
                        show(after.get(key))
                    )
                })
                .collect();
            if !changed.is_empty() {
                failures.push(format!(
                    "with {described} the scratch-repository tests wrote into the named \
                     repository:\n{}",
                    changed.join("\n")
                ));
            }
            if !(output.status.success()
                && stdout.contains(&format!(
                    "test result: ok. {} passed; 0 failed",
                    CHILD_TESTS.len()
                )))
            {
                failures.push(format!(
                    "with {described} the representative tests did not all run and \
                     pass:\n{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    }

    #[test]
    fn prepared_cohort_paths_keep_the_default_and_key_the_native_cohort() {
        let store = Path::new("/fixture/target/ci/nextest-binaries");
        assert_eq!(
            DEFAULT_COHORT.record_path(store),
            store.join("current.json")
        );
        assert_eq!(DEFAULT_COHORT.lock_path(store), store.join("lock"));
        assert_eq!(DEFAULT_COHORT.target_dir(), None);
        assert_eq!(DEFAULT_COHORT.expected_feature_set(), None);
        assert_eq!(
            NATIVE_EXEC_COHORT.record_path(store),
            store.join("cohorts/native-exec.json")
        );
        assert_eq!(
            NATIVE_EXEC_COHORT.lock_path(store),
            store.join("cohorts/lock.native-exec")
        );
        assert_eq!(
            NATIVE_EXEC_COHORT.target_dir(),
            Some("target/cohort-native-exec")
        );
        assert_eq!(PreparedCohort::from_slug(None).unwrap(), DEFAULT_COHORT);
        assert_eq!(
            PreparedCohort::from_slug(Some("native-exec")).unwrap(),
            NATIVE_EXEC_COHORT
        );
        assert!(PreparedCohort::from_slug(Some("bogus")).is_err());
        // The closed cohort's constant is the feature set its selection
        // derives, so the table and the selection cannot drift apart.
        let native = selections(&[
            "-p hermit-run --features liteinst,kvm-native-test-support,native-exec --lib --bins",
        ]);
        assert_eq!(
            prepared_feature_set(&native).unwrap(),
            NATIVE_EXEC_COHORT.expected_feature_set().unwrap()
        );
        // The exec-stop-launcher cohort keeps its own record, lock and
        // target, and its constant is its selection's derived feature set.
        assert_eq!(
            EXEC_STOP_LAUNCHER_COHORT.record_path(store),
            store.join("cohorts/exec-stop-launcher.json")
        );
        assert_eq!(
            EXEC_STOP_LAUNCHER_COHORT.lock_path(store),
            store.join("cohorts/lock.exec-stop-launcher")
        );
        assert_eq!(
            EXEC_STOP_LAUNCHER_COHORT.target_dir(),
            Some("target/cohort-exec-stop-launcher")
        );
        assert_eq!(
            PreparedCohort::from_slug(Some("exec-stop-launcher")).unwrap(),
            EXEC_STOP_LAUNCHER_COHORT
        );
        let exec_stop =
            selections(&["-p hermit-run --features exec-stop-launcher,liteinst --lib --bins"]);
        assert_eq!(
            prepared_feature_set(&exec_stop).unwrap(),
            EXEC_STOP_LAUNCHER_COHORT.expected_feature_set().unwrap()
        );
        assert_eq!(EXEC_STOP_LAUNCHER_COHORT.pinned_build_mode(), Some("cargo"));
        // The skid-refusal cohort likewise, and its constant is the feature
        // set its one test binary derives: the test-only hook, nothing else.
        assert_eq!(
            SKID_REFUSAL_COHORT.record_path(store),
            store.join("cohorts/skid-refusal.json")
        );
        assert_eq!(
            SKID_REFUSAL_COHORT.target_dir(),
            Some("target/cohort-skid-refusal")
        );
        assert_eq!(
            PreparedCohort::from_slug(Some("skid-refusal")).unwrap(),
            SKID_REFUSAL_COHORT
        );
        let skid = selections(&[
            "-p hermit-run --features rcb-overshoot-test-hook --test skid_refusal_ranking",
        ]);
        assert_eq!(
            prepared_feature_set(&skid).unwrap(),
            SKID_REFUSAL_COHORT.expected_feature_set().unwrap()
        );
        assert_eq!(SKID_REFUSAL_COHORT.pinned_build_mode(), Some("cargo"));
    }

    #[test]
    fn cohort_locks_and_records_neither_block_nor_replace_each_other() {
        let root = std::env::temp_dir().join(format!(
            "hermit-prepared-cohorts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        // A default generation is already published.
        let store = root.join("target/ci/nextest-binaries");
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("current.json"), "{\"schema\":7}").unwrap();
        // The native producer holds its exclusive lock and publishes its
        // record; the default cohort's lock stays takeable and its record
        // byte-identical throughout.
        let native = LockedArtifacts::open(&root, true, NATIVE_EXEC_COHORT).unwrap();
        let probe = |path: PathBuf| {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            (rc, file)
        };
        let (native_rc, native_probe) = probe(store.join("cohorts/lock.native-exec"));
        assert_eq!(native_rc, -1, "the native lock must be held");
        drop(native_probe);
        let (default_rc, default_probe) = probe(store.join("lock"));
        assert_eq!(default_rc, 0, "the default lock must stay free");
        // Release the probe's lock before the consumer takes its shared one.
        drop(default_probe);
        let staging = native.root.join("staging.json");
        fs::write(&staging, "{\"schema\":7,\"cohort\":\"native-exec\"}").unwrap();
        fs::rename(staging, &native.record).unwrap();
        assert_eq!(
            fs::read_to_string(store.join("current.json")).unwrap(),
            "{\"schema\":7}"
        );
        let consumer = LockedArtifacts::open(&root, false, DEFAULT_COHORT).unwrap();
        assert_eq!(
            consumer.current_value().unwrap(),
            serde_json::json!({"schema": 7})
        );
        drop(native);
        drop(consumer);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Set only in the child runs of the standalone CPU wrapper tests: the
    /// checkout the child prepares in.
    const STANDALONE_WRAPPER_CHILD_ENV: &str = "HERMIT_TEST_STANDALONE_WRAPPER_ROOT";

    /// Stands in for the core-build wrapper of a standalone CPU wrapper
    /// fixture. Each `cargo metadata` reports the next line of fake-targets
    /// (the last line repeating), as Cargo reports its effective target
    /// whatever selected it. Each `cargo build` is recorded in fake-builds
    /// and fails, so a child returns soon after it starts building.
    const FAKE_CORE_BUILD: &str = r#"#!/bin/sh
case "$2" in
metadata)
    calls=$(($(cat fake-metadata-calls 2>/dev/null || echo 0) + 1))
    echo "$calls" > fake-metadata-calls
    target=$(sed -n "${calls}p" fake-targets)
    [ -n "$target" ] || target=$(tail -n 1 fake-targets)
    printf '{"target_directory":"%s","packages":[]}\n' "$target"
    ;;
build)
    echo build >> fake-builds
    exit 7
    ;;
*)
    exit 9
    ;;
esac
"#;

    /// In a child run, build the CPU wrapper and report what it returned.
    fn standalone_wrapper_child() -> bool {
        let Some(root) = std::env::var_os(STANDALONE_WRAPPER_CHILD_ENV) else {
            return false;
        };
        let result = build_cpu_wrapper(Path::new(&root));
        println!(
            "standalone-cpu-wrapper-returned: {}",
            match result {
                Ok(path) => path.display().to_string(),
                Err(error) => error.message,
            }
        );
        true
    }

    /// A canonical checkout whose standalone builds Cargo reports into the
    /// targets written to its fake-targets.
    fn standalone_fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hermit-standalone-wrapper-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("ci")).unwrap();
        let script = root.join("ci/run-with-core-build.sh");
        fs::write(&script, FAKE_CORE_BUILD).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        root.canonicalize().unwrap()
    }

    /// Run TEST's child: `build_cpu_wrapper` in ROOT, in its own process
    /// group, with only CARGO_TARGET_DIR of the official environment.
    fn spawn_standalone(test: &str, root: &Path, target_dir: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;

        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                &format!("nextest_binaries::tests::{test}"),
            ])
            .env(STANDALONE_WRAPPER_CHILD_ENV, root)
            .env("CARGO_TARGET_DIR", target_dir)
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove(REQUIRED_ENV)
            .env_remove(PROJECT_ENV)
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    /// Wait up to 30 s for CHILD, then what it returned. On expiry, kill
    /// its process group and panic with HANG.
    fn standalone_result(mut child: std::process::Child, hang: &str) -> String {
        let group = child.id() as libc::pid_t;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                unsafe { libc::kill(-group, libc::SIGKILL) };
                child.wait().unwrap();
                panic!("HANG: {hang}; waited 30 s, killed process group {group}");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "child failed: {stdout}");
        // libtest prints the child's line after "test <name> ... ".
        let marker = "standalone-cpu-wrapper-returned: ";
        assert_eq!(stdout.matches(marker).count(), 1, "{stdout}");
        let returned = &stdout[stdout.find(marker).unwrap() + marker.len()..];
        returned.lines().next().unwrap_or_default().to_owned()
    }

    fn fake_builds(root: &Path) -> usize {
        fs::read_to_string(root.join("fake-builds")).map_or(0, |log| log.lines().count())
    }

    /// dh-g3xj4x: each real Nextest fixture case runs `build-cpu-wrapper` with
    /// a private CARGO_TARGET_DIR inside the outer validation's checkout,
    /// while the outer test nodes hold that checkout's store lock shared. The
    /// child is that operation; this parent holds the shared lock for it.
    #[test]
    fn standalone_cpu_wrapper_never_waits_on_the_checkout_store_lock() {
        if standalone_wrapper_child() {
            return;
        }
        let root = standalone_fixture();
        let store = root.join("target/ci/nextest-binaries");
        fs::create_dir_all(&store).unwrap();
        let outer = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.join("lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(outer.as_raw_fd(), libc::LOCK_SH) }, 0);
        let private = root.join("fixture-target");
        fs::write(
            root.join("fake-targets"),
            format!("{}\n", private.display()),
        )
        .unwrap();
        let returned = standalone_result(
            spawn_standalone(
                "standalone_cpu_wrapper_never_waits_on_the_checkout_store_lock",
                &root,
                &private,
            ),
            &format!(
                "build_cpu_wrapper with CARGO_TARGET_DIR={} waited on {}, the checkout store lock an outer consumer holds shared",
                private.display(),
                store.join("lock").display()
            ),
        );
        assert!(returned.contains("Cargo preparation failed"), "{returned}");
        assert_eq!(fake_builds(&root), 1);
        assert!(
            private.join("ci/nextest-binaries/target.lock").is_file(),
            "the standalone build must lock the private target"
        );
        drop(outer);
        fs::remove_dir_all(&root).unwrap();
    }

    /// dh-g3xj4x review: a standalone build into a target that a prepared
    /// generation's producer or reader holds must wait for it, whichever
    /// store that generation uses and however Cargo was pointed there.
    #[test]
    fn standalone_cpu_wrapper_waits_for_the_producer_and_readers_of_its_target() {
        if standalone_wrapper_child() {
            return;
        }
        // (holder, exclusive, Cargo reports the target through a symlink,
        // CARGO_TARGET_DIR names the target)
        for (holder, exclusive, through_link, named) in [
            ("a prepared consumer", false, true, false),
            ("a producer", true, false, true),
        ] {
            let root = standalone_fixture();
            let private = root.join("fixture-target");
            fs::create_dir_all(&private).unwrap();
            let link = root.join("target-link");
            std::os::unix::fs::symlink(&private, &link).unwrap();
            let reported = if through_link { &link } else { &private };
            fs::write(
                root.join("fake-targets"),
                format!("{}\n", reported.display()),
            )
            .unwrap();
            let mut held = LockedArtifacts::open(&root, exclusive, DEFAULT_COHORT).unwrap();
            held.lock_targets(&private, None).unwrap();
            let target_dir = if named {
                private.clone()
            } else {
                root.join("elsewhere")
            };
            let mut child = spawn_standalone(
                "standalone_cpu_wrapper_waits_for_the_producer_and_readers_of_its_target",
                &root,
                &target_dir,
            );
            let release = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < release {
                if child.try_wait().unwrap().is_some() || fake_builds(&root) != 0 {
                    let returned = standalone_result(child, "unreachable");
                    panic!(
                        "CONCURRENT: build_cpu_wrapper (Cargo reports {}, CARGO_TARGET_DIR={}) ran while {holder} held Cargo target {}: {returned}",
                        reported.display(),
                        target_dir.display(),
                        private.display()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            drop(held);
            let returned = standalone_result(
                child,
                &format!("build_cpu_wrapper still waited after {holder} released its locks"),
            );
            assert!(returned.contains("Cargo preparation failed"), "{returned}");
            assert_eq!(fake_builds(&root), 1);
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// The standalone build names each target it cannot lock rather than
    /// building or failing with a bare OS error.
    #[test]
    fn standalone_cpu_wrapper_refuses_unlockable_targets_by_name() {
        if standalone_wrapper_child() {
            return;
        }
        for case in ["moved", "relative", "uncreatable"] {
            let root = standalone_fixture();
            fs::write(root.join("a-file"), "").unwrap();
            let (targets, expected) = match case {
                // A target redirected between the read that chose the lock
                // and the read under it.
                "moved" => (
                    format!(
                        "{}\n{}\n",
                        root.join("first").display(),
                        root.join("second").display()
                    ),
                    format!(
                        "Cargo's target directory changed from {} to {} after its lock was taken",
                        root.join("first").display(),
                        root.join("second").display()
                    ),
                ),
                "relative" => (
                    "relative-target\n".to_string(),
                    "Cargo reported a relative target directory relative-target".to_string(),
                ),
                _ => (
                    format!("{}\n", root.join("a-file/target").display()),
                    format!(
                        "cannot create the Cargo target directory {}",
                        root.join("a-file/target").display()
                    ),
                ),
            };
            fs::write(root.join("fake-targets"), targets).unwrap();
            let returned = standalone_result(
                spawn_standalone(
                    "standalone_cpu_wrapper_refuses_unlockable_targets_by_name",
                    &root,
                    &root.join("first"),
                ),
                &format!("build_cpu_wrapper with a {case} target"),
            );
            assert!(returned.contains(&expected), "{case}: {returned}");
            assert_eq!(fake_builds(&root), 0, "{case}");
            assert!(!root.join("second").exists(), "{case}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// The producer takes the same target lock before any build: it waits
    /// for a standalone build or another store's producer of its target, and
    /// refuses by name a project target that is its core tool owner's, whose
    /// lock it already holds.
    #[test]
    fn producer_target_lock_waits_for_standalone_builds_and_refuses_the_core_target() {
        let root = standalone_fixture();
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        let cargo = serde_json::json!({ "target_directory": target });
        // A ToolOwner holds locks of the thread that opened it, so each
        // producer opens its own.
        let producer = |project: Option<PreparedProject>| {
            let (root, cargo) = (root.clone(), cargo.clone());
            let (send, receive) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let owner = ToolOwner::open(project).unwrap();
                let mut artifacts = LockedArtifacts::open(&root, true, DEFAULT_COHORT).unwrap();
                let result = lock_producer_target(
                    &mut artifacts,
                    &cargo,
                    owner.as_ref(),
                    &root,
                    DEFAULT_COHORT,
                    "prepare fixture",
                );
                let _ = send.send(result);
            });
            receive
        };
        let other = standalone_fixture();
        for holder in ["a standalone build", "another store's producer"] {
            let held = if holder == "a standalone build" {
                (Some(acquire_targets(&[(&target, true)]).unwrap()), None)
            } else {
                let mut producer = LockedArtifacts::open(&other, true, DEFAULT_COHORT).unwrap();
                producer.lock_targets(&target, None).unwrap();
                (None, Some(producer))
            };
            let waiting = producer(None);
            assert!(
                waiting
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_err(),
                "CONCURRENT: the producer locked Cargo target {} while {holder} held it",
                target.display()
            );
            drop(held);
            let locked = waiting
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| {
                    panic!("HANG: the producer still waited after {holder} released its target")
                });
            assert_eq!(locked.unwrap(), target);
        }

        let (tools, project) = published_core(&target);
        let refused = producer(Some(project))
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("HANG: the project producer waited on its own tool owner's target lock")
            .unwrap_err();
        assert!(
            refused.contains("which is its core tool owner's target"),
            "{refused}"
        );
        fs::remove_dir_all(&tools.root).unwrap();
        fs::remove_dir_all(&other).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    /// The global lock order's last rule: a thread holding a Cargo target lock
    /// is refused, by name, any further store or target lock instead of being
    /// allowed to wait for it. Releasing the target lifts the refusal.
    #[test]
    fn a_thread_holding_a_target_lock_takes_no_further_lock() {
        let root = standalone_fixture();
        let (first, second) = (root.join("first"), root.join("second"));
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let held = acquire_targets(&[(&first, false)]).unwrap();
        let store = LockedArtifacts::open(&root, false, DEFAULT_COHORT)
            .err()
            .unwrap();
        assert!(
            store.starts_with("lock order violated: artifact store"),
            "{store}"
        );
        let target = acquire_targets(&[(&second, false)]).err().unwrap();
        assert!(
            target.starts_with("lock order violated: Cargo target locks"),
            "{target}"
        );
        drop(held);
        let mut store = LockedArtifacts::open(&root, false, DEFAULT_COHORT).unwrap();
        store.lock_targets(&first, None).unwrap();
        drop(store);
        fs::remove_dir_all(&root).unwrap();
    }

    /// coord7 review of e99604a2, F2 and F7. A default-cohort `run` must hand
    /// its budget check its own record: the check could not lock the default
    /// cohort again after run's target, and without the record it is refused
    /// "lock order violated" (shown last). Another cohort's run of the regular
    /// selection is refused by name before any lock; its other selections
    /// need no record.
    #[test]
    fn run_hands_its_budget_check_its_own_record() {
        let fixture = Fixture::new();
        let (record, _) = fixture.selection();
        let regular = REGULAR_BUDGET_SELECTION.map(String::from).to_vec();
        let held = budget_held(DEFAULT_COHORT, &regular, &record, &fixture.cargo).unwrap();
        assert!(
            held.is_some_and(
                |(held, cargo)| std::ptr::eq(held, &record) && std::ptr::eq(cargo, &fixture.cargo)
            ),
            "a default-cohort run must pass its own record"
        );
        let refused = budget_held(NATIVE_EXEC_COHORT, &regular, &record, &fixture.cargo)
            .err()
            .unwrap();
        assert!(
            refused.contains(&format!(
                "cohort {} runs the regular budget selection, which belongs to the default cohort",
                NATIVE_EXEC_COHORT.name()
            )),
            "{refused}"
        );
        let other = vec!["-p".to_string(), "fixture".into(), "--lib".into()];
        assert!(
            budget_held(NATIVE_EXEC_COHORT, &other, &record, &fixture.cargo)
                .unwrap()
                .is_none()
        );
        let root = fixture.root.canonicalize().unwrap();
        let target = acquire_targets(&[(&fixture.target.canonicalize().unwrap(), false)]).unwrap();
        let unheld = budget_context_with(&root, &regular, None, None).unwrap_err();
        assert!(unheld.starts_with("lock order violated"), "{unheld}");
        drop(target);
        fs::remove_dir_all(&fixture.root).unwrap();
    }

    /// A core checkout whose published default-cohort record names Cargo
    /// target TARGET, and a prepared project whose tool owner it is.
    fn published_core(target: &Path) -> (Fixture, PreparedProject) {
        let core = Fixture::new();
        let (mut record, _) = core.selection();
        record.target = target.to_owned();
        let store = core.root.join("target/ci/nextest-binaries");
        fs::create_dir_all(&store).unwrap();
        let path = DEFAULT_COHORT.record_path(&store);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let identity = file_identity(&path, false).unwrap();
        let project = PreparedProject {
            descriptor: identity.clone(),
            graph: identity.clone(),
            tools_root: core.root.clone(),
            core_preparation: identity,
            shared_package: "fixture".into(),
        };
        (core, project)
    }

    /// Whether a thread of this process waits in flock(2) for the lock file
    /// PATH: a "->" line of /proc/locks with this process's pid and PATH's
    /// inode. The readiness barrier of the lock-order tests: it shows a
    /// contender has reached its contested lock. The device field is not
    /// compared: on btrfs, /proc/locks names the filesystem's device while
    /// stat(2) names the subvolume's (measured: 00:2c against 0:48 for one
    /// file), so only the inode and pid identify the file and the waiter.
    fn flock_waiter_on(path: &Path) -> bool {
        let inode = format!(":{}", fs::metadata(path).unwrap().ino());
        let pid = std::process::id().to_string();
        fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                fields.get(1) == Some(&"->")
                    && fields.get(2) == Some(&"FLOCK")
                    && fields.get(5) == Some(&pid.as_str())
                    && fields.get(6).is_some_and(|file| file.ends_with(&inode))
            })
    }

    fn within_30_s(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// dh-g3xj4x review of 2f6f5e85, P1: a project reader held its own target
    /// TP shared and then asked for its core tool owner's store, while a core
    /// producer building into TP held that store exclusively and asked for TP.
    /// Under the global lock order the reader queues for the core store
    /// before it holds any target, so the producer gets TP and both finish.
    #[test]
    fn a_project_reader_holds_no_target_while_it_waits_for_a_core_producer() {
        let root = standalone_fixture();
        let (project_target, core_target) = (root.join("project-target"), root.join("core-target"));
        fs::create_dir_all(&project_target).unwrap();
        fs::create_dir_all(&core_target).unwrap();
        let (core, project) = published_core(&core_target);
        let reader_root = root.join("project");
        fs::create_dir_all(&reader_root).unwrap();
        let mut record = core.selection().0;
        record.target = project_target.clone();
        record.repository = reader_root.clone();
        record.project = Some(project.clone());

        let (held, producer_holds) = std::sync::mpsc::channel();
        let (go, producer_go) = std::sync::mpsc::channel::<()>();
        let (done, producer_done) = std::sync::mpsc::channel();
        {
            let (core_root, target) = (core.root.clone(), project_target.clone());
            std::thread::spawn(move || {
                let mut producer = LockedArtifacts::open(&core_root, true, DEFAULT_COHORT).unwrap();
                held.send(()).unwrap();
                producer_go.recv().unwrap();
                let result = lock_producer_target(
                    &mut producer,
                    &serde_json::json!({ "target_directory": target }),
                    None,
                    &core_root,
                    DEFAULT_COHORT,
                    "prepare core",
                );
                let _ = done.send(result);
            });
        }
        producer_holds
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the core producer never locked its store");
        let (read, reader_done) = std::sync::mpsc::channel();
        {
            let reader_root = reader_root.clone();
            std::thread::spawn(move || {
                let result = ReaderLocks::open(&reader_root, DEFAULT_COHORT, Some(project))
                    .and_then(|mut locks| locks.verify(&reader_root, &record));
                let _ = read.send(result);
            });
        }
        let core_store = core.root.join("target/ci/nextest-binaries/lock");
        assert!(
            within_30_s(|| flock_waiter_on(&core_store)),
            "the project reader never queued for its tool owner's store {}",
            core_store.display()
        );
        go.send(()).unwrap();
        assert_eq!(
            producer_done
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!(
                    "DEADLOCK: the core producer, holding its store, waited 30 s for Cargo target {} while a project reader of that target waited for the store",
                    project_target.display()
                ))
                .unwrap(),
            project_target
        );
        let error = reader_done
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("HANG: the project reader still waited after the core producer finished")
            .unwrap_err();
        // The fixture record is not a real preparation; any refusal past the
        // locks will do, but never a lock refusal.
        assert!(!error.contains("lock"), "{error}");
        fs::remove_dir_all(&core.root).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    /// dh-g3xj4x review of 2f6f5e85, P2: project producer 1 (core target T1,
    /// own target T2) and project producer 2 (core target T2, own target T1)
    /// each held one target shared and waited for the other exclusively.
    /// This test holds both targets shared until both producers queue, then
    /// releases them at once. Taken together in path order, the two producers
    /// finish one after the other.
    #[test]
    fn crossed_project_producers_take_their_targets_in_one_order() {
        let root = standalone_fixture();
        let (t1, t2) = (root.join("target-1"), root.join("target-2"));
        fs::create_dir_all(&t1).unwrap();
        fs::create_dir_all(&t2).unwrap();
        let cores = [published_core(&t1), published_core(&t2)];
        let gate = acquire_targets(&[(&t1, false), (&t2, false)]).unwrap();
        let mut finished = Vec::new();
        for (index, (_, project)) in cores.iter().enumerate() {
            let own_root = root.join(format!("project-{}", index + 1));
            fs::create_dir_all(&own_root).unwrap();
            let own_target = if index == 0 { t2.clone() } else { t1.clone() };
            let project = project.clone();
            assert_ne!(project.tools_root, own_root);
            let (ready, is_ready) = std::sync::mpsc::channel();
            let (done, producer_done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let owner = ToolOwner::open(Some(project));
                let artifacts = LockedArtifacts::open(&own_root, true, DEFAULT_COHORT);
                let (owner, mut artifacts) = match (owner, artifacts) {
                    (Ok(owner), Ok(artifacts)) => (owner, artifacts),
                    (owner, artifacts) => {
                        let _ = ready.send(Err(format!("{:?} {:?}", owner.err(), artifacts.err())));
                        return;
                    }
                };
                ready.send(Ok(())).unwrap();
                let result = lock_producer_target(
                    &mut artifacts,
                    &serde_json::json!({ "target_directory": own_target }),
                    owner.as_ref(),
                    &own_root,
                    DEFAULT_COHORT,
                    "prepare project",
                );
                let _ = done.send(result);
            });
            is_ready
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("a project producer never opened its stores")
                .unwrap_or_else(|error| panic!("project producer {}: {error}", index + 1));
            finished.push(producer_done);
        }
        for target in [&t1, &t2] {
            let lock = target.join("ci/nextest-binaries/target.lock");
            assert!(
                within_30_s(|| flock_waiter_on(&lock)),
                "no project producer queued for Cargo target {}",
                target.display()
            );
        }
        drop(gate);
        for (index, done) in finished.iter().enumerate() {
            done.recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!(
                    "DEADLOCK: project producer {} still waited 30 s after the crossed targets {} and {} were released",
                    index + 1,
                    t1.display(),
                    t2.display()
                ))
                .unwrap();
        }
        for (core, _) in &cores {
            fs::remove_dir_all(&core.root).unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cohort_check_refuses_wrong_mode_feature_set_and_pre7_records() {
        let native_features = NATIVE_EXEC_COHORT.expected_feature_set().unwrap();
        let good = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "cargo",
            "feature_set": native_features,
        });
        check_prepared_cohort(
            &good,
            "prepared Nextest run",
            NATIVE_EXEC_COHORT,
            "cargo",
            Some(native_features),
        )
        .unwrap();
        let buck = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "buck",
            "feature_set": native_features,
        });
        let error = check_prepared_cohort(
            &buck,
            "prepared Nextest run",
            NATIVE_EXEC_COHORT,
            "cargo",
            Some(native_features),
        )
        .unwrap_err();
        assert!(error.contains("buck build mode"), "{error}");
        assert!(error.contains("--cohort native-exec"), "{error}");
        let wrong_features = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "cargo",
            "feature_set": "hermit-run/liteinst",
        });
        let error = check_prepared_cohort(
            &wrong_features,
            "prepared Nextest run",
            NATIVE_EXEC_COHORT,
            "cargo",
            Some(native_features),
        )
        .unwrap_err();
        assert!(error.contains("feature set"), "{error}");
        let pre7 = serde_json::json!({
            "schema": 6, "prepared_for": "full", "cargo_profile": "validate",
        });
        let error = check_prepared_cohort(
            &pre7,
            "prepared Nextest run",
            NATIVE_EXEC_COHORT,
            "cargo",
            Some(native_features),
        )
        .unwrap_err();
        assert!(error.contains("not schema 7"), "{error}");
        // The default cohort without an expected set still refuses a record
        // from the wrong mode, and accepts its own mode with any union.
        let default_record = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "cargo",
            "feature_set": "hermit-run/liteinst",
        });
        check_prepared_cohort(&default_record, "run", DEFAULT_COHORT, "cargo", None).unwrap();
        assert!(
            check_prepared_cohort(&default_record, "run", DEFAULT_COHORT, "buck", None).is_err()
        );
    }

    #[test]
    fn pinned_cohort_resolves_cargo_in_a_buck_run_by_name_only() {
        // Option (ii): native-exec is pinned to cargo by cohort name, so a
        // buck run's consumer expects its truthful cargo record, while the
        // default cohort still follows the run mode exactly.
        assert_eq!(NATIVE_EXEC_COHORT.pinned_build_mode(), Some("cargo"));
        assert_eq!(DEFAULT_COHORT.pinned_build_mode(), None);
        assert_eq!(NATIVE_EXEC_COHORT.resolve_build_mode("buck"), "cargo");
        assert_eq!(NATIVE_EXEC_COHORT.resolve_build_mode("cargo"), "cargo");
        assert_eq!(DEFAULT_COHORT.resolve_build_mode("buck"), "buck");
        assert_eq!(DEFAULT_COHORT.resolve_build_mode("cargo"), "cargo");
        // The mixed-mode disclosure names every cohort's resolved mode.
        assert_eq!(
            cohort_build_modes("buck"),
            vec![
                ("default", "buck".to_string()),
                ("native-exec", "cargo".to_string()),
                ("exec-stop-launcher", "cargo".to_string()),
                ("skid-refusal", "cargo".to_string())
            ]
        );
        assert_eq!(
            cohort_build_modes("cargo"),
            vec![
                ("default", "cargo".to_string()),
                ("native-exec", "cargo".to_string()),
                ("exec-stop-launcher", "cargo".to_string()),
                ("skid-refusal", "cargo".to_string())
            ]
        );
        // End to end through the consumer check: the cargo-stamped
        // native-exec record passes under the buck run's resolved mode,
        // and a buck-stamped native-exec record (which prepare refuses
        // to produce) is refused.
        let native_features = NATIVE_EXEC_COHORT.expected_feature_set().unwrap();
        let cargo_record = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "cargo",
            "feature_set": native_features,
        });
        check_prepared_cohort(
            &cargo_record,
            "prepared Nextest run",
            NATIVE_EXEC_COHORT,
            NATIVE_EXEC_COHORT.resolve_build_mode("buck"),
            Some(native_features),
        )
        .unwrap();
        let buck_record = serde_json::json!({
            "schema": RECORD_SCHEMA, "prepared_for": "full",
            "cargo_profile": "validate", "build_mode": "buck",
            "feature_set": native_features,
        });
        assert!(
            check_prepared_cohort(
                &buck_record,
                "prepared Nextest run",
                NATIVE_EXEC_COHORT,
                NATIVE_EXEC_COHORT.resolve_build_mode("buck"),
                Some(native_features),
            )
            .is_err()
        );
        // The pinned producer command carries the literal mode, never the
        // run-mode forwarding that prepare would refuse under buck.
        let command = cohort_prepare_command("full", NATIVE_EXEC_COHORT).unwrap();
        assert!(
            command.contains("--build-mode cargo --cohort native-exec"),
            "{command}"
        );
        assert!(!command.contains("HERMIT_VALIDATE_BUILD_MODE"), "{command}");
    }

    #[test]
    fn cohort_target_declaration_is_enforced_against_cargos_report() {
        let root = Path::new("/fixture");
        // The declared cohort target is the only target a native record
        // or build may name; the historically forced default target (the
        // pinned-wrapper override) refuses by name.
        check_cohort_target(
            root,
            NATIVE_EXEC_COHORT,
            Path::new("/fixture/target/cohort-native-exec"),
            "prepare full",
        )
        .unwrap();
        let error = check_cohort_target(
            root,
            NATIVE_EXEC_COHORT,
            Path::new("/fixture/target"),
            "prepare full",
        )
        .unwrap_err();
        assert!(error.contains("declares Cargo target"), "{error}");
        assert!(error.contains("cohort-native-exec"), "{error}");
        // The default cohort declares no target and keeps any target
        // Cargo reports, as before cohorts existed.
        check_cohort_target(root, DEFAULT_COHORT, Path::new("/fixture/target"), "run").unwrap();
        check_cohort_target(root, DEFAULT_COHORT, Path::new("/elsewhere/target"), "run").unwrap();
    }

    #[test]
    fn config_selections_partition_by_cohort() {
        let mut graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let template = graph
            .steps
            .iter()
            .find(|step| step.env.contains_key(SELECTION_ENV))
            .unwrap()
            .clone();
        let mut default_step = template.clone();
        default_step.deps.clear();
        default_step.labels = vec!["full".into()];
        default_step.env.insert(
            SELECTION_ENV.into(),
            serde_json::to_string(&args("-p hermit-run --features liteinst --lib")).unwrap(),
        );
        default_step.env.remove(COHORT_ENV);
        let mut native_step = template;
        native_step.deps.clear();
        native_step.labels = vec!["full".into()];
        native_step.env.insert(
            SELECTION_ENV.into(),
            serde_json::to_string(&args(
                "-p hermit-run --features liteinst,kvm-native-test-support,native-exec --lib --bins",
            ))
            .unwrap(),
        );
        native_step
            .env
            .insert(COHORT_ENV.into(), "native-exec".into());
        graph.steps = vec![default_step, native_step];
        let default = config_selections(&graph, "full").unwrap();
        assert_eq!(
            default.values().collect::<Vec<_>>(),
            vec![&args("-p hermit-run --features liteinst --lib")]
        );
        let native = config_selections_in_cohort(&graph, "full", NATIVE_EXEC_COHORT).unwrap();
        assert_eq!(
            native.values().collect::<Vec<_>>(),
            vec![&args(
                "-p hermit-run --features liteinst,kvm-native-test-support,native-exec --lib --bins"
            )]
        );
        graph.steps[1].env.insert(COHORT_ENV.into(), "bogus".into());
        assert!(config_selections(&graph, "full").is_err());
        assert!(config_selections_in_cohort(&graph, "full", NATIVE_EXEC_COHORT).is_err());
    }

    #[test]
    fn full_preparation_includes_privileged_only_selections() {
        let mut graph = dagrun::io::dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let template = graph
            .steps
            .iter()
            .find(|step| step.env.contains_key(SELECTION_ENV))
            .unwrap()
            .clone();
        let mut full_step = template.clone();
        full_step.group = "test".into();
        full_step.job = "full_only".into();
        full_step.deps.clear();
        full_step.labels = vec!["full".into()];
        full_step.env.insert(
            SELECTION_ENV.into(),
            serde_json::to_string(&args("-p hermit-run --features liteinst --lib")).unwrap(),
        );
        full_step.env.remove(COHORT_ENV);
        full_step.env.remove(PROJECT_ENV);
        let mut privileged_step = template;
        privileged_step.group = "privileged-test".into();
        privileged_step.job = "privileged_only".into();
        privileged_step.deps.clear();
        privileged_step.labels = vec!["privileged".into()];
        privileged_step.env.insert(
            SELECTION_ENV.into(),
            serde_json::to_string(&args(
                "-p hermit-run --features liteinst --test mount_introspection",
            ))
            .unwrap(),
        );
        privileged_step.env.remove(COHORT_ENV);
        privileged_step.env.remove(PROJECT_ENV);
        graph.steps = vec![full_step, privileged_step];

        let full = config_selections(&graph, "full").unwrap();
        let privileged = config_selections(&graph, "privileged").unwrap();
        assert_eq!(privileged.len(), 1);
        for (key, selection) in &privileged {
            assert_eq!(
                full.get(key),
                Some(selection),
                "full preparation omits privileged-only selection {selection:?}"
            );
        }
        assert_eq!(full.len(), 2);
    }
}
