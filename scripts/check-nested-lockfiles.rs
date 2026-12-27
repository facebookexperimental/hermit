#!/usr/bin/env -S rust-script --force
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */
//! Fail fast when a *nested* Cargo workspace's `Cargo.lock` is stale relative to
//! its own manifest, before the opaque `--locked` build failure downstream.
//!
//! `liteinst-runtime-build/` is a SEPARATE nested Cargo workspace
//! (`[workspace] members = ["runtime"]` in its own `Cargo.toml`); it is NOT a
//! member of the root Hermit workspace. Its inner `runtime` crate has a git
//! dependency on Reverie pinned by `rev`. Because it is a distinct workspace, a
//! root-level `cargo update` — or a Reverie-pin bump — refreshes the root
//! `Cargo.lock` but NOT `liteinst-runtime-build/Cargo.lock`. When the pin moves
//! and the nested lock is left behind, the staged build
//! (`scripts/stage-liteinst-runtime.sh` via `hermit-install/build.rs`) runs
//! `cargo build --locked` and fails ~78s in with the cryptic:
//!
//! ```text
//! error: cannot update the lock file liteinst-runtime-build/Cargo.lock
//!        because --locked was passed
//! ```
//!
//! `scripts/check-reverie-pin.rs` scans tracked Cargo metadata for a consistent
//! Reverie `rev` string but does NOT verify that each nested lockfile is fresh
//! versus its manifest. This checker closes that gap: for each known nested
//! workspace it runs `cargo metadata --locked` — the SAME probe that reproduces
//! the bug (rc=0 fresh / non-zero stale) — and, on failure, prints the exact
//! regenerate command and fails BEFORE the slow, opaque build.rs panic.
//!
//! `cargo metadata --locked` resolves the git dependency, so it needs network:
//! run it under the proxy on Meta hosts.
//!
//! Local use on Meta hosts:
//!
//! ```text
//! with-proxy ./scripts/check-nested-lockfiles.rs
//! ```

#[path = "lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

/// Nested Cargo workspaces (repo-relative directory holding a `Cargo.toml` with
/// its own `[workspace]` table and a sibling `Cargo.lock`) that the root
/// workspace does NOT include as members. Add one line per future nested
/// workspace.
const NESTED_WORKSPACES: &[&str] = &["liteinst-runtime-build"];

#[derive(Default)]
struct Config {
    repo: Option<PathBuf>,
}

fn usage() -> &'static str {
    "Usage: check-nested-lockfiles.rs [OPTIONS]\n\
     \n\
     Verify that each nested Cargo workspace's Cargo.lock is fresh versus its\n\
     manifest, using `cargo metadata --locked` (needs network for git deps; run\n\
     under with-proxy on Meta hosts).\n\
     \n\
     Options:\n\
       --repo PATH    Hermit checkout (default: git root)\n\
       -h, --help     Show this help"
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_args() -> Result<Config, String> {
    let args: Vec<String> = env::args().collect();
    let mut config = Config::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => config.repo = Some(PathBuf::from(take_value(&args, &mut i, "--repo")?)),
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        i += 1;
    }
    Ok(config)
}

fn git_root() -> Result<PathBuf, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("could not run git rev-parse: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

/// The actionable one-liner shown when a nested lockfile is stale. `workspace`
/// is the repo-relative nested-workspace directory (e.g. `liteinst-runtime-build`).
fn stale_message(workspace: &str) -> String {
    format!(
        "{workspace}/Cargo.lock is STALE vs its manifest. \
         Regenerate: (cd {workspace} && with-proxy cargo metadata --format-version 1 >/dev/null) \
         then commit {workspace}/Cargo.lock"
    )
}

/// Run `cargo metadata --locked` for one nested workspace. Returns Ok(()) when
/// the lockfile is fresh (rc=0), Err(captured stderr) when stale or otherwise
/// unresolvable (non-zero rc). A spawn failure (no cargo on PATH) is a hard
/// checker error.
fn probe_workspace(root: &Path, workspace: &str) -> Result<Result<(), String>, String> {
    let manifest = root.join(workspace).join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!(
            "nested workspace manifest not found: {}",
            manifest.display()
        ));
    }
    let output = Command::new("cargo")
        .args(["metadata", "--locked", "--format-version", "1"])
        .arg("--manifest-path")
        .arg(&manifest)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            format!("could not run cargo metadata for {workspace}: {error} (is cargo on PATH?)")
        })?;
    if output.status.success() {
        Ok(Ok(()))
    } else {
        Ok(Err(String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_string()))
    }
}

fn loud_header(title: &str) {
    eprintln!("======================================================================");
    eprintln!("NESTED LOCKFILE LINT: {title}");
    eprintln!("======================================================================");
}

fn run_with_config(config: Config) -> Result<i32, String> {
    let root = config.repo.clone().map_or_else(git_root, Ok)?;
    eprintln!(
        "Scope: checking {} nested Cargo workspace(s) for lockfile freshness ({}).",
        NESTED_WORKSPACES.len(),
        NESTED_WORKSPACES.join(", ")
    );

    let mut stale = false;
    for workspace in NESTED_WORKSPACES {
        match probe_workspace(&root, workspace)? {
            Ok(()) => {
                println!("OK: {workspace}/Cargo.lock is fresh versus its manifest.");
            }
            Err(cargo_stderr) => {
                stale = true;
                loud_header("NESTED Cargo.lock IS STALE - BLOCKED");
                eprintln!("{}", stale_message(workspace));
                if !cargo_stderr.is_empty() {
                    eprintln!("cargo metadata --locked reported:");
                    for line in cargo_stderr.lines() {
                        eprintln!("  {line}");
                    }
                }
            }
        }
    }

    if stale {
        eprintln!();
        eprintln!(
            "A nested workspace is NOT a member of the root Cargo workspace, so a root-level"
        );
        eprintln!(
            "`cargo update` or Reverie-pin bump does NOT refresh its Cargo.lock. Regenerate and"
        );
        eprintln!("commit the nested lockfile (see the per-file command above) before landing.");
        Ok(1)
    } else {
        println!(
            "All {} nested workspace lockfile(s) are fresh.",
            NESTED_WORKSPACES.len()
        );
        Ok(0)
    }
}

fn run() -> Result<i32, String> {
    run_with_config(parse_args()?)
}

fn main() {
    rust_script_prelude::init();
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            loud_header("CHECKER ERROR - BLOCKED");
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Output;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use super::*;

    /// Remove git's repository-location variables from `command`. Git exports
    /// them to hooks and `git rebase --exec` steps, and each overrides the
    /// working directory, so an inherited `GIT_DIR` would send a fixture's
    /// `git init` and commit into the caller's repository
    /// (https://github.com/rrnewton/hermit/issues/3362). The production
    /// scripts these tests run on a fixture call git from the fixture root, so
    /// they drop the same variables.
    fn without_repository_location(command: &mut Command) -> &mut Command {
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_PREFIX",
        ] {
            command.env_remove(name);
        }
        command
    }

    /// A git command for a scratch fixture.
    fn fixture_git() -> Command {
        let mut command = Command::new("git");
        without_repository_location(&mut command);
        command
    }

    fn split_validate_dry_run(args: &[&str]) -> std::process::Output {
        // `git_root` is the production lookup and follows an inherited
        // GIT_DIR, which would name the test's working directory instead.
        let root = fixture_git()
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
            .unwrap_or_else(|| {
                Path::new(file!())
                    .canonicalize()
                    .expect("checker source path")
                    .parent()
                    .and_then(Path::parent)
                    .expect("checker lives under the repository scripts directory")
                    .to_owned()
            });
        let mut command = Command::new(root.join("ci/hermetic/run-split-validate.sh"));
        without_repository_location(&mut command)
            .args(args)
            .arg("--dry-run")
            .current_dir(root)
            .output()
            .expect("run split-validate dry-run")
    }

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Copy, Debug)]
    enum FetchMutation {
        None,
        OmitPreparation,
        OmitResolution,
        OmitLockedFetch,
        OmitAgentUtils,
        OmitAgentUtilsNeutralCwd,
        OmitAgentUtilsLockedFetch,
    }

    struct ProductionFixture {
        base: PathBuf,
        root: PathBuf,
        fake_bin: PathBuf,
        journal: PathBuf,
    }

    impl Drop for ProductionFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn source_repo_root() -> PathBuf {
        Path::new(file!())
            .canonicalize()
            .expect("checker source path")
            .parent()
            .and_then(Path::parent)
            .expect("checker lives under the repository scripts directory")
            .to_owned()
    }

    fn write_executable(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create executable parent");
        }
        fs::write(path, contents).expect("write executable fixture");
        let mut permissions = fs::metadata(path).expect("fixture metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make fixture executable");
    }

    fn replace_exactly_once(source: &str, needle: &str, replacement: &str) -> String {
        assert_eq!(
            source.matches(needle).count(),
            1,
            "production mutation target must occur exactly once"
        );
        source.replacen(needle, replacement, 1)
    }

    const ROOT_LOCK_FIXTURE: &str = "version = 4\n# committed root lockfile fixture\n";

    fn production_fixture(mutation: FetchMutation) -> ProductionFixture {
        production_fixture_under(&env::temp_dir(), mutation)
    }

    /// A production fixture whose base directory is created under `parent`.
    fn production_fixture_under(parent: &Path, mutation: FetchMutation) -> ProductionFixture {
        let source_root = source_repo_root();
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let base = parent.join(format!(
            "split-validate-generated-fetch-{}-{sequence}",
            std::process::id()
        ));
        let root = base.join("repo");
        let fake_bin = base.join("bin");
        let journal = base.join("journal");
        fs::create_dir_all(root.join("ci/hermetic")).expect("create fixture repository");
        fs::create_dir_all(root.join("liteinst-runtime-build"))
            .expect("create nested workspace fixture");
        fs::create_dir_all(root.join("agent-utils/rs"))
            .expect("create Agent Utils workspace fixture");
        fs::create_dir_all(&fake_bin).expect("create fake binary directory");

        let mut split = fs::read_to_string(source_root.join("ci/hermetic/run-split-validate.sh"))
            .expect("read production split validator");
        let mut prepare = fs::read_to_string(source_root.join("ci/prepare-rust-scripts.sh"))
            .expect("read production rust-script producer");
        match mutation {
            FetchMutation::None => {}
            FetchMutation::OmitAgentUtils => {
                split = replace_exactly_once(&split, "    agent-utils/rs/Cargo.toml\n", "");
            }
            FetchMutation::OmitAgentUtilsNeutralCwd => {
                split = replace_exactly_once(
                    &split,
                    "                    cd /\n",
                    "                    : # mutation control: neutral Cargo cwd omitted\n",
                );
            }
            FetchMutation::OmitAgentUtilsLockedFetch => {
                split = replace_exactly_once(
                    &split,
                    "\"$cargo_bin\" fetch --locked \\\n",
                    "\"$cargo_bin\" fetch \\\n",
                );
            }
            FetchMutation::OmitPreparation => {
                split = replace_exactly_once(
                    &split,
                    "        CARGO_HOME=\"$cargo_home\" retry_fetch \"prepare-rust-scripts --fetch-only\" \\\n            host_fetch ./ci/prepare-rust-scripts.sh --fetch-only\n",
                    "        : # mutation control: generated workspace preparation omitted\n",
                );
            }
            FetchMutation::OmitResolution => {
                let block = r#"    if ! cargo generate-lockfile --manifest-path "$workspace_manifest" >"$output" 2>&1; then
        report_cargo_failure 'the generated rust-script workspace' "$workspace_manifest" "$output" \
            'resolve dependencies for' || exit $?
    fi
    cat "$output"
"#;
                prepare = replace_exactly_once(
                    &prepare,
                    block,
                    "    # mutation control: generated workspace resolution omitted\n",
                );
            }
            FetchMutation::OmitLockedFetch => {
                let block = r#"    if ! cargo fetch --locked --manifest-path "$workspace_manifest" >"$output" 2>&1; then
        report_cargo_failure 'the generated rust-script workspace' "$workspace_manifest" "$output" \
            'fetch dependencies for' || exit $?
    fi
    cat "$output"
"#;
                prepare = replace_exactly_once(
                    &prepare,
                    block,
                    "    # mutation control: generated workspace locked fetch omitted\n",
                );
            }
        }
        write_executable(&root.join("ci/hermetic/run-split-validate.sh"), &split);
        let retry = fs::read_to_string(source_root.join("ci/hermetic/retry-fetch.sh"))
            .expect("read production fetch retry helper");
        write_executable(&root.join("ci/hermetic/retry-fetch.sh"), &retry);
        let cargo_proxy = fs::read_to_string(source_root.join("ci/hermetic/cargo-proxy.sh"))
            .expect("read production Cargo proxy helper");
        write_executable(&root.join("ci/hermetic/cargo-proxy.sh"), &cargo_proxy);
        write_executable(&root.join("ci/prepare-rust-scripts.sh"), &prepare);
        // The producer runs its cargo builds through this wrapper, which execs
        // or, on a compiler crash, reruns them once.
        let crash_retry = fs::read_to_string(source_root.join("ci/retry-on-compiler-crash.sh"))
            .expect("read production compiler-crash retry wrapper");
        write_executable(&root.join("ci/retry-on-compiler-crash.sh"), &crash_retry);

        fs::write(
            root.join("ci/portable-shards.json"),
            r#"{
  "preflight_nodes": [],
  "check_nodes": [],
  "build_debug_nodes": [],
  "build_dbt_nodes": [],
  "build_aux_nodes": [],
  "debug_shards": [{"slug": "unit", "nodes": ["fixture.node"]}],
  "release_shards": [],
  "strict_compat_nodes": [],
  "e2e_nodes": [],
  "final_nodes": []
}
"#,
        )
        .expect("write shard fixture");
        fs::write(root.join("ci/expected-e2e-plan.json"), "{}\n").expect("write plan fixture");
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n")
            .expect("write root manifest fixture");
        fs::write(root.join("Cargo.lock"), ROOT_LOCK_FIXTURE).expect("write root lockfile fixture");
        fs::write(
            root.join("liteinst-runtime-build/Cargo.toml"),
            "[workspace]\nmembers = []\n",
        )
        .expect("write nested manifest fixture");
        fs::write(
            root.join("agent-utils/rs/Cargo.toml"),
            "[workspace]\nmembers = []\n",
        )
        .expect("write Agent Utils manifest fixture");
        fs::write(
            root.join("fixture.rs"),
            "#!/usr/bin/env -S rust-script --force\nfn main() {}\n",
        )
        .expect("write tracked rust-script fixture");
        // The producer also prepares the submodule rust-scripts named in
        // ci/rust-script-submodule-entrypoints.txt, beside this checkout's own
        // tracked entrypoints. The fixture names its own small one rather than
        // copying the real list, whose entrypoint the fixture doesn't hold and
        // the producer rightly refuses by name.
        fs::create_dir_all(root.join("reverie/scripts")).expect("create submodule fixture");
        fs::write(
            root.join("reverie/scripts/fixture.rs"),
            "#!/usr/bin/env -S rust-script --force\nfn main() {}\n",
        )
        .expect("write submodule rust-script fixture");
        fs::write(
            root.join("ci/rust-script-submodule-entrypoints.txt"),
            "# Fixture submodule entrypoints, as the producer reads them.\n\
             reverie/scripts/fixture.rs\n",
        )
        .expect("write submodule entrypoints fixture");

        write_executable(
            &root.join("ci/hermetic/assert-no-network.sh"),
            r#"#!/usr/bin/env bash
set -euo pipefail
printf 'network-probe\n' >>"${FIXTURE_JOURNAL:?}"
[[ ${1:-} == --expect-network ]]
"#,
        );
        write_executable(
            &root.join("ci/hermetic/run-in-pinned-root.sh"),
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ -n ${FIXTURE_PROXY_JOURNAL:-} ]]; then
    printf 'offline:%s:%s\n' "${CARGO_HTTP_PROXY+x}" "${CARGO_HTTP_PROXY:-}" >>"$FIXTURE_PROXY_JOURNAL"
fi
cargo_home=
while [[ $# -gt 0 ]]; do
    case $1 in
        --cargo-home) cargo_home=$2; shift 2 ;;
        *) shift ;;
    esac
done
[[ -f $cargo_home/generated-workspace-resolved ]] || {
    printf 'offline-missing-generated-resolution\n' >>"${FIXTURE_JOURNAL:?}"
    exit 91
}
[[ -f $cargo_home/generated-workspace-fetched ]] || {
    printf 'offline-missing-generated-fetch\n' >>"${FIXTURE_JOURNAL:?}"
    exit 92
}
[[ -f $cargo_home/agent-utils-workspace-fetched ]] || {
    printf 'offline-missing-agent-utils-fetch\n' >>"${FIXTURE_JOURNAL:?}"
    exit 94
}
printf 'offline-consumer\n' >>"${FIXTURE_JOURNAL:?}"
"#,
        );
        write_executable(
            &fake_bin.join("rust-script"),
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == --version ]]; then
    echo 'rust-script 0.35.0'
    exit 0
fi
package_dir=
while [[ $# -gt 0 ]]; do
    case $1 in
        --package) shift ;;
        --pkg-path) package_dir=$2; shift 2 ;;
        *) shift ;;
    esac
done
[[ -n $package_dir ]]
mkdir -p "$package_dir"
printf '[package]\nname = "fixture"\nversion = "0.0.0"\nedition = "2021"\n' >"$package_dir/Cargo.toml"
printf 'fn main() {}\n' >"$package_dir/main.rs"
printf 'rust-script-package\n' >>"${FIXTURE_JOURNAL:?}"
"#,
        );
        write_executable(
            &fake_bin.join("rustc"),
            r#"#!/usr/bin/env bash
set -euo pipefail
printf 'rustc 1.90.0 (fixture)\nbinary: rustc\ncommit-hash: fixture\n'
"#,
        );
        write_executable(
            &fake_bin.join("cargo"),
            r#"#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == -Z* ]]; then
    printf 'unstable-cargo-option:%s\n' "$*" >>"${FIXTURE_JOURNAL:?}"
    exit 96
fi
command_name=${1:-}
shift || true
if [[ $command_name == --version ]]; then
    printf '%s\n' "${FIXTURE_CARGO_VERSION:-cargo 1.100.0-nightly (fixture)}"
    exit 0
fi
manifest=
locked=0
while [[ $# -gt 0 ]]; do
    case $1 in
        --manifest-path) manifest=$2; shift 2 ;;
        --locked) locked=1; shift ;;
        *) shift ;;
    esac
done
if [[ -n ${FIXTURE_PROXY_JOURNAL:-} ]]; then
    printf '%s:%s:%s:%s:%s:%s\n' "$command_name" "$manifest" \
        "${CARGO_HTTP_PROXY+x}" "${CARGO_HTTP_PROXY:-}" \
        "${no_proxy:-}" "${NO_PROXY:-}" >>"$FIXTURE_PROXY_JOURNAL"
fi
case $command_name in
    config)
        printf 'cargo-config-invoked\n' >>"${FIXTURE_JOURNAL:?}"
        exit 95
        ;;
    metadata)
        printf 'generated-metadata\n' >>"${FIXTURE_JOURNAL:?}"
        for package_manifest in "${manifest%/*}"/*/Cargo.toml; do
            jq -n --arg manifest "$package_manifest" \
                '{manifest_path: $manifest, targets: [{kind: ["bin"], name: "fixture"}]}'
        done | jq -s '{packages: .}'
        ;;
    generate-lockfile)
        [[ $manifest == */hermit-rust-script-packages.*/Cargo.toml ]]
        : >"${manifest%/*}/Cargo.lock"
        : >"${CARGO_HOME:?}/generated-workspace-resolved"
        printf 'generated-resolve\n' >>"${FIXTURE_JOURNAL:?}"
        ;;
    fetch)
        [[ $locked -eq 1 ]]
        mkdir -p "${CARGO_HOME:?}/registry"
        if [[ $manifest == */hermit-rust-script-packages.*/Cargo.toml ]]; then
            [[ -f ${manifest%/*}/Cargo.lock ]]
            [[ -f $CARGO_HOME/generated-workspace-resolved ]]
            : >"$CARGO_HOME/generated-workspace-fetched"
            printf 'generated-locked-fetch\n' >>"${FIXTURE_JOURNAL:?}"
        elif [[ $manifest == */agent-utils/rs/Cargo.toml ]]; then
            [[ $PWD == / ]]
            [[ $CARGO_HOME == /* ]]
            [[ -z ${CARGO_BUILD_TARGET+x} && -z ${CARGO_TARGET_DIR+x} ]]
            [[ -f $manifest ]]
            : >"$CARGO_HOME/agent-utils-workspace-fetched"
            printf 'agent-utils-neutral-locked-fetch\n' >>"${FIXTURE_JOURNAL:?}"
        else
            printf 'committed-locked-fetch:%s\n' "$manifest" >>"${FIXTURE_JOURNAL:?}"
        fi
        ;;
    *)
        printf 'unexpected fake cargo command: %s\n' "$command_name" >&2
        exit 93
        ;;
esac
"#,
        );

        let init = fixture_git()
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .expect("initialize fixture repository");
        assert!(init.success());
        let add = fixture_git()
            .args(["add", "fixture.rs"])
            .current_dir(&root)
            .status()
            .expect("stage rust-script fixture");
        assert!(add.success());
        let commit = fixture_git()
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "-m",
                "fixture",
            ])
            .current_dir(&root)
            .status()
            .expect("commit rust-script fixture");
        assert!(commit.success());

        ProductionFixture {
            base,
            root,
            fake_bin,
            journal,
        }
    }

    /// The fixture's run-split-validate.sh, started so that no Cargo config
    /// file ABOVE the fixture's base directory can decide anything for it.
    /// Cargo, and so the proxy default under test, reads every parent
    /// directory's .cargo/config(.toml); a fixture under a home whose
    /// ~/.cargo/config.toml sets http.proxy otherwise fails every "no Cargo
    /// setting" expectation. ci/hermetic/tests/lib/isolate-cargo-ancestry.sh
    /// hides those files, or refuses by name when it cannot. It finds its own
    /// tools on this test's PATH, because some cases run the script on a
    /// restricted one.
    fn production_fixture_command(fixture: &ProductionFixture) -> Command {
        let mut command = Command::new(
            source_repo_root().join("ci/hermetic/tests/lib/isolate-cargo-ancestry.sh"),
        );
        command
            .arg(&fixture.base)
            .arg("--")
            .arg(fixture.root.join("ci/hermetic/run-split-validate.sh"))
            .env(
                "CARGO_ANCESTRY_TOOLS_PATH",
                env::var_os("PATH").expect("test PATH"),
            );
        production_fixture_command_on(fixture, command)
    }

    /// The same command without the isolation: the red control of
    /// production_host_fetch_hides_a_cargo_config_above_its_fixture.
    fn production_fixture_command_unisolated(fixture: &ProductionFixture) -> Command {
        let command = Command::new(fixture.root.join("ci/hermetic/run-split-validate.sh"));
        production_fixture_command_on(fixture, command)
    }

    fn production_fixture_command_on(fixture: &ProductionFixture, mut command: Command) -> Command {
        let path = env::join_paths(
            std::iter::once(fixture.fake_bin.clone())
                .chain(env::split_paths(&env::var_os("PATH").expect("test PATH"))),
        )
        .expect("join fixture PATH");
        without_repository_location(&mut command)
            .args(["--out", "phase-output", "--shards", "unit"])
            .current_dir(&fixture.root)
            .env("PATH", path)
            .env(
                "HERMIT_REAL_RUST_SCRIPT",
                fixture.fake_bin.join("rust-script"),
            )
            .env("FIXTURE_JOURNAL", &fixture.journal)
            .env("CARGO_BUILD_TARGET", "fixture-consumer-target")
            .env("CARGO_TARGET_DIR", "fixture-consumer-output");
        for key in [
            "CARGO_HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "http_proxy",
            "HTTP_PROXY",
            "no_proxy",
            "NO_PROXY",
            "FIXTURE_PROXY_JOURNAL",
            "FIXTURE_CARGO_VERSION",
            "FIXTURE_EXPLICIT_STABLE",
            "FIXTURE_TOOLCHAIN_JOURNAL",
        ] {
            command.env_remove(key);
        }
        command
    }

    fn run_production_fixture(mutation: FetchMutation) -> (Output, String) {
        let fixture = production_fixture(mutation);
        let output = production_fixture_command(&fixture)
            .output()
            .expect("run production split validator fixture");
        let journal = fs::read_to_string(&fixture.journal).unwrap_or_default();
        (output, journal)
    }

    fn journal_position(journal: &str, event: &str) -> usize {
        journal
            .lines()
            .position(|line| line == event)
            .unwrap_or_else(|| panic!("missing {event:?} in fixture journal:\n{journal}"))
    }

    #[test]
    fn production_prepare_reports_compiler_json_errors_without_publishing() {
        for kind in ["rendered", "message", "malformed"] {
            let fixture = production_fixture(FetchMutation::None);
            write_executable(
                &fixture.fake_bin.join("cargo"),
                r#"#!/usr/bin/env bash
set -euo pipefail
command_name=${1:?}
shift
manifest=
while [[ $# -gt 0 ]]; do
    case $1 in
        --manifest-path) manifest=$2; shift 2 ;;
        *) shift ;;
    esac
done
case $command_name in
    metadata)
        for package_manifest in "${manifest%/*}"/*/Cargo.toml; do
            jq -n --arg manifest "$package_manifest" \
                '{manifest_path: $manifest, targets: [{kind: ["bin"], name: "fixture"}]}'
        done | jq -s '{packages: .}'
        ;;
    clippy|build) exit 0 ;;
    test)
        case ${FIXTURE_DIAGNOSTIC_KIND:?} in
            rendered)
                printf '%s\n' '{"reason":"compiler-message","message":{"level":"error","rendered":"error[E9999]: fixture compiler type mismatch\n","message":"fixture plain detail"}}'
                ;;
            message)
                printf '%s\n' '{"reason":"compiler-message","message":{"level":"error","rendered":null,"message":"fixture plain detail"}}'
                ;;
            malformed) printf '%s\n' 'not compiler JSON' ;;
            *) exit 99 ;;
        esac
        echo 'cargo fixture: could not compile test due to 1 previous error' >&2
        exit 101
        ;;
    *) echo "unexpected fixture cargo command: $command_name" >&2; exit 99 ;;
esac
"#,
            );
            let published = fixture.root.join("target/ci/rust-scripts");
            fs::create_dir_all(&published).unwrap();
            fs::write(published.join("sentinel"), b"previous prepared artifacts").unwrap();
            let path = env::join_paths(
                std::iter::once(fixture.fake_bin.clone())
                    .chain(env::split_paths(&env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let mut producer = Command::new(fixture.root.join("ci/prepare-rust-scripts.sh"));
            let output = without_repository_location(&mut producer)
                .current_dir(&fixture.root)
                .env("PATH", path)
                .env(
                    "HERMIT_REAL_RUST_SCRIPT",
                    fixture.fake_bin.join("rust-script"),
                )
                .env("FIXTURE_JOURNAL", &fixture.journal)
                .env("FIXTURE_DIAGNOSTIC_KIND", kind)
                .output()
                .expect("run real producer with failed compiler fixture");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{kind}: {stderr}");
            assert!(
                stderr.contains("could not compile test due to 1 previous error"),
                "{stderr}"
            );
            assert!(stderr.contains("prepare-rust-scripts: FAIL"), "{stderr}");
            let cause = match kind {
                "rendered" => "error[E9999]: fixture compiler type mismatch",
                "message" => "fixture plain detail",
                "malformed" => "could not decode compiler diagnostics",
                _ => unreachable!(),
            };
            assert!(stderr.contains(cause), "{kind}: {stderr}");
            assert_eq!(
                fs::read(published.join("sentinel")).unwrap(),
                b"previous prepared artifacts"
            );
            assert_eq!(fs::read_dir(&published).unwrap().count(), 1);
            assert!(!published.join("stamp").exists());
            assert!(!published.join("manifest.tsv").exists());
        }
    }

    #[test]
    fn production_prepare_checks_against_the_committed_lockfile() {
        let fixture = production_fixture(FetchMutation::None);
        write_executable(
            &fixture.fake_bin.join("cargo"),
            r#"#!/usr/bin/env bash
set -euo pipefail
command_name=${1:?}
shift
manifest=
while [[ $# -gt 0 ]]; do
    case $1 in
        --manifest-path) manifest=$2; shift 2 ;;
        *) shift ;;
    esac
done
case $command_name in
    metadata)
        for package_manifest in "${manifest%/*}"/*/Cargo.toml; do
            jq -n --arg manifest "$package_manifest" \
                '{manifest_path: $manifest, targets: [{kind: ["bin"], name: "fixture"}]}'
        done | jq -s '{packages: .}'
        ;;
    clippy)
        [[ -n $manifest ]] || exit 0
        printf 'clippy-lock:' >>"${FIXTURE_JOURNAL:?}"
        cat "${manifest%/*}/Cargo.lock" >>"$FIXTURE_JOURNAL"
        exit 1
        ;;
    *) echo "unexpected fixture cargo command: $command_name" >&2; exit 99 ;;
esac
"#,
        );
        let path = env::join_paths(
            std::iter::once(fixture.fake_bin.clone())
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut producer = Command::new(fixture.root.join("ci/prepare-rust-scripts.sh"));
        let output = without_repository_location(&mut producer)
            .current_dir(&fixture.root)
            .env("PATH", path)
            .env(
                "HERMIT_REAL_RUST_SCRIPT",
                fixture.fake_bin.join("rust-script"),
            )
            .env("FIXTURE_JOURNAL", &fixture.journal)
            .output()
            .expect("run real producer with lock-recording cargo fixture");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        let journal = fs::read_to_string(&fixture.journal).unwrap_or_default();
        assert!(
            journal.contains(&format!("clippy-lock:{ROOT_LOCK_FIXTURE}")),
            "the generated workspace must resolve from the committed lockfile: {journal}"
        );
    }

    #[test]
    fn nested_workspace_list_is_non_empty() {
        assert!(
            !NESTED_WORKSPACES.is_empty(),
            "at least one nested workspace must be checked"
        );
    }

    #[test]
    fn liteinst_runtime_build_is_covered() {
        assert!(
            NESTED_WORKSPACES.contains(&"liteinst-runtime-build"),
            "the known nested workspace must be checked"
        );
    }

    #[test]
    fn hermetic_default_dry_run_covers_both_phases_and_nested_workspaces() {
        let output = split_validate_dry_run(&[]);
        assert!(
            output.status.success(),
            "split-validate dry-run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let marker = "cargo fetch --locked --manifest-path ";
        let stdout = String::from_utf8_lossy(&output.stdout);
        let source_root = source_repo_root();
        let actual = stdout
            .lines()
            .filter_map(|line| {
                line.split_once(marker).map(|(_, manifest)| {
                    Path::new(manifest)
                        .strip_prefix(&source_root)
                        .unwrap_or_else(|_| Path::new(manifest))
                        .to_string_lossy()
                        .into_owned()
                })
            })
            .collect::<BTreeSet<_>>();
        let expected = std::iter::once("Cargo.toml".to_owned())
            .chain(
                NESTED_WORKSPACES
                    .iter()
                    .map(|workspace| format!("{workspace}/Cargo.toml")),
            )
            .chain(std::iter::once("reverie/Cargo.toml".to_owned()))
            .chain(std::iter::once("agent-utils/rs/Cargo.toml".to_owned()))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            expected, actual,
            "the hermetic fetch phase must cover root, checked nested workspaces and the Agent Utils launcher workspace"
        );
        assert!(stdout.contains("-- fetch phase would run"));
        assert!(stdout.contains("-- offline phase would run"));
        assert!(stdout.contains("./ci/prepare-rust-scripts.sh --fetch-only"));
    }

    #[test]
    fn hermetic_fetch_only_dry_run_does_not_show_offline() {
        let output = split_validate_dry_run(&["--fetch-only"]);
        assert!(
            output.status.success(),
            "split-validate dry-run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("FETCH phase"));
        assert!(stdout.contains("-- fetch phase would run"));
        assert!(stdout.contains("cargo fetch --locked"));
        assert!(stdout.contains("./ci/prepare-rust-scripts.sh --fetch-only"));
        assert!(!stdout.contains("OFFLINE phase"));
        assert!(!stdout.contains("-- offline phase would run"));
    }

    #[test]
    fn hermetic_offline_dry_run_does_not_show_a_fetch() {
        let output = split_validate_dry_run(&["--offline-only"]);
        assert!(
            output.status.success(),
            "split-validate dry-run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("OFFLINE phase"));
        assert!(stdout.contains("-- offline phase would run"));
        assert!(!stdout.contains("FETCH phase"));
        assert!(!stdout.contains("-- fetch phase would run"));
        assert!(!stdout.contains("cargo fetch --locked"));
    }

    #[test]
    fn production_split_resolves_and_fetches_generated_workspace_before_offline_use() {
        let (output, journal) = run_production_fixture(FetchMutation::None);
        assert!(
            output.status.success(),
            "production split fixture failed:\nstdout:\n{}\nstderr:\n{}\njournal:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            journal
        );

        let network = journal_position(&journal, "network-probe");
        let metadata = journal_position(&journal, "generated-metadata");
        let resolve = journal_position(&journal, "generated-resolve");
        let fetch = journal_position(&journal, "generated-locked-fetch");
        let offline = journal_position(&journal, "offline-consumer");
        assert!(
            network < metadata && metadata < resolve && resolve < fetch && fetch < offline,
            "generated workspace preparation must finish before the offline consumer:\n{journal}"
        );
    }

    #[test]
    fn production_split_fails_if_any_generated_workspace_fetch_call_is_removed() {
        for mutation in [
            FetchMutation::OmitPreparation,
            FetchMutation::OmitResolution,
            FetchMutation::OmitLockedFetch,
        ] {
            let (output, journal) = run_production_fixture(mutation);
            assert!(
                !output.status.success(),
                "{mutation:?} unexpectedly reached a successful offline consumer:\n{journal}"
            );
            assert!(
                !journal.lines().any(|line| line == "offline-consumer"),
                "{mutation:?} reached the offline consumer without complete generated-workspace preparation:\n{journal}"
            );
        }
    }

    #[test]
    fn production_split_fetches_agent_utils_in_its_launcher_config_scope() {
        let (output, journal) = run_production_fixture(FetchMutation::None);
        assert!(output.status.success(), "{output:?}\n{journal}");
        let root = journal_position(&journal, "committed-locked-fetch:Cargo.toml");
        let liteinst = journal_position(
            &journal,
            "committed-locked-fetch:liteinst-runtime-build/Cargo.toml",
        );
        let agent_utils = journal_position(&journal, "agent-utils-neutral-locked-fetch");
        let generated = journal_position(&journal, "generated-locked-fetch");
        let offline = journal_position(&journal, "offline-consumer");
        assert!(root < liteinst && liteinst < agent_utils && agent_utils < generated);
        assert!(generated < offline);
    }

    #[test]
    fn production_split_refuses_incomplete_or_misconfigured_agent_utils_fetch() {
        for mutation in [
            FetchMutation::OmitAgentUtils,
            FetchMutation::OmitAgentUtilsNeutralCwd,
            FetchMutation::OmitAgentUtilsLockedFetch,
        ] {
            let (output, journal) = run_production_fixture(mutation);
            assert!(
                !output.status.success(),
                "{mutation:?}: {output:?}\n{journal}"
            );
            assert!(
                !journal.lines().any(|line| line == "offline-consumer"),
                "{mutation:?} reached offline consumption: {journal}"
            );
        }
    }

    #[test]
    fn production_host_fetch_preserves_proxy_choices_and_offline_environment() {
        // Exercise the real split script and generated-workspace preparation,
        // observing their child environments rather than a copied selector.
        type ProxyVariables<'a> = &'a [(&'a str, &'a str)];
        let cases: &[(ProxyVariables<'_>, Option<&str>)] = &[
            (&[], None),
            (
                &[("https_proxy", "https://lower.invalid")],
                Some("https://lower.invalid"),
            ),
            (
                &[("HTTPS_PROXY", "https://upper.invalid")],
                Some("https://upper.invalid"),
            ),
            (
                &[
                    ("https_proxy", "https://lower.invalid"),
                    ("HTTPS_PROXY", "https://upper.invalid"),
                ],
                Some("https://lower.invalid"),
            ),
            (
                &[
                    ("https_proxy", ""),
                    ("HTTPS_PROXY", "https://upper.invalid"),
                ],
                Some("https://upper.invalid"),
            ),
            (&[("https_proxy", "")], None),
            (&[("http_proxy", "http://http-only.invalid")], None),
            (&[("HTTP_PROXY", "http://uppercase-http.invalid")], None),
            (
                &[
                    ("CARGO_HTTP_PROXY", "https://cargo.invalid"),
                    ("https_proxy", "https://lower.invalid"),
                ],
                Some("https://cargo.invalid"),
            ),
            (
                &[
                    ("CARGO_HTTP_PROXY", ""),
                    ("https_proxy", "https://lower.invalid"),
                ],
                Some(""),
            ),
        ];
        for (environment, expected) in cases {
            let fixture = production_fixture(FetchMutation::None);
            let proxy_journal = fixture.base.join("proxy-journal");
            let mut command = production_fixture_command(&fixture);
            command
                .env("FIXTURE_PROXY_JOURNAL", &proxy_journal)
                .env("no_proxy", "localhost,.lower.invalid")
                .env("NO_PROXY", ".upper.invalid");
            for (key, value) in *environment {
                command.env(key, value);
            }
            let output = command.output().unwrap();
            let journal = fs::read_to_string(&proxy_journal).unwrap_or_default();
            assert!(
                output.status.success(),
                "{environment:?}: {output:?}\n{journal}"
            );
            let rows = journal.lines().collect::<Vec<_>>();
            assert_eq!(
                rows.len(),
                8,
                "all seven Cargo operations plus offline: {journal}"
            );
            for (row, prefix) in rows[..7].iter().zip([
                "fetch:Cargo.toml:",
                "fetch:reverie/Cargo.toml:",
                "fetch:liteinst-runtime-build/Cargo.toml:",
                "fetch:",
                "metadata:",
                "generate-lockfile:",
                "fetch:",
            ]) {
                assert!(row.starts_with(prefix), "{journal}");
                let suffix = format!(
                    ":{}:{}:localhost,.lower.invalid:.upper.invalid",
                    if expected.is_some() { "x" } else { "" },
                    expected.unwrap_or("")
                );
                assert!(row.ends_with(&suffix), "{environment:?}: {journal}");
            }
            assert!(rows[3].contains("/agent-utils/rs/Cargo.toml:"), "{journal}");
            assert!(
                rows[6].contains("/hermit-rust-script-packages."),
                "{journal}"
            );
            let original = environment
                .iter()
                .find(|(key, _)| *key == "CARGO_HTTP_PROXY");
            assert_eq!(
                rows[7],
                format!(
                    "offline:{}:{}",
                    if original.is_some() { "x" } else { "" },
                    original.map_or("", |(_, value)| *value)
                )
            );
        }
    }

    #[test]
    fn production_host_fetch_respects_cargo_config_proxy_in_each_cargo_cwd() {
        // Cargo's own http.proxy, in each form and file Cargo reads, wins over
        // the environment's. The decision is made in each fetch's own cwd: a
        // repository (or parent) config does not reach the neutral Agent Utils
        // fetch at /, while a CARGO_HOME config reaches every fetch.
        for content in [
            "[http]\nproxy = \"https://configured.invalid\"\n",
            "http.proxy = \"https://configured.invalid\"\n",
            "http = { proxy = \"\" }\n",
        ] {
            for (location, reaches_neutral) in [
                ("repo/.cargo/config.toml", false),
                ("repo/.cargo/config", false),
                (".cargo/config.toml", false),
                ("repo/phase-output/cargo/config.toml", true),
            ] {
                let fixture = production_fixture(FetchMutation::None);
                let file = fixture.base.join(location);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, content).unwrap();
                let proxy_journal = fixture.base.join("proxy-journal");
                let output = production_fixture_command(&fixture)
                    .env("FIXTURE_PROXY_JOURNAL", &proxy_journal)
                    .env("https_proxy", "https://environment.invalid")
                    .output()
                    .unwrap();
                let journal = fs::read_to_string(&proxy_journal).unwrap_or_default();
                assert!(
                    output.status.success(),
                    "{location} {content:?}: {output:?}\n{journal}"
                );
                // Named as the decision found it: the physical path for a
                // file above the cwd, CARGO_HOME as given for the Cargo home.
                let named = if reaches_neutral {
                    "phase-output/cargo/config.toml".to_owned()
                } else {
                    fixture
                        .base
                        .canonicalize()
                        .unwrap()
                        .join(location)
                        .display()
                        .to_string()
                };
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains(&format!(
                        "{named} sets Cargo's http.proxy; applying nothing"
                    )),
                    "{location}: {stderr}"
                );
                let rows = journal.lines().collect::<Vec<_>>();
                assert_eq!(rows.len(), 8, "{journal}");
                for (index, row) in rows[..7].iter().enumerate() {
                    let respected = index != 3 || reaches_neutral;
                    let suffix = if respected {
                        "::::"
                    } else {
                        ":x:https://environment.invalid::"
                    };
                    assert!(
                        row.ends_with(suffix),
                        "{location} {content:?} row {index}: {journal}"
                    );
                }
                assert_eq!(rows[7], "offline::");
                let operations = fs::read_to_string(&fixture.journal).unwrap();
                assert!(!operations.contains("cargo-config-invoked"), "{operations}");
            }
        }
    }

    #[test]
    fn production_host_fetch_refuses_unreadable_cargo_config() {
        // A Cargo config path that exists but cannot be read leaves Cargo's
        // own proxy choice unknown: refuse before any fetch rather than guess.
        let fixture = production_fixture(FetchMutation::None);
        fs::create_dir_all(fixture.root.join(".cargo/config.toml")).unwrap();
        let proxy_journal = fixture.base.join("proxy-journal");
        let output = production_fixture_command(&fixture)
            .env("FIXTURE_PROXY_JOURNAL", &proxy_journal)
            .env("https_proxy", "https://environment.invalid")
            .env("HERMETIC_FETCH_ATTEMPTS", "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr
                .contains(".cargo/config.toml, so whether Cargo has its own http.proxy is unknown"),
            "{stderr}"
        );
        assert!(
            !proxy_journal.exists(),
            "no fetch or offline execution after a refused proxy decision"
        );
        // An already-fetched offline-only invocation must not inspect or
        // synthesize host proxy configuration at all.
        let cargo_home = fixture.root.join("phase-output/cargo");
        fs::create_dir_all(cargo_home.join("registry")).unwrap();
        for marker in [
            "generated-workspace-resolved",
            "generated-workspace-fetched",
            "agent-utils-workspace-fetched",
        ] {
            fs::write(cargo_home.join(marker), "").unwrap();
        }
        let offline = production_fixture_command(&fixture)
            .arg("--offline-only")
            .env("FIXTURE_PROXY_JOURNAL", &proxy_journal)
            .env("https_proxy", "https://environment.invalid")
            .output()
            .unwrap();
        assert!(offline.status.success(), "{offline:?}");
        assert_eq!(fs::read_to_string(&proxy_journal).unwrap(), "offline::\n");
    }

    #[test]
    fn production_host_fetch_keeps_selected_cargo_with_relative_path_entry() {
        let fixture = production_fixture(FetchMutation::None);
        let proxy_journal = fixture.base.join("proxy-journal");
        let path = env::join_paths(
            std::iter::once(PathBuf::from("../bin"))
                .chain(env::split_paths(&env::var_os("PATH").expect("test PATH"))),
        )
        .unwrap();
        let output = production_fixture_command(&fixture)
            .env("PATH", path)
            .env("FIXTURE_PROXY_JOURNAL", &proxy_journal)
            .env("https_proxy", "https://environment.invalid")
            .output()
            .unwrap();
        let journal = fs::read_to_string(&proxy_journal).unwrap_or_default();
        assert!(output.status.success(), "{output:?}\n{journal}");
        let rows = journal.lines().collect::<Vec<_>>();
        assert_eq!(rows.len(), 8, "{journal}");
        for row in &rows[..7] {
            assert!(
                row.ends_with(":x:https://environment.invalid::"),
                "{journal}"
            );
        }
        assert!(rows[3].contains("/agent-utils/rs/Cargo.toml:"), "{journal}");
        assert_eq!(rows[7], "offline::");
    }

    fn install_rustup_fixture(fixture: &ProductionFixture, hardlink: bool) {
        let cargo = fs::read_to_string(fixture.fake_bin.join("cargo")).unwrap();
        for name in ["nightly", "stable"] {
            let marker = format!(
                "set -euo pipefail\nprintf '{name}:%s:%s\\n' \"$PWD\" \"$*\" >>\"${{FIXTURE_TOOLCHAIN_JOURNAL:?}}\"\n"
            );
            let mut implementation = replace_exactly_once(&cargo, "set -euo pipefail\n", &marker);
            if name == "stable" {
                implementation = replace_exactly_once(
                    &implementation,
                    "if [[ ${1:-} == -Z* ]]; then\n",
                    "FIXTURE_CARGO_VERSION='cargo 1.99.0 (fixture)'\nif [[ ${1:-} == -Z* ]]; then\n",
                );
            }
            write_executable(
                &fixture.fake_bin.join(format!("{name}-cargo")),
                &implementation,
            );
        }
        write_executable(
            &fixture.fake_bin.join("rustup"),
            r#"#!/usr/bin/env bash
set -euo pipefail
bin=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
if [[ ${0##*/} == rustup ]]; then
    [[ $1 == which && $2 == cargo && $PWD != / ]]
    if [[ ${FIXTURE_EXPLICIT_STABLE:-0} == 1 ]]; then
        printf '%s/stable-cargo\n' "$bin"
    else
        printf '%s/nightly-cargo\n' "$bin"
    fi
elif [[ $PWD == / || ${FIXTURE_EXPLICIT_STABLE:-0} == 1 ]]; then
    exec "$bin/stable-cargo" "$@"
else
    exec "$bin/nightly-cargo" "$@"
fi
"#,
        );
        fs::remove_file(fixture.fake_bin.join("cargo")).unwrap();
        if hardlink {
            fs::hard_link(
                fixture.fake_bin.join("rustup"),
                fixture.fake_bin.join("cargo"),
            )
            .unwrap();
        } else {
            std::os::unix::fs::symlink("rustup", fixture.fake_bin.join("cargo")).unwrap();
        }
    }

    #[test]
    fn production_host_fetch_keeps_rustup_toolchain_choices() {
        // The proxy decision asks no Cargo (and so no toolchain) anything, and
        // each fetch keeps the Cargo its rustup shim selects: the neutral
        // Agent Utils fetch at / keeps the default toolchain.
        for (explicit_stable, hardlink) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let fixture = production_fixture(FetchMutation::None);
            install_rustup_fixture(&fixture, hardlink);
            let toolchains = fixture.base.join("toolchain-journal");
            let proxies = fixture.base.join("proxy-journal");
            let output = production_fixture_command(&fixture)
                .env("https_proxy", "https://environment.invalid")
                .env("FIXTURE_TOOLCHAIN_JOURNAL", &toolchains)
                .env("FIXTURE_PROXY_JOURNAL", &proxies)
                .env(
                    "FIXTURE_EXPLICIT_STABLE",
                    if explicit_stable { "1" } else { "0" },
                )
                .output()
                .unwrap();
            let journal = fs::read_to_string(&toolchains).unwrap_or_default();
            assert!(output.status.success(), "{output:?}\n{journal}");
            assert!(!journal.contains("config"), "{journal}");
            assert!(!journal.contains("-Z"), "{journal}");
            assert!(!journal.contains("--version"), "{journal}");
            let stable = journal
                .lines()
                .filter(|row| row.starts_with("stable:"))
                .collect::<Vec<_>>();
            if explicit_stable {
                assert!(!journal.contains("nightly:"), "{journal}");
            } else {
                assert_eq!(stable.len(), 1, "{journal}");
            }
            assert!(
                stable.iter().any(|row| row
                    .starts_with("stable:/:fetch --locked --manifest-path ")
                    && row.ends_with("/agent-utils/rs/Cargo.toml")),
                "{journal}"
            );
            let proxy_journal = fs::read_to_string(&proxies).unwrap();
            let rows = proxy_journal.lines().collect::<Vec<_>>();
            assert_eq!(rows.len(), 8, "{proxy_journal}");
            for row in &rows[..7] {
                assert!(
                    row.ends_with(":x:https://environment.invalid::"),
                    "{proxy_journal}"
                );
            }
            assert_eq!(rows[7], "offline::");
        }
    }

    #[test]
    fn production_host_fetch_applies_the_proxy_default_with_a_stable_cargo() {
        // The pinned toolchain is stable. The nightly-only check this replaced
        // never ran there, so a cold fetch went through Git's http.proxy; the
        // default must apply with a stable Cargo, and an explicit
        // CARGO_HTTP_PROXY, even an empty one, must still win.
        for explicit_proxy in [None, Some("https://explicit.invalid"), Some("")] {
            let fixture = production_fixture(FetchMutation::None);
            let proxies = fixture.base.join("proxy-journal");
            let mut command = production_fixture_command(&fixture);
            command
                .env("https_proxy", "https://environment.invalid")
                .env("FIXTURE_CARGO_VERSION", "cargo 1.97.1 (fixture)")
                .env("FIXTURE_PROXY_JOURNAL", &proxies);
            if let Some(value) = explicit_proxy {
                command.env("CARGO_HTTP_PROXY", value);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let branch = if explicit_proxy.is_some() {
                "CARGO_HTTP_PROXY is already set in the environment"
            } else {
                "exported CARGO_HTTP_PROXY from the environment's https proxy"
            };
            assert!(stderr.contains(branch), "{stderr}");
            let journal = fs::read_to_string(&proxies).unwrap();
            let rows = journal.lines().collect::<Vec<_>>();
            assert_eq!(rows.len(), 8, "{journal}");
            let value = explicit_proxy.unwrap_or("https://environment.invalid");
            for row in &rows[..7] {
                assert!(row.ends_with(&format!(":x:{value}::")), "{journal}");
            }
            let present = if explicit_proxy.is_some() { "x" } else { "" };
            assert_eq!(
                rows[7],
                format!("offline:{present}:{}", explicit_proxy.unwrap_or(""))
            );
        }
    }

    #[test]
    fn production_host_fetch_hides_a_cargo_config_above_its_fixture() {
        // A Cargo config above the fixture, standing in for a
        // host's ~/.cargo/config.toml, decides for every Cargo started below
        // it, as Cargo reads it. Unhidden, it captures the proxy decision (the
        // red control); through production_fixture_command it is hidden, and
        // the default applies as on a clean host.
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let planted = env::temp_dir().join(format!(
            "split-validate-planted-ancestor-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(planted.join(".cargo")).unwrap();
        fs::write(
            planted.join(".cargo/config.toml"),
            "[http]\nproxy = \"http://planted-ancestor.invalid\"\n",
        )
        .unwrap();
        // The default names the file by its physical path.
        let planted_config = planted.join(".cargo/config.toml").canonicalize().unwrap();
        let fixture = production_fixture_under(&planted, FetchMutation::None);
        for isolated in [false, true] {
            let proxies = fixture.base.join(format!("proxy-journal-{isolated}"));
            let mut command = if isolated {
                production_fixture_command(&fixture)
            } else {
                production_fixture_command_unisolated(&fixture)
            };
            command
                .env("https_proxy", "https://environment.invalid")
                .env("FIXTURE_CARGO_VERSION", "cargo 1.97.1 (fixture)")
                .env("FIXTURE_PROXY_JOURNAL", &proxies);
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let journal = fs::read_to_string(&proxies).unwrap();
            let rows = journal.lines().collect::<Vec<_>>();
            assert_eq!(rows.len(), 8, "{journal}");
            let planted_decides = format!(
                "{} sets Cargo's http.proxy; applying nothing",
                planted_config.display()
            );
            if isolated {
                assert!(!stderr.contains(&planted_decides), "{stderr}");
                assert!(
                    stderr.contains("exported CARGO_HTTP_PROXY from the environment's https proxy"),
                    "{stderr}"
                );
                for row in &rows[..7] {
                    assert!(
                        row.ends_with(":x:https://environment.invalid::"),
                        "{journal}"
                    );
                }
            } else {
                assert!(stderr.contains(&planted_decides), "{stderr}");
                assert!(
                    rows[..7]
                        .iter()
                        .any(|row| !row.ends_with(":x:https://environment.invalid::")),
                    "{journal}"
                );
            }
        }
        drop(fixture);
        let _ = fs::remove_dir_all(&planted);
    }

    fn check_unresolved_rustup_fetch(mismatched: bool) {
        for explicit_proxy in [None, Some("https://explicit.invalid"), Some("")] {
            let fixture = production_fixture(FetchMutation::None);
            install_rustup_fixture(&fixture, true);
            // Retain the hardlinked Cargo proxy without a matching rustup
            // name. Do not accidentally discover the host's real rustup.
            fs::remove_file(fixture.fake_bin.join("rustup")).unwrap();
            let utilities = fixture.base.join("utilities");
            fs::create_dir(&utilities).unwrap();
            for name in [
                "awk",
                "bash",
                "cat",
                "cut",
                "dirname",
                "flock",
                "git",
                "grep",
                "jq",
                "mkdir",
                "mktemp",
                "realpath",
                "rm",
                "sh",
                "sha256sum",
                "sort",
                "tr",
                "wc",
            ] {
                let executable = env::split_paths(&env::var_os("PATH").expect("test PATH"))
                    .map(|directory| directory.join(name))
                    .find(|path| {
                        path.is_file()
                            && fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
                    })
                    .unwrap_or_else(|| panic!("required fixture utility: {name}"))
                    .canonicalize()
                    .unwrap();
                std::os::unix::fs::symlink(executable, utilities.join(name)).unwrap();
            }
            if mismatched {
                write_executable(
                    &utilities.join("rustup"),
                    "#!/usr/bin/env bash\nprintf 'foreign-rustup-invoked\\n' >>\"${FIXTURE_JOURNAL:?}\"\nexit 67\n",
                );
            }
            let path = env::join_paths([&fixture.fake_bin, &utilities]).unwrap();
            let discovered = Command::new(utilities.join("bash"))
                .args(["-c", "command -v rustup"])
                .env("PATH", &path)
                .output()
                .unwrap();
            assert_eq!(discovered.status.success(), mismatched, "{discovered:?}");
            if mismatched {
                assert_eq!(
                    String::from_utf8(discovered.stdout).unwrap().trim(),
                    utilities.join("rustup").to_str().unwrap()
                );
            }

            let toolchains = fixture.base.join("toolchain-journal");
            let proxies = fixture.base.join("proxy-journal");
            let mut command = production_fixture_command(&fixture);
            command
                .env("PATH", path)
                .env("https_proxy", "https://environment.invalid")
                .env("no_proxy", "localhost")
                .env("NO_PROXY", "bypass.invalid")
                .env("FIXTURE_TOOLCHAIN_JOURNAL", &toolchains)
                .env("FIXTURE_PROXY_JOURNAL", &proxies);
            if let Some(value) = explicit_proxy {
                command.env("CARGO_HTTP_PROXY", value);
            }
            let output = command.output().unwrap();
            let journal = fs::read_to_string(&toolchains).unwrap_or_default();
            assert!(output.status.success(), "{output:?}\n{journal}");
            // No Cargo is asked anything to decide the proxy.
            assert!(!journal.contains("-Z"), "{journal}");
            assert!(!journal.contains("config"), "{journal}");
            assert!(!journal.contains("--version"), "{journal}");
            let neutral_fetches = journal
                .lines()
                .filter(|row| row.starts_with("stable:/:fetch --locked --manifest-path "))
                .collect::<Vec<_>>();
            assert_eq!(neutral_fetches.len(), 1, "{journal}");
            assert!(neutral_fetches[0].ends_with("/agent-utils/rs/Cargo.toml"));
            let proxy_journal = fs::read_to_string(&proxies).unwrap();
            let rows = proxy_journal.lines().collect::<Vec<_>>();
            assert_eq!(rows.len(), 8, "{proxy_journal}");
            let expected = explicit_proxy.unwrap_or("https://environment.invalid");
            for row in &rows[..7] {
                assert!(
                    row.ends_with(&format!(":x:{expected}:localhost:bypass.invalid")),
                    "{proxy_journal}"
                );
            }
            let present = if explicit_proxy.is_some() { "x" } else { "" };
            assert_eq!(
                rows[7],
                format!("offline:{present}:{}", explicit_proxy.unwrap_or(""))
            );
            let operations = fs::read_to_string(&fixture.journal).unwrap();
            assert!(operations.contains("offline-consumer"), "{operations}");
            assert!(
                !operations.contains("foreign-rustup-invoked"),
                "{operations}"
            );
        }
    }

    #[test]
    fn production_host_fetch_with_missing_rustup_keeps_original_neutral_fetch() {
        check_unresolved_rustup_fetch(false);
    }

    #[test]
    fn production_host_fetch_with_mismatched_rustup_keeps_original_neutral_fetch() {
        check_unresolved_rustup_fetch(true);
    }

    #[test]
    fn hermetic_dry_run_refuses_both_phase_only_flags() {
        let output = split_validate_dry_run(&["--fetch-only", "--offline-only"]);
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("--fetch-only and --offline-only cannot be combined")
        );
    }

    #[test]
    fn stale_message_names_the_file_and_regenerate_command() {
        let message = stale_message("liteinst-runtime-build");
        assert!(message.contains("liteinst-runtime-build/Cargo.lock is STALE"));
        assert!(message.contains("cargo metadata --format-version 1"));
        assert!(message.contains("then commit liteinst-runtime-build/Cargo.lock"));
    }

    #[test]
    fn stale_message_uses_repo_relative_paths_only() {
        // Portability: no absolute/owner-specific paths in the guidance.
        let message = stale_message("liteinst-runtime-build");
        assert!(!message.contains("/home/"));
        assert!(!message.contains('\t'));
    }

    #[test]
    fn missing_manifest_is_a_hard_checker_error() {
        let root = env::temp_dir().join(format!(
            "check-nested-lockfiles-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        let result = probe_workspace(&root, "does-not-exist");
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            result.is_err(),
            "a missing nested manifest must be a hard checker error, not a silent pass"
        );
    }

    #[test]
    fn help_states_the_checker_scope() {
        let help = usage();
        assert!(help.contains("nested Cargo workspace"));
        assert!(help.contains("--locked"));
    }
}
