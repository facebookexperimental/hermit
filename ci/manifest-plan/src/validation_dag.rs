/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Refresh and audit the generated partition of the committed validation DAG.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use dagrun::io::dag_from_json;
use dagrun::io::dag_to_json;
use dagrun::model::DagConfig;
use dagrun::model::DagManifest;
use dagrun::model::ResultManifest;
use dagrun::model::Step;
use dagrun::model::result_manifest_owner;
use dagrun::select_steps_by_labels;
use serde::Deserialize;

use crate::runner::E2E_KERNEL_VERSION_ENV;
use crate::runner::E2E_MACHINE_SHORTNAME_ENV;
use crate::validation_dag_static::BUCK_DAEMON_RESOURCE;
use crate::validation_dag_static::StructuredResultProducerKind;

pub const OUTPUT: &str = "ci/dag/validate.json";
const EXPECTED_PLAN: &str = "ci/expected-e2e-plan.json";
const SUPER_REPETITIONS: &str = "20";
const PINNED_ROOT_FETCH_TAG: &str = "setup.pinned_root_fetch";
/// The three isolation-matrix nodes, which hash the declared
/// installation build.workspace_in_pinned_root stages (dh-j8eb7).
const ISOLATION_MATRIX_TAGS: [&str; 3] = [
    "test.isolation_matrix_ptrace_runtime",
    "test.isolation_matrix_dbt_in_guest",
    "privileged-test.isolation_matrix_kvm",
];
const PINNED_ROOT_FETCH_COMMAND: &str = "seed=(); if [ -n \"${CARGO_HOME:-}\" ]; then seed=(--seed-cargo \"$CARGO_HOME\"); fi; ./ci/hermetic/run-split-validate.sh --fetch-only \"${seed[@]}\"";
const DAGRUN_PREPARE_COMMAND: &str = "AGENT_UTILS_RS_ENSURE_ONLY=1 ./agent-utils/rs/bin/dagrun && ";
/// The rust-script producer invocation, and its pinned-root form. No pinned-root node
/// runs a script's test harness (check.script_unit_tests runs them on the host), and
/// the host producer runs clippy over the same sources with the same compiler, so the
/// pinned-root twin builds the release executables alone. Measured 2026-10-17, cold at
/// CARGO_BUILD_JOBS=8: clippy 106 CPU-s, release plus harnesses 1,138 CPU-s (roughly a
/// third of it the debug harness build), of the producer's 1,184-1,287 CPU-s per run.
const RUST_SCRIPT_PRODUCER_INVOCATION: &str = "./ci/prepare-rust-scripts.sh";
const RUST_SCRIPT_PRODUCER_RELEASE_ONLY_INVOCATION: &str =
    "./ci/prepare-rust-scripts.sh --release-only";
pub(super) const PIN_GATE_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; hermit_run_pin_check() { if [ -n "${HERMIT_REVERIE_AUTHORITY_MIRROR:-}" ]; then "$@" --authority-mirror "$HERMIT_REVERIE_AUTHORITY_MIRROR"; elif command -v with-proxy >/dev/null 2>&1; then with-proxy "$@"; else "$@"; fi; }; hermit_run_pin_check ./ci/run-reverie-pin-check.sh --repo "$PWD""#;
pub(super) const CARGO_LOCK_GATE_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; hermit_run_lock_check() { if command -v with-proxy >/dev/null 2>&1; then with-proxy "$@"; else "$@"; fi; }; hermit_run_lock_check ./ci/run-cargo-lock-check.sh --repo "$PWD""#;
const LINT_CHECKS_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; ./ci/lint-checks-node.sh"#;

/// Literal argv rendering only, not admission authority. The driver retains its
/// private authenticated slot proof and checks the complete derived graph.
pub fn admitted_pin_command(tag: &str, floor: Option<&str>) -> Result<Option<String>, String> {
    let (base, flag) = match tag {
        "pre.reverie_pin" | "pre.reverie_pin_on_host" => (PIN_GATE_COMMAND, "--base-ref"),
        "check.lint_checks" => (LINT_CHECKS_COMMAND, "--reverie-pin-base-ref"),
        other if other.starts_with("pre.reverie_pin") => {
            return Err(format!("unknown pin node {other}"));
        }
        _ => return Ok(None),
    };
    match floor {
        Some(sha) if crate::ledger::admission_hex(sha, 40) => {
            Ok(Some(format!("{base} {flag} '{sha}'")))
        }
        Some(_) => Err("pin command requires one literal full lowercase SHA".into()),
        None => Ok(Some(base.into())),
    }
}
const OUTCOME_CONSUMERS_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; ./ci/check-outcome-consumers-node.sh"#;
/// The accept arm of the canonical ledger adapter contract needs the dev-hermit
/// parent adapter, so it runs as its own node in the `full` lane only (the lane
/// whose checkouts are nested under the parent) and as a direct python3 command,
/// because make would turn its exit 75 (no_result) into a failure.
/// scripts/test_validate_stop_paths.py --exclude-canonical-adapter-accept-arm
/// checks the same ownership from the committed JSON at run time.
const CANONICAL_ADAPTER_ACCEPT_TAG: &str = "check.canonical_adapter_accept";
const CANONICAL_ADAPTER_ACCEPT_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; python3 ./scripts/test_validate_stop_paths.py --canonical-adapter-accept-arm-only"#;
const PINNED_ROOT_TWIN_SUFFIX: &str = "_in_pinned_root";

/// The pinned-root workspace producer is two nodes. The compile node runs the
/// Cargo half of `build.workspace` and needs no rust-script tool, so it starts
/// beside `build.rust_scripts_in_pinned_root` instead of after it. The prepare
/// node keeps the producer's tag, so every consumer still names it, and runs
/// `./ci/nextest-binaries.rs prepare` and then the ordinary Detcore package
/// finalizer. The preparation needs the prebuilt rust-script tools.
pub const PINNED_WORKSPACE_COMPILE_TAG: &str = "build.workspace_compile_in_pinned_root";
pub const PINNED_WORKSPACE_PREPARE_TAG: &str = "build.workspace_in_pinned_root";
/// The native-exec cohort's pinned producer is the same two-node shape: a
/// compile node that builds the cohort selection (and the CPU wrapper) into
/// the cohort target directory with no rust-script need, and a prepare node
/// that lists, publishes, and asserts the cohort record. Unlike the
/// workspace pair they are constructed directly in their pinned form
/// (`materialize_native_exec_producers`): no host node consumes them.
pub const PINNED_NATIVE_EXEC_COMPILE_TAG: &str = "build.hermit_native_exec_compile_in_pinned_root";
pub const PINNED_NATIVE_EXEC_PREPARE_TAG: &str = "build.hermit_native_exec_in_pinned_root";
const PINNED_NATIVE_EXEC_COMPILE_JOB: &str = "hermit_native_exec_compile_in_pinned_root";
const PINNED_NATIVE_EXEC_PREPARE_JOB: &str = "hermit_native_exec_in_pinned_root";
const PINNED_NATIVE_EXEC_COMPILE_DESC: &str = "Build the native-exec cohort's hermit-run targets and CPU wrapper in the validate profile, beside the workspace compile";
const PINNED_NATIVE_EXEC_COMPILE_DESCRIPTION: &str = "The Cargo half of the native-exec cohort producer (dh-10l17): builds exactly the cohort selection, -p hermit-run --features liteinst,kvm-native-test-support,native-exec --lib --bins, in the [profile.validate] profile into the cohort target directory (target/cohort-native-exec, from the cohort declaration in nextest_binaries), then the dev-profile nextest-cpu-wrapper the prepare half records. Nothing in it runs a rust-script, so it starts beside build.rust_scripts_in_pinned_root like the workspace compile; it keeps the rust-script environment so a rust-script added here later fails at once. Its only completion consumer is build.hermit_native_exec_in_pinned_root. Why split: measured 2026-11-08 at hermit d9ac2c5e on the development host in a cgroup box at 32 jobs, the unsplit cold build+list took 471.535 s wall and 3055.371 CPU-s (1.5x wall 707 s, above the 600 s bound, and no ceiling exception was taken); this compile half cold took 298.979 s wall and 2502.180 CPU-s, plus 48.837 s and 162.345 CPU-s for the wrapper, so 4200 CPU-s is the next 300-second bucket above 1.5 times their sum (3996) and the 600-second wall covers 1.5 times their summed wall (522). Memory: the cold cohort build peaked at 14631858176 bytes of cgroup memory.peak in the same measurements, so rss_baseline is 14 GiB and the hard cap 18 GiB. preferred_inner_jobs=32 is the measured width. CPU AND WALL RE-DERIVATION 2026-11-28 (INTERIM): in the super validations of 239ca43d, 52277f90 and 2cefc176 this node used 1369.9, 2649.6 and 3139.6 CPU-seconds (user 1342.3/2530.9/2967.5, system 27.5/118.8/172.1 in the retained step profiles); the last is a WALL-killed FLOOR at the old 600-second wall, not a completed measurement. Its cpu_timeout is now its own rather than shared with the exec-stop cohort: 4800 is the next 300-second bucket above 1.5 times that floor (4709.4). The wall returns to a livelock backstop: 1500 seconds is the next bucket above 1.5 times the full CPU bound at this node's worst measured effective width (5.05 cores: 1425.7 s; its critical path uses about five cores however many jobs it is offered), above 1.5 times the kill wall (901.7), with a step_limits::WALL_CEILING_EXCEPTIONS entry. Re-derive from the first green super validation's retained profiles and remove or renew the exception then. The growth is user CPU (2.21 times in two weeks at 5.5% system share), tracking the recompiled-unit count (16/40/43 Compiling lines).";
const PINNED_NATIVE_EXEC_PREPARE_DESC: &str =
    "List the native-exec cohort's prepared executables and publish and assert its record";
const PINNED_NATIVE_EXEC_PREPARE_DESCRIPTION: &str = "The preparation half of the native-exec cohort producer (dh-10l17). Once build.hermit_native_exec_compile_in_pinned_root has built the cohort selection and build.rust_scripts_in_pinned_root has published the tools, nextest-binaries.rs prepare full --build-mode cargo --cohort native-exec lists the test harnesses from that build in the cohort target directory, hashes them, and publishes the one selection at target/ci/nextest-binaries/cohorts/native-exec.json under its own lock; the immediately following assert full --cohort native-exec verifies the published record, so the consumer's ancestry contains the cohort check by construction. The cohort is pinned to cargo build mode by name (it has no Buck harvest twins), so a --build-mode buck run is mixed-mode: this record stays cargo-stamped and its consumers resolve the pin instead of the run mode. It deliberately stages no runtime (neither hermit-install's stage-detcore-liteinst, which installs the qualified one, nor ci/stage-detcore-liteinst.sh, which builds an unqualified one beside the tests): the assumption, tested by the targeted pinned run in dh-10l17, is that the 81 native-exec cases need the LiteInst runtime only at link time through the embedded native bundle, not the staged artifact. Measured 2026-11-08 at hermit d9ac2c5e on the development host in a cgroup box at 32 jobs: the listing half on the compile node's warm artifacts took 238.299 s wall and 882.438 CPU-s; 1800 CPU-s is the next 300-second bucket above 1.5 times that listing plus prepare's hashing and publication overhead, to be re-derived from this node's first targeted pinned receipt. The 600-second wall covers 1.5 times the measured wall. Memory keeps the compile half's 14-GiB baseline and 18-GiB hard cap from the same cold measurements.";
/// The exec-stop-launcher cohort's pinned producer pair, the same shape as
/// the native-exec pair and constructed the same way
/// (`materialize_cohort_producers`).
pub const PINNED_EXEC_STOP_LAUNCHER_COMPILE_TAG: &str =
    "build.hermit_exec_stop_launcher_compile_in_pinned_root";
pub const PINNED_EXEC_STOP_LAUNCHER_PREPARE_TAG: &str =
    "build.hermit_exec_stop_launcher_in_pinned_root";
const PINNED_EXEC_STOP_LAUNCHER_COMPILE_JOB: &str =
    "hermit_exec_stop_launcher_compile_in_pinned_root";
const PINNED_EXEC_STOP_LAUNCHER_PREPARE_JOB: &str = "hermit_exec_stop_launcher_in_pinned_root";
const PINNED_EXEC_STOP_LAUNCHER_COMPILE_DESC: &str = "Build the exec-stop-launcher cohort's hermit-run targets and CPU wrapper in the validate profile, beside the workspace compile";
const PINNED_EXEC_STOP_LAUNCHER_COMPILE_DESCRIPTION: &str = "The Cargo half of the exec-stop-launcher cohort producer: builds exactly the cohort selection, -p hermit-run --features exec-stop-launcher,liteinst --lib --bins, in the [profile.validate] profile into the cohort target directory (target/cohort-exec-stop-launcher, from the cohort declaration in nextest_binaries), then ci/stage-detcore-liteinst.sh --source . --target-dir \"${CARGO_TARGET_DIR:?}\" --profile validate --offline (offline explicitly, by the 2026-11-22 ruling that fixture staging never reaches the network; setup.pinned_root_fetch has already fetched every locked Cargo input), which builds the in-guest Detcore runtime (the detcore-liteinst cdylib) into the same validate deps directory as the test executables, where Hermit finds it when no installation is selected (the default workspace build leaves the default cohort's runtime in the same place, with its own feature resolution; without it the LiteInst cases of test.hermit_exec_stop_launcher fail with the runtime unavailable), then the dev-profile nextest-cpu-wrapper the prepare half records. Before this node existed no validation node or Buck target ran code behind cfg(all(feature = \"exec-stop-launcher\", feature = \"liteinst\")): lint.clippy and doc.rustdoc only type-check it under --all-features. The feature pair gets its own cohort so it never enters the default workspace union or the production binary. Nothing in it runs a rust-script, so it starts beside build.rust_scripts_in_pinned_root like the workspace compile. ci/stage-detcore-liteinst.sh is not hermit-install's stage-detcore-liteinst, which builds, qualifies and installs the packaged runtime into an installation's rsrcs/: it builds an unqualified runtime in the tests' own profile, takes its path from Cargo's compiler-artifact report, and leaves it in their deps directory, never installed. Budgets, by the step_limits rule from build.hermit_native_exec_compile_in_pinned_root, which this node copies (same package and profile, a smaller feature set) and extends with the runtime build: that node's compile half and wrapper took 2502 + 162 CPU-s cold at 32 jobs, so the CPU bound stays 4200, the next 300-second bucket above 1.5 times their sum; the runtime build is not yet measured, so recalibrate from this node's first retained runs. Wall: that node passed at 479.6 and 518.9 s in the post-land runs of e308b558 and 2b2e9ecf and at 592 s, and was WALL-killed at 606 s (P1 bead dh-59uah3), so this node's wall bound is 960 s, the bucket above 1.5 times the kill wall (909 s), with a step_limits::WALL_CEILING_EXCEPTIONS entry. Its only completion consumer is build.hermit_exec_stop_launcher_in_pinned_root. CPU BOUND NOTE 2026-11-28: the native-exec node's bound was re-derived to 4800 (see its description); this node keeps 4200, still the bucket above 1.5 times the cold sum above and 1.78 times its largest sample in the same three super validations (2357.2 CPU-seconds at 2cefc176). The two cohorts' CPU bounds are now separate fields.";
const PINNED_EXEC_STOP_LAUNCHER_PREPARE_DESC: &str =
    "List the exec-stop-launcher cohort's prepared executables and publish and assert its record";
const PINNED_EXEC_STOP_LAUNCHER_PREPARE_DESCRIPTION: &str = "The preparation half of the exec-stop-launcher cohort producer. Once build.hermit_exec_stop_launcher_compile_in_pinned_root has built the cohort selection and build.rust_scripts_in_pinned_root has published the tools, nextest-binaries.rs prepare full --build-mode cargo --cohort exec-stop-launcher lists the test harnesses from that build in the cohort target directory, hashes them, and publishes the one selection at target/ci/nextest-binaries/cohorts/exec-stop-launcher.json under its own lock; the immediately following assert full --cohort exec-stop-launcher verifies the published record, so its consumer (test.hermit_exec_stop_launcher) has the cohort check in its ancestry by construction. The cohort is pinned to cargo build mode by name (it has no Buck harvest twins), so a --build-mode buck run is mixed-mode and the run record names it. Budgets are the native-exec prepare's, not yet measured for this selection.";
/// The skid-refusal cohort's pinned producer pair, the same shape as the
/// native-exec pair. Its consumer is full-only, because its audited runs
/// need the exact branch counter, so the producers carry only that label.
pub const PINNED_SKID_REFUSAL_COMPILE_TAG: &str =
    "build.hermit_skid_refusal_compile_in_pinned_root";
pub const PINNED_SKID_REFUSAL_PREPARE_TAG: &str = "build.hermit_skid_refusal_in_pinned_root";
const PINNED_SKID_REFUSAL_COMPILE_JOB: &str = "hermit_skid_refusal_compile_in_pinned_root";
const PINNED_SKID_REFUSAL_PREPARE_JOB: &str = "hermit_skid_refusal_in_pinned_root";
const PINNED_SKID_REFUSAL_COMPILE_DESC: &str = "Build the skid-refusal cohort's test binary and CPU wrapper in the validate profile, beside the workspace compile";
const PINNED_SKID_REFUSAL_COMPILE_DESCRIPTION: &str = "The Cargo half of the skid-refusal cohort producer: builds exactly the cohort selection, -p hermit-run --features rcb-overshoot-test-hook --test skid_refusal_ranking, in the [profile.validate] profile into the cohort target directory (target/cohort-skid-refusal, from the cohort declaration in nextest_binaries), then the dev-profile nextest-cpu-wrapper the prepare half records. That selection also builds the hermit executable the binary runs through CARGO_BIN_EXE_hermit, which is the one binary carrying Detcore's test-only skid-overshoot hook; the cohort exists so the hook never enters the default workspace union or a shipped binary, and no other node compiles it. Nothing in it runs a rust-script, so it starts beside build.rust_scripts_in_pinned_root like the workspace compile. Budgets copy build.hermit_exec_stop_launcher_compile_in_pinned_root, whose selection is the same package and profile with more features and targets plus a runtime build this node doesn't need: they aren't measured for this selection, so recalibrate from its first retained runs. Its only completion consumer is build.hermit_skid_refusal_in_pinned_root.";
const PINNED_SKID_REFUSAL_PREPARE_DESC: &str =
    "List the skid-refusal cohort's prepared executables and publish and assert its record";
const PINNED_SKID_REFUSAL_PREPARE_DESCRIPTION: &str = "The preparation half of the skid-refusal cohort producer. Once build.hermit_skid_refusal_compile_in_pinned_root has built the cohort selection and build.rust_scripts_in_pinned_root has published the tools, nextest-binaries.rs prepare full --build-mode cargo --cohort skid-refusal lists the test harness from that build in the cohort target directory, hashes it, and publishes the one selection at target/ci/nextest-binaries/cohorts/skid-refusal.json under its own lock; the immediately following assert full --cohort skid-refusal verifies the published record, so its consumer (test.skid_refusal_ranking) has the cohort check in its ancestry by construction. The cohort is pinned to cargo build mode by name (it has no Buck harvest twins), so a --build-mode buck run is mixed-mode and the run record names it. Budgets are the other cohort prepares', not yet measured for this selection.";
pub const PINNED_E2E_ARTIFACT_TAG: &str = "build.e2e_artifact_in_pinned_root";
pub const HERMIT_BIN_ARTIFACT: &str = "hermit-bin";
pub(crate) const HERMIT_BIN_SIGNAL_SUFFIX: &str = " --message-format json-render-diagnostics > >(python3 ./ci/cargo-artifact-ready.py hermit-bin)";
pub const EARLY_ARTIFACT_GATE_SUFFIX: &str = " && ./ci/verify-early-hermit-e2e-artifact.sh";
const PINNED_WORKSPACE_COMPILE_JOB: &str = "workspace_compile_in_pinned_root";
const PINNED_RUST_SCRIPTS_TAG: &str = "build.rust_scripts_in_pinned_root";
/// The ordinary in-guest Detcore runtime's prebuild: the packaged-LiteInst
/// finalizer's own Cargo command, run as a producer so its pinned-root twin
/// compiles beside the workspace compile (see its static description).
const LITEINST_RUNTIME_TAG: &str = "build.liteinst_runtime";
/// The exact text at which the workspace payload is cut: everything before it
/// is Cargo, everything after the ` && ` is preparation.
const WORKSPACE_PREPARATION_BOUNDARY: &str = " && ./ci/nextest-binaries.rs prepare ";
const PINNED_WORKSPACE_COMPILE_DESC: &str = "Build every workspace target, the backend plugins and the one Hermit binary in the validate profile, beside the rust-script build";
const PINNED_WORKSPACE_COMPILE_DESCRIPTION: &str = "The Cargo half of the pinned-root workspace build and the one Cargo compilation of Hermit in the full and portable validations, in the [profile.validate] profile: release optimisation with debug assertions and overflow checks on, so cells run an optimised Hermit with detcore's debug_assert invariants and the determinism-log hash lines --verify compares. It first builds exactly the nextest preparation's guest build, `-p hermetic_infra_hermit_tests --bins`, in the same profile, so that build finds every unit it links already fresh. The workspace build cannot serve it: it resolves 14 shared dependencies with wider features (parking_lot gains send_guard, bytes serde, syn fold), which gives every reverie and hermit-detcore unit a new hash, and building hermit-install alone instead (def08d743) made the guest build compile them inside build.workspace_in_pinned_root, 46 s, so it was reverted. Until 2026-10-18 this first build was `-p detcore-dbt`, a superset of the guest build's units plus reverie-dbt's DynamoRIO build script (25.8 s) and detcore-dbt itself (24.4 s), both rebuilt by the workspace build anyway, which also builds reverie-dbt before hermit-install's build script reads its DynamoRIO cache (the cache publishes by atomic rename, so concurrent builders are safe). In the 32-job timings of 601df499 the first build took 55.9 s and the guest build's own units end at about 47 s; the workspace build's critical chain (163.4 s replayed) does not move when the DynamoRIO build script joins it, since it finishes before detcore-dbt can start, then builds the whole workspace, all targets, with the union of the features every prepared Nextest selection names. Nothing in it runs a rust-script (run-with-reverie-dbt-budget.sh compiles its pin checks with rustc, and no build script calls one), so it does not wait for build.rust_scripts_in_pinned_root and the two compile side by side in the same pinned root, writing different target directories; it keeps the rust-script environment, with HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1, so a rust-script added here later fails at once instead of compiling or running unprepared. Its completion consumer is build.workspace_in_pinned_root, which lists the executables this build produced; it also publishes the hermit-bin artifact signal for the early E2E publisher once Cargo links that binary and its staged LiteInst inputs. Until 2026-10-06 the two halves were one node that waited for the rust-script tools, about 183 seconds, before this 175-to-182-second Cargo phase began. preferred_inner_jobs=32 is kept from the cold measurement at hermit@846baeca. CPU RE-DERIVATION 2026-11-01: across 265 retained full-run step profiles (ci-hub history node-cpu-budgets, kill samples excluded) this node's worst valid CPU was 7336.6 seconds (p99 7316.1), and a composite rerun was killed at the former 7200-second cap at about 7330 CPU-seconds while the same node at the same commit passed at about 6090; the shared workspace CPU budget is now 11100, the next 300-second bucket above 1.5 times that worst (11004.8). CPU AND WALL RE-DERIVATION 2026-11-28 (INTERIM): in the super validations of 239ca43d (2026-11-14), 52277f90 (2026-11-27) and 2cefc176 (2026-11-28) this node used 4653.6, 7392.8 and 10257.1 CPU-seconds (user 4526.5/7002.9/9695.3, system 127.2/389.9/561.7 in the retained step profiles); the last is a WALL-killed FLOOR at the old 1200-second wall with 92.4% of the CPU bound used, not a completed measurement. The shared workspace CPU budget is now 15600, the next 300-second bucket above 1.5 times that floor (15385.7), at least 1.5 times every completed measurement. The wall returns to a livelock backstop: 3000 seconds (WORKSPACE_WALL_SECONDS) is the next bucket above 1.5 times the full CPU bound consumed at the worst measured effective width (8.53 cores: 2743 s), above 1.5 times the kill wall (1802.7), so the CPU bound fires first at any progress above 5.2 effective cores. INTERIM: re-derive both bounds from the first green super validation's retained profiles, whose completed worst these kill-censored floors may still understate. The growth is user CPU (2.14 times in two weeks at 5.5% system share), tracking the retained step logs' recompiled-unit count (30, 55, then 58 Compiling lines as reverie churn dirtied more of the graph), not host system-CPU inflation.";
const PINNED_WORKSPACE_PREPARE_DESC: &str = "List every prepared Nextest executable from the one validate-profile build and record each selection's subset";
const PINNED_WORKSPACE_PREPARE_DESCRIPTION: &str = "The preparation half of the pinned-root workspace build. Once build.workspace_compile_in_pinned_root has built every workspace target and build.rust_scripts_in_pinned_root has published the prebuilt rust-script tools, `nextest-binaries.rs prepare full` runs in the same pinned root, target directory and Cargo home: one `cargo nextest list` over the unified validate-profile build, the hermit_modes guests and record workloads from that build, and a dev-profile build of the nextest-cpu-wrapper. It hashes every listed executable and publishes all selections in one record, so no selection recompiles anything or relinks target/validate/hermit. After the final preparation Cargo invocation, `target/validate/stage-detcore-liteinst --source-copy target` builds the ordinary preload in the existing liteinst-runtime profile, applies the unchanged source/constructor proof and atomically stages its receipt and bytes. Every completion consumer of the workspace build names this node, so none starts before both preparation and finalization complete; it finally verifies the early-published E2E artifact still matches this node's final binary and staged resources. COLD ORDINARY FINALIZATION 2026-10-17: at Hermit 9b0e652d, eight admitted CPUs, with only target/liteinst-runtime removed before the run, the complete preparation plus ordinary finalizer took 294.965 wall seconds and 1383.852 CPU-seconds (1327.116 user, 56.736 system), with a 4.9-GiB peak and no OOM. This includes preparation rebuilding the stamped CLI and install staging; it is not just a warm artifact check. The former 1200-CPU-second cap interrupted the added dedicated-profile build. 2100 CPU-seconds is the next 300-second bucket above 1.5 times the complete measured cost (2075.778); the 600-second wall and 8-GiB memory bounds remain. CPU RE-DERIVATION 2026-11-01: across 274 retained full-run step profiles (ci-hub history node-cpu-budgets, kill samples excluded) the preparation's worst valid CPU was 3618.0 seconds (p99 3562.4), so the cap is now 5700, the next 300-second bucket above 1.5 times that worst (5427.0). The constructor/source proof and every prepared selection are unchanged. The budget is measured: in eight full validations on 2026-10-06 the unsplit node took 235 to 241 seconds, of which Cargo reported 45 to 46 for detcore-dbt and 130 to 136 for the workspace, leaving 58 to 60 seconds for container start and preparation. The CPU-wrapper build is the largest part, 27 to 28 seconds at 32 workers in those runs; a cold 16-worker build of it outside the root took 28 seconds, 135 CPU-seconds and a 2.4 GB memory peak. The 32-worker preference is the width preparation ran at inside the unsplit node.";
/// Measured preparation budget; see PINNED_WORKSPACE_PREPARE_DESCRIPTION.
const PINNED_WORKSPACE_PREPARE_EST_SECONDS: f64 = 60.0;
const PINNED_WORKSPACE_PREPARE_WALL_SECONDS: i64 = 600;
const PINNED_WORKSPACE_PREPARE_CPU_SECONDS: i64 = 5700;
// 2026-10-30 rush-fix measurement: uncapped
// `prepare full` at 32 jobs in the pinned root peaked at
// 16,466,087,936 bytes (15.3 GiB) of cgroup memory.peak, against
// the old 8 GiB hard cap (4 oom_kill events in 75 s). The growth
// is validate-profile compile parallelism over a larger workspace,
// not a leak: the same selection's test execution peaks far below.
// Baseline takes the measured peak rounded up; hard cap adds
// roughly 30% headroom for colder caches.
const PINNED_WORKSPACE_PREPARE_RSS_BASELINE_BYTES: i64 = 16 * 1024 * 1024 * 1024;
const PINNED_WORKSPACE_PREPARE_HARD_MEM_MAX_BYTES: i64 = 20 * 1024 * 1024 * 1024;

/// The group of every tool self-test node: `selftest.<name>`.
pub const TOOL_SELF_TEST_GROUP: &str = "selftest";
const TOOL_SELF_TEST_GROUP_PREFIX: &str = "selftest.";

/// One repository tool's self-test, run by `test-harness selftest <name>`.
pub struct ToolSelfTest {
    /// The `selftest` argument and the job of its `selftest.<name>` node.
    pub name: &'static str,
    /// The program, relative to the repository root.
    pub program: &'static str,
    pub args: &'static [&'static str],
    /// `None` runs the self-test in every validation. `Some(triggers)` runs
    /// it on main and whenever a path changed since the merge base with
    /// `origin/main` is under one of the triggers (a trigger ending in `/` is
    /// a directory; any other trigger is one tracked path, a file or a
    /// submodule); otherwise the node prints a NOT RUN line
    /// (`self_test_selection`) and passes.
    pub run_when_changed: Option<&'static [&'static str]>,
    /// `test-harness selftest` passes the `hermit-manifest-plan` binary that
    /// its own build wrote beside it through `HERMIT_MANIFEST_PLAN_BIN`, so the
    /// program runs that binary instead of building one with Cargo inside the
    /// node's CPU cap. Only the scorecard reads it.
    pub manifest_plan_helper: bool,
}

/// The paths whose change selects the scorecard's commands tier; see
/// `scorecard_commands` in [`TOOL_SELF_TESTS`]. Every entry must name a tracked
/// path (`self_test_selection`'s tests check it).
pub const SCORECARD_INPUTS: &[&str] = &[
    "ci/compat-envelope/",
    "ci/manifest-plan/",
    "detcore-model/",
    "agent-utils",
    ".gitmodules",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "scripts/lib/rust_script_prelude.rs",
    "ci/rust-script-bin/",
    "ci/prepare-rust-scripts.sh",
    "ci/prepare-scorecard-self-test-corpus.sh",
    "ci/expected-e2e-plan.json",
    "tests/e2e/manifests/",
];

/// The tool self-tests the validation DAG runs as `selftest.<name>` leaf nodes.
/// They test the repository's own tooling, not a precondition of any product
/// node, so no node depends on them; each still turns the validation red when
/// it fails. `assert_tool_self_test_nodes` requires exactly one node per entry
/// in every profile that runs `gate.manifest`'s local audits.
pub const TOOL_SELF_TESTS: &[ToolSelfTest] = &[
    ToolSelfTest {
        name: "scorecard",
        program: "ci/compat-envelope/scorecard.rs",
        args: &["self-test-and-check"],
        run_when_changed: None,
        manifest_plan_helper: true,
    },
    // The scorecard's commands tier runs its commands against a scratch
    // clone, ledger and reverie repository, and costs minutes; the regression
    // tier above runs in seconds. It runs when one of its known inputs
    // changes, and always on main, which also catches a change elsewhere that
    // it reads: the scorecard's own directory; the manifest-plan crate it
    // builds and runs, with that crate's path dependencies (detcore-model/,
    // and agent-utils, a gitlink that `git diff` lists without a trailing
    // slash, and .gitmodules, which says where it comes from) and Cargo.lock;
    // the rust-script prelude it includes and the
    // prepared rust-script launchers; the script that pins its ledger corpus;
    // and the E2E manifests its cells and its `system-utils/record-getpid`
    // command fixture come from.
    ToolSelfTest {
        name: "scorecard_commands",
        program: "ci/compat-envelope/scorecard.rs",
        args: &["self-test-commands"],
        run_when_changed: Some(SCORECARD_INPUTS),
        manifest_plan_helper: false,
    },
    ToolSelfTest {
        name: "pressure_test",
        program: "ci/compat-envelope/pressure-test.rs",
        args: &["self-test"],
        run_when_changed: None,
        manifest_plan_helper: false,
    },
    // The removed shell front door accumulated plan/scheduler/receipt guards
    // that now belong to the Rust validate driver. Exercise those brackets
    // without executing the validation DAG.
    ToolSelfTest {
        name: "validate_rs",
        program: "scripts/validate.rs",
        args: &["--self-test"],
        run_when_changed: None,
        manifest_plan_helper: false,
    },
    ToolSelfTest {
        name: "manifest_cli",
        program: "tests/manifest-cli.rs",
        args: &["self-test"],
        run_when_changed: None,
        manifest_plan_helper: false,
    },
    // The core build wrapper checks the actual local source pin and the
    // runner-admitted width before entering its command. Keep the end-to-end
    // command sentinel, refusal, status and timing controls; no SDK calibration
    // is selected by this first-party self-test.
    ToolSelfTest {
        name: "core_build",
        program: "ci/run-with-core-build-test.sh",
        args: &[],
        run_when_changed: None,
        manifest_plan_helper: false,
    },
    // ci/verify-submodules.sh's refusal cases on scratch repositories. It
    // tests the checker, not the tree, so it gates nothing; it used to run in
    // front of the check inside pre.submodules, the root of every lane's
    // critical path, where it took 86.3 s wall of that node's ~89 s
    // (2026-11-21). pre.submodules now runs only the check.
    ToolSelfTest {
        name: "verify_submodules",
        program: "ci/verify-submodules.sh",
        args: &["--self-test"],
        run_when_changed: None,
        manifest_plan_helper: false,
    },
];
pub const HOSTED_PORTABLE_LABEL: &str = "hosted-portable";
const HOSTED_PRIVILEGED_LABEL: &str = "hosted-privileged";
pub(crate) const HOSTED_VARIANT_SUFFIX: &str = "_on_host";
/// Hermit backends the GitHub-hosted portable profile omits.
///
/// GitHub-hosted runners expose `/dev/kvm` through nested virtualization but
/// provide no PMU, so every KVM guest fails when its clock opens the retired
/// branch counter (`perf_event_open` returns ENOENT). They also lack CPUID
/// faulting, which the in-guest LiteInst runtime of the `liteinst` and
/// `in-guest-trap` backends needs before the guest's first instruction
/// (`detcore-liteinst: initialization failed: CPUID faulting is unavailable`,
/// the same refusal that keeps the in-guest `test.cli` cases off these runners;
/// see [`HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS`]). The local `full` and
/// `portable` profiles still select every cell of these backends. The hosted E2E commands,
/// their result ownership, the hosted expected population, and the hosted
/// scorecard verification all omit the same backends, so an omitted cell is
/// never reported as a pass. `.github/workflows/ci-portable.yml`,
/// `ci/check-shard-coverage.sh`, and `ci/hermetic/run-split-validate.sh`
/// apply the same filter to `ci/expected-e2e-plan.json`; a test below keeps
/// them in agreement with this list.
pub const HOSTED_PORTABLE_EXCLUDED_BACKENDS: &[&str] = &["kvm", "liteinst", "in-guest-trap"];

/// `test.cli` cases the GitHub-hosted portable profile excludes by exact name.
///
/// These cases need actual CPUID faulting, a host capability like the PMU.
/// The ptrace first-image-instruction sentinel requires its literal entry
/// CPUID to reach Detcore and return the fixed table; a capability refusal
/// fails it. The other cases start the in-guest LiteInst runtime, which needs
/// the same facility. GitHub-hosted runners have none: in portable
/// run 37383177918 the first 25 refused with `detcore-liteinst:
/// initialization failed: CPUID faulting is unavailable: No such device`, and
/// the runtime-staging case failed earlier only because the prebuilt tree did
/// not yet ship the runtime it launches. The five `liteinst_in_guest_verify_`
/// cases came later and run guests under the same runtime. In portable run
/// <https://github.com/rrnewton/hermit/actions/runs/37543769782> four later
/// cases (exit reaping, unscheduled deaths, userfaultfd self-service and the
/// `/dev/fuse` refusal) failed with the same error. The FUSE plain-file case
/// starts the same runtime; that run reported it passed only because the
/// runner has no FUSE mount, so it returned before launching anything, and on
/// a runner with one it would fail the same way. The four `in_guest_trap_`
/// cases run guests under the same runtime with site patching off
/// (`--backend=in-guest-trap`), and the three self-signal-death cases run
/// guests under both in-guest backends. The two scalar SIGALRM tests also
/// require this runtime capability, as do the four in-guest-trap SIGALRM
/// pipe-read cases (dev-hermit dh-ru056 slice 2). Only `test.cli_on_host`
/// excludes them, with one exact-name filterset (`-E 'not (test(=NAME) |
/// ...)'`) rather than substring `--skip`s; the local `test.cli` keeps running
/// every one in the pinned root, and a test below holds both sides to this
/// list.
pub const HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS: &[&str] = &[
    "first_instruction_cpuid::ptrace_intercepts_cpuid_at_the_first_image_instruction",
    "liteinst_backend_stats_report_the_guests_own_dispatch_paths",
    "liteinst_in_guest_programs::in_guest_backends_end_a_run_whose_program_skips_the_runtime_by_name",
    "liteinst_in_guest_programs::in_guest_backends_run_every_form_of_execveat",
    "liteinst_in_guest_programs::in_guest_backends_run_the_programs_a_shell_starts",
    "liteinst_in_guest_programs::in_guest_trap_dispatch_record_reports_no_patched_sites",
    "liteinst_in_guest_programs::in_guest_trap_keeps_site_patching_off_whatever_a_guest_library_does",
    "liteinst_in_guest_programs::in_guest_trap_refuses_by_name_the_sigalrm_pipe_reads_slice_2_does_not_place",
    "liteinst_in_guest_programs::in_guest_trap_sets_site_patching_off_and_refuses_a_caller_who_turns_it_on",
    "liteinst_in_guest_programs::in_guest_trap_sigalrm_interrupts_a_guest_held_pipe_read_as_ptrace_does",
    "liteinst_in_guest_programs::in_guest_trap_sigalrm_scalar_identity_matches_ptrace",
    "liteinst_in_guest_programs::in_guest_trap_stops_by_name_when_a_waiting_pipe_reads_authority_is_revoked",
    "liteinst_in_guest_programs::in_guest_trap_stops_by_name_when_a_waiting_pipe_reads_status_changes",
    "liteinst_in_guest_programs::in_guest_trap_verifies_a_program_with_no_site_patched",
    "liteinst_in_guest_programs::in_guest_unsequentialized_runs_refuse_a_caught_handler_by_name",
    "liteinst_in_guest_programs::liteinst_in_guest_a_root_that_aborts_ends_with_its_own_status",
    "liteinst_in_guest_programs::liteinst_in_guest_a_held_parent_death_signal_at_an_unscheduled_death_ends_the_run_by_name",
    "liteinst_in_guest_programs::liteinst_in_guest_a_held_parent_death_signal_that_would_fire_ends_the_run_by_name",
    "liteinst_in_guest_programs::liteinst_in_guest_abnormal_exit_after_registration_does_not_hang",
    "liteinst_in_guest_programs::liteinst_in_guest_admitted_sigalrm_leaves_the_guest_heap_as_the_program_made_it",
    "liteinst_in_guest_programs::liteinst_in_guest_an_undeliverable_sigalrm_is_a_loss_and_stops_the_guest",
    "liteinst_in_guest_programs::liteinst_in_guest_checks_and_hides_the_config_fingerprint",
    "liteinst_in_guest_programs::liteinst_in_guest_cpu_limit_changes_are_refused_with_a_warning",
    "liteinst_in_guest_programs::liteinst_in_guest_close_range_releases_ports_like_ptrace",
    "liteinst_in_guest_programs::liteinst_in_guest_cpuid_in_a_late_loaded_library_runs",
    "liteinst_in_guest_programs::liteinst_in_guest_alarm_outside_emulated_sleep_keeps_its_loss",
    "liteinst_in_guest_programs::liteinst_in_guest_default_fatal_alarms_end_emulated_sleeps_and_verify",
    "liteinst_in_guest_programs::liteinst_in_guest_noninterrupting_alarms_preserve_sleep_and_pending_state",
    "liteinst_in_guest_programs::liteinst_in_guest_detcore_micro_suite",
    "liteinst_in_guest_programs::liteinst_in_guest_dispatch_record_reports_patched_sites",
    "liteinst_in_guest_programs::liteinst_in_guest_dup_aliases_share_one_cursor_after_fork",
    "liteinst_in_guest_programs::liteinst_in_guest_encoding_and_digest_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_exit_reaping_matches_ptrace",
    "liteinst_in_guest_programs::liteinst_in_guest_file_and_text_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_fork_child_heap_is_the_parents",
    "liteinst_in_guest_programs::liteinst_in_guest_fork_runs_without_hanging",
    "liteinst_in_guest_programs::liteinst_in_guest_formatting_and_sequence_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_heap_growth_avoids_trampoline_mappings",
    "liteinst_in_guest_programs::liteinst_in_guest_host_timed_producer_completions_are_refused",
    "liteinst_in_guest_programs::liteinst_in_guest_identity_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_launch_raises_a_soft_cpu_limit_and_refuses_a_hard_one",
    "liteinst_in_guest_programs::liteinst_in_guest_launch_refuses_an_inherited_signal_producer",
    "liteinst_in_guest_programs::liteinst_in_guest_library_launch_checks_what_a_caller_callback_leaves",
    "liteinst_in_guest_programs::liteinst_in_guest_library_launch_refuses_a_configured_producer",
    "liteinst_in_guest_programs::liteinst_in_guest_max_log_bytes_exits_promptly_when_stderr_is_a_full_pipe",
    "liteinst_in_guest_programs::liteinst_in_guest_parent_death_signals_are_held_or_refused_at_arming",
    "liteinst_in_guest_programs::liteinst_in_guest_patching_off_by_environment_still_reserves_sigtrap",
    "liteinst_in_guest_programs::liteinst_in_guest_path_and_language_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_python_entropy",
    "liteinst_in_guest_programs::liteinst_in_guest_python_random_example",
    "liteinst_in_guest_programs::liteinst_in_guest_reads_a_plain_file_on_a_fuse_filesystem",
    "liteinst_in_guest_programs::liteinst_in_guest_refuses_a_guest_that_opens_dev_fuse",
    "liteinst_in_guest_programs::liteinst_in_guest_refuses_a_static_exec_and_thread_creation_by_name",
    "liteinst_in_guest_programs::liteinst_in_guest_reserved_group_sends_stay_refused_by_name",
    "liteinst_in_guest_programs::liteinst_in_guest_reserved_sends_keep_linuxs_siginfo_answers",
    "liteinst_in_guest_programs::liteinst_in_guest_reserved_sends_to_exited_targets_keep_linuxs_answers",
    "liteinst_in_guest_programs::liteinst_in_guest_reserved_signal_sends_and_armings_are_refused",
    "liteinst_in_guest_programs::liteinst_in_guest_round2_arithmetic_and_predicate_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_round2_encoding_and_comparison_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_round2_representation_and_path_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_round3_encoding_and_compression_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_round3_portable_system_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_round3_stdin_filter_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_runtime_bootstrap_is_not_charged_to_host_identity_uptime",
    "liteinst_in_guest_programs::liteinst_in_guest_runtime_calls_none_of_the_converted_libc_wrappers",
    "liteinst_in_guest_programs::liteinst_in_guest_runtime_leaves_the_guest_heap_as_the_program_made_it",
    "liteinst_in_guest_programs::liteinst_in_guest_runtime_owned_self_signals_refuse_verification",
    "liteinst_in_guest_programs::liteinst_in_guest_self_signal_deaths_are_scheduled_and_verify",
    "liteinst_in_guest_programs::liteinst_in_guest_semantic_file_and_sqlite_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_semantic_text_utilities",
    "liteinst_in_guest_programs::liteinst_in_guest_serves_its_own_userfaultfd_and_exits_registered",
    "liteinst_in_guest_programs::liteinst_in_guest_shell_and_entropy_consumer",
    "liteinst_in_guest_programs::liteinst_in_guest_sigalrm_committed_at_an_instruction_trap_runs_before_exit",
    "liteinst_in_guest_programs::liteinst_in_guest_sigalrm_handler_is_virtual_and_published",
    "liteinst_in_guest_programs::liteinst_in_guest_sigalrm_handler_runs_at_syscall_completion",
    "liteinst_in_guest_programs::liteinst_in_guest_sigalrm_pending_at_handler_return_runs_before_the_next_syscall",
    "liteinst_in_guest_programs::liteinst_in_guest_tool_directory_reads_stay_out_of_the_guest_heap",
    "liteinst_in_guest_programs::liteinst_in_guest_unscheduled_deaths_complete_and_refuse_verification",
    "liteinst_in_guest_programs::liteinst_in_guest_user_address_limit_queries_keep_the_guest_errno",
    "liteinst_in_guest_programs::liteinst_in_guest_virtual_identity_and_time",
    "liteinst_in_guest_programs::liteinst_sigalrm_scalar_identity_keeps_handler_admission_controls",
    "liteinst_in_guest_refuses_a_guest_socket_at_the_forwarding_number",
    "liteinst_in_guest_verify_compares_the_records_the_guest_forwards",
    "liteinst_in_guest_verify_forwards_records_by_the_cli_filters_per_target_answer",
    "liteinst_in_guest_verify_log_keeps_records_in_ptraces_order",
    "liteinst_in_guest_verify_survives_a_guest_stderr_without_a_reader",
    "liteinst_in_guest_verify_with_records_past_the_log_bound_is_no_result",
    "run_liteinst_finds_the_runtime_staged_as_an_installed_resource",
];

/// rr suite cases the GitHub-hosted portable profile excludes by exact name.
///
/// This rr program makes progress only when Hermit preempts a spinning
/// thread, which needs the PMU timer. GitHub-hosted runners have no PMU, so
/// hermit continues with `--max-timeslice=disabled`. Measured 2026-10-15 on
/// the validation host: with the timer disabled it times out at the suite's
/// 120 s cap, and every other running rr case passes as with the timer
/// (rr_spinlock_priorities also times out, and is `#[ignore]`d for the
/// per-test CPU budget). The local `test.rr_suite_contract` keeps running it
/// in the pinned root. Only its hosted twin excludes it, with one exact-name
/// filterset, as `test.cli_on_host` does for
/// [`HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS`].
pub const HOSTED_PORTABLE_PMU_TIMER_RR_TESTS: &[&str] = &["rr_no_mask_timeslice"];

/// hermit-verify replay-mode cases the GitHub-hosted portable profile
/// excludes by exact name.
///
/// GitHub-hosted runners have no PMU, so hermit continues with
/// `--max-timeslice=disabled`. Measured 2026-10-15 on the validation host by
/// passing that flag to every hermit-verify/tests/replay_modes.rs case: these
/// nine chaos-replay cases (six C guests, three Rust guests) then fail or time
/// out, and every other case that runs locally still passes. The local `test.regular_crates` keeps running them in the
/// pinned root. Five strict and chaos `hermit-verify run` cases, measured the
/// same way with `--max-timeslice=disabled` in place of their
/// `--preemption-timeout`, time out: their guests spin waiting for another
/// thread, which only a preemption lets run. The other 185 of the 190 that run
/// locally pass.
/// `trace_replay_split_just_spin` remains selected in both profiles: its
/// comparisons still run without PMU support, while its additional correction
/// coverage guard reports not applicable only for corroborated run downgrades.
pub const HOSTED_PORTABLE_PMU_TIMER_REPLAY_TESTS: &[&str] = &[
    "chaos_replay_ipc_determinism_eventfd",
    "chaos_replay_ipc_determinism_pipe_order",
    "chaos_replay_ipc_determinism_socketpair",
    "chaos_replay_sched_yield_progress",
    "chaos_replay_thread_sync_determinism_barrier",
    "chaos_replay_thread_sync_determinism_rwlock",
    "chaos_replay_rust_futex_and_print",
    "chaos_replay_rust_futex_wake_some",
    "chaos_replay_rust_sched_yield",
    "verify_run_chaos_rust_futex_and_print",
    "verify_run_chaos_rust_futex_wake_some",
    "verify_run_chaos_rust_poll_spin",
    "verify_run_strict_rust_clock_total_order",
    "verify_run_strict_rust_exit_group",
];

/// `test.hermit_unit` cases the GitHub-hosted portable profile excludes by
/// exact name.
///
/// The forced-gate rows of A5 step 3c.1's harness
/// (hermit-cli/src/in_guest_delivery_harness.rs, design D60) each launch a
/// guest on in-guest-trap, whose in-guest LiteInst runtime needs CPUID
/// faulting before the guest's first instruction, the facility
/// [`HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS`] keeps off GitHub-hosted
/// runners; the harness counts a skip as a failure, so on those runners they
/// could never pass. The local `test.hermit_unit` keeps running every one in
/// the pinned root, as root. Only its hosted twin excludes them, with one
/// exact-name filterset placed before the test binary's own arguments; the
/// harness's `the_parent_runner_never_forces_the_gate`, which launches no
/// guest, still runs there.
pub const HOSTED_PORTABLE_CPUID_FAULTING_HERMIT_UNIT_TESTS: &[&str] = &[
    "in_guest_delivery_harness::forced_gate_a_managed_wait4_publishes_the_guests_own_mask",
    "in_guest_delivery_harness::forced_gate_a_masked_waits_arrivals_are_removed",
    "in_guest_delivery_harness::forced_gate_a_send_to_a_vfork_parent_is_refused_by_name",
    "in_guest_delivery_harness::forced_gate_d37_removal_runs_through_the_tools_injection",
    "in_guest_delivery_harness::forced_gate_mask_calls_act_on_the_saved_mask_in_linuxs_order",
    "in_guest_delivery_harness::forced_gate_the_polled_guest_sigtimedwait_runs",
];

/// Where the hosted unit twin's filterset goes: before the test binary's own
/// arguments, which follow its one ` -- `.
const HERMIT_UNIT_ARGUMENTS: &str = " -- ";

/// Where the hosted regular-crates twin's filterset goes: after its selection.
const REGULAR_CRATES_SELECTION_END: &str = "--exclude hermetic_infra_hermit_flaky-tests";

/// The exact-name filterset that keeps `names` out of a hosted twin.
fn hosted_exclusion_filterset(names: &[&str]) -> String {
    let exclusions = names
        .iter()
        .map(|name| format!("test(={name})"))
        .collect::<Vec<_>>()
        .join(" | ");
    format!(" -E 'not ({exclusions})'")
}

/// Where the hosted rr twin's filterset goes: right after its one binary.
const RR_SUITE_SELECTION: &str = "--test rr_suite -j 8";

fn hosted_portable_excludes(cell: &DagManifest) -> bool {
    cell.backend
        .as_deref()
        .is_some_and(|backend| HOSTED_PORTABLE_EXCLUDED_BACKENDS.contains(&backend))
}

/// Every backend set the hosted-portable exclusion has named, oldest first.
/// Plans constructed while only KVM was excluded carry `--exclude-backend kvm`
/// alone and omit only KVM's cells; retained receipts of that shape must keep
/// reading. The generator writes only the last entry,
/// [`HOSTED_PORTABLE_EXCLUDED_BACKENDS`].
const HOSTED_PORTABLE_EXCLUSION_GENERATIONS: &[&[&str]] =
    &[&["kvm"], HOSTED_PORTABLE_EXCLUDED_BACKENDS];

/// Whether constructed `step` omits `backend`'s cells under the hosted-portable
/// exclusion. Only a hosted-portable step whose harness selector carries the
/// exact exclusion flags of one generation omits that generation's backends; a
/// plan retained before any exclusion has neither the flags nor the omission,
/// and keeps reading as before. The flags follow the bucket's whole selector,
/// as the generator writes them: `--prebuilt` for most buckets, and
/// `--diagnostic-results` for the compat bucket, whose selector ends there.
pub(crate) fn hosted_step_omits_backend(step: &Step, backend: &str) -> bool {
    let anchor = step.manifest.as_ref().map_or("--prebuilt", |manifest| {
        manifest_selector_flags(&manifest.category)
    });
    step.labels == [HOSTED_PORTABLE_LABEL]
        && HOSTED_PORTABLE_EXCLUSION_GENERATIONS
            .iter()
            .any(|excluded| {
                excluded.contains(&backend)
                    && carries_exclusion_once(&step.cmd, excluded, anchor, " ")
            })
}

/// Whether constructed `step` omits `backend`'s cells: under the
/// hosted-portable exclusion ([`hosted_step_omits_backend`]), or as the
/// portable-strict-compat-only compat step that carries exactly the
/// [`PORTABLE_FOCUSED_EXCLUDED_BACKENDS`] flags after its selector. A plan
/// retained before that step carried the flags owns every compat cell of its
/// own expected plan and keeps reading as before.
pub(crate) fn step_omits_backend(step: &Step, backend: &str) -> bool {
    hosted_step_omits_backend(step, backend)
        || (step.tag() == PORTABLE_FOCUSED_COMPAT_TAG
            && PORTABLE_FOCUSED_EXCLUDED_BACKENDS.contains(&backend)
            && carries_exclusion_once(
                &step.cmd,
                PORTABLE_FOCUSED_EXCLUDED_BACKENDS,
                manifest_selector_flags("compat"),
                " ",
            ))
}

/// Whether `cmd` carries the current hosted-portable exclusion flags exactly
/// once, directly after `anchor` and followed by `after`.
fn carries_hosted_exclusion_once(cmd: &str, anchor: &str, after: &str) -> bool {
    carries_exclusion_once(cmd, HOSTED_PORTABLE_EXCLUDED_BACKENDS, anchor, after)
}

/// Whether `cmd` carries the exclusion flags for `excluded` exactly once,
/// directly after `anchor` and followed by `after`, and no other
/// `--exclude-backend` word. `test-harness` refuses a repeated
/// `--exclude-backend`, so a command that repeats the flags would fail when
/// run; a substring check alone cannot see the repeat. The word count also
/// keeps one generation's flags from matching a prefix of a later one's.
fn carries_exclusion_once(cmd: &str, excluded: &[&str], anchor: &str, after: &str) -> bool {
    let exclusion = exclusion_flags(excluded);
    let anchored = format!("{anchor}{exclusion}{after}");
    let anchored_count = if after.is_empty() {
        usize::from(cmd.ends_with(&anchored))
    } else {
        cmd.matches(&anchored).count()
    };
    anchored_count == 1
        && cmd
            .split_whitespace()
            .filter(|word| *word == "--exclude-backend")
            .count()
            == excluded.len()
}

fn hosted_portable_exclusion_flags() -> String {
    exclusion_flags(HOSTED_PORTABLE_EXCLUDED_BACKENDS)
}

/// Whether a step's command reaches one of the Buck entry points, the commands that run buck2:
/// the harvest (ci/harvest-reverie-buck.sh), the release build
/// (`build-buck-release.rs --validate-dag-build`) and ci/buck-e2e/validate-node in every form but
/// `--stage-only`, which stages with Cargo (the only runners with a separate stage node,
/// buck-local and buck-hybrid). `--validate-dag-install`, in the E2E publishers, only installs
/// the verified binary. This reads the command's text: a step that ran buck2 some other way
/// would escape it, so it is a backstop for the commands this DAG writes, not a proof.
fn reaches_buck_entry_point(cmd: &str) -> bool {
    const VALIDATE_NODE: &str = "ci/buck-e2e/validate-node";
    cmd.contains("ci/harvest-reverie-buck.sh")
        || cmd.contains("build-buck-release.rs --validate-dag-build")
        || cmd
            .match_indices(VALIDATE_NODE)
            .any(|(at, _)| !cmd[at + VALIDATE_NODE.len()..].starts_with(" --stage-only"))
}

fn exclusion_flags(excluded: &[&str]) -> String {
    excluded
        .iter()
        .map(|backend| format!(" --exclude-backend {backend}"))
        .collect()
}
// The capacity column is the step's resource's resource_caps entry: a hosted run selects its
// steps from the same validate.json, so it carries the same capacities as a local run.
const HOSTED_RESOURCE_TUPLES: [(&str, &str, i64, i64); 16] = [
    // --buck-release supports the hosted-portable plan; its one buck2 daemon per checkout.
    ("build.buck_release_artifact", "buck_daemon", 1, 1),
    ("e2e.manifest_applications", "manifest_guest", 1, 20),
    ("e2e.manifest_bin_c", "manifest_guest", 1, 20),
    ("e2e.manifest_c_programs", "manifest_guest", 8, 20),
    ("e2e.manifest_chaos_c", "manifest_guest", 1, 20),
    ("e2e.manifest_compat", "manifest_guest", 8, 20),
    ("e2e.manifest_data_handling", "manifest_guest", 1, 20),
    ("e2e.manifest_debugger_c", "manifest_guest", 1, 20),
    ("e2e.manifest_determinism_stress", "manifest_guest", 1, 20),
    ("e2e.manifest_determinism_stress_c", "manifest_guest", 1, 20),
    ("e2e.manifest_gvisor", "manifest_guest", 1, 20),
    ("e2e.manifest_language_runtimes", "manifest_guest", 1, 20),
    ("e2e.manifest_rr", "manifest_guest", 1, 20),
    ("e2e.manifest_shared_futex_c", "manifest_guest", 1, 20),
    ("e2e.manifest_system_utils", "manifest_guest", 1, 20),
    ("e2e.manifest_util_c", "manifest_guest", 1, 20),
];
/// Pinned-root consumers that run Cargo in its dev profile, each in a target
/// directory of its own (lint.clippy in target/clippy, doc.doctests in
/// target/doctests, doc.rustdoc in target/debug and target/doc), and so need
/// nothing build.e2e_artifact_in_pinned_root or the validate-profile build
/// writes: their dependency on it, kept from the host graph, only queued them
/// behind the critical path. reverie-dbt's DynamoRIO cache is per profile
/// directory and published by rename, so they never share the validate build's
/// entry either. In the full validation of 9bf1b194, replaying the graph
/// without this dependency moved its end from +525 s to +511 s.
const DEV_PROFILE_PINNED_CONSUMERS: &[&str] = &["lint.clippy", "doc.doctests", "doc.rustdoc"];
const PINNED_ROOT_PRODUCER_STEPS: &[&str] = &[
    "build.rust_scripts",
    "setup.manifest_plan",
    "build.workspace",
    "build.e2e_artifact",
    "build.liteinst_allocator_fixtures",
    "build.liteinst_runtime",
    "build.manifest_guests",
    "compatprep.hermit_release",
    // The compat fixtures snapshot the preparing environment's toolchain
    // (tests/compat/prepare_real_compat_fixtures.sh), so the in-image corpus
    // needs fixtures prepared in-image, not the host's rustup links.
    "compatprep.fixtures",
];
// Explicit execution destinations; hosted variants retain their original host commands.
const PINNED_ROOT_EXECUTION_STEPS: &[&str] = &[
    // Consumers of the one validate-profile build. They ran on the host, against
    // a second, host-built copy of the same producers, until 2026-09-30.
    "check.dbt_runtime_abi",
    "lint.clippy",
    "doc.doctests",
    "doc.rustdoc",
    "test.regular_crates",
    "test.hermit_unit",
    "test.hermit_native_exec",
    "test.hermit_exec_stop_launcher",
    "test.detcore_unit",
    "test.detcore_misc",
    "test.detcore_parallel",
    "test.detcore_time",
    "test.hermit_integration",
    "test.hermit_integration_2",
    "test.hermit_integration_3",
    "test.arbitrary_binaries",
    "test.record_replay",
    "test.cli",
    "test.liteinst_allocator",
    "test.liteinst_stacks",
    "test.isolated_dbt_workdir",
    "test.inherited_terminal_read",
    "test.pty_blocking_read",
    "test.skid_refusal_ranking",
    "test.isolation_matrix_ptrace_runtime",
    "test.isolation_matrix_dbt_in_guest",
    "test.isolated_detcore_workdir",
    "test.sabre_examples",
    "sabrecompat.sabre_examples",
    "test.hermit_modes",
    "test.app_strict_verify",
    "test.command_strict_verify",
    "test.ignored_syscall_regressions",
    "test.rr_suite_contract",
    "test.envelope_levels",
    "test.applications_e2e",
    "quick.build",
    "quick.detcore_unit",
    "quick.run_smoke",
    "quick.verify_smoke",
    "quick.record_replay_smoke",
    "privileged-build.privileged_tests",
    "privileged-cpuid.faulting",
    "privileged-pmu.preemption",
    "privileged-test.pmu_buck_chaos_cases",
    "privileged-test.pmu_ptrace_completion_cases",
    "privileged-test.pmu_cli_cases",
    "privileged-test.autofs_cases",
    "privileged-test.binder_cli_cases",
    "privileged-test.autofs_bind_cases",
    "privileged-test.pmu_detcore_time_cases",
    "privileged-cpuid.cpu_profile_v3",
    "test.pmu_integration_cases",
    "test.pmu_integration_cases_2",
    "privileged-test.cli_kvm",
    "privileged-test.deadline_slice_cap_kvm",
    "privileged-test.isolation_matrix_kvm",
    "privileged-only-cpuid.faulting",
    "privileged-only-pmu.preemption",
    "privileged-only-test.pmu_buck_chaos_cases",
    "privileged-only-test.cli_kvm",
];

const PINNED_ROOT_FORWARDED_ENV: &[&str] = &[
    "CI",
    "CARGO_BUILD_JOBS",
    "DAGRUN_STEP_STARTED_MONOTONIC_NS",
    "E2E_BUILD_ROOT",
    E2E_KERNEL_VERSION_ENV,
    E2E_MACHINE_SHORTNAME_ENV,
    "E2E_RESULT_ROOT",
    "E2E_RUN_ID",
    "HERMIT_E2E_EMPTY_WORKDIR",
    // Forwarded only when set: one pinned epoch for every harness process of a
    // run, so parity operands from different nodes give their guests one clock,
    // and the parity post-pass's two activation variables, so a run that
    // selects or disables parity cells does so inside the pinned root too.
    "HERMIT_EPOCH",
    crate::parity::PARITY_POST_PASS_ENV,
    crate::parity::PARITY_SELECT_ENV,
    crate::timeouts::TEST_CPU_TIMEOUT_MULTIPLIER_ENV,
    crate::timeouts::TEST_WALL_TIMEOUT_MULTIPLIER_ENV,
    "HERMIT_VALIDATE_HOST_CAPABILITY_PRESENT",
    // The queue adapter supplies the stamped census base under these names
    // (HERMIT_CENSUS_BASE_LISTED_IDS for a single-suite node,
    // HERMIT_CENSUS_BASE_DIR with one stamped <suite>.listed-ids per suite
    // plus HERMIT_CENSUS_BASE_COMMIT and HERMIT_CENSUS_DROPPED_FILE);
    // forwarded only when set, they carry that supply into the pinned
    // root, where counted nodes require their base and refuse by name
    // without it. Without forwarding, hermetic counted nodes never see
    // the base and fail closed.
    "HERMIT_CENSUS_BASE_COMMIT",
    "HERMIT_CENSUS_BASE_DIR",
    "HERMIT_CENSUS_BASE_LISTED_IDS",
    "HERMIT_CENSUS_DROPPED_FILE",
    // validate --keep-going sets these to 0 on every step; forwarded only
    // when set, they carry the run-past-the-first-failure opt-in into the
    // pinned root, where the counted nextest wrapper and the e2e harness
    // read them. Without forwarding, pinned-root nodes always fail fast.
    "HERMIT_E2E_FAIL_FAST",
    "HERMIT_NEXTEST_FAIL_FAST",
    // validate --tests sets these on case-selected nextest steps; forwarded
    // only when set, they carry the case filter and the named cases into the
    // pinned root, where the counted wrapper fails the node, naming them,
    // when a named case is not listed. Without forwarding, a hermetic node
    // would never see the names and a case that matches nothing would pass
    // with zero tests run.
    "HERMIT_NEXTEST_FILTER_EXPR",
    "HERMIT_NEXTEST_SELECTED_CASES",
    "HERMIT_VALIDATE_RELEASE_BUILD_MODE",
    "HERMIT_VALIDATE_BUCK_DOTSLASH",
    "HERMIT_VALIDATE_BUILD_MODE",
    "HERMIT_VALIDATE_BUCK2",
    "L4_REPS",
    "NEXTEST_TEST_THREADS",
    "PR_NUMBER",
    // validate.rs sets it to 16 MiB for every cargo and rustc of a run.
    "RUST_MIN_STACK",
    "SUPER_REPETITIONS",
    "THIRD_PARTY_BUILD_JOBS",
    "VALIDATE_VERBOSITY",
    "VALIDATE_RUN_STATE",
];
#[derive(Clone, Copy)]
struct Profile {
    label: &'static str,
    direct_steps: usize,
    selected_steps: usize,
}

// full, portable and hosted-portable each lost one step when test.dbt_parity
// and its _on_host twin were retired (slice S13 of
// https://github.com/rrnewton/hermit/issues/3301): 271/272, 260/261 and
// 251/251 before. full then gained check.canonical_adapter_accept, the
// parent-only accept arm split out of check.lint_checks: 270/271 before.
// full then gained one more step, and privileged and hosted-privileged one
// each, for the privileged system-utils nodes: 271/272, 11/19 and 12/12
// before. full, portable, quick, super and hosted-portable then gained the five
// selftest.* nodes (the quick/super variants for quick and super) split out of
// gate.manifest: 272/273, 259/260, 15/16, 145/146 and 250/250 before. The
// same five profiles then gained selftest.scorecard_commands (its quick/super
// variant for quick and super): 277/278, 264/265, 20/21, 150/151 and 255/255
// before. The one-build change of 2026-09-30 then removed Hermit producers
// only, no test, check or E2E node: full and portable lost the host
// build.workspace, build.e2e_artifact, build.runtime_release and
// build.liteinst_runtime_release and the pinned-root build.runtime_release and
// build.liteinst_runtime_release, and both gained build.host_hermit_link:
// 278/279 and 265/266 before. privileged lost the host
// privileged-only-build.privileged_tests, whose pinned-root twin its consumers
// use: 12/20 before. hosted-portable lost
// build.runtime_release and build.liteinst_runtime_release_on_host, and
// check.dbt_runtime_abi became check.dbt_runtime_abi_on_host: 256/256 before.
// full, portable and hosted-portable then gained check.script_unit_tests, split
// out of check.lint_checks: 273/274, 260/261 and 254/254 before.
// full, portable and hosted-portable then replaced 189 compat.<program> nodes
// with one e2e.manifest_compat bucket (its hosted twin for hosted-portable):
// 274/275, 261/262 and 255/255 before.
// full, portable and hosted-portable then gained check.e9patch_corpus when the
// e9patch corpus left tests/backend-parity (slice S13 of
// https://github.com/rrnewton/hermit/issues/3301): 86/87, 73/74 and
// 67/67 before. full, portable and hosted-portable then each lost one step
// when check.backend_parity_suites and its _on_host twin were retired with
// tests/backend-parity (also slice S13): 87/88, 74/75 and 68/68 before.
// full then gained privileged-test.pmu_detcore_time_cases when the 29
// tests_time cases that need a PMU left test.detcore_time and its hosted twin
// (https://github.com/rrnewton/hermit/issues/3663): 87/88 before. portable and
// hosted-portable are unchanged because the node carries only the full label.
// full and portable then gained test.record_replay, the first node to run
// hermit-cli/tests/record_replay.rs outside the super diagnostics: 88/89 and
// 74/75 before. hosted-portable is unchanged because the node has no hosted
// twin.
// full-buck-e2e is only the Buck E2E nodes; a Buck full run selects it with a
// pruned full (buck_e2e_selection), which assert_buck_e2e_selection counts.
// It gained e2e.buck_stage when the staging left e2e.buck_cells: 18/23 before.
const PROFILES: [Profile; 11] = [
    // full and portable each lost test.liteinst_strict, hosted-portable lost
    // its twin test.liteinst_strict_on_host, and super lost
    // super.liteinst_python3_verify_diagnostics when the LiteInst host hybrid
    // was retired (https://github.com/rrnewton/hermit/issues/3520): 88/89,
    // 74/75, 68/68 and 56/57 before. full and portable each gained
    // test.record_replay afterwards: 87/88 and 73/74 before. full and
    // portable then each gained build.workspace_compile_in_pinned_root, the
    // Cargo half of build.workspace_in_pinned_root, which carries the same two
    // labels: 88/89 and 74/75 before. full then gained
    // test.pmu_integration_cases when the 25 external_signal_interrupt
    // ptrace cases that need the PMU timer left test.hermit_integration and
    // its hosted twin: 89/90 before. portable and hosted-portable are
    // unchanged because the node carries only the full label.
    // full and portable each gained test.hermit_integration_2 and _3 when the
    // local test.hermit_integration began running in three shards: 94/95 and
    // 78/79 before.
    Profile {
        // The six inherited-terminal regressions add one full-only node.
        // privileged-cpuid.cpu_profile_v3 adds another
        // (https://github.com/rrnewton/hermit/issues/4243).
        // test.pmu_integration_cases_2 adds one full-only node: 97/98 before.
        // The backend isolation matrix adds three full-only nodes
        // (test.isolation_matrix_ptrace_runtime, test.isolation_matrix_dbt_in_guest
        // and privileged-test.isolation_matrix_kvm): 98/99 before.
        // The syscall conformance check added two full-only nodes
        // (test.syscall_conformance_ptrace and
        // privileged-test.syscall_conformance_kvm), 101/102 before, and they
        // left when the check moved to Reverie's own validate and CI
        // (reverie-examples/e2e/run.sh): 103/104 before.
        // full and portable each gained build.liteinst_runtime_in_pinned_root,
        // the ordinary in-guest Detcore runtime's prebuild, which carries the
        // same two labels: 101/102 and 80/81 before.
        // 102/103 since the host compatprep.fixtures step retired from
        // full/portable whenever its pinned-root twin exists (one writer
        // for the shared fixtures, issue 4997): 103/104 before.
        // privileged-test.deadline_slice_cap_kvm, the deadline_slice_cap suite
        // on KVM held to its gap ledger, adds one full-only node: 102/103
        // before.
        // build.reverie_buck (M2) is a post-split extension node: these
        // counts stay the frozen lineage; the node joins through
        // POST_SPLIT_CORE_NODES, not this table.
        // 101/102 since the host copies of the guest builds,
        // build.manifest_guests and privileged-build.manifest_guests, left
        // full: their pinned-root twins prepare every guest a local bucket
        // reads, and nothing in full consumed either host copy (dh-63c2n3):
        // 103/104 before.
        label: "full",
        direct_steps: 101,
        selected_steps: 102,
    },
    Profile {
        // 81/82 with the same host-fixtures retirement: 82/83 before.
        // 80/81 since build.manifest_guests, the host copy of the guest
        // build, left portable with the same retirement (dh-63c2n3): 81/82
        // before.
        label: "portable",
        direct_steps: 80,
        selected_steps: 81,
    },
    Profile {
        label: "quick",
        direct_steps: 21,
        selected_steps: 22,
    },
    // 56/57 since the 100 superstress repetition nodes became one node per
    // probe (5), each running its 20 repetitions: 151/152 before.
    // 52/53 since the four generated compat.<row> nodes became the one static
    // supercompat.manifest_compat (https://github.com/rrnewton/hermit/issues/4276).
    Profile {
        label: "super",
        direct_steps: 52,
        selected_steps: 53,
    },
    Profile {
        // 12/20 since privileged-test.binder_cli_cases joined the
        // privileged lane (PR 4742): 11/19 before.
        // 11/19 since privileged-build.manifest_guests, the host copy of the
        // privileged guest build, left privileged: the privileged buckets
        // read only its pinned-root twin's guests, and hosted-privileged
        // keeps its own privileged-build.manifest_guests_on_host
        // (dh-63c2n3): 12/20 before.
        // 12/20 since privileged-test.autofs_cases joined the privileged
        // lane for the two host-limited autofs cases (dh-b1go3k): 11/19
        // before.
        // autofs_bind_cases doesn't move these counts: they describe the
        // retained source lineage, and the registry admits it separately.
        label: "privileged",
        direct_steps: 12,
        selected_steps: 20,
    },
    Profile {
        label: HOSTED_PORTABLE_LABEL,
        direct_steps: 67,
        selected_steps: 67,
    },
    Profile {
        label: HOSTED_PRIVILEGED_LABEL,
        direct_steps: 13,
        selected_steps: 13,
    },
    // The corpus-only run type: its release build, fixtures and bucket, plus
    // the gate and producers they need.
    Profile {
        label: FULL_BUCK_E2E_LABEL,
        direct_steps: 19,
        selected_steps: 24,
    },
    Profile {
        label: "portable-strict-compat-only",
        direct_steps: 3,
        selected_steps: 10,
    },
    // The SaBRe run type: its fixtures and bucket, plus the validation's one
    // Hermit build (the pinned-root producers and the host link) they need.
    // 2/14 since that build's pinned-root producer became two nodes,
    // build.workspace_compile_in_pinned_root and build.workspace_in_pinned_root:
    // 2/13 before. The strict and rr run types gained the same ancestor.
    Profile {
        // Its closure gained build.liteinst_runtime_in_pinned_root through
        // build.workspace_in_pinned_root: 2/14 before.
        label: "sabre-compat-only",
        direct_steps: 3,
        selected_steps: 16,
    },
    // The rr run type: the same shape again.
    Profile {
        // Its closure gained build.liteinst_runtime_in_pinned_root through
        // build.workspace_in_pinned_root: 2/14 before.
        label: "rr-compat-only",
        direct_steps: 2,
        selected_steps: 15,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedPlan {
    schema: u64,
    cells: Vec<ExpectedCell>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedCell {
    lane: String,
    category: String,
    test: String,
    mode: String,
    backend: String,
    #[serde(default)]
    requires_host_capabilities: Vec<String>,
    /// Routing and budget fields for consumers outside the DAG (Buck cell
    /// generation). Optional so plans retained before they existed still parse.
    #[serde(default)]
    #[allow(dead_code)]
    requires: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    timeout_seconds: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    cpu_timeout_seconds: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    classification: Option<String>,
}

impl From<ExpectedCell> for DagManifest {
    fn from(cell: ExpectedCell) -> Self {
        Self {
            lane: cell.lane,
            category: cell.category,
            test: Some(cell.test),
            mode: Some(cell.mode),
            backend: Some(cell.backend),
        }
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Result<Self, String> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("clock is before Unix epoch: {error}"))?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hermit-generate-validation-dag-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path).map_err(|error| {
            format!(
                "cannot create scratch directory {}: {error}",
                path.display()
            )
        })?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn repo_root() -> Result<PathBuf, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|error| format!("cannot run git rev-parse: {error}"))?;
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

/// What makes a directory a Hermit product root, each with whether it is a
/// directory: the root manifest, this generator's own crate, and the
/// graph's directory.
const PRODUCT_ROOT_MARKERS: [(&str, bool); 3] = [
    ("Cargo.toml", false),
    ("ci/manifest-plan/Cargo.toml", false),
    ("ci/dag", true),
];

const PRODUCT_ROOT_REMEDY: &str = "pass --root DIR naming the directory that holds Hermit's root \
     Cargo.toml and ci/manifest-plan";

/// The Hermit product root the generator reads: `explicit` when given (a
/// tree that is not its own Git checkout, such as Meta's internal
/// monorepo copy, whose Git or Sapling top level, if any, is
/// not Hermit's), else the Git checkout's top level. Either is
/// canonicalized and refused, naming each missing marker, unless it holds
/// every one of PRODUCT_ROOT_MARKERS.
pub fn product_root(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let (candidate, origin) = match explicit {
        Some(path) => (path.to_path_buf(), "--root"),
        None => (
            repo_root().map_err(|error| {
                format!("cannot find the Hermit root: {error}; {PRODUCT_ROOT_REMEDY}")
            })?,
            "the Git top level",
        ),
    };
    let root = fs::canonicalize(&candidate).map_err(|error| {
        format!(
            "cannot resolve {origin} {}: {error}; {PRODUCT_ROOT_REMEDY}",
            candidate.display()
        )
    })?;
    let missing: Vec<String> = PRODUCT_ROOT_MARKERS
        .iter()
        .filter(|(marker, is_dir)| {
            let path = root.join(marker);
            if *is_dir {
                !path.is_dir()
            } else {
                !path.is_file()
            }
        })
        .map(|(marker, is_dir)| format!("{marker}{}", if *is_dir { "/" } else { "" }))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{origin} {} is not a Hermit product root: it has no {}; {PRODUCT_ROOT_REMEDY}",
            root.display(),
            missing.join(", ")
        ));
    }
    Ok(root)
}

fn generated_plan(root: &Path, scratch: &Path) -> Result<DagConfig, String> {
    // In-process, so neither generate-validation-dag nor the freshness test
    // compiles scripts/validate.rs (see scripts/lib/validate_generator.rs).
    let repetitions = SUPER_REPETITIONS
        .parse::<i64>()
        .map_err(|error| format!("invalid SUPER_REPETITIONS {SUPER_REPETITIONS:?}: {error}"))?;
    crate::validate_generator::committed_generated_partition(
        root,
        &scratch.join("run-state"),
        repetitions,
    )
}

/// The required cells each run type's manifest bucket nodes own: the default
/// run type's from ci/expected-e2e-plan.json (dereferencing to them), and
/// each run type a node selects by label from the manifests themselves.
struct Populations {
    full: Vec<DagManifest>,
    labelled: BTreeMap<&'static str, Vec<DagManifest>>,
}

impl std::ops::Deref for Populations {
    type Target = Vec<DagManifest>;

    fn deref(&self) -> &Self::Target {
        &self.full
    }
}

impl Populations {
    /// The required cells of the run type `label` selects: its labelled
    /// cells when a node selects it by label, else the default run type's
    /// subset for that profile.
    fn for_label(&self, label: &str) -> Vec<&DagManifest> {
        match self.labelled.get(label) {
            Some(cells) => cells.iter().collect(),
            None => expected_for_label(label, &self.full),
        }
    }

    /// The cells a manifest bucket node owns.
    fn owned_by(&self, step: &Step) -> Vec<&DagManifest> {
        let Some(selector) = &step.manifest else {
            return Vec::new();
        };
        let cells = match crate::validation_dag_static::manifest_run_type(&step.tag()) {
            Some(label) => self.labelled.get(label).map_or(&[][..], Vec::as_slice),
            None => &self.full[..],
        };
        cells
            .iter()
            .filter(|cell| cell.lane == selector.lane && cell.category == selector.category)
            .collect()
    }

    fn all(&self) -> impl Iterator<Item = &DagManifest> {
        self.full.iter().chain(self.labelled.values().flatten())
    }
}

fn expected_cells(root: &Path) -> Result<Populations, String> {
    let path = root.join(EXPECTED_PLAN);
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let full = expected_cells_from_json(&text)
        .map_err(|error| format!("invalid {}: {error}", path.display()))?;
    let owners = crate::execution_owners::ExecutionOwners::load(root)?;
    for cell in &full {
        if owners.owner(cell.backend.as_deref())? != "core" {
            return Err(format!(
                "{EXPECTED_PLAN} still claims a transferred cell; regenerate the actual core expected plan and retain that identity in its extension owner"
            ));
        }
    }
    let manifests = crate::runner::ManifestSet::load(root)?;
    let mut labelled = BTreeMap::new();
    for label in crate::validation_dag_static::manifest_run_types() {
        if owners.run_type_owner(label) != "core" {
            continue;
        }
        let cells = manifests
            .select(&crate::runner::Selection {
                population: Some(crate::runner::Population::Required),
                execution_backends: Some(owners.backends("core")?),
                labels: vec![label.to_string()],
                ..Default::default()
            })?
            .into_iter()
            .map(|cell| DagManifest {
                lane: cell.test.lane.clone(),
                category: cell.category.clone(),
                test: Some(cell.id.test.clone()),
                mode: Some(cell.id.mode.clone()),
                backend: cell.id.backend.clone(),
            })
            .collect::<Vec<_>>();
        if cells.is_empty() {
            return Err(format!("run type {label} requires no manifest cell"));
        }
        labelled.insert(label, cells);
    }
    Ok(Populations { full, labelled })
}

/// Decode the same source-owned expected population for generation and retained
/// plan verification. Duplicates are refused before constructing any set.
pub fn expected_cells_from_json(text: &str) -> Result<Vec<DagManifest>, String> {
    let plan: ExpectedPlan = serde_json::from_str(text)
        .map_err(|error| format!("invalid expected E2E plan: {error}"))?;
    if plan.schema != 1 {
        return Err("expected E2E plan schema must be 1".into());
    }
    let mut seen = BTreeSet::new();
    let mut cells = Vec::new();
    for cell in plan.cells {
        if [
            &cell.lane,
            &cell.category,
            &cell.test,
            &cell.mode,
            &cell.backend,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
            || cell
                .requires_host_capabilities
                .iter()
                .any(|field| field.trim().is_empty())
        {
            return Err("expected E2E plan contains an empty identity or capability".into());
        }
        let cell: DagManifest = cell.into();
        if !seen.insert(result_identity(&cell)) {
            return Err("expected E2E plan contains a duplicate cell identity".into());
        }
        cells.push(cell);
    }
    Ok(cells)
}

fn normalize_step(step: &mut Step, root: &Path, run_state: &Path) -> Result<(), String> {
    let root = root
        .to_str()
        .ok_or_else(|| "repository root is not valid UTF-8".to_string())?;
    let run_state = run_state
        .to_str()
        .ok_or_else(|| "generator scratch path is not valid UTF-8".to_string())?;
    step.result_manifests = Some(
        step.result_manifests
            .take()
            .unwrap_or_default()
            .into_iter()
            .filter(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
            .collect(),
    );
    step.cmd = step
        .cmd
        .replace(run_state, "$VALIDATE_RUN_STATE")
        .replace(root, "$PWD");
    step.desc = step
        .desc
        .replace(run_state, "$VALIDATE_RUN_STATE")
        .replace(root, "$PWD");
    step.description = step
        .description
        .replace(run_state, "$VALIDATE_RUN_STATE")
        .replace(root, "$PWD");
    for value in step.env.values_mut() {
        *value = value
            .replace(run_state, "$VALIDATE_RUN_STATE")
            .replace(root, "$PWD");
    }
    if step.timeout <= 0 || step.cpu_timeout <= 0 {
        return Err(format!(
            "{} does not carry explicit wall/CPU budgets: wall={} cpu={}",
            step.tag(),
            step.timeout,
            step.cpu_timeout
        ));
    }
    if step.hint.rss_baseline_bytes.is_none() && step.hint.hard_mem_max_bytes.is_none() {
        return Err(format!(
            "{} does not carry an explicit memory budget",
            step.tag()
        ));
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&byte))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

fn pinned_root_twin_tag(tag: &str) -> String {
    format!("{tag}{PINNED_ROOT_TWIN_SUFFIX}")
}

fn is_manifest_run(step: &Step) -> bool {
    step.manifest.is_some() || (step.group == "quick" && step.job == "e2e_verify")
}

fn is_hosted_variant(step: &Step) -> bool {
    step.job.ends_with(HOSTED_VARIANT_SUFFIX)
}

fn hosted_resource_tuples(cfg: &DagConfig) -> Result<Vec<(String, String, i64, i64)>, String> {
    let selected = select_steps_by_labels(cfg, &[HOSTED_PORTABLE_LABEL.to_string()])?;
    let mut tuples = Vec::new();
    for step in &selected.steps {
        let tag = step.tag();
        let tag = tag
            .strip_suffix(HOSTED_VARIANT_SUFFIX)
            .unwrap_or(&tag)
            .to_string();
        for (resource, demand) in &step.hint.resources {
            let capacity = selected
                .resource_caps
                .get(resource)
                .copied()
                .ok_or_else(|| {
                    format!(
                        "{HOSTED_PORTABLE_LABEL} step {} demands undeclared resource {resource}",
                        step.tag()
                    )
                })?;
            tuples.push((tag.clone(), resource.clone(), *demand, capacity));
        }
    }
    tuples.sort();
    Ok(tuples)
}

fn is_pinned_root_producer(step: &Step) -> bool {
    PINNED_ROOT_PRODUCER_STEPS.contains(&step.tag().as_str())
        || step.job == "manifest_guests"
        || (step.job == "privileged_tests"
            && step.cmd.contains("cargo ")
            && step.cmd.contains("publish-hermit-e2e-artifact.sh"))
}

/// Manifest bucket nodes that run on the validation host rather than in the
/// pinned root. The strict compatibility corpus's full-profile bucket
/// (e2e.manifest_compat) is not one of them since 2026-10-30: the pinned
/// image carries every program its rows name (measured delta before the
/// move: 25 programs, about 2.0 GiB of closure, dominated by clang and the
/// JDK), so it runs in the pinned root like the other e2e buckets. The
/// focused run types below still run on the host: `portablecompat` and
/// `supercompat` against their own release Hermit builds, and `rrcompat`
/// against the validation's shared build through `build.host_hermit_link`,
/// by their own descriptions.
pub const HOST_MANIFEST_RUNS: &[&str] = &[
    "portablecompat.manifest_compat",
    "sabrecompat.manifest_compat",
    "supercompat.manifest_compat",
    "rrcompat.manifest_compat",
];

/// The run type a manifest bucket node selects with `test-harness run
/// --label`, from the node's static source; `None` for the default run type.
pub fn manifest_run_type(tag: &str) -> Option<&'static str> {
    crate::validation_dag_static::manifest_run_type(tag)
}

/// The release Hermit compatprep.hermit_release_in_pinned_root builds, as the
/// host sees it: the pinned root's /src/target is ignored/hermetic/split/target.
pub const PORTABLE_FOCUSED_HERMIT_BIN: &str = "ignored/hermetic/split/target/release/hermit";

/// The step that runs the compat bucket for the portable-strict-compat-only
/// run type against [`PORTABLE_FOCUSED_HERMIT_BIN`].
const PORTABLE_FOCUSED_COMPAT_TAG: &str = "portablecompat.manifest_compat";

/// Backends whose cells the `PORTABLE_FOCUSED_COMPAT_TAG` step omits with
/// `--exclude-backend`. Its release build, `cargo build --locked --release -p
/// hermit-run --features liteinst`, does not build the in-guest Detcore
/// runtime (libdetcore_liteinst.so, the separate detcore-liteinst package)
/// that the `liteinst` and `in-guest-trap` backends load, so each of their
/// cells would end backend-unavailable. The run type stays what it was, the
/// corpus's ptrace cells under one release build; the full and portable
/// profiles run the in-guest cells (e2e.manifest_compat, whose e2e artifact
/// ships the runtime). The step's owned results and the run type's expected
/// population omit the same backends.
pub const PORTABLE_FOCUSED_EXCLUDED_BACKENDS: &[&str] = &["liteinst", "in-guest-trap"];

fn portable_focused_excludes(cell: &DagManifest) -> bool {
    cell.backend
        .as_deref()
        .is_some_and(|backend| PORTABLE_FOCUSED_EXCLUDED_BACKENDS.contains(&backend))
}

fn runs_in_pinned_root(step: &Step) -> bool {
    !is_hosted_variant(step)
        && !HOST_MANIFEST_RUNS.contains(&step.tag().as_str())
        && !is_buck_import_twin(step)
        && (is_manifest_run(step) || PINNED_ROOT_EXECUTION_STEPS.contains(&step.tag().as_str()))
}

/// The host-side name of the one Hermit binary that build.e2e_artifact publishes
/// inside the pinned root at target/ci/hermit.
pub(crate) const HOST_HERMIT_LINK_TAG: &str = "build.host_hermit_link";

/// Route the local host consumers of the Hermit producers to the pinned-root
/// build.
///
/// The focused compatibility run types exercise host-installed programs.
/// The pinned image now carries every program their rows name, but they,
/// and the fixtures they read, still run on the host until those buckets
/// move into the pinned root or are retired
/// (https://github.com/rrnewton/dev-hermit-beads/blob/main/issues/dh-u6do9t.md).
/// In the committed DAG, only `rrcompat` reaches the validation's one
/// Hermit through `build.host_hermit_link`, which links the host's
/// target/ci/hermit to the pinned root's published binary;
/// `portablecompat` instead runs its lane's pinned-root release build
/// and `supercompat` runs super's own host release build. The linked
/// binary runs on the host because its loader and libraries are the host nix
/// store paths the image was built from. No local host step may depend on the
/// workspace build itself.
fn route_host_consumers_to_pinned_build(cfg: &mut DagConfig) -> Result<(), String> {
    for step in &mut cfg.steps {
        if is_hosted_variant(step)
            || (is_pinned_root_producer(step) && step.tag() != "compatprep.fixtures")
            || step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
            || step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ")
            || !step
                .labels
                .iter()
                .any(|label| label != HOSTED_PORTABLE_LABEL)
        {
            continue;
        }
        let tag = step.tag();
        for dependency in &mut step.deps {
            if dependency == "build.workspace" {
                return Err(format!(
                    "local host step {tag} depends on build.workspace; only the pinned root builds Hermit"
                ));
            }
            // The corpus-only lane builds its release Hermit in the pinned
            // root; the host producer drops that lane's label.
            if dependency == "compatprep.hermit_release"
                && step.labels == ["portable-strict-compat-only"]
            {
                *dependency = pinned_root_twin_tag("compatprep.hermit_release");
            }
            if dependency == "build.e2e_artifact" {
                *dependency = if tag == HOST_HERMIT_LINK_TAG {
                    pinned_root_twin_tag("build.e2e_artifact")
                } else {
                    HOST_HERMIT_LINK_TAG.into()
                };
            }
        }
        step.deps.sort();
        step.deps.dedup();
    }
    Ok(())
}

/// A pinned-root producer that compiles or publishes Hermit itself, as opposed
/// to the host tooling producers (rust scripts, the manifest plan, the manifest
/// guests). The host copies of the rust scripts and the manifest plan serve
/// host-side checks and keep their labels; the host copies of the manifest
/// guests leave every local label their twin serves
/// ([`retire_host_guest_builds_when_twin_present`]), and test-harness validate
/// requires exactly the twin there.
fn builds_hermit(step: &Step) -> bool {
    matches!(
        step.tag().as_str(),
        "build.workspace"
            | "build.e2e_artifact"
            | "build.liteinst_allocator_fixtures"
            | LITEINST_RUNTIME_TAG
    ) || step.job == "privileged_tests"
}

/// Retire host copies of the Hermit producers that no local host step consumes.
///
/// Every producer in [`PINNED_ROOT_PRODUCER_STEPS`] gains an `_in_pinned_root`
/// twin, and the local profiles consume the twins. A host copy of a Hermit
/// producer survives in a local profile only while some local host step still
/// depends on it. Until 2026-09-30 the host originals of build.workspace,
/// build.runtime_release, build.e2e_artifact and build.liteinst_runtime_release
/// kept their local labels and a full validation compiled Hermit on the host as
/// well as in the pinned root. An unconsumed copy keeps only its hosted-portable
/// label, or is removed when it has none. Host tooling producers are left as
/// they are.
fn retire_unconsumed_host_producers(cfg: &mut DagConfig) {
    loop {
        let before = (
            cfg.steps.len(),
            cfg.steps.iter().map(|s| s.labels.len()).sum::<usize>(),
        );
        let tags = cfg
            .steps
            .iter()
            .filter(|step| {
                is_pinned_root_producer(step)
                    && builds_hermit(step)
                    && !is_hosted_variant(step)
                    && !step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
            })
            .map(Step::tag)
            .collect::<Vec<_>>();
        for tag in tags {
            let local_consumer = cfg.steps.iter().any(|step| {
                step.tag() != tag
                    && step
                        .labels
                        .iter()
                        .any(|label| label != HOSTED_PORTABLE_LABEL)
                    && step.deps.iter().any(|dependency| dependency == &tag)
            });
            let any_consumer = cfg
                .steps
                .iter()
                .any(|step| step.deps.iter().any(|dependency| dependency == &tag));
            if local_consumer {
                continue;
            }
            let step = cfg
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .expect("tag was collected from these steps");
            step.labels.retain(|label| label == HOSTED_PORTABLE_LABEL);
            if step.labels.is_empty() && !any_consumer {
                cfg.steps.retain(|step| step.tag() != tag);
            }
        }
        let after = (
            cfg.steps.len(),
            cfg.steps.iter().map(|s| s.labels.len()).sum::<usize>(),
        );
        if after == before {
            break;
        }
    }
}

// Dagrun appends admitted argv after the complete wrapper command. Re-quote
// each resulting argument before appending it to the original shell payload;
// preserve literal bytes and the original command's argument placement.
pub const PINNED_ROOT_COMMAND_GUARD: &str = r#"/src/ci/hermetic/assert-no-network.sh && /src/ci/hermetic/assert-build-dependencies.sh && hermit_payload=$1 && shift && if [ "$#" -gt 0 ]; then printf -v hermit_extra ' %q' "$@"; hermit_payload+=$hermit_extra; fi && exec bash -c "$hermit_payload""#;
pub const LEGACY_PINNED_ROOT_COMMAND_GUARD: &str = r#"/src/ci/hermetic/assert-no-network.sh && /src/ci/hermetic/assert-build-dependencies.sh && exec bash -c "$1""#;
pub const TEST_NODE_COMMAND_GUARD: &str = r#"/src/ci/hermetic/assert-no-network.sh && /src/ci/hermetic/assert-test-dependencies.sh && hermit_payload=$1 && shift && if [ "$#" -gt 0 ]; then printf -v hermit_extra ' %q' "$@"; hermit_payload+=$hermit_extra; fi && exec bash -c "$hermit_payload""#;
pub const LEGACY_TEST_NODE_COMMAND_GUARD: &str = r#"/src/ci/hermetic/assert-no-network.sh && /src/ci/hermetic/assert-test-dependencies.sh && exec bash -c "$1""#;

/// Family-to-image map at the container seam (single source in code;
/// values mirror ci/hermetic/images/*.json receipts and are
/// cross-validated by the manifest-plan tests against those files).
/// Build nodes are never mapped: only test-running e2e buckets switch.
pub fn family_image_reference(tag: &str) -> Option<&'static str> {
    match tag {
        "e2e.manifest_system_utils" => Some(
            "localhost/hermit-hermetic-mini-suite@sha256:d0b77afab51be486af62c9977d9e9d6ce0dde82dca2f4a75d5cedcd666c3434c",
        ),
        _ => None,
    }
}

fn command_guard_for_tag(tag: &str) -> &'static str {
    if family_image_reference(tag).is_some() {
        TEST_NODE_COMMAND_GUARD
    } else {
        PINNED_ROOT_COMMAND_GUARD
    }
}

fn needs_proc_locks_runtime(tag: &str) -> bool {
    matches!(
        tag,
        "test.hermit_integration"
            | "test.hermit_integration_2"
            | "test.hermit_integration_3"
            | "e2e.manifest_c_programs"
            | "quick.e2e_verify"
    )
}

/// The pinned-root wrapper of `step`'s command. Also the one construction
/// recorded_compiles::runs_exactly compares a wrapped authored compile with.
pub(crate) fn pinned_root_command(step: &Step) -> String {
    let mut env_names = PINNED_ROOT_FORWARDED_ENV
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if is_manifest_run(step)
        || step
            .structured_test_results_manifest()
            .ok()
            .flatten()
            .is_some()
    {
        env_names.insert("DAGRUN_TEST_COUNTS_PATH");
    }
    if !step.publishes.is_empty() {
        env_names.insert("DAGRUN_ARTIFACT_READY_DIR");
        env_names.insert("DAGRUN_OUTER_RUN");
    }
    env_names.extend(step.env.keys().map(String::as_str));
    if family_image_reference(&step.tag()).is_some() {
        env_names.insert("HERMIT_VALIDATION_IMAGE");
    }
    // A width channel that the root does not forward leaves the command at its
    // own default however wide the step was admitted.
    env_names.extend(step.jobs_env.as_deref().filter(|name| !name.is_empty()));
    let mut argv = vec![
        "./ci/hermetic/run-in-pinned-root.sh".to_string(),
        "--src".into(),
        ".".into(),
        "--out".into(),
        "ignored/hermetic/split".into(),
        "--src-rw".into(),
        "--cargo-home".into(),
        "ignored/hermetic/split/cargo".into(),
    ];
    if let Some(reference) = family_image_reference(&step.tag()) {
        argv.extend(["--digest".into(), reference.into()]);
    }
    // Proc-locks snapshots include OFD locks from other PID namespaces. Share
    // the native host lease inode, not one file per container or validation.
    if needs_proc_locks_runtime(&step.tag()) {
        argv.push("--proc-locks-runtime".into());
    }
    if step.tag() == "test.regular_crates" {
        argv.push("--nextest-calibration".into());
    }
    for name in env_names {
        argv.extend(["--env".into(), name.into()]);
    }
    argv.extend([
        "--".into(),
        "bash".into(),
        "-c".into(),
        command_guard_for_tag(&step.tag()).into(),
        "bash".into(),
        if step.tag() == "test.regular_crates" {
            step.cmd.replace("./ci/run-nextest-counted.sh", "./ci/run-nextest-counted.sh --calibration-launch-proof /run/hermit-nextest-launch.json")
        } else { step.cmd.clone() },
    ]);
    argv.iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

// The authored source already contains wrapped manifest commands. Keep their
// command payload unchanged while carrying the current environment policy into
// the outer wrapper; otherwise only newly cloned producers see added settings.
pub(crate) fn refresh_pinned_root_environment(tag: &str, command: &str) -> Result<String, String> {
    let (header, payload) = command
        .split_once(" -- bash -c ")
        .ok_or_else(|| format!("{tag} has an unrecognized pinned-root command boundary"))?;
    let words = header.split_whitespace().collect::<Vec<_>>();
    let mut refreshed = header.to_owned();
    let lease_options = words
        .iter()
        .filter(|word| **word == "--proc-locks-runtime")
        .count();
    match (needs_proc_locks_runtime(tag), lease_options) {
        (true, 0) => {
            let position = header.find(" --env ").unwrap_or(header.len());
            refreshed.insert_str(position, " --proc-locks-runtime");
        }
        (true, 1) | (false, 0) => {}
        _ => return Err(format!("{tag} has an unexpected proc-locks runtime option")),
    }
    for name in PINNED_ROOT_FORWARDED_ENV {
        let count = words
            .windows(2)
            .filter(|pair| pair[0] == "--env" && pair[1] == *name)
            .count();
        match count {
            0 => refreshed.push_str(&format!(" --env {name}")),
            1 => {}
            _ => {
                return Err(format!(
                    "{tag} forwards pinned-root environment name {name} more than once"
                ));
            }
        }
    }
    let digests: Vec<&str> = words
        .windows(2)
        .filter(|pair| pair[0] == "--digest")
        .map(|pair| pair[1])
        .collect();
    match (family_image_reference(tag), digests.as_slice()) {
        (Some(reference), []) => {
            let position = refreshed.find(" --env ").unwrap_or(refreshed.len());
            refreshed.insert_str(position, &format!(" --digest {reference}"));
        }
        (Some(_), [_]) => {}
        _ => {}
    }
    // Forward the image stamp only on family-mapped buckets: authored
    // static commands carry no such token, so insert it with the digest.
    if family_image_reference(tag).is_some() {
        let stamp_count = words
            .windows(2)
            .filter(|pair| pair[0] == "--env" && pair[1] == "HERMIT_VALIDATION_IMAGE")
            .count();
        match stamp_count {
            0 => refreshed.push_str(" --env HERMIT_VALIDATION_IMAGE"),
            1 => {}
            _ => {
                return Err(format!(
                    "{tag} forwards HERMIT_VALIDATION_IMAGE more than once"
                ));
            }
        }
    }
    match (family_image_reference(tag), digests.as_slice()) {
        (Some(_), []) => {}
        (Some(reference), [present]) if *present == reference => {}
        (Some(_), _) => {
            return Err(format!(
                "{tag} has an unexpected family image digest option"
            ));
        }
        (None, []) => {}
        (None, _) => {
            return Err(format!("{tag} must not set a family image digest"));
        }
    }
    let (current_guard, accepted_guards): (&str, [&str; 4]) =
        if family_image_reference(tag).is_some() {
            // Authored static commands still carry the build guard; the
            // family switch upgrades them to the test-node guard here.
            (
                TEST_NODE_COMMAND_GUARD,
                [
                    TEST_NODE_COMMAND_GUARD,
                    LEGACY_TEST_NODE_COMMAND_GUARD,
                    PINNED_ROOT_COMMAND_GUARD,
                    LEGACY_PINNED_ROOT_COMMAND_GUARD,
                ],
            )
        } else {
            (
                PINNED_ROOT_COMMAND_GUARD,
                [
                    PINNED_ROOT_COMMAND_GUARD,
                    LEGACY_PINNED_ROOT_COMMAND_GUARD,
                    PINNED_ROOT_COMMAND_GUARD,
                    LEGACY_PINNED_ROOT_COMMAND_GUARD,
                ],
            )
        };
    let current = format!("{} bash ", shell_quote(current_guard));
    let mut upgraded = None;
    for guard in accepted_guards {
        let prefix = format!("{} bash ", shell_quote(guard));
        if let Some(command) = payload.strip_prefix(&prefix) {
            upgraded = Some(format!("{current}{command}"));
            break;
        }
    }
    let payload =
        upgraded.ok_or_else(|| format!("{tag} has an unrecognized pinned-root argv guard"))?;
    Ok(format!("{refreshed} -- bash -c {payload}"))
}

/// The fetch node. Its memory cap, 1.75 GiB, is sized for a COLD Cargo home,
/// not the warm shared one ordinary runs reuse (where the fetch takes 16-18 s).
/// Measured 2026-10-08 at hermit 8d464d3b, `run-split-validate.sh --fetch-only`
/// with no seed and no cap: peaks of 1,133,400,064 and 1,142,509,568 bytes
/// (most of it page cache from writing a ~958 MB Cargo home), 20-22 s. The
/// earlier 1 GiB cap OOM-killed every cold fetch, which is every
/// `--frozen-validate` run, because such a run starts with an empty Cargo home.
/// 1.5x the higher peak is 1,713,764,352 bytes, rounded up to 7 x 256 MiB.
///
/// MEM-CAP RE-DERIVATION 2027-01-01: that 1.75-GiB cap held the node in a
/// full validate of c61a11cd, with 42,440 memory.events max, and in 94 of
/// 98 retained runs, so the node first ran under a temporary 32-GiB cap.
/// That selected run (`--only full
/// lint.clippy,doc.rustdoc,setup.pinned_root_fetch`, cold build cache)
/// passed 11 of 11 nodes, and the fetch exited 0 with cgroup memory.peak
/// 6,447,661,056 bytes (6.005 GiB) and memory.events low/high/max/oom/
/// oom_kill all 0. Its sampled anonymous maximum was only 923,783,168 bytes
/// (0.860 GiB), so the rest isn't anonymous memory; it's probably page
/// cache from writing the Cargo home, though only the total and the
/// anonymous sample were recorded. A hard cap counts cache either way, and
/// a cap below the peak just censors it again: a 4-GiB cap tried in a full
/// validate on the same day was reached 20,948 times while the node passed
/// in 101 s, about what the uncensored run took. So this node takes the same
/// rule as the other two. The hard cap is 1.5 times the measured peak
/// (9,671,491,584 bytes, 9.01 GiB) rounded up to 10 GiB, 10,737,418,240
/// bytes, and rss_baseline_bytes records the measured peak. A cap reserves
/// nothing, since validate doesn't reserve memory at step start.
///
/// The fetch itself has grown, for a reason nobody has found yet. Its own
/// comment above puts the uncapped peak at 1.14 GB on 2026-10-08, and
/// retained profiles show the work stepping up between 2026-12-22 23:10 and
/// 2026-12-23 03:50 UTC, from about 7 to 81 CPU-seconds, 23 to 98 s of wall
/// time and 0.08 to 0.87 GiB anonymous; it has stayed there. That doesn't
/// hold up the cap, which needs to clear today's peak either way, but the
/// next look-back should name the cause. One cold run also doesn't prove
/// this margin for every input.
fn pinned_root_fetch() -> Result<Step, String> {
    let text = format!(
        r#"{{"description":"Pinned-root fetch node","steps":[{{"group":"setup","job":"pinned_root_fetch","desc":"Fetch locked Cargo inputs","description":"Fetch locked Cargo inputs before network-disabled pinned-root commands.","cmd":{},"deps":[],"env":{{"VALIDATE_VERBOSITY":"1"}},"labels":[],"result_manifests":[],"timeout":600,"cpu_timeout":600,"hint":{{"rss_baseline_bytes":6447661056,"hard_mem_max_bytes":10737418240}},"fail_fast_family":"setup.pinned_root_fetch"}}]}}"#,
        serde_json::to_string(PINNED_ROOT_FETCH_COMMAND).expect("constant is serializable")
    );
    let mut step = dag_from_json(&text)
        .map_err(|error| format!("internal pinned-root fetch node is invalid: {error}"))?
        .steps
        .into_iter()
        .next()
        .ok_or_else(|| "internal pinned-root fetch node disappeared".to_string())?;
    step.deps = vec!["pre.reverie_pin".into()];
    Ok(step)
}

/// One directly constructed pinned producer step of a non-default cohort's
/// pair, in the shape `split_pinned_workspace_twin` leaves its halves:
/// pinned dependencies and environment set, payload wrapped by
/// `pinned_root_command`. The cohort environment (slug and target
/// directory) comes from the one cohort declaration, exactly as
/// `materialize` attaches it to the authored consumer.
struct CohortPinnedStep {
    cohort: crate::nextest_binaries::PreparedCohort,
    job: &'static str,
    desc: &'static str,
    description: &'static str,
    payload: String,
    deps: Vec<&'static str>,
    est_duration_s: f64,
    timeout: i64,
    cpu_timeout: i64,
    labels: &'static [&'static str],
}

fn cohort_pinned_step(spec: CohortPinnedStep) -> Result<Step, String> {
    let CohortPinnedStep {
        cohort,
        job,
        desc,
        description,
        payload,
        deps,
        est_duration_s,
        timeout,
        cpu_timeout,
        labels,
    } = spec;
    let name = cohort.name();
    // Dependencies are assigned after the parse, like the fetch node's:
    // dag_from_json refuses a dependency no step in its own document
    // declares, and these producers depend on nodes of the full graph.
    let text = format!(
        r#"{{"description":"{name} pinned producer","steps":[{{"group":"build","job":{job},"desc":{desc},"description":{description},"cmd":{cmd},"deps":[],"env":{{"HERMIT_E2E_EMPTY_WORKDIR":"/test","HERMIT_KACHE_COMPILE":"1",{cohort_env}:{slug},"CARGO_TARGET_DIR":{target_dir}}},"labels":{labels},"result_manifests":[],"timeout":{timeout},"cpu_timeout":{cpu_timeout},"jobs_flag":"","jobs_env":"CARGO_BUILD_JOBS","hint":{{"est_duration_s":{est_duration_s},"rss_baseline_bytes":15032385536,"hard_mem_max_bytes":19327352832,"classification":"cpu-bound","preferred_inner_jobs":32}},"fail_fast_family":{family}}}]}}"#,
        job = serde_json::to_string(job).expect("constant is serializable"),
        desc = serde_json::to_string(desc).expect("constant is serializable"),
        description = serde_json::to_string(description).expect("constant is serializable"),
        cmd = serde_json::to_string(&payload).expect("constant is serializable"),
        cohort_env = serde_json::to_string(crate::nextest_binaries::COHORT_ENV)
            .expect("constant is serializable"),
        slug = serde_json::to_string(
            cohort
                .env_value()
                .ok_or("a cohort producer needs a non-default cohort")?
        )
        .expect("constant is serializable"),
        target_dir = serde_json::to_string(
            cohort
                .target_dir()
                .ok_or("a cohort producer needs a cohort target directory")?
        )
        .expect("constant is serializable"),
        labels = serde_json::to_string(labels).expect("constant is serializable"),
        family = serde_json::to_string(&format!("build.{job}")).expect("constant is serializable"),
    );
    let mut step = dag_from_json(&text)
        .map_err(|error| format!("internal {name} producer node is invalid: {error}"))?
        .steps
        .into_iter()
        .next()
        .ok_or_else(|| format!("internal {name} producer node disappeared"))?;
    step.deps = deps.iter().map(|dependency| (*dependency).into()).collect();
    step.cmd = pinned_root_command(&step);
    Ok(step)
}

/// One non-default cohort's producer pair: the consumer whose declared
/// selection the compile half builds, and each half's identity and budgets.
struct CohortProducers {
    cohort: crate::nextest_binaries::PreparedCohort,
    consumer: &'static str,
    compile_tag: &'static str,
    compile_job: &'static str,
    compile_desc: &'static str,
    compile_description: &'static str,
    prepare_job: &'static str,
    prepare_desc: &'static str,
    prepare_description: &'static str,
    /// The compile half's wall bound, by the step_limits rule (its
    /// description gives the derivation).
    compile_timeout: i64,
    /// The compile half's CPU bound, per cohort (its description gives
    /// the derivation).
    compile_cpu_timeout: i64,
    /// Whether the compile half also builds the in-guest Detcore runtime
    /// beside the cohort's test executables (ci/stage-detcore-liteinst.sh),
    /// as the default workspace build does for the default cohort.
    stages_liteinst_runtime: bool,
    /// The labels both halves carry: the consumer's, since a producer no
    /// selected node consumes is work the profile didn't ask for.
    labels: &'static [&'static str],
}

/// Each non-default cohort's producer pair.
const COHORT_PRODUCERS: [CohortProducers; 3] = [
    CohortProducers {
        cohort: crate::nextest_binaries::NATIVE_EXEC_COHORT,
        consumer: "test.hermit_native_exec",
        compile_tag: PINNED_NATIVE_EXEC_COMPILE_TAG,
        compile_job: PINNED_NATIVE_EXEC_COMPILE_JOB,
        compile_desc: PINNED_NATIVE_EXEC_COMPILE_DESC,
        compile_description: PINNED_NATIVE_EXEC_COMPILE_DESCRIPTION,
        prepare_job: PINNED_NATIVE_EXEC_PREPARE_JOB,
        prepare_desc: PINNED_NATIVE_EXEC_PREPARE_DESC,
        prepare_description: PINNED_NATIVE_EXEC_PREPARE_DESCRIPTION,
        compile_timeout: 1500,
        compile_cpu_timeout: 4800,
        stages_liteinst_runtime: false,
        labels: &["full", "portable"],
    },
    CohortProducers {
        cohort: crate::nextest_binaries::EXEC_STOP_LAUNCHER_COHORT,
        consumer: "test.hermit_exec_stop_launcher",
        compile_tag: PINNED_EXEC_STOP_LAUNCHER_COMPILE_TAG,
        compile_job: PINNED_EXEC_STOP_LAUNCHER_COMPILE_JOB,
        compile_desc: PINNED_EXEC_STOP_LAUNCHER_COMPILE_DESC,
        compile_description: PINNED_EXEC_STOP_LAUNCHER_COMPILE_DESCRIPTION,
        prepare_job: PINNED_EXEC_STOP_LAUNCHER_PREPARE_JOB,
        prepare_desc: PINNED_EXEC_STOP_LAUNCHER_PREPARE_DESC,
        prepare_description: PINNED_EXEC_STOP_LAUNCHER_PREPARE_DESCRIPTION,
        compile_timeout: 960,
        compile_cpu_timeout: 4200,
        stages_liteinst_runtime: true,
        labels: &["full", "portable"],
    },
    CohortProducers {
        cohort: crate::nextest_binaries::SKID_REFUSAL_COHORT,
        consumer: "test.skid_refusal_ranking",
        compile_tag: PINNED_SKID_REFUSAL_COMPILE_TAG,
        compile_job: PINNED_SKID_REFUSAL_COMPILE_JOB,
        compile_desc: PINNED_SKID_REFUSAL_COMPILE_DESC,
        compile_description: PINNED_SKID_REFUSAL_COMPILE_DESCRIPTION,
        prepare_job: PINNED_SKID_REFUSAL_PREPARE_JOB,
        prepare_desc: PINNED_SKID_REFUSAL_PREPARE_DESC,
        prepare_description: PINNED_SKID_REFUSAL_PREPARE_DESCRIPTION,
        compile_timeout: 960,
        compile_cpu_timeout: 4200,
        stages_liteinst_runtime: false,
        labels: &["full"],
    },
];

/// Each cohort's compile node, with the consumer whose declared selection it
/// builds and the cohort itself.
pub(crate) fn cohort_compile_nodes() -> Vec<(
    &'static str,
    &'static str,
    crate::nextest_binaries::PreparedCohort,
)> {
    COHORT_PRODUCERS
        .iter()
        .map(|producers| (producers.compile_tag, producers.consumer, producers.cohort))
        .collect()
}

/// The compile-half step that builds the in-guest Detcore runtime
/// (libdetcore_liteinst.so) into the cohort's validate-profile deps
/// directory, beside its test executables, where Hermit's resolver finds it
/// when no installation is selected.
pub(crate) const EXEC_STOP_LAUNCHER_RUNTIME_STAGING: &str = "./ci/run-with-core-build.sh ./ci/stage-detcore-liteinst.sh --source . --target-dir \"${CARGO_TARGET_DIR:?}\" --profile validate --offline && ";

/// Every non-default cohort's compile and prepare producers, constructed in
/// their pinned form (no host node consumes them). Called after
/// `materialize_pinned_root`, whose retention would otherwise drop
/// authored `_in_pinned_root` jobs; admission is through
/// `POST_SPLIT_CORE_NODES` like every post-split node.
/// A cohort compile node's typed value (`recorded_compiles::CohortCompile`):
/// the cohort consumer's declared selection, and whether the cohort stages
/// the LiteInst runtime. The node's command and its build record both come
/// from it, and `recorded_compiles::assert_cohort_compiles` compares the final
/// graph's node with its command.
fn cohort_compile(
    producers: &CohortProducers,
) -> Result<crate::recorded_compiles::CohortCompile, String> {
    let selection = crate::nextest_build_selections::for_step(producers.consumer)
        .ok_or_else(|| {
            format!(
                "{} has no declared Cargo build selection",
                producers.consumer
            )
        })?
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
    Ok(crate::recorded_compiles::CohortCompile {
        selection,
        stages_liteinst_runtime: producers.stages_liteinst_runtime,
    })
}

/// Each cohort compile node's tag and typed value ([`cohort_compile`]).
pub(crate) fn cohort_compiles()
-> Result<Vec<(&'static str, crate::recorded_compiles::CohortCompile)>, String> {
    COHORT_PRODUCERS
        .iter()
        .map(|producers| Ok((producers.compile_tag, cohort_compile(producers)?)))
        .collect()
}

/// Each cohort prepare node's tag and typed value
/// (`recorded_compiles::CohortPrepare`), from the same producer declarations
/// the nodes are built from.
pub(crate) fn cohort_prepares()
-> Result<Vec<(String, crate::recorded_compiles::CohortPrepare)>, String> {
    Ok(COHORT_PRODUCERS
        .iter()
        .map(|producers| {
            (
                format!("build.{}", producers.prepare_job),
                crate::recorded_compiles::CohortPrepare {
                    cohort: producers.cohort,
                },
            )
        })
        .collect())
}

fn materialize_cohort_producers(cfg: &mut DagConfig) -> Result<(), String> {
    for producers in &COHORT_PRODUCERS {
        let compile = cohort_pinned_step(CohortPinnedStep {
            cohort: producers.cohort,
            job: producers.compile_job,
            desc: producers.compile_desc,
            description: producers.compile_description,
            payload: cohort_compile(producers)?.command(),
            deps: vec!["pre.reverie_pin", PINNED_ROOT_FETCH_TAG],
            est_duration_s: 350.0,
            timeout: producers.compile_timeout,
            cpu_timeout: producers.compile_cpu_timeout,
            labels: producers.labels,
        })?;
        let prepare = cohort_pinned_step(CohortPinnedStep {
            cohort: producers.cohort,
            job: producers.prepare_job,
            desc: producers.prepare_desc,
            description: producers.prepare_description,
            payload: crate::recorded_compiles::CohortPrepare {
                cohort: producers.cohort,
            }
            .command()?,
            deps: vec![
                producers.compile_tag,
                PINNED_RUST_SCRIPTS_TAG,
                "pre.reverie_pin",
                PINNED_ROOT_FETCH_TAG,
            ],
            est_duration_s: 260.0,
            timeout: 600,
            cpu_timeout: 1800,
            labels: producers.labels,
        })?;
        cfg.steps.push(compile);
        cfg.steps.push(prepare);
    }
    Ok(())
}

/// Add the hosted label to the corpus-derived portable compatibility rows.
///
/// Authored hosted steps and host-only variants come from the independent typed
/// source. The corpus rows are regenerated, so their label is derived here from
/// their typed generated partition rather than copied from the output artifact.
fn materialize_hosted_portable_selection(cfg: &mut DagConfig) {
    for step in &mut cfg.steps {
        if generated_partition(step) == Some(GeneratedPartition::PortableCompat)
            && !step
                .labels
                .iter()
                .any(|label| label == HOSTED_PORTABLE_LABEL)
        {
            step.labels.push(HOSTED_PORTABLE_LABEL.into());
            step.labels.sort();
            step.labels.dedup();
        }
    }
}

/// Separate the hosted dependency closure without dropping fixture success checks.
/// Generated compatibility rows keep their commands and run-state paths; only
/// their hosted identity and dependencies change. Runtime consumes these nodes.
fn materialize_hosted_test_variants(cfg: &mut DagConfig) -> Result<(), String> {
    let mut split = cfg
        .steps
        .iter()
        .filter(|step| {
            runs_in_pinned_root(step)
                && step
                    .labels
                    .iter()
                    .any(|label| label == HOSTED_PORTABLE_LABEL)
        })
        .map(Step::tag)
        .collect::<BTreeSet<_>>();
    // 16 until test.dbt_parity was retired (slice S13 of
    // https://github.com/rrnewton/hermit/issues/3301); 15 until the one-build
    // change of 2026-09-30 moved the host consumers of the retired host Hermit
    // build into the pinned root: check.dbt_runtime_abi,
    // check.backend_parity_suites, lint.clippy, doc.doctests and doc.rustdoc,
    // which were already in this split's dependency closure and became its
    // roots; 20 until check.backend_parity_suites was retired with
    // tests/backend-parity (also slice S13). 20 since test.detcore_time and its hosted twin were enrolled.
    // 19 since test.liteinst_strict, whose hosted twin was
    // test.liteinst_strict_on_host, was retired with the LiteInst host hybrid
    // (https://github.com/rrnewton/hermit/issues/3520).
    let expected_roots = crate::dag_source_ownership::hosted_split_tags(false);
    if split != expected_roots {
        return Err(format!(
            "hosted core roots changed: {split:?} != {expected_roots:?}"
        ));
    }

    // The hosted test consumers need a producer whose prepared population and
    // metadata belong to their committed profile. Keep the shared test cases
    // and features, including kvm-native-test-support, while separating the
    // hosted artifact identity from the pinned local producer.
    // Split the producer before closing over its shared downstream consumers,
    // so no hosted path retains a dependency on the local full producer.
    split.insert("build.workspace".into());
    loop {
        let previous = split.len();
        for step in &cfg.steps {
            if step
                .labels
                .iter()
                .any(|label| label == HOSTED_PORTABLE_LABEL)
                && step
                    .labels
                    .iter()
                    .any(|label| label != HOSTED_PORTABLE_LABEL)
                && step
                    .deps
                    .iter()
                    .any(|dependency| split.contains(dependency))
            {
                split.insert(step.tag());
            }
        }
        if split.len() == previous {
            break;
        }
    }
    // 213 until test.dbt_parity was retired (slice S13 of
    // https://github.com/rrnewton/hermit/issues/3301); 212 until the 189
    // compat.<program> nodes that depended on compatprep.fixtures became the
    // e2e.manifest_compat bucket (2026-10-01), whose hosted twin is authored.
    // 23 until check.backend_parity_suites was retired with
    // tests/backend-parity (also slice S13). 23 since test.detcore_time and its hosted twin were enrolled.
    // 22 since test.liteinst_strict, one of the split's roots, was retired
    // with the LiteInst host hybrid (https://github.com/rrnewton/hermit/issues/3520).
    let expected_closure = crate::dag_source_ownership::hosted_split_tags(true);
    if split != expected_closure {
        return Err(format!(
            "hosted core dependency closure changed: {split:?} != {expected_closure:?}"
        ));
    }

    let mut variants = Vec::new();
    for step in &mut cfg.steps {
        if split.contains(&step.tag()) {
            let mut hosted = step.clone();
            if hosted.tag() == "test.rr_suite_contract" {
                if hosted.cmd.matches(RR_SUITE_SELECTION).count() != 1 {
                    return Err(format!(
                        "test.rr_suite_contract must select `{RR_SUITE_SELECTION}` once"
                    ));
                }
                hosted.cmd = hosted.cmd.replacen(
                    RR_SUITE_SELECTION,
                    &format!(
                        "--test rr_suite{} -j 1",
                        hosted_exclusion_filterset(HOSTED_PORTABLE_PMU_TIMER_RR_TESTS)
                    ),
                    1,
                );
            }
            if hosted.tag() == "test.hermit_unit" {
                if hosted.cmd.matches(HERMIT_UNIT_ARGUMENTS).count() != 1 {
                    return Err(format!(
                        "test.hermit_unit must pass its test binary's arguments after one \
                         `{HERMIT_UNIT_ARGUMENTS}`"
                    ));
                }
                hosted.cmd = hosted.cmd.replacen(
                    HERMIT_UNIT_ARGUMENTS,
                    &format!(
                        "{}{HERMIT_UNIT_ARGUMENTS}",
                        hosted_exclusion_filterset(
                            HOSTED_PORTABLE_CPUID_FAULTING_HERMIT_UNIT_TESTS
                        )
                    ),
                    1,
                );
            }
            hosted.job.push_str(HOSTED_VARIANT_SUFFIX);
            hosted.labels = vec![HOSTED_PORTABLE_LABEL.into()];
            hosted.fail_fast_family = Some(hosted.tag());
            // Hosted twins carry no pinned population: each counted node is
            // census-guarded on its own listed IDs (see
            // validation_dag_static's note on the retired count table).
            let owner = hosted.tag();
            for result in hosted.result_manifests.iter_mut().flatten() {
                if let ResultManifest::StructuredTestResults(result) = result {
                    result.owner = owner.clone();
                }
            }
            step.labels.retain(|label| label != HOSTED_PORTABLE_LABEL);
            variants.push(hosted);
        }
    }
    cfg.steps.extend(variants);
    for step in &mut cfg.steps {
        if step.labels == [HOSTED_PORTABLE_LABEL] {
            for dependency in &mut step.deps {
                if split.contains(dependency) {
                    dependency.push_str(HOSTED_VARIANT_SUFFIX);
                }
            }
        }
    }
    let hosted_workspace = cfg
        .steps
        .iter_mut()
        .find(|step| step.tag() == "build.workspace_on_host")
        .ok_or("hosted workspace producer is absent")?;
    let local_prepare = "./ci/nextest-binaries.rs prepare full --build-mode \"${HERMIT_VALIDATE_BUILD_MODE:-cargo}\"";
    if hosted_workspace.cmd.matches(local_prepare).count() != 1 {
        return Err("hosted workspace producer lost the exact local preparation command".into());
    }
    hosted_workspace.cmd = hosted_workspace.cmd.replace(
        local_prepare,
        "./ci/nextest-binaries.rs prepare hosted-portable",
    );
    // The hosted profile has its own selections, so its workspace build
    // compiles their union rather than the local full profile's.
    let local_prebuild = crate::nextest_binaries::unified_prebuild_command(cfg, "full")?;
    let hosted_prebuild =
        crate::nextest_binaries::unified_prebuild_command(cfg, HOSTED_PORTABLE_LABEL)?;
    let hosted_workspace = cfg
        .steps
        .iter_mut()
        .find(|step| step.tag() == "build.workspace_on_host")
        .ok_or("hosted workspace producer is absent")?;
    let local_prebuild = local_prebuild.replace(
        "./ci/nextest-binaries.rs prepare full --build-mode \"${HERMIT_VALIDATE_BUILD_MODE:-cargo}\"",
        "./ci/nextest-binaries.rs prepare hosted-portable",
    );
    if hosted_workspace.cmd.matches(&local_prebuild).count() != 1 {
        return Err("hosted workspace producer lost the local unified workspace build".into());
    }
    hosted_workspace.cmd = hosted_workspace
        .cmd
        .replace(&local_prebuild, &hosted_prebuild);
    // The hosted runner builds at three Cargo workers on varying hardware, so
    // the hosted twin alone carries a longer wall; its CPU bound and memory
    // hints stay the local node's. See HOSTED_WORKSPACE_WALL_DESCRIPTION.
    if hosted_workspace.timeout != crate::validation_dag_static::WORKSPACE_WALL_SECONDS {
        return Err(format!(
            "hosted workspace producer inherited a {}s wall, not build.workspace's {}s",
            hosted_workspace.timeout,
            crate::validation_dag_static::WORKSPACE_WALL_SECONDS
        ));
    }
    hosted_workspace.timeout = crate::validation_dag_static::HOSTED_WORKSPACE_WALL_SECONDS;
    hosted_workspace
        .description
        .push_str(crate::validation_dag_static::HOSTED_WORKSPACE_WALL_DESCRIPTION);
    // The publisher verifies the binary it publishes against the preparation
    // record of the profile its workspace producer prepared.
    let hosted_publisher = cfg
        .steps
        .iter_mut()
        .find(|step| step.tag() == "build.e2e_artifact_on_host")
        .ok_or("hosted E2E publisher is absent")?;
    let local_assert = "./ci/nextest-binaries.rs assert full";
    if hosted_publisher.cmd.matches(local_assert).count() != 1 {
        return Err("hosted E2E publisher lost the exact prepared-record assertion".into());
    }
    hosted_publisher.cmd = hosted_publisher.cmd.replace(
        local_assert,
        "./ci/nextest-binaries.rs assert hosted-portable",
    );
    Ok(())
}

/// The authored portable Hermit integration node, whose local copy runs in shards.
pub const HERMIT_INTEGRATION_TAG: &str = "test.hermit_integration";

/// The shards of the local [`HERMIT_INTEGRATION_TAG`], as (job, first binary,
/// estimated seconds).
///
/// Until 2026-10-15 its binaries ran one test at a time, under nextest's
/// former `hermit-serialized` group, so the node's wall time was the sum of
/// its tests' times: on 2bf536af the 407 tests took 312.5 s of a 312.6 s
/// nextest run, and the node ended the DAG's portable tail at +723 s, 327 s
/// after it started. Each shard now runs eight tests at a time (its width
/// channel is NEXTEST_TEST_THREADS): every guest these binaries build under
/// CARGO_TARGET_TMPDIR goes to a `<name>-<pid>` path, so two test processes
/// of one binary never overwrite each other's program.
///
/// Each shard takes a contiguous range of binary names, from its first
/// binary up to the next shard's. Every shard runs the authored command, with
/// its prepared selection, and narrows the authored filter to its own
/// binaries, so a binary runs in exactly one shard.
/// A binary added to the node joins the shard whose range holds its name; the
/// shard's listed population is census-guarded like every counted node's. The
/// hosted twin is made before this split and runs the whole node.
///
/// The ranges and estimates are the per-binary sums of the PASS times of the
/// 2bf536af and 656b74d4 runs, averaged: 66, 123 and 125 s.
/// One shard: its job name, its first binary (None for the first shard) and
/// its estimated seconds.
pub type Shard = (&'static str, Option<&'static str>, f64);

pub const HERMIT_INTEGRATION_SHARDS: &[Shard] = &[
    ("hermit_integration", None, 66.0),
    (
        "hermit_integration_2",
        Some("copy_file_range_refusal"),
        123.0,
    ),
    ("hermit_integration_3", Some("procfs_determinism"), 125.0),
];

/// Buck import twins whose import is not about a second, as (tag, estimated
/// seconds, workers). The others take 1-2 s at one worker. At the former 1 s
/// for every twin, the dispatch order ranked e2e.manifest_c_programs_buck,
/// which full-scorecard.compatibility_buck waits for, below every ready test
/// node.
///
/// The width is the import's parity post-pass: one `hermit log-diff` per
/// compared cell (1,415 for c-programs, 1,070 for compat), which runs as many
/// at once as `--jobs` allows; the twins' counterparts already declare
/// jobs_flag `--jobs`. Measured 2026-10-17 on the rows of
/// validate-claude-coord-62374347d461-1792248733030795509-314424-be3b3567,
/// whose ingest was rerun into a private import directory: c-programs took
/// 28.8 s at --jobs 1 (30.5 s in that validation), 8.6 s at 8 and 7.1 s at
/// 16; compat 11.1 s at 1 and 4.1 s at 8; system-utils 3.4 s at 1 and 1.8 s
/// at 8. Every width published the same 1,498, 544 and 126 PASS rows and the
/// same parity population and credit (c-programs 224 full, 946 partial, 245
/// zero). The c-programs cgroup peaked at 0.60 GiB at one worker and 0.73 GiB
/// at eight, inside the twin's 1-GiB baseline; it used 32.7 and 35.3 CPU-s.
pub const BUCK_TWIN_MEASURED_ESTIMATES: &[(&str, f64, i64)] = &[
    ("e2e.manifest_c_programs_buck", 9.0, 8),
    ("e2e.manifest_compat_buck", 4.0, 8),
    ("e2e.manifest_system_utils_buck", 4.0, 1),
];

/// The authored PMU integration node, which runs in shards.
pub const PMU_INTEGRATION_TAG: &str = "test.pmu_integration_cases";

/// The shards of [`PMU_INTEGRATION_TAG`], as (job, first binary, estimated seconds).
///
/// It runs the PMU-only cases of three binaries, one test at a time, and
/// ended the DAG on e9473c43: +460 s to +669 s (209 s), after
/// test.hermit_integration ran in shards. Its e9473c43 PASS lines give
/// deadline_slice_cap 114.9 s (36 tests), external_signal_interrupt 78.1 s
/// (27) and chaos_sched_yield_progress 4.6 s (1). The first shard takes the
/// names up to deadline_slice_cap (chaos and deadline, ~120 s), the second
/// the rest (external_signal_interrupt, ~78 s). It is selected by the same
/// rule as [`HERMIT_INTEGRATION_SHARDS`].
///
/// The estimates are the medians of 38 full validations from 2026-10-16 to
/// 2026-10-17 (141 s and 98 s; the shards gained cases since e9473c43).
/// With 120 s, the first shard tied five nodes whose own 120 s estimates hid
/// medians of 24 to 96 s, and in the validation of 40c58818 it lost all five
/// ties: ready at +335 s, it waited for a slot until +384 s and ended the DAG
/// at +527 s.
pub const PMU_INTEGRATION_SHARDS: &[Shard] = &[
    ("pmu_integration_cases", None, 141.0),
    (
        "pmu_integration_cases_2",
        Some("dentry_state_determinism"),
        98.0,
    ),
];

/// The nodes that run in shards, with their shards.
const SHARDED_NODES: &[(&str, &[Shard])] = &[
    (HERMIT_INTEGRATION_TAG, HERMIT_INTEGRATION_SHARDS),
    (PMU_INTEGRATION_TAG, PMU_INTEGRATION_SHARDS),
];

fn shard_tags(shards: &[Shard]) -> Vec<String> {
    shards
        .iter()
        .map(|(job, _, _)| format!("test.{job}"))
        .collect()
}

/// Every local Hermit integration shard's tag, in shard order.
pub fn hermit_integration_shard_tags() -> Vec<String> {
    shard_tags(HERMIT_INTEGRATION_SHARDS)
}

/// Every PMU integration shard's tag, in shard order.
pub fn pmu_integration_shard_tags() -> Vec<String> {
    shard_tags(PMU_INTEGRATION_SHARDS)
}

/// The binaries of the shard at INDEX, from the node's sorted binary list.
fn shard_binaries<'a>(shards: &[Shard], binaries: &'a [String], index: usize) -> Vec<&'a String> {
    let start = shards[index].1;
    let end = shards.get(index + 1).and_then(|(_, first, _)| *first);
    binaries
        .iter()
        .filter(|binary| start.is_none_or(|start| binary.as_str() >= start))
        .filter(|binary| end.is_none_or(|end| binary.as_str() < end))
        .collect()
}

/// Split every node in [`SHARDED_NODES`] into its shards.
fn materialize_shards(cfg: &mut DagConfig) -> Result<(), String> {
    for (tag, shards) in SHARDED_NODES {
        materialize_node_shards(cfg, tag, shards)?;
    }
    Ok(())
}

/// Split the node TAG into SHARDS.
///
/// Each shard runs the authored command, with its prepared selection and
/// `--test` list, and narrows the authored filter to the shard's binaries:
/// `-E '(binary(=a) | ...) & (<authored filter>)'`. A binary therefore runs in
/// exactly one shard, and a binary's tests stay serialized there.
fn materialize_node_shards(cfg: &mut DagConfig, tag: &str, shards: &[Shard]) -> Result<(), String> {
    let index = cfg
        .steps
        .iter()
        .position(|step| step.tag() == tag)
        .ok_or_else(|| format!("{tag} is absent"))?;
    let authored = cfg.steps[index].clone();
    if authored
        .labels
        .iter()
        .any(|label| label == HOSTED_PORTABLE_LABEL)
    {
        return Err(format!("{tag} is split before its hosted twin is made"));
    }
    let binaries = authored
        .integration_test_binaries
        .clone()
        .ok_or_else(|| format!("{tag} declares no integration test binaries"))?;
    if !binaries.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(format!(
            "{tag} must list its integration test binaries sorted and once each"
        ));
    }
    // The shard filter is ANDed onto the authored one, which must be the one
    // filter and end the command.
    const FILTER: &str = " -E '";
    let Some((head, filter)) = authored.cmd.split_once(FILTER) else {
        return Err(format!("{tag} must end with one authored filter -E '...'"));
    };
    let Some(filter) = filter.strip_suffix('\'') else {
        return Err(format!("{tag} must end with one authored filter -E '...'"));
    };
    if authored.cmd.matches(" -E ").count() != 1 || filter.contains('\'') || filter.is_empty() {
        return Err(format!("{tag} must end with one authored filter -E '...'"));
    }
    let mut split = Vec::new();
    let mut covered = 0;
    for (shard_index, (job, _, estimate)) in shards.iter().enumerate() {
        let members = shard_binaries(shards, &binaries, shard_index);
        let (Some(first), Some(last)) = (members.first(), members.last()) else {
            return Err(format!("{tag} shard {job} has no binaries"));
        };
        covered += members.len();
        let mut shard = authored.clone();
        shard.job = (*job).into();
        let shard_tag = shard.tag();
        let selected = members
            .iter()
            .map(|binary| format!("binary(={binary})"))
            .collect::<Vec<_>>()
            .join(" | ");
        shard.cmd = format!("{head}{FILTER}({selected}) & ({filter})'");
        for result in shard.result_manifests.iter_mut().flatten() {
            if let ResultManifest::StructuredTestResults(result) = result {
                result.owner = shard_tag.clone();
            }
        }
        shard.fail_fast_family = Some(shard_tag.clone());
        shard.hint.est_duration_s = *estimate;
        let position = shard_index + 1;
        let count = shards.len();
        shard.desc.push_str(&format!(
            " -- shard {position} of {count}, {first} to {last}"
        ));
        shard.description.push_str(&format!(
            " SHARD {position} of {count} (validation_dag::SHARDED_NODES): the {} binaries from {first} to {last}, selected by binary(=NAME) on top of the authored filter. Each shard runs the same prepared selection, and each binary runs in one shard, serialized there. The {estimate} s estimate is this shard's.",
            members.len()
        ));
        split.push(shard);
    }
    if covered != binaries.len() {
        return Err(format!(
            "{tag} shards cover {covered} of {} binaries",
            binaries.len()
        ));
    }
    cfg.steps.splice(index..=index, split);
    Ok(())
}

/// The authored script unit-test node, which the local lanes run.
const SCRIPT_UNIT_TESTS_TAG: &str = "check.script_unit_tests";
/// Its hosted twin, which carries the longer hosted wall.
const HOSTED_SCRIPT_UNIT_TESTS_TAG: &str = "check.script_unit_tests_on_host";

/// Give the hosted portable lane its own copy of check.script_unit_tests.
///
/// The hosted runner runs the node at three CPUs on slower hardware, so the
/// twin alone carries a longer wall; its command, dependencies, CPU bound and
/// memory hints stay the local node's. See
/// HOSTED_SCRIPT_UNIT_TESTS_WALL_DESCRIPTION for the measurement.
fn materialize_hosted_script_unit_tests(cfg: &mut DagConfig) -> Result<(), String> {
    let local = cfg
        .steps
        .iter_mut()
        .find(|step| step.tag() == SCRIPT_UNIT_TESTS_TAG)
        .ok_or_else(|| format!("{SCRIPT_UNIT_TESTS_TAG} is absent"))?;
    if !local
        .labels
        .iter()
        .any(|label| label == HOSTED_PORTABLE_LABEL)
    {
        return Err(format!(
            "{SCRIPT_UNIT_TESTS_TAG} lost its {HOSTED_PORTABLE_LABEL} label"
        ));
    }
    if local.timeout != crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS {
        return Err(format!(
            "{SCRIPT_UNIT_TESTS_TAG} has a {}s wall, not its authored {}s",
            local.timeout,
            crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS
        ));
    }
    let mut hosted = local.clone();
    local.labels.retain(|label| label != HOSTED_PORTABLE_LABEL);
    hosted.job.push_str(HOSTED_VARIANT_SUFFIX);
    hosted.labels = vec![HOSTED_PORTABLE_LABEL.into()];
    hosted.fail_fast_family = Some(hosted.tag());
    hosted.timeout = crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS;
    hosted
        .description
        .push_str(crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_DESCRIPTION);
    cfg.steps.push(hosted);
    Ok(())
}

/// The label of the Buck E2E nodes a `--e2e-runner buck-local|buck-hybrid` full run
/// adds to the `full` selection; see [`buck_e2e_selection`].
pub const FULL_BUCK_E2E_LABEL: &str = "full-buck-e2e";
/// The host node that runs every E2E cell under Buck/Tpx.
///
/// Fail-fast exemption (owner early-exit directive, 2026-11-04): this
/// node deliberately runs EVERY cell even after one fails, in both
/// the default and `--keep-going` modes. All cells execute as one or
/// two parallel `buck2 test` invocations, the import twins judge the
/// complete row set, and a full run populates the RE test-result
/// cache that makes the next unchanged cell free. Stopping at the
/// first failing cell would break judging and waste the cache. The
/// node also emits no early-failure line: `ci/buck-e2e/run` captures
/// buck2's output to its work log and fetches verdicts with testx
/// only after the batch completes, so through this runner per-cell
/// results cannot stream; the first failure signal is the batch's
/// completion. The graph still aborts around it as usual.
pub const BUCK_CELLS_TAG: &str = "e2e.buck_cells";
/// The wall bound of e2e.buck_cells, in seconds, which ci/buck-e2e/validate-node
/// cannot read from dagrun.
const BUCK_STEP_WALL_ENV: &str = "HERMIT_VALIDATE_BUCK_STEP_WALL_SECONDS";
/// The host node that stages the inputs Buck does not build for
/// [`BUCK_CELLS_TAG`]. It needs only the pinned Reverie, so it runs beside the
/// rust-script build and the manifest-plan build that the cells wait for.
pub const BUCK_STAGE_TAG: &str = "e2e.buck_stage";
const BUCK_TWIN_SUFFIX: &str = "_buck";
/// The assignment that puts a twin's `target/debug/test-harness run` in import mode,
/// naming where e2e.buck_cells leaves the Buck rows.
pub const BUCK_IMPORT_ASSIGNMENT: &str =
    "E2E_IMPORT_RESULTS=\"$VALIDATE_RUN_STATE/buck-e2e/results\" ";
const BUCK_CELLS_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; ./ci/buck-e2e/validate-node --cells-only"#;
/// The stage keeps the rust-script environment although it runs no rust-script
/// (its cargo builds, ci/publish-hermit-e2e-artifact.sh, `test-harness build` and
/// tests/compat/prepare_real_compat_fixtures.sh call none), so one added later
/// fails loudly instead of compiling unprepared. It no longer waits for
/// build.rust_scripts, so whether such a call finds the prepared binaries would
/// depend on timing: it would fail or run the prepared binary, never run
/// something unprepared.
const BUCK_STAGE_COMMAND: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; ./ci/buck-e2e/validate-node --stage-only"#;
/// The scorecard that judges the cargo buckets' result files, and its twin.
const FULL_SCORECARD_TAG: &str = "full-scorecard.compatibility";
/// The `full` nodes that exist only to build inputs for, or to run, the cargo
/// E2E buckets. A Buck full run drops them with the buckets they serve.
pub const BUCK_REPLACED_PRODUCERS: &[&str] = &[
    "build.host_hermit_link",
    "build.manifest_guests_in_pinned_root",
    "compatprep.fixtures",
    "privileged-build.manifest_guests_in_pinned_root",
    "setup.manifest_plan_in_pinned_root",
];

/// The two `full-buck-e2e` nodes that run the Buck runner itself rather than
/// replace a cargo node: the stage and the cells.
fn is_buck_runner_node(step: &Step) -> bool {
    matches!(step.tag().as_str(), BUCK_CELLS_TAG | BUCK_STAGE_TAG)
}

fn is_buck_import_twin(step: &Step) -> bool {
    step.job.ends_with(BUCK_TWIN_SUFFIX)
        && step.manifest.is_some()
        && step.labels == [FULL_BUCK_E2E_LABEL]
}

/// The `full` selection of a Buck E2E run: every `full` node except the cargo
/// E2E buckets, their scorecard and [`BUCK_REPLACED_PRODUCERS`], plus the
/// `full-buck-e2e` nodes: e2e.buck_stage, e2e.buck_cells, one import twin per
/// bucket and the twin scorecard. Each twin owns its bucket's cells and writes its bucket's
/// result files, so the selection reports the same cells at the same paths.
///
/// Refuses a `full` node that still depends on a replaced node, since the
/// label closure would silently bring the cargo path back.
pub fn buck_e2e_selection(committed: &DagConfig) -> Result<DagConfig, String> {
    let replaced = buck_replaced_tags(committed)?;
    let mut pruned = committed.clone();
    // Post-split extension nodes named *_buck (the rr twins and
    // build.reverie_buck) are part of this selection's population per the
    // registry contract; no exclusion is applied here. The bracket is
    // accounted for explicitly in validate.rs's runner plan and in
    // assert_buck_e2e_selection's dropped-set derivation below.
    for step in &mut pruned.steps {
        if replaced.contains(&step.tag()) {
            step.labels.retain(|label| label != "full");
        }
    }
    let selected =
        select_steps_by_labels(&pruned, &["full".to_string(), FULL_BUCK_E2E_LABEL.into()])?;
    let kept = selected
        .steps
        .iter()
        .map(Step::tag)
        .filter(|tag| replaced.contains(tag))
        .collect::<Vec<_>>();
    if !kept.is_empty() {
        let dependents = selected
            .steps
            .iter()
            .filter(|step| step.deps.iter().any(|dep| kept.contains(dep)))
            .map(Step::tag)
            .collect::<Vec<_>>();
        return Err(format!(
            "the Buck E2E selection still needs replaced node(s) {kept:?}, through {dependents:?}"
        ));
    }
    Ok(selected)
}

/// The Buck-only subsets `scripts/validate.rs --buck-<name>` runs, each in
/// [`buck_subset_path`]: lanes, backends and categories whose every input Buck
/// builds. s1 is s0 plus the applications category.
pub const BUCK_SUBSETS: [&str; 2] = ["s0", "s1"];
/// The file of subset `name` ([`BUCK_SUBSETS`]), relative to the checkout.
pub fn buck_subset_path(name: &str) -> String {
    format!("ci/buck-e2e/subsets/{name}.json")
}
/// The s0 subset file, which `scripts/validate.rs --buck-s0` runs.
pub const BUCK_S0_SUBSET: &str = "ci/buck-e2e/subsets/s0.json";
/// The label of every node of the `--buck-s0` selection. A `--buck-<name>`
/// selection's nodes carry `buck-<name>`, and its jobs end in `_<name>`.
pub const BUCK_S0_LABEL: &str = "buck-s0";
/// The staged Buck-built harness the `--buck-s0` import twins judge with,
/// written by `ci/buck-e2e/stage --from-buck` (there is no target/debug), over
/// the staged source the cells ran: a Buck-built harness has no compiled-in
/// checkout root, and the rows record the staged `git archive` of SOURCE_SHA.
const BUCK_S0_HARNESS: &str = "ci/buck-e2e/staged/bin/test-harness run --repo-root \"$PWD/ci/buck-e2e/staged/src\" --source-sha \"$(cat ci/buck-e2e/staged/SOURCE_SHA)\" ";
/// gate.manifest's `test-harness validate` as the Buck-only gate runs it: the
/// staged Buck-built harness over the staged source, as [`BUCK_S0_HARNESS`]
/// names them (it has no checkout of its own to fall back on), with every
/// audit but the generated test footprints, which it reports NOT RUN.
const BUCK_GATE_VALIDATE: &str = "ci/buck-e2e/staged/bin/test-harness validate --without-footprint-check --repo-root \"$PWD/ci/buck-e2e/staged/src\" --source-sha \"$(cat ci/buck-e2e/staged/SOURCE_SHA)\"";
/// Where `pre.reverie_pin` compiles its two rustc checkers and keeps its
/// Reverie graph cache in a `--buck-s0` run: ignored/validation/pin-check, not
/// the checkout's target/. ci/run-reverie-pin-check.sh compiles in
/// ${CARGO_TARGET_DIR:-target}/ci (rustc; no cargo runs), and
/// scripts/check-reverie-pin.rs keeps the cache below
/// HERMIT_REVERIE_GRAPH_CACHE_ROOT, which only this plan sets, so no other
/// caller of CARGO_TARGET_DIR moves its cache. Stable across runs, so the graph
/// cache is fetched incrementally.
const BUCK_S0_PIN_CHECK_ROOT: &str = "CARGO_TARGET_DIR=\"$PWD/ignored/validation/pin-check\" HERMIT_REVERIE_GRAPH_CACHE_ROOT=\"$PWD/ignored/validation/pin-check\" ";
/// The job of the one `--buck-<name>` node that stages and runs the cells
/// (`buck_s0`).
fn buck_node_job(name: &str) -> String {
    format!("buck_{name}")
}
/// The preflight nodes the `--buck-s0` node runs beside, in dependency order.
/// Each records its exit status in [`BUCK_S0_PREFLIGHT_STATUS_DIR`], and
/// ci/buck-e2e/validate-node (HERMIT_VALIDATE_AWAIT_PREFLIGHT) waits for every
/// one before the first cell runs.
const BUCK_S0_PREFLIGHT: [&str; 2] = ["pre.submodules", "pre.reverie_pin"];
/// Where each `--buck-s0` preflight node writes `<tag>.rc`, its exit status;
/// ci/buck-e2e/validate-node reads `$VALIDATE_RUN_STATE/preflight/$tag.rc`.
const BUCK_S0_PREFLIGHT_STATUS_DIR: &str = "$VALIDATE_RUN_STATE/preflight";
/// Where each `--buck-s0` import twin writes `<tag>.rc`, its exit status, for
/// the last node ([`buck_no_cargo_job`]), which waits for every twin's record
/// instead of depending on the twins, so a failed twin does not skip it.
const BUCK_TWIN_STATUS_DIR: &str = "$VALIDATE_RUN_STATE/twin-status";
/// The job of the first `--buck-s0` node, which removes an earlier execution's
/// preflight and twin records before the preflight and the twins write them or
/// validate-node and the last node wait for them. A run state is reused by a
/// plan export's scheduler (`<export dir>/run-state`) and by a nested payload,
/// and a record left there by an earlier execution would otherwise pass a wait
/// before this execution's node finished (`buck_s0_records`).
fn buck_records_job(name: &str) -> String {
    format!("buck_{name}_records")
}

/// The command of the [`buck_records_job`] node, tagged `tag`. It refuses (exit 2, nothing
/// deleted) unless VALIDATE_RUN_STATE is an absolute path to an existing
/// directory, not a symbolic link, whose last component is named like a run
/// state (`run-<profile>-<pid>-<nonce>`, or a plan export's `run-state`); then
/// it removes only that directory's `preflight` and `twin-status` children.
fn clear_preflight_records(tag: &str) -> String {
    let refuse = format!(r#"refuse() {{ echo "{tag}: $1; nothing was deleted" >&2; exit 2; }}"#);
    let script = [
        refuse.as_str(),
        r#"d=${VALIDATE_RUN_STATE-}"#,
        r#"[[ -n $d ]] || refuse "VALIDATE_RUN_STATE is unset or empty""#,
        r#"[[ $d == /* ]] || refuse "VALIDATE_RUN_STATE=$d is not an absolute path""#,
        r#"name=${d##*/}"#,
        r#"[[ $name =~ ^run-[A-Za-z0-9-]+-[0-9]+-[0-9]+$ || $name == run-state ]] || refuse "VALIDATE_RUN_STATE=$d is not named like a run state (run-<profile>-<pid>-<nonce>, or a plan export's run-state)""#,
        r#"[[ -d $d && ! -L $d ]] || refuse "VALIDATE_RUN_STATE=$d is not an existing directory""#,
        r#"rm -rf -- "$d/preflight" "$d/twin-status""#,
    ]
    .join("; ");
    format!("bash -c {}", shell_quote(&script))
}
const BUCK_S0_AWAIT_PREFLIGHT_ENV: &str = "HERMIT_VALIDATE_AWAIT_PREFLIGHT";
const BUCK_S0_AWAIT_PREFLIGHT_SECONDS_ENV: &str = "HERMIT_VALIDATE_AWAIT_PREFLIGHT_SECONDS";
/// Put first on every `--buck-s0` node's PATH, and named by CARGO for the tools
/// that run `$CARGO` (ci/manifest-plan's locked_cargo.rs,
/// ci/build-compatible-cli.rs): [`BUCK_S0_NO_CARGO_SHIM`] runs nothing, exits 97
/// and appends the refused call to [`BUCK_S0_CARGO_REFUSED_LOG`], so a cargo call
/// fails the run even where a caller tolerates its failure ([`runs_cargo`] only
/// lints command strings).
const BUCK_S0_NO_CARGO_PATH: &str =
    "export PATH=\"$PWD/ci/buck-e2e/no-cargo:$PATH\" CARGO=\"$PWD/ci/buck-e2e/no-cargo/cargo\"; ";
/// The refusing cargo shim. [`runs_cargo`] reads this path as the shim, not as
/// cargo.
const BUCK_S0_NO_CARGO_SHIM: &str = "ci/buck-e2e/no-cargo/cargo";
/// Where the shim records a refused call, relative to the checkout. The shim
/// finds it from its own path, so the record survives where VALIDATE_RUN_STATE
/// does not: the stage's fixture builds set their own, and buck2 clears a test's
/// environment but for PATH and five others. When a `--buck-s0` run starts,
/// scripts/validate.rs, holding the invocation lock, renames an earlier run's
/// record beside it (`cargo-refused.before-<run>.log`).
pub const BUCK_S0_CARGO_REFUSED_LOG: &str = "ignored/validation/cargo-refused.log";
/// The job of the last `--buck-<name>` node (`no_cargo_s0`): after every import
/// twin, it refuses on any refused cargo call, the twins' included.
fn buck_no_cargo_job(name: &str) -> String {
    format!("no_cargo_{name}")
}
/// The job of the `--buck-<name>` stand-in for gate.manifest (`manifest_s0`),
/// which runs the Cargo-built target/debug/test-harness validate.
fn buck_gate_job(name: &str) -> String {
    format!("manifest_{name}")
}
/// The buck2 daemon runs in its own systemd scope (buck2.slice), outside the
/// node's cgroup, so the node's box and CPU budget do not see the cells:
/// ci/buck-e2e/validate-node sets the scope's MemoryMax to this many bytes and
/// stops the daemon once the scope's CPU passes the node's CPU budget.
const BUCK_S0_DAEMON_MEMORY_MAX_ENV: &str = "HERMIT_VALIDATE_BUCK_DAEMON_MEMORY_MAX";
const BUCK_S0_DAEMON_CPU_SECONDS_ENV: &str = "HERMIT_VALIDATE_BUCK_DAEMON_CPU_SECONDS";
/// 32 GiB: 1.5 times the highest daemon-scope memory.peak measured in a cold
/// `--buck-s0` run of s0 (21.3 GiB on 2026-11-17, on the host named in
/// docs/TESTING_ENVIRONMENTS.md, Named measurement hosts; the range was
/// 12.4-21.3 GiB). Also the node's admission estimate, since dagrun cannot see
/// the daemon's memory to correct it.
const BUCK_S0_DAEMON_MEMORY_MAX_BYTES: i64 = 32 << 30;

/// `cmd` with its exit status written to `<dir>/<tag>.rc` (by rename, so a
/// reader never sees half a file) and kept as the node's own. An EXIT trap set
/// before `cmd` writes the record, so `cmd` stays the END of the command
/// string: dagrun appends a step's inner-parallelism arguments there
/// (`dagrun::model::command_with_inner_jobs`, for example the c-programs
/// twin's `--jobs 8`), and they must reach `cmd`'s last program, not land
/// after a trailing `exit`. The trap runs on every exit of the node's shell,
/// an `exit` inside `cmd` and a `set -e` failure included, and its own `exit`
/// keeps the status.
///
/// dagrun ends a node it kills (at its wall or CPU budget, or on a
/// cancellation) with SIGTERM to the node's process group, then SIGKILL after
/// a grace. Bash runs the EXIT trap on that SIGTERM too, but `$?` there is the
/// status of the last command that completed, typically an earlier `export`,
/// so the record would read 0 for a killed node. The TERM, INT and HUP traps
/// therefore exit with the shell's own statuses for those signals (143, 130 and
/// 129), and the EXIT trap records that. A node killed by SIGKILL (for example
/// one whose child ignores SIGTERM, so its shell is still waiting when the
/// grace ends) writes no record, which leaves the reader to refuse when its
/// wait runs out. `cmd` must not set a trap of its own or `exec`, either of
/// which would drop or falsify the record ([`refuse_record_breakers`]).
///
/// The signal traps come BEFORE the EXIT trap. Once an EXIT trap is set, bash
/// handles TERM, INT and HUP itself and runs that trap with `$?` from the last
/// completed command (0 for the `trap` builtin), so a signal landing between an
/// earlier EXIT trap and its signal trap would record 0. In this order a signal
/// at any point leaves either no record (before the EXIT trap is set: the
/// shell dies of it, or exits from its signal trap) or the signal's status.
fn recording_status(cmd: &str, dir: &str, tag: &str) -> String {
    assert!(
        !dir.contains('\'') && !tag.contains('\''),
        "a status record path is quoted in single quotes"
    );
    let file = format!("{dir}/{tag}.rc");
    format!(
        "trap 'exit {}' TERM; trap 'exit {}' INT; trap 'exit {}' HUP; trap 'rc=$?; mkdir -p \"{dir}\" && echo \"$rc\" > \"{file}.tmp\" && mv \"{file}.tmp\" \"{file}\"; exit $rc' EXIT; {cmd}",
        RECORDED_SIGNAL_STATUSES[0], RECORDED_SIGNAL_STATUSES[1], RECORDED_SIGNAL_STATUSES[2]
    )
}

/// The statuses [`recording_status`] records for a node killed by SIGTERM,
/// SIGINT and SIGHUP: 128 plus the signal number, as the shell reports them.
const RECORDED_SIGNAL_STATUSES: [u8; 3] = [143, 130, 129];

/// Refuse a command [`recording_status`] cannot record: one that sets any trap
/// of its own (replacing the recorder's EXIT trap, or the TERM, INT and HUP
/// traps that keep a killed node's record non-zero) or `exec`s (leaving the
/// shell before the trap runs), or that runs `eval` or `source`, which could do
/// either out of sight. A word counts with its quotes and backslashes removed,
/// and an assignment's value is a word (`x=exec`), so `\exec`, `"trap"` and
/// `x=exec; $x` are refused too.
///
/// It is a cheap lint on the command's words, which cannot see inside a script
/// the command runs, a `.` (it also names the current directory, as in
/// `--src .`), a variable set outside the command, or a word the shell builds
/// at run time (`$'\x65xec'`, `$(printf …)`, `${a}p`). A hidden `exec` or EXIT
/// trap fails closed: no record, so the reader refuses. A hidden trap that
/// restores a signal's default does not: bash still runs the EXIT trap on that
/// signal, so a killed node would record its last completed command's status.
/// No committed command it checks runs a trap, `exec`, `eval` or `source`: the
/// selection tests build every subset through it.
fn refuse_record_breakers(tag: &str, cmd: &str) -> Result<(), String> {
    let words = cmd
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, ';' | '&' | '|' | '(' | ')' | '=' | '`' | '$' | '{' | '}')
        })
        .map(|word| word.replace(['"', '\'', '\\'], ""))
        .collect::<Vec<_>>();
    for breaker in ["trap", "exec", "eval", "source"] {
        if words.iter().any(|word| word == breaker) {
            return Err(format!(
                "{tag}'s command runs `{breaker}`, which would drop its exit-status record"
            ));
        }
    }
    Ok(())
}

/// [`recording_status`] into `$VALIDATE_RUN_STATE/preflight`, where
/// ci/buck-e2e/validate-node waits for a preflight node's record.
fn recording_preflight_status(cmd: &str, tag: &str) -> String {
    recording_status(cmd, BUCK_S0_PREFLIGHT_STATUS_DIR, tag)
}

/// The command of the last `--buck-<name>` node ([`buck_no_cargo_job`]),
/// tagged `tag`: wait up to `bound` seconds for each import twin's exit status
/// in [`BUCK_TWIN_STATUS_DIR`], so every twin has finished and no node can
/// still call cargo, then refuse on any refused cargo call. It reports each
/// twin's status but judges none: the twins own their verdicts, and this node's
/// verdict is the no-cargo property alone. A twin killed at its wall or
/// cancelled by an eager exit leaves no verdict, whichever way it shows: no
/// status within the bound (killed by SIGKILL), or a recorded signal status
/// ([`RECORDED_SIGNAL_STATUSES`]), written while dagrun's reap grace may still
/// leave the twin's processes running. Either way the node names the twin and
/// exits 1.
fn buck_no_cargo_wait_then_check(tag: &str, twins: &[String], bound: i64) -> String {
    let killed = RECORDED_SIGNAL_STATUSES
        .map(|status| status.to_string())
        .join("|");
    let wait = format!(
        "deadline=$((SECONDS + {bound})); statuses=; for twin in {}; do f=\"{BUCK_TWIN_STATUS_DIR}/$twin.rc\"; until [ -e \"$f\" ]; do if [ \"$SECONDS\" -ge \"$deadline\" ]; then echo \"{tag}: the import twin $twin wrote no exit status to $f within {bound} s, so it may not have finished; no verdict\" >&2; exit 1; fi; sleep 5; done; s=$(cat \"$f\"); case \"$s\" in {killed}) echo \"{tag}: the import twin $twin was killed by a signal (exit $s in $f), so its processes may still be running; no verdict\" >&2; exit 1;; esac; statuses=\"$statuses $twin=$s\"; done; echo \"{tag}: every import twin finished (exit statuses:$statuses; the twins own those verdicts)\"",
        twins.join(" ")
    );
    format!(
        "{wait}; {}; echo \"{tag}: the no-cargo shim refused no call\"",
        buck_s0_cargo_refusal_check(tag)
    )
}

/// A Buck-only E2E subset: the plan cells in every one of its lists. `name`
/// is one of [`BUCK_SUBSETS`] and names the selection's nodes.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct BuckSubset {
    pub name: String,
    pub lanes: Vec<String>,
    pub backends: Vec<String>,
    pub categories: Vec<String>,
}

impl BuckSubset {
    /// Subset `name` from the text of its file, [`buck_subset_path`]`(name)`,
    /// whose own `name` must be `name`.
    pub fn from_json(name: &str, text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct File {
            name: String,
            lanes: Vec<String>,
            backends: Vec<String>,
            categories: Vec<String>,
        }
        let path = buck_subset_path(name);
        if !BUCK_SUBSETS.contains(&name) {
            return Err(format!(
                "no Buck-only subset is named {name:?}; the subsets are {BUCK_SUBSETS:?}"
            ));
        }
        let file: File = serde_json::from_str(text).map_err(|error| format!("{path}: {error}"))?;
        if file.name != name {
            return Err(format!("{path}: its name is {:?}, not {name:?}", file.name));
        }
        let subset = BuckSubset {
            name: file.name,
            lanes: file.lanes,
            backends: file.backends,
            categories: file.categories,
        };
        if subset.lanes.is_empty() || subset.backends.is_empty() || subset.categories.is_empty() {
            return Err(format!(
                "{path}: lanes, backends and categories must each name at least one"
            ));
        }
        Ok(subset)
    }
}

/// Whether a node command runs cargo, a rust-script (which cargo compiles, or
/// the ci/rust-script-bin wrapper reads from target/ci/rust-scripts) or a Cargo
/// build product, which a `--buck-s0` plan must never do. A cheap lint on the
/// command strings, which cannot see inside the scripts a command runs; the
/// enforcement is [`BUCK_S0_NO_CARGO_PATH`].
fn runs_cargo(cmd: &str) -> bool {
    let cmd = &cmd.replace(BUCK_S0_NO_CARGO_SHIM, "ci/buck-e2e/no-cargo/");
    cmd.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| word == "cargo" || word == "rust-script")
        || cmd
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
            .any(|word| word.ends_with(".rs"))
        || cmd.contains("target/debug/")
        || cmd.contains("target/release/")
        || cmd.contains("target/validate/")
}

/// The shell check a `--buck-s0` gate node runs first: exit 1, naming every
/// refused call, if the no-cargo shim recorded any ([`BUCK_S0_CARGO_REFUSED_LOG`]).
fn buck_s0_cargo_refusal_check(tag: &str) -> String {
    format!(
        "if [ -e \"$PWD/{BUCK_S0_CARGO_REFUSED_LOG}\" ]; then echo \"{tag}: the no-cargo shim refused these calls from --buck-s0 nodes:\" >&2; cat \"$PWD/{BUCK_S0_CARGO_REFUSED_LOG}\" >&2; exit 1; fi"
    )
}

/// The plan of `scripts/validate.rs --buck-s0`: a Buck-only validation of one
/// subset with ZERO cargo nodes, in a checkout that needs no Cargo target
/// directory. It keeps the two preflight nodes (pre.submodules, and
/// pre.reverie_pin with its rustc checkers compiled into the run's state), adds
/// ONE node, e2e.buck_s0, built from the committed e2e.buck_cells, that stages
/// and runs the cells with one buck2 daemon (ci/buck-e2e/validate-node with no
/// argument under HERMIT_VALIDATE_E2E_RUNNER=buck-stock: ci/buck-e2e/stage
/// --from-buck, then the public buck2's stock test runner over the subset's
/// cells) beside the preflight, waiting for the preflight before any cell;
/// gate.manifest_s0, which refuses if any node ran cargo and runs the staged
/// Buck-built harness's `validate --without-footprint-check`
/// (`BUCK_GATE_VALIDATE`) in place of gate.manifest; and one import twin per
/// (lane, category) of the subset,
/// cloned from the committed `<bucket>_buck` twin with the staged Buck-built
/// harness and the plan's other backends excluded, so each twin selects exactly
/// the subset's cells of its bucket and writes that bucket's result files,
/// recording its exit status; and gate.no_cargo_s0, which waits for every
/// twin's record and then refuses if any node ran cargo, so its verdict exists
/// even when a twin fails (`buck_no_cargo_wait_then_check`).
/// Every other node is left out. Every node runs with the refusing cargo shim
/// first on its PATH (`BUCK_S0_NO_CARGO_PATH`).
///
/// `plan_backends` is every backend of ci/expected-e2e-plan.json. Refuses a
/// subset that names a backend outside them, a category or lane without a
/// committed twin, and any selected node whose command string runs cargo.
pub fn buck_subset_selection(
    committed: &DagConfig,
    subset: &BuckSubset,
    plan_backends: &BTreeSet<String>,
) -> Result<DagConfig, String> {
    let name = subset.name.as_str();
    let flag = format!("--buck-{name}");
    let subset_path = buck_subset_path(name);
    let node_job = buck_node_job(name);
    let gate_job = buck_gate_job(name);
    let find = |tag: &str| {
        committed
            .steps
            .iter()
            .find(|step| step.tag() == tag)
            .cloned()
            .ok_or_else(|| format!("the {flag} selection needs committed node {tag}"))
    };
    let unknown = subset
        .backends
        .iter()
        .filter(|backend| !plan_backends.contains(*backend))
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        return Err(format!(
            "{subset_path} names backends {unknown:?} the plan does not hold"
        ));
    }
    let excluded = plan_backends
        .iter()
        .filter(|backend| !subset.backends.contains(*backend))
        .map(|backend| format!(" --exclude-backend {backend}"))
        .collect::<String>();
    let relabel = |step: &mut Step| {
        step.labels = vec![format!("buck-{name}")];
        step.fail_fast_family = Some(step.tag());
    };
    let mut steps = Vec::new();

    // First, before the preflight writes its records or validate-node reads
    // them, an earlier execution's records go (buck_records_job).
    let mut records = find(BUCK_S0_PREFLIGHT[0])?;
    records.job = buck_records_job(name);
    records.cmd = clear_preflight_records(&records.tag());
    records.desc = format!("Remove an earlier execution's {flag} preflight records");
    records.description = format!(
        "Selected only by scripts/validate.rs {flag}, first. Removes {BUCK_S0_PREFLIGHT_STATUS_DIR}, so the preflight nodes ({}) and e2e.{node_job}, which depend on this node, see only this execution's records: a run state is reused by a plan export's scheduler and by a nested payload, and an earlier execution's 0 would otherwise pass e2e.{node_job}'s preflight wait before this execution's preflight finished. Refuses, deleting nothing, unless VALIDATE_RUN_STATE is an existing absolute directory named like a run state (run-<profile>-<pid>-<nonce>, or a plan export's run-state).",
        BUCK_S0_PREFLIGHT.join(", ")
    );
    records.deps = Vec::new();
    records.env.clear();
    records.timeout = 60;
    records.cpu_timeout = 30;
    relabel(&mut records);
    let records_tag = records.tag();
    steps.push(records);

    let mut submodules = find(BUCK_S0_PREFLIGHT[0])?;
    refuse_record_breakers(BUCK_S0_PREFLIGHT[0], &submodules.cmd)?;
    submodules.cmd = recording_preflight_status(&submodules.cmd, BUCK_S0_PREFLIGHT[0]);
    submodules.deps = vec![records_tag.clone()];
    relabel(&mut submodules);
    let submodules_wall = submodules.timeout;
    steps.push(submodules);
    let mut pin = find(BUCK_S0_PREFLIGHT[1])?;
    let pin_call = "hermit_run_pin_check ./ci/run-reverie-pin-check.sh";
    if pin.cmd.matches(pin_call).count() != 1 {
        return Err("pre.reverie_pin lost its one ci/run-reverie-pin-check.sh call".into());
    }
    pin.cmd = pin
        .cmd
        .replace(pin_call, &format!("{BUCK_S0_PIN_CHECK_ROOT}{pin_call}"));
    refuse_record_breakers(BUCK_S0_PREFLIGHT[1], &pin.cmd)?;
    pin.cmd = recording_preflight_status(&pin.cmd, BUCK_S0_PREFLIGHT[1]);
    relabel(&mut pin);
    let pin_wall = pin.timeout;
    steps.push(pin);

    // ONE node stages and runs the cells, so the stage's buck2 daemon is the
    // cells' daemon. dagrun ends every node by killing each process that
    // carries the node's DAGRUN_STEP nonce, and a buck2 daemon inherits it
    // from its client, so a daemon never outlives its node: with a stage node
    // and a cells node, the cells always started a cold daemon and analysed
    // and built again. The node runs beside the preflight, which only reads
    // the checkout (the pin check skips the staged copy). A failed preflight
    // cancels it at once by the default fail-fast (validate collapses every
    // family into the global eager exit), and under -k, which cancels
    // nothing, validate-node waits for the preflight's exit statuses before
    // the first cell and refuses on a failed or silent one.
    let stage = find(BUCK_STAGE_TAG)?;
    let mut cells = find(BUCK_CELLS_TAG)?;
    let cells_only = "./ci/buck-e2e/validate-node --cells-only";
    if cells.cmd.matches(cells_only).count() != 1 {
        return Err(format!("{BUCK_CELLS_TAG} lost its one {cells_only} call"));
    }
    cells.cmd = cells.cmd.replace(cells_only, "./ci/buck-e2e/validate-node");
    cells.job = node_job.clone();
    cells.desc = "Stage and run the Buck-only subset's cells with one buck2 daemon".into();
    cells.description = format!(
        "Selected only by scripts/validate.rs {flag}. One node, so the stage's buck2 daemon is the cells' daemon (dagrun reaps a node's processes, a daemon its client started included, when the node ends). On the host, ci/buck-e2e/validate-node with no argument under HERMIT_VALIDATE_E2E_RUNNER=buck-stock runs ci/buck-e2e/stage --from-buck (//ci/buck-e2e:harness-bin built by the given buck2, `git archive HEAD`, the subset's fixtures built by that Buck-built harness, and the libunwind runtime closure the Buck-built hermit loads; it refuses a tree with uncommitted changes to tracked files), then waits for the preflight it runs beside ({}, each one's exit status in {BUCK_S0_PREFLIGHT_STATUS_DIR}/<tag>.rc; a failed or silent preflight ends the node before any cell), then runs the subset's shell-test twins (//ci/buck-e2e:stock-local, every cell on this host, the Buck-built //hermit-cli:hermit-release) and ingests their artifacts into $VALIDATE_RUN_STATE/buck-e2e/results with ci/buck-e2e/ingest.py --local-listing, which refuses unless the cells Buck ran are exactly the subset plan's. No cargo runs and nothing is written to target/; the third-party rules shim/third-party/rust/BUCK are the checkout's setup, generated once by bootstrap/regenerate-rust-deps for this checkout's inputs (refused on a stamp mismatch). The buck2 daemon and the cells run in the daemon's own systemd scope, outside this node's cgroup, so this node's box and CPU budget do not cover them: before the stage, validate-node starts the daemon, sets the scope's MemoryMax to {BUCK_S0_DAEMON_MEMORY_MAX_ENV} bytes, stops the daemon (failing the node) once the scope's CPU passes {BUCK_S0_DAEMON_CPU_SECONDS_ENV} (this node's CPU budget), and records the scope's CPU and memory.peak. It judges nothing: the import twins own the verdicts. Subset: {subset_path}.",
        BUCK_S0_PREFLIGHT.join(", ")
    );
    // Beside the preflight: only after the first node's clear.
    cells.deps = vec![records_tag.clone()];
    // Both committed bounds: this node does the stage's work and the cells'.
    cells.timeout += stage.timeout;
    cells.cpu_timeout += stage.cpu_timeout;
    cells.hint.est_duration_s += stage.hint.est_duration_s;
    cells.hint.rss_baseline_bytes = Some(BUCK_S0_DAEMON_MEMORY_MAX_BYTES);
    cells.env.insert(
        BUCK_S0_DAEMON_MEMORY_MAX_ENV.into(),
        BUCK_S0_DAEMON_MEMORY_MAX_BYTES.to_string(),
    );
    cells.env.insert(
        BUCK_S0_DAEMON_CPU_SECONDS_ENV.into(),
        cells.cpu_timeout.to_string(),
    );
    cells
        .env
        .insert(BUCK_STEP_WALL_ENV.into(), cells.timeout.to_string());
    cells.env.insert(
        BUCK_S0_AWAIT_PREFLIGHT_ENV.into(),
        BUCK_S0_PREFLIGHT.join(" "),
    );
    cells.env.insert(
        BUCK_S0_AWAIT_PREFLIGHT_SECONDS_ENV.into(),
        (submodules_wall + pin_wall).to_string(),
    );
    relabel(&mut cells);
    steps.push(cells.clone());

    // gate.manifest runs the Cargo-built target/debug/test-harness validate.
    // The staged Buck-built harness runs the same validate here, with
    // --without-footprint-check: every audit (DAG correspondence, budget
    // ordering, determinism-stress evidence, CLI brackets, the expected plan
    // and the synced cell files, after the front-door manifest planner) except
    // the generated footprints, whose target/debug/generate-test-footprints runs
    // `cargo metadata`; validate prints that check as NOT RUN.
    let mut gate = find("gate.manifest")?;
    gate.job = gate_job.clone();
    let gate_template = gate.clone();
    gate.cmd = format!(
        "{}; {BUCK_GATE_VALIDATE}",
        buck_s0_cargo_refusal_check(&format!("gate.{gate_job}"))
    );
    gate.desc =
        "Buck-only gate: no node ran cargo, and the staged harness's manifest audits".into();
    gate.description = format!(
        "Selected only by scripts/validate.rs {flag}, in place of gate.manifest (the Cargo-built target/debug/test-harness validate). After {}, whose preflight wait means both preflight nodes have exited: it refuses if any {flag} node ran cargo ({BUCK_S0_CARGO_REFUSED_LOG}, which {BUCK_S0_NO_CARGO_SHIM} appends to), then runs the staged Buck-built harness's validate over the staged source ({BUCK_GATE_VALIDATE}). That is gate.manifest's own command on the Buck-built binary: the front-door manifest planner, then the DAG correspondence, budget ordering, determinism-stress evidence and CLI bracket audits, each printing what it checked, then the expected plan and the cell files synced from the manifests. One audit does not run in this mode, and validate prints it as NOT RUN: the generated test footprints, whose Cargo-built target/debug/generate-test-footprints runs cargo metadata.",
        cells.tag()
    );
    gate.deps = vec![cells.tag()];
    gate.env.clear();
    relabel(&mut gate);
    let gate_tag = gate.tag();
    steps.push(gate);
    let mut twin_tags = Vec::new();
    let mut longest_twin_wall = 0;

    for lane in &subset.lanes {
        let group = match lane.as_str() {
            "portable" => "e2e",
            "privileged" => "privileged-e2e",
            other => {
                return Err(format!(
                    "{subset_path} names lane {other}, which has no E2E group"
                ));
            }
        };
        for category in &subset.categories {
            let tag = format!(
                "{group}.manifest_{}{BUCK_TWIN_SUFFIX}",
                category.replace('-', "_")
            );
            let mut twin = find(&tag)?;
            let launcher = format!("{BUCK_IMPORT_ASSIGNMENT}target/debug/test-harness run ");
            if twin.cmd.matches(&launcher).count() != 1 {
                return Err(format!(
                    "{tag} lost its one import-mode test-harness launcher"
                ));
            }
            twin.cmd = format!(
                "{}{excluded}",
                twin.cmd.replace(
                    &launcher,
                    &format!("{BUCK_IMPORT_ASSIGNMENT}{BUCK_S0_HARNESS}")
                )
            );
            twin.job.push_str(&format!("_{name}"));
            twin.desc = format!("{} (Buck-only subset)", twin.desc);
            twin.description = format!(
                "The {flag} import twin of {tag}: the same bucket's result files from the rows {} wrote, judged by the staged Buck-built test-harness, with the plan's backends outside the subset excluded ({}), so it owns exactly the subset's cells of the bucket. Its exit status also goes to {BUCK_TWIN_STATUS_DIR}/<tag>.rc, which the last node waits for.",
                cells.tag(),
                excluded.trim()
            );
            twin.deps = vec![cells.tag(), gate_tag.clone(), BUCK_S0_PREFLIGHT[1].into()];
            relabel(&mut twin);
            let owner = twin.tag();
            refuse_record_breakers(&owner, &twin.cmd)?;
            twin.cmd = recording_status(&twin.cmd, BUCK_TWIN_STATUS_DIR, &owner);
            longest_twin_wall = longest_twin_wall.max(twin.timeout);
            twin_tags.push(owner.clone());
            for result in twin.result_manifests.iter_mut().flatten() {
                if let ResultManifest::StructuredTestResults(result) = result {
                    result.owner = owner.clone();
                }
            }
            steps.push(twin);
        }
    }

    // The twins run after gate.manifest_s0, so this last node checks the shim's
    // record again once they are done: its verdict says whether any node, the
    // twins included, ran cargo. It waits for the twins' recorded exit statuses
    // rather than depending on the twins, because dagrun skips every dependent
    // of a failed node: a twin's FAIL would otherwise leave the no-cargo
    // question without a verdict, as it did in every run before this.
    let mut last = gate_template;
    last.job = buck_no_cargo_job(name);
    let last_tag = last.tag();
    // The longest twin wall plus a minute for the last record to land. The
    // twins start when this node does (both wait on gate.manifest_s0) and run
    // side by side; import-only twins took 2-7 s each in the 2026-11-18 s0 run
    // against walls of 600 s. So one twin running to its own wall still fits,
    // and twins that queue behind each other near their walls end in a "no
    // verdict" refusal, never a pass. Summing the walls instead made this the
    // plan's longest node (5520 s for s0, above the cells node), which refused
    // --run-timeout values the plan accepted before and held this node's
    // memory reservation for up to 91 minutes after a twin was killed.
    let wait_bound = longest_twin_wall + 60;
    last.cmd = buck_no_cargo_wait_then_check(&last_tag, &twin_tags, wait_bound);
    last.desc = "Buck-only gate: no node, the import twins included, ran cargo".into();
    last.description = format!(
        "Selected only by scripts/validate.rs {flag}, after {gate_tag} and beside the import twins: it waits up to {wait_bound} s for every twin's exit status in {BUCK_TWIN_STATUS_DIR}/<tag>.rc ({}), prints them, then refuses if any {flag} node ran cargo ({BUCK_S0_CARGO_REFUSED_LOG}, which {BUCK_S0_NO_CARGO_SHIM} appends to). {gate_tag} checks the same record before the twins run; this covers the twins too. Its verdict is the no-cargo property alone, whatever the twins' verdicts, which stay theirs: it waits for the twins instead of depending on them, because dagrun skips every dependent of a failed node. A twin killed at its wall or cancelled leaves no verdict, and the node says which: it wrote no status within the wait (SIGKILL), or its record holds a signal status (143, 130 or 129, from SIGTERM, SIGINT or SIGHUP), written while dagrun's reap grace may still leave its processes running. Under validate's default eager exit a failed twin also cancels this node; `-k` keeps every node in its own fail-fast family, so a run that needs this verdict whatever the twins say runs with -k (which also sets HERMIT_E2E_FAIL_FAST=0, so the twins judge every cell).",
        twin_tags.join(", ")
    );
    last.deps = vec![gate_tag.clone()];
    last.timeout = wait_bound + 60;
    last.env.clear();
    relabel(&mut last);
    steps.push(last);

    let cargo = steps
        .iter()
        .filter(|step| runs_cargo(&step.cmd))
        .map(Step::tag)
        .collect::<Vec<_>>();
    if !cargo.is_empty() {
        return Err(format!(
            "the {flag} selection must run no cargo, but {cargo:?} would"
        ));
    }
    for step in &mut steps {
        step.cmd = format!("{BUCK_S0_NO_CARGO_PATH}{}", step.cmd);
    }
    let mut selected = committed.clone();
    selected.steps = steps;
    Ok(selected)
}

/// The cargo nodes a Buck full run replaces: every bucket and scorecard that
/// has a `_buck` twin, and the producers only they consume.
fn buck_replaced_tags(cfg: &DagConfig) -> Result<BTreeSet<String>, String> {
    let tags = cfg.steps.iter().map(Step::tag).collect::<BTreeSet<_>>();
    let mut replaced = BTreeSet::new();
    for step in &cfg.steps {
        if step.labels != [FULL_BUCK_E2E_LABEL] || is_buck_runner_node(step) {
            continue;
        }
        let cargo = step
            .tag()
            .strip_suffix(BUCK_TWIN_SUFFIX)
            .map(str::to_string)
            .ok_or_else(|| format!("{} is a Buck node with no cargo counterpart", step.tag()))?;
        if !tags.contains(&cargo) {
            return Err(format!("{} replaces absent node {cargo}", step.tag()));
        }
        replaced.insert(cargo);
    }
    for producer in BUCK_REPLACED_PRODUCERS {
        if !tags.contains(*producer) {
            return Err(format!("Buck-replaced producer {producer} is absent"));
        }
        replaced.insert((*producer).to_string());
    }
    Ok(replaced)
}

/// Add the `full-buck-e2e` nodes: e2e.buck_stage, which stages the inputs Buck
/// does not build; e2e.buck_cells, which runs every cell under Buck/Tpx against
/// them; one host import twin per `full` E2E bucket; and a twin of the full
/// scorecard that waits for the twins.
///
/// A twin keeps its bucket's manifest selector and test-harness arguments, so
/// it owns the same cells and writes the same result files. It only adds
/// `E2E_IMPORT_RESULTS`, so the harness executes nothing and publishes the
/// Buck rows instead; a cell with no row becomes an ERROR row.
fn materialize_buck_e2e(cfg: &mut DagConfig) -> Result<(), String> {
    let buckets = cfg
        .steps
        .iter()
        .filter(|step| {
            step.manifest.is_some()
                && matches!(step.group.as_str(), "e2e" | "privileged-e2e")
                && step.labels.iter().any(|label| label == "full")
        })
        .cloned()
        .collect::<Vec<_>>();
    // 17 since the rr bucket (first post-split extension bucket) joined;
    // 18 with the gvisor bucket.
    if buckets.len() != 18 {
        return Err(format!(
            "the full profile has {} E2E buckets, expected 18",
            buckets.len()
        ));
    }
    let deps = [
        BUCK_CELLS_TAG,
        "build.rust_scripts",
        "gate.manifest",
        "pre.reverie_pin",
        "setup.manifest_plan",
    ];
    let mut added = Vec::new();
    let mut bucket_tags = BTreeSet::new();
    for bucket in &buckets {
        let cargo = bucket.tag();
        // A twin executes no cell, so it runs on the host (runs_in_pinned_root
        // excludes it): keep only the payload of an authored pinned-root wrapper.
        let payload = if bucket
            .cmd
            .starts_with("./ci/hermetic/run-in-pinned-root.sh ")
        {
            let argv = shell_words::split(&bucket.cmd)
                .map_err(|error| format!("{cargo}: invalid pinned-root quoting: {error}"))?;
            let boundary = argv
                .iter()
                .position(|arg| arg == "--")
                .ok_or_else(|| format!("{cargo}: missing pinned-root payload boundary"))?;
            match &argv[boundary..] {
                [_, bash, dash_c, guard, name, payload]
                    if bash == "bash"
                        && dash_c == "-c"
                        && name == "bash"
                        && [PINNED_ROOT_COMMAND_GUARD, LEGACY_PINNED_ROOT_COMMAND_GUARD]
                            .contains(&guard.as_str()) =>
                {
                    payload.clone()
                }
                _ => return Err(format!("{cargo}: unrecognized pinned-root invocation")),
            }
        } else {
            bucket.cmd.clone()
        };
        let launcher = [
            "./ci/run-with-hermit-e2e-artifact.sh --require-install target/debug/test-harness run ",
            "./ci/run-with-hermit-e2e-artifact.sh target/debug/test-harness run ",
        ]
        .into_iter()
        .find(|launcher| payload.matches(launcher).count() == 1)
        .ok_or_else(|| format!("{cargo} lost its one test-harness run launcher"))?;
        let mut twin = bucket.clone();
        twin.job.push_str(BUCK_TWIN_SUFFIX);
        let tag = twin.tag();
        twin.desc = format!("{} (Buck rows)", bucket.desc);
        // Lead with the counterpart's own description: the twin owns exactly
        // its cells, so what that says about the selection holds here too.
        twin.description = format!(
            "{} Buck import twin: publishes the cells of {cargo} from the rows e2e.buck_cells wrote: test-harness in import mode (E2E_IMPORT_RESULTS) with {cargo}'s arguments, so it owns the same cells and writes the same result files. It executes no cell. A cell with no row, a row from another commit or an unclean tree, or a PASS without complete evidence is an ERROR, so executed equals plan. Selected only by scripts/validate.rs --e2e-runner buck-local|buck-hybrid, which drops {cargo}.",
            bucket.description
        );
        twin.labels = vec![FULL_BUCK_E2E_LABEL.into()];
        twin.cmd = payload.replace(
            launcher,
            &format!("{BUCK_IMPORT_ASSIGNMENT}target/debug/test-harness run "),
        );
        twin.deps = deps.iter().map(|dep| (*dep).to_string()).collect();
        twin.env.clear();
        // The import's parity post-pass counts its bound from the step start,
        // so dagrun must not kill the step first.
        twin.timeout = crate::parity::PARITY_STEP_WALL_FLOOR.as_secs() as i64;
        twin.cpu_timeout = 600;
        twin.hint.resources.clear();
        let (seconds, workers) = BUCK_TWIN_MEASURED_ESTIMATES
            .iter()
            .find_map(|(twin_tag, seconds, workers)| {
                (*twin_tag == tag).then_some((*seconds, *workers))
            })
            .unwrap_or((1.0, 1));
        twin.hint.est_duration_s = seconds;
        twin.hint.rss_baseline_bytes = Some(1 << 30);
        twin.hint.hard_mem_max_bytes = Some(3 << 30);
        twin.hint.classification = dagrun::model::StepClass::Light;
        twin.hint.preferred_inner_jobs = (workers > 1).then_some(workers);
        twin.fail_fast_family = Some(tag.clone());
        for result in twin.result_manifests.iter_mut().flatten() {
            if let ResultManifest::StructuredTestResults(result) = result {
                result.owner = tag.clone();
            }
        }
        bucket_tags.insert(cargo);
        added.push(twin);
    }

    let scorecard = cfg
        .steps
        .iter()
        .find(|step| step.tag() == FULL_SCORECARD_TAG)
        .ok_or("the full scorecard is absent")?;
    let scorecard_deps = scorecard
        .deps
        .iter()
        .filter(|dep| bucket_tags.contains(*dep))
        .count();
    if scorecard_deps != bucket_tags.len() {
        return Err(format!(
            "{FULL_SCORECARD_TAG} waits for {scorecard_deps} of the {} full E2E buckets",
            bucket_tags.len()
        ));
    }
    let mut scorecard_twin = scorecard.clone();
    scorecard_twin.job.push_str(BUCK_TWIN_SUFFIX);
    scorecard_twin.labels = vec![FULL_BUCK_E2E_LABEL.into()];
    scorecard_twin.description = format!(
        "{FULL_SCORECARD_TAG}, run after the Buck import twins instead of the cargo buckets. {}",
        scorecard.description
    );
    for dep in &mut scorecard_twin.deps {
        if bucket_tags.contains(dep) {
            dep.push_str(BUCK_TWIN_SUFFIX);
        }
    }
    scorecard_twin.fail_fast_family = Some(scorecard_twin.tag());
    added.push(scorecard_twin);

    let release_artifact = cfg
        .steps
        .iter()
        .find(|step| step.tag() == "build.buck_release_artifact")
        .ok_or("build.buck_release_artifact is absent")?
        .clone();

    // The stage is three Cargo builds and the fixtures, in target/release,
    // target/stage-hermit and target/validate, so it keeps the release
    // artifact's 64-GiB hard cap, CPU-bound class and 32-wide CARGO_BUILD_JOBS.
    let mut stage = release_artifact.clone();
    stage.group = "e2e".into();
    stage.job = "buck_stage".into();
    stage.desc = "Stage the inputs Buck does not build for the E2E cells".into();
    stage.description = "Selected only by scripts/validate.rs --e2e-runner buck-local|buck-hybrid, with e2e.buck_cells. On the host it runs ci/buck-e2e/stage --from-cargo (ci/buck-e2e/validate-node --stage-only): a Cargo build in the checkout's target/ of the release test-harness and hermit-manifest-plan (target/release), the validate-profile hermit (target/stage-hermit, copied to target/validate/hermit) and detcore-dbt then the install bundle (target/validate), published with ci/publish-hermit-e2e-artifact.sh; then git archive HEAD and the CI-selected fixtures built from it. It writes ci/buck-e2e/staged/ for HEAD, SOURCE_SHA last, and refuses a tree with uncommitted changes to tracked files. It needs no buck2 and no runner, only the pinned Reverie (pre.reverie_pin): it builds nothing in target/ci or target/debug, so it runs beside build.rust_scripts (target/ci/rust-script-build) and setup.manifest_plan (target/debug), and Cargo's per-profile-directory locks keep the three from waiting on each other. Until 2026-10-05 the stage ran inside e2e.buck_cells, after those two and gate.manifest: in the full validation of hermit f53e746779 on a 284-core host they took 202, 34 and 3 seconds before the 422.74-second e2e.buck_cells began.".into();
    stage.labels = vec![FULL_BUCK_E2E_LABEL.into()];
    stage.cmd = BUCK_STAGE_COMMAND.into();
    // It stages with Cargo and runs no buck2, so it takes no buck_daemon unit: it does not
    // wait behind the Buck builds.
    stage.hint.resources.remove(BUCK_DAEMON_RESOURCE);
    stage.deps = vec!["pre.reverie_pin".into()];
    // ci/buck-e2e/stage with its builds side by side (02eba338ab), cold:
    // 143.3 to 144.2 s wall at 32 jobs and 128.6 s at 96, 2276 to 2312 CPU-s.
    // Since reproducible staging (https://github.com/rrnewton/hermit/pull/3948)
    // it builds in a fixed directory: six full validations on 2026-10-08/09
    // measured 172.6 to 181.2 s wall and 2438 to 2561 CPU-s.
    // The CPU bound was the next 300-s bucket above 1.5 x 2561 (3842), 3900.
    // Until 2026-10-26 every stage was cold (the fixed directory was wiped
    // before and after). It is now kept and refreshed by content, so most stages
    // rebuild only what changed, but a stage is still cold when its directory is
    // new, at least once a day and over its size bound, so the bounds below stay
    // those of a cold stage. The work grew by
    // about 500 CPU-s when d4594afa (2026-10-17) added a cold build of the
    // liteinst-runtime profile to the stage, which b42f1992 then ran beside the
    // other builds (its throttled time doubled, its CPU did not change). Across
    // the 169 passing full validations from d4594afa to 2026-10-24, the step's cgroup
    // CPU was 2558 to 3801 CPU-s (median 3269, p99 3597), and the validation of
    // 46be6638 was killed at 3901 CPU-s and 215 s wall, before its builds
    // finished. The CPU bound is the next 300-s bucket above 1.5 x 3901 (5851).
    // The wall bound keeps build.buck_release_artifact's 1800 s for the same builds,
    // about 10 times the measurement; it also encloses the stage's lock wait,
    // whose default (HERMIT_BUCK_STAGE_LOCK_TIMEOUT, 1200 s) leaves room for one
    // stage after it.
    // 2026-11-02 (step_limits.rs): under concurrent full validations two stages
    // were killed at that 1800-second WALL bound with 4039 and 3248 CPU-s used,
    // and 499 passing stages to that date peaked at 4419 CPU-s. The CPU bound is
    // the next 300-s bucket above 1.5 x 4419 (6628), 6900; the wall is 1.5 x
    // the 1800-s kill bound, 2700, so a full lock wait still leaves 1500 s for
    // the stage itself. It cannot be 3000: no node's wall may leave less than
    // PREPARATION_RESERVE_S of the 4200-s run budget
    // (committed_selections_survive_a_slow_preparation).
    stage.timeout = 2700;
    stage.cpu_timeout = 6900;
    stage.hint.est_duration_s = 177.0;
    // The baseline cloned from build.buck_release_artifact (8.39 GiB) is below
    // what ci/buck-e2e/stage peaks at with its builds running side by side:
    // cgroup memory.peak 8.69 and 9.27 GiB cold at 32 jobs, 9.47 GiB at 96.
    stage.hint.rss_baseline_bytes = Some(10 << 30);
    stage.fail_fast_family = Some(BUCK_STAGE_TAG.into());
    added.push(stage);

    let mut cells = release_artifact;
    cells.group = "e2e".into();
    cells.job = "buck_cells".into();
    cells.desc = "Run every E2E cell under Buck/Tpx".into();
    cells.description = "Selected only by scripts/validate.rs --e2e-runner buck-local|buck-hybrid, which passes the runner in HERMIT_VALIDATE_E2E_RUNNER and the internal buck2 in HERMIT_VALIDATE_BUCK2. On the host (ci/buck-e2e/validate-node --cells-only) it refuses with exit 2 unless e2e.buck_stage staged the inputs Buck does not build for HEAD (ci/buck-e2e/staged/SOURCE_SHA), regenerates the Buck third-party rules, stages the RE link inputs for buck-hybrid, and runs every cell of ci/expected-e2e-plan.json under Buck (ci/buck-e2e/run --no-verdict), locally or with RE-routed cells on Meta RE. It judges nothing: the rows go to $VALIDATE_RUN_STATE/buck-e2e/results for the import twins, which own the verdicts. The verify logs (run1_log_*, run2_log_*) of every cell execution that did not pass, which for an RE cell exist only as its Tpx artifacts, go to $E2E_RESULT_ROOT/buck-failed-verify-logs with an index.jsonl, each log bounded at 1 GiB + 1 MiB (hermit's own 1 GiB log bound plus its truncation marker); so do the last 64 KiB of each such execution's Hermit stderr (hermit-stderr.tail) and, in its index entry, the class of its HERMIT_INTERNAL_FAILURE line, whether or not it left a log. Any other runner value exits 2; nothing falls back to cargo.".into();
    cells.labels = vec![FULL_BUCK_E2E_LABEL.into()];
    cells.cmd = BUCK_CELLS_COMMAND.into();
    // The rust-script tools (bootstrap/regenerate-rust-deps runs two) and the
    // debug test-harness the import twins share come from the producers that
    // the stage no longer waits for.
    let mut cells_deps = deps[1..]
        .iter()
        .map(|dep| (*dep).to_string())
        .collect::<Vec<_>>();
    cells_deps.push(BUCK_STAGE_TAG.into());
    cells_deps.sort();
    cells.deps = cells_deps;
    // Measured: across the 131 e2e.buck_cells runs in the retained step
    // profiles of one development host (2026-09 to 2026-10-08), median 164 s,
    // p95 520 s, max 831 s, 6 over 600 s, none over 1000 s, none timed out;
    // the slowest are Buck RE downloads, which buck2 does not time out.
    // 2400 s is 2.9 times that maximum and equals check.lint_checks, the
    // largest other node budget in the full selection, so it costs the
    // preparation reserve nothing. It was 3600 s, carried from the node that
    // also staged. The committed selection is never clamped to the time left
    // after preparation, so a 3600 s node made every buck-runner full
    // validation refuse once its preparation passed the 600 s that a 4200 s
    // run budget left (https://github.com/rrnewton/hermit/issues/3896; see
    // committed_selections_survive_a_slow_preparation).
    cells.timeout = 2400;
    // dagrun gives a step the time it started (DAGRUN_STEP_STARTED_MONOTONIC_NS)
    // but not its wall bound; validate-node keeps the Buck invocation records
    // only in what is left of this one. The committed Buck selection is never
    // clamped, so this is the bound dagrun enforces.
    cells
        .env
        .insert(BUCK_STEP_WALL_ENV.into(), cells.timeout.to_string());
    cells.cpu_timeout = 14400;
    // 422.74 s for the node that also staged (hermit f53e746779, before
    // 02eba338ab overlapped the stage's builds), minus the 258.9 s its step
    // log shows those then-serial Cargo builds took (46.10, 46.60, 120 and
    // 46.20 s): at most 163.8 s for the rest, of which the archive and the
    // fixtures also moved to e2e.buck_stage.
    cells.hint.est_duration_s = 165.0;
    // Not lowered with the stage gone: the 10-GiB baseline covered the stage's
    // measured peak, and the peak of the Buck run alone (its daemon and up to
    // 32 cells at once) has not been measured.
    cells.hint.rss_baseline_bytes = Some(10 << 30);
    cells.fail_fast_family = Some(BUCK_CELLS_TAG.into());
    added.push(cells);

    cfg.steps.extend(added);
    Ok(())
}

/// Cut the workspace producer's payload into its Cargo half and its
/// preparation half. Both halves keep the leading rust-script environment, so
/// `join_workspace_payloads` restores the original bytes exactly. Refuses
/// unless the payload starts with that environment and contains the
/// preparation boundary exactly once.
pub(crate) fn split_workspace_payload(payload: &str) -> Result<(String, String), String> {
    let environment = crate::validation_dag_static::RUST_SCRIPT_ENVIRONMENT;
    if payload.matches(WORKSPACE_PREPARATION_BOUNDARY).count() != 1 {
        return Err(format!(
            "workspace producer lost its exact Nextest preparation boundary `{WORKSPACE_PREPARATION_BOUNDARY}`"
        ));
    }
    if !payload.starts_with(environment) {
        return Err("workspace producer lost its leading rust-script environment".into());
    }
    let (compile, profile) = payload
        .split_once(WORKSPACE_PREPARATION_BOUNDARY)
        .expect("boundary counted above");
    let preparation = &WORKSPACE_PREPARATION_BOUNDARY[" && ".len()..];
    let prepare = format!("{environment}{preparation}{profile}");
    if join_workspace_payloads(compile, &prepare)? != payload {
        return Err("workspace producer payload does not split losslessly".into());
    }
    Ok((compile.to_string(), prepare))
}

fn workspace_compile_payload_with_signal(payload: &str) -> String {
    format!("{payload}{HERMIT_BIN_SIGNAL_SUFFIX}")
}

fn workspace_prepare_payload_with_gate(payload: &str) -> String {
    format!("{payload}{EARLY_ARTIFACT_GATE_SUFFIX}")
}

/// Rejoin the two halves into the payload the unsplit producer ran: the Cargo
/// half, ` && `, then the preparation half without its repeated environment.
pub fn join_workspace_payloads(compile: &str, prepare: &str) -> Result<String, String> {
    let compile = compile
        .strip_suffix(HERMIT_BIN_SIGNAL_SUFFIX)
        .unwrap_or(compile);
    let prepare = prepare
        .strip_suffix(EARLY_ARTIFACT_GATE_SUFFIX)
        .unwrap_or(prepare);
    let environment = crate::validation_dag_static::RUST_SCRIPT_ENVIRONMENT;
    let preparation = &WORKSPACE_PREPARATION_BOUNDARY[" && ".len()..];
    let Some(prepare_tail) = prepare.strip_prefix(environment) else {
        return Err(format!(
            "{PINNED_WORKSPACE_PREPARE_TAG} lost its leading rust-script environment"
        ));
    };
    if !prepare_tail.starts_with(preparation) {
        return Err(format!(
            "{PINNED_WORKSPACE_PREPARE_TAG} runs something before `{preparation}`"
        ));
    }
    if !compile.starts_with(environment) {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} lost its leading rust-script environment"
        ));
    }
    if compile.contains(preparation.trim_end()) {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} runs Nextest preparation itself"
        ));
    }
    Ok(format!("{compile} && {prepare_tail}"))
}

/// The complete payload of the pinned-root workspace producer, rejoined from
/// its two nodes. Refuses unless both nodes exist, run under byte-identical
/// pinned-root wrappers apart from the compile node's artifact-signal
/// environment (the same --src, --out, --cargo-home, other forwarded
/// environment and guard), and the prepare node depends directly on the
/// compile node. Checks written for the unsplit producer apply unchanged to
/// the returned bytes.
pub fn pinned_workspace_producer_payload(cfg: &DagConfig) -> Result<String, String> {
    let find = |tag: &str| {
        cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("validation DAG lost {tag}"))
    };
    let compile = find(PINNED_WORKSPACE_COMPILE_TAG)?;
    let prepare = find(PINNED_WORKSPACE_PREPARE_TAG)?;
    if !prepare
        .deps
        .iter()
        .any(|dependency| dependency == PINNED_WORKSPACE_COMPILE_TAG)
    {
        return Err(format!(
            "{PINNED_WORKSPACE_PREPARE_TAG} can prepare before {PINNED_WORKSPACE_COMPILE_TAG} has built"
        ));
    }
    let wrapper = |step: &Step| -> Result<Vec<String>, String> {
        if !step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ") {
            return Err(format!("{} does not run in the pinned root", step.tag()));
        }
        let mut argv =
            shell_words::split(&step.cmd).map_err(|error| format!("{}: {error}", step.tag()))?;
        argv.pop();
        // Only the publishing compile node forwards the scheduler-owned
        // artifact-ready channel. Every other wrapper argument must match.
        let mut normalized = Vec::with_capacity(argv.len());
        let mut index = 0;
        while index < argv.len() {
            if argv[index] == "--env"
                && matches!(
                    argv.get(index + 1).map(String::as_str),
                    Some("DAGRUN_ARTIFACT_READY_DIR" | "DAGRUN_OUTER_RUN")
                )
            {
                index += 2;
            } else {
                normalized.push(std::mem::take(&mut argv[index]));
                index += 1;
            }
        }
        Ok(normalized)
    };
    if wrapper(compile)? != wrapper(prepare)? {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} and {PINNED_WORKSPACE_PREPARE_TAG} run under different pinned-root wrappers"
        ));
    }
    join_workspace_payloads(
        &crate::nextest_build_selections::execution_command(compile)?,
        &crate::nextest_build_selections::execution_command(prepare)?,
    )
}

/// Turn the pinned-root workspace twin into its compile and prepare nodes.
/// `twin` arrives with its pinned-root dependencies and environment set and
/// its payload not yet wrapped.
fn split_pinned_workspace_twin(twin: Step) -> Result<[Step; 2], String> {
    let (compile_payload, prepare_payload) = split_workspace_payload(&twin.cmd)?;
    let mut compile = twin.clone();
    compile.job = PINNED_WORKSPACE_COMPILE_JOB.into();
    compile.desc = PINNED_WORKSPACE_COMPILE_DESC.into();
    compile.description = PINNED_WORKSPACE_COMPILE_DESCRIPTION.into();
    compile.cmd = workspace_compile_payload_with_signal(&compile_payload);
    compile.publishes = vec![dagrun::model::PublishedArtifact {
        name: HERMIT_BIN_ARTIFACT.into(),
        path: Some("target/validate/hermit".into()),
    }];
    compile
        .deps
        .retain(|dependency| dependency != PINNED_RUST_SCRIPTS_TAG);
    compile.fail_fast_family = None;
    compile.cmd = pinned_root_command(&compile);

    let mut prepare = twin;
    prepare.desc = PINNED_WORKSPACE_PREPARE_DESC.into();
    prepare.description = PINNED_WORKSPACE_PREPARE_DESCRIPTION.into();
    prepare.cmd = workspace_prepare_payload_with_gate(&prepare_payload);
    // The twin's own dependencies, build.rust_scripts_in_pinned_root among
    // them, stay on the prepare node.
    prepare.deps.push(PINNED_WORKSPACE_COMPILE_TAG.into());
    prepare.deps.sort();
    prepare.deps.dedup();
    prepare.hint.est_duration_s = PINNED_WORKSPACE_PREPARE_EST_SECONDS;
    prepare.hint.rss_baseline_bytes = Some(PINNED_WORKSPACE_PREPARE_RSS_BASELINE_BYTES);
    prepare.hint.hard_mem_max_bytes = Some(PINNED_WORKSPACE_PREPARE_HARD_MEM_MAX_BYTES);
    prepare.timeout = PINNED_WORKSPACE_PREPARE_WALL_SECONDS;
    prepare.cpu_timeout = PINNED_WORKSPACE_PREPARE_CPU_SECONDS;
    prepare.cmd = pinned_root_command(&prepare);
    Ok([compile, prepare])
}

/// One writer for the shared compat fixtures (issue 4997). The host
/// compatprep.fixtures and its pinned-root twin both build
/// $VALIDATE_RUN_STATE/strict-compat/real-compat-fixtures, with different
/// toolchains, and the bucket depends only on the twin. If the host copy
/// kept its full/portable labels it stayed selected with no consumer and
/// could rm -rf and rebuild the shared directory while cells were reading
/// it, so the same cell saw different inputs across runs. When the twin
/// exists, retire the host copy from the local profiles; the authored
/// hosted variant (compatprep.fixtures_on_host) is a separate step.
///
/// The same class holds the host copies of the guest builds
/// ([`retire_host_guest_builds_when_twin_present`], dh-63c2n3).
fn retire_host_fixtures_when_twin_present(cfg: &mut DagConfig) {
    // Called after the twins are pushed into cfg, so the twin is visible
    // in cfg.steps.
    let twin_present = cfg
        .steps
        .iter()
        .any(|step| step.tag() == "compatprep.fixtures_in_pinned_root");
    if twin_present {
        for step in &mut cfg.steps {
            if step.tag() == "compatprep.fixtures" {
                step.labels
                    .retain(|label| label != "full" && label != "portable");
            }
        }
    }
    retire_host_guest_builds_when_twin_present(cfg);
}

/// The steps a dagrun label selection runs: every step carrying `label`, and
/// its dependency ancestry within `cfg`. Computed here rather than with
/// dagrun's selector because generation calls it before every edge is final.
fn label_closure(cfg: &DagConfig, label: &str) -> BTreeSet<String> {
    let by_tag = cfg
        .steps
        .iter()
        .map(|step| (step.tag(), step))
        .collect::<BTreeMap<_, _>>();
    let mut selected = BTreeSet::new();
    let mut pending = cfg
        .steps
        .iter()
        .filter(|step| step.labels.iter().any(|value| value == label))
        .map(Step::tag)
        .collect::<Vec<_>>();
    while let Some(tag) = pending.pop() {
        if !selected.insert(tag.clone()) {
            continue;
        }
        if let Some(step) = by_tag.get(&tag) {
            pending.extend(step.deps.iter().cloned());
        }
    }
    selected
}

/// Retire the host copies of the guest builds from every local label their
/// pinned-root twin serves (dh-63c2n3), and return what each copy lost.
///
/// `build.manifest_guests` and `privileged-build.manifest_guests` run
/// `test-harness build` on the validation host. Since the 2026-09-03
/// pinned-root rewrite every local bucket reads the guests its twin prepares
/// in the pinned root (`--prebuilt` from `/src/target/e2e-build`), so in the
/// `full`, `portable` and `privileged` selections the host copies prepared
/// guests nothing consumed, and a host package gap (no Lua or Ruby on the
/// validation host) could stop those runs. The hosted selections keep their
/// host copies, which their buckets consume.
///
/// Decided per label: a host copy loses label `L` only when its twin is in
/// `L`'s selection and no other step in that selection depends on the copy.
/// `hosted-portable` is therefore never stripped: no twin exists there. Only
/// a host copy (not a twin, not a hosted variant) of a pinned-root producer
/// whose job is `manifest_guests` is in the class; a leaf check with no
/// consumers and a pinned twin is never retired here.
fn retire_host_guest_builds_when_twin_present(cfg: &mut DagConfig) -> Vec<(String, Vec<String>)> {
    let mut decisions = Vec::new();
    for step in cfg.steps.iter().filter(|step| {
        is_pinned_root_producer(step)
            && step.job == "manifest_guests"
            && !is_hosted_variant(step)
            && !step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
    }) {
        let tag = step.tag();
        let twin = pinned_root_twin_tag(&tag);
        let mut lost = Vec::new();
        for label in &step.labels {
            let selection = label_closure(cfg, label);
            let consumed = cfg.steps.iter().any(|other| {
                other.tag() != tag
                    && selection.contains(&other.tag())
                    && other.deps.iter().any(|dependency| dependency == &tag)
            });
            if selection.contains(&twin) && !consumed {
                lost.push(label.clone());
            }
        }
        if !lost.is_empty() {
            decisions.push((tag, lost));
        }
    }
    for (tag, lost) in &decisions {
        let step = cfg
            .steps
            .iter_mut()
            .find(|step| step.tag() == *tag)
            .expect("decided on a step of this cfg");
        step.labels.retain(|label| !lost.contains(label));
    }
    decisions
}

fn materialize_pinned_root(cfg: &mut DagConfig) -> Result<(), String> {
    cfg.steps.retain(|step| {
        step.tag() != PINNED_ROOT_FETCH_TAG && !step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
    });

    let producers = cfg
        .steps
        .iter()
        .filter(|step| is_pinned_root_producer(step))
        .cloned()
        .collect::<Vec<_>>();
    let producer_tags = producers.iter().map(Step::tag).collect::<BTreeSet<_>>();
    let has_rust_scripts = producer_tags.contains("build.rust_scripts");

    for step in &mut cfg.steps {
        if is_hosted_variant(step) {
            continue;
        }
        if !runs_in_pinned_root(step) {
            continue;
        }
        if step.tag() == "test.envelope_levels" {
            let previous =
                "ARGS='run --base-env=minimal --no-virtualize-cpuid --max-timeslice=disabled'";
            if step.cmd.matches(previous).count() != 1 {
                return Err(
                    "working-envelope command lost its exact guest argument boundary".into(),
                );
            }
            step.cmd = step.cmd.replace(previous, "ARGS='run --base-env=minimal --no-virtualize-cpuid --max-timeslice=disabled --mount=type=tmpfs,target=/test --workdir=/test'");
        }
        // test.record_replay never reads HERMIT_E2E_EMPTY_WORKDIR and
        // never calls the harness's guest-workdir injection, and
        // run_node.py gives each of its cases an isolated cwd of its
        // own. Naming /test for it only makes the runner's workdir
        // probe skip the whole node on hosts without /test. Every
        // other pinned-root step keeps the variable.
        if step.tag() != "test.record_replay" {
            step.env
                .insert("HERMIT_E2E_EMPTY_WORKDIR".into(), "/test".into());
        }
        // Only compile steps may mount the Kache store. Test and e2e steps
        // run the candidate's code, and code under test must never be able
        // to change an entry another run then trusts.
        if matches!(
            step.group.as_str(),
            "build" | "privileged-build" | "setup" | "lint" | "doc" | "compatprep"
        ) && step.tag() != "doc.doctests"
            || step.tag() == "quick.build"
        {
            step.env.insert("HERMIT_KACHE_COMPILE".into(), "1".into());
        }
        step.deps = step
            .deps
            .iter()
            .map(|dependency| {
                if producer_tags.contains(dependency) {
                    pinned_root_twin_tag(dependency)
                } else {
                    dependency.clone()
                }
            })
            .collect();
        // The image supplies Nextest. Test execution consumes the metadata
        // prepared in that same root, not a host installation or Cargo cache.
        step.deps.retain(|dependency| dependency != "setup.nextest");
        // The dev-profile consumers build in target directories of their own and
        // read nothing the validate-profile build writes, so they do not wait for it
        // (DEV_PROFILE_PINNED_CONSUMERS). Hosted variants are skipped above and keep
        // their order: a hosted runner has too little memory for clippy beside the
        // workspace build.
        if DEV_PROFILE_PINNED_CONSUMERS.contains(&step.tag().as_str()) {
            let e2e_artifact = pinned_root_twin_tag("build.e2e_artifact");
            step.deps.retain(|dependency| *dependency != e2e_artifact);
        }
        if (step.group == "privileged-e2e" || step.group == "e2e")
            && producer_tags.contains("build.e2e_artifact")
            && !step
                .deps
                .iter()
                .any(|dependency| dependency == "build.e2e_artifact_in_pinned_root")
        {
            step.deps.push("build.e2e_artifact_in_pinned_root".into());
        }
        if has_rust_scripts
            && !step
                .deps
                .iter()
                .any(|dependency| dependency == "build.rust_scripts_in_pinned_root")
        {
            step.deps.push("build.rust_scripts_in_pinned_root".into());
        }
        if !step
            .deps
            .iter()
            .any(|dependency| dependency == PINNED_ROOT_FETCH_TAG)
        {
            step.deps.push(PINNED_ROOT_FETCH_TAG.into());
        }
        // The isolation matrix reads and hashes the declared installation
        // (target/install_pkg) before and after every cell, and
        // build.workspace_in_pinned_root is the node whose stager
        // (stage-detcore-liteinst) rewrites install_pkg/libdetcore_liteinst.so
        // while the matrix runs: in 3 of 3 failing donor jobs the stager
        // rewrote it +7.5 to +25.4 s into the matrix and the same cells
        // failed input_stability; in the 2 passing jobs the compile ran
        // past the matrix (+173/+188 s). This is a true data dependency -
        // the matrix hashes that node's output - not an ordering hint
        // (https://github.com/rrnewton/dev-hermit-beads/blob/main/issues/dh-j8eb7.md).
        if ISOLATION_MATRIX_TAGS.contains(&step.tag().as_str())
            && !step
                .deps
                .iter()
                .any(|dependency| dependency == "build.workspace_in_pinned_root")
        {
            step.deps.push("build.workspace_in_pinned_root".into());
            step.deps.sort();
            step.deps.dedup();
        }
        step.deps.sort();
        step.deps.dedup();
        // Family-composed buckets stamp the image they ran in, so
        // result rows can never credit another image (seat F6). The
        // wrapper forwards this name because it is in step env.
        if let Some(reference) = family_image_reference(&step.tag()) {
            step.env
                .insert("HERMIT_VALIDATION_IMAGE".into(), reference.into());
        }
        if !step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ") {
            step.cmd = pinned_root_command(step);
        } else {
            step.cmd = refresh_pinned_root_environment(&step.tag(), &step.cmd)?;
        }
    }

    let mut twins = Vec::with_capacity(producers.len());
    for producer in &producers {
        let mut twin = producer.clone();
        twin.job.push_str(PINNED_ROOT_TWIN_SUFFIX);
        twin.labels.retain(|label| label != HOSTED_PORTABLE_LABEL);
        if producer.tag() == "compatprep.hermit_release" {
            twin.labels
                .retain(|label| label == "portable-strict-compat-only");
        }
        twin.deps = producer
            .deps
            .iter()
            .filter(|dependency| producer_tags.contains(*dependency))
            .map(|dependency| pinned_root_twin_tag(dependency))
            .collect();
        if producer.tag() == "build.e2e_artifact" {
            // This host-only node is a no-op in the default Cargo mode. In the
            // explicit Buck mode it prepares one content-addressed binary
            // before the network-disabled pinned root installs those bytes.
            twin.deps.push("build.buck_release_artifact".into());
        }
        // The ordinary-runtime prebuild runs no rust-script, so it starts beside
        // the workspace compile rather than after the rust-script tools.
        if producer.tag() != "build.rust_scripts"
            && producer.tag() != LITEINST_RUNTIME_TAG
            && has_rust_scripts
        {
            twin.deps.push("build.rust_scripts_in_pinned_root".into());
        }
        if producer.job == "manifest_guests" && producer_tags.contains("setup.manifest_plan") {
            twin.deps.push("setup.manifest_plan_in_pinned_root".into());
        }
        // The host rust-script producer prepares the tracked Rust dagrun before
        // opening its Cargo build directory. The pinned-root twin has private
        // agent-utils state and publishes only rust-script artifacts, so it
        // must not repeat that host-cache preparation.
        if producer.tag() == "build.rust_scripts" {
            if twin.cmd.matches(DAGRUN_PREPARE_COMMAND).count() != 1 {
                return Err(
                    "rust-script producer lost its exact dagrun preparation boundary".into(),
                );
            }
            twin.cmd = twin.cmd.replacen(DAGRUN_PREPARE_COMMAND, "", 1);
            if twin.cmd.matches(RUST_SCRIPT_PRODUCER_INVOCATION).count() != 1 {
                return Err(
                    "rust-script producer lost its one prepare-rust-scripts.sh call".into(),
                );
            }
            twin.cmd = twin.cmd.replacen(
                RUST_SCRIPT_PRODUCER_INVOCATION,
                RUST_SCRIPT_PRODUCER_RELEASE_ONLY_INVOCATION,
                1,
            );
            twin.description.push_str(
                " RELEASE-ONLY IN THE PINNED ROOT 2026-10-17: this twin runs ci/prepare-rust-scripts.sh --release-only, which publishes the release executables alone, without the clippy pass or the test harnesses. No pinned-root node runs a script's test harness (check.script_unit_tests runs them on the host, against build.rust_scripts), the host producer already runs clippy over the same sources with the same compiler, and ci/rust-script-bin refuses a test-harness request against a release-only publication by name. Measured cold at CARGO_BUILD_JOBS=8: clippy 106 CPU-s; release plus harnesses 1,138 CPU-s, roughly a third of it the debug harness build.",
            );
        }
        if producer.tag() == "compatprep.hermit_release" {
            twin.deps.push("gate.manifest".into());
        }
        if producer.tag() == "build.e2e_artifact" {
            // The pinned publisher is the one early consumer of the compile
            // node's hermit-bin signal. It stages the LiteInst runtime itself
            // and publishes while that compile finishes; the prepare node
            // later gates the snapshot against the final staged tree. The
            // hosted publisher keeps its prepared-record assertion.
            let local_assert = "./ci/nextest-binaries.rs assert full && ";
            if twin.cmd.matches(local_assert).count() != 1 {
                return Err(
                    "pinned E2E publisher lost its exact Cargo preparation assertion".into(),
                );
            }
            twin.cmd = twin.cmd.replace(
                local_assert,
                "target/validate/stage-detcore-liteinst --source-copy target && ",
            );
            twin.deps
                .retain(|dependency| dependency != PINNED_WORKSPACE_PREPARE_TAG);
            if producer_tags.contains(LITEINST_RUNTIME_TAG) {
                twin.deps.push(pinned_root_twin_tag(LITEINST_RUNTIME_TAG));
            }
            twin.artifact_deps.push(dagrun::model::ArtifactDep {
                step: PINNED_WORKSPACE_COMPILE_TAG.into(),
                artifact: HERMIT_BIN_ARTIFACT.into(),
            });
            twin.description.push_str(
                " EARLY IN THE PINNED ROOT: this twin stages the LiteInst runtime itself and publishes on the compile node's hermit-bin signal, before Nextest preparation; build.workspace_in_pinned_root depends on it and verifies the snapshot against the final binary and staged resources.",
            );
        }
        twin.deps.push(PINNED_ROOT_FETCH_TAG.into());
        twin.deps.sort();
        twin.deps.dedup();
        twin.env
            .insert("HERMIT_E2E_EMPTY_WORKDIR".into(), "/test".into());
        // Producers compile by construction; see the compile-only rule above.
        twin.env.insert("HERMIT_KACHE_COMPILE".into(), "1".into());
        // Only the trailing `nextest-binaries.rs prepare` needs the prebuilt
        // rust-script tools, so the Cargo half starts without them. The
        // packaged-LiteInst finalizer in the prepare half reuses the ordinary
        // runtime the prebuild twin compiled, so only that half waits for it.
        if producer.tag() == "build.workspace" {
            let mut halves = split_pinned_workspace_twin(twin)?;
            if producer_tags.contains(LITEINST_RUNTIME_TAG) {
                let prepare = &mut halves[1];
                prepare
                    .deps
                    .push(pinned_root_twin_tag(LITEINST_RUNTIME_TAG));
                prepare.deps.sort();
                prepare.deps.dedup();
            }
            if producer_tags.contains("build.e2e_artifact") {
                let prepare = &mut halves[1];
                prepare
                    .deps
                    .push(pinned_root_twin_tag("build.e2e_artifact"));
                prepare.deps.sort();
                prepare.deps.dedup();
            }
            twins.extend(halves);
            continue;
        }
        twin.cmd = pinned_root_command(&twin);
        twins.push(twin);
    }

    for step in &mut cfg.steps {
        if step.tag() == "compatprep.hermit_release" {
            step.labels
                .retain(|label| label != "portable-strict-compat-only");
        }
    }
    cfg.steps.push(pinned_root_fetch()?);
    cfg.steps.extend(twins);
    route_host_consumers_to_pinned_build(cfg)?;
    // Prepared-executable consumers used to reach the prepare node
    // transitively through the E2E publisher. That edge now runs the other
    // way (prepare gates the publisher's early snapshot), so a consumer
    // carrying a prepared Cargo selection must name the prepare node
    // directly; its executables are not ready at the hermit-bin signal.
    if cfg
        .steps
        .iter()
        .any(|step| step.tag() == PINNED_E2E_ARTIFACT_TAG)
    {
        for step in &mut cfg.steps {
            if step
                .deps
                .iter()
                .any(|dependency| dependency == PINNED_E2E_ARTIFACT_TAG)
                && step
                    .env
                    .contains_key(crate::nextest_binaries::SELECTION_ENV)
            {
                step.deps.push(PINNED_WORKSPACE_PREPARE_TAG.into());
                step.deps.sort();
                step.deps.dedup();
            }
        }
    }
    // Retire after routing: clearing the host fixtures step's labels first
    // would exempt it from routing, leaving its dependency on the host
    // build producers in place and keeping those retired producers alive.
    retire_host_fixtures_when_twin_present(cfg);
    retire_unconsumed_host_producers(cfg);
    if cfg.steps.iter().any(|step| {
        step.deps
            .iter()
            .any(|dependency| dependency == "compatprep.hermit_release")
    }) {
        return Err("first-party graph retained a host focused-template consumer".into());
    }
    cfg.steps
        .retain(|step| step.tag() != "compatprep.hermit_release");
    Ok(())
}

// These six shared ancestors need separate immutable IDs because quick/super
// use the measured 1200-second Rust-script CPU budget, while the other profiles
// keep the established 7200-second cold-build budget. This is generation, not
// a runtime rewrite of the selected graph. Each `selftest.<name>` node also
// gets a variant (`is_quick_super_variant`): it depends on gate.manifest, so
// without one a quick/super selection would pull the ordinary producers too.
const QUICK_SUPER_VARIANTS: &[&str] = &[
    "build.rust_scripts",
    "build.rust_scripts_in_pinned_root",
    "gate.manifest",
    "setup.manifest_plan",
    "setup.manifest_plan_in_pinned_root",
    "setup.nextest",
];

fn quick_super_variant(tag: &str) -> String {
    format!("quick-super-{tag}")
}

fn is_quick_super_variant(tag: &str) -> bool {
    QUICK_SUPER_VARIANTS.contains(&tag)
        || tag
            .strip_prefix(TOOL_SELF_TEST_GROUP_PREFIX)
            .is_some_and(|name| TOOL_SELF_TESTS.iter().any(|tool| tool.name == name))
}

fn materialize_quick_super_budgets(cfg: &mut DagConfig) {
    let is_quick_super = |label: &str| matches!(label, "quick" | "super");
    let mut variants = Vec::new();
    for step in &mut cfg.steps {
        if is_quick_super_variant(&step.tag()) {
            let mut variant = step.clone();
            variant.group = format!("quick-super-{}", variant.group);
            variant.labels.retain(|label| is_quick_super(label));
            variant.fail_fast_family = Some(variant.tag());
            if step.group == "build" {
                variant.timeout = crate::validation_dag_static::RUST_SCRIPT_PRODUCER_WALL_SECONDS;
                variant.cpu_timeout =
                    crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS;
                variant.hint.rss_baseline_bytes =
                    Some(crate::validation_dag_static::RUST_SCRIPT_PRODUCER_RSS_BASELINE_BYTES);
                variant.hint.hard_mem_max_bytes =
                    Some(crate::validation_dag_static::RUST_SCRIPT_PRODUCER_HARD_MEM_MAX_BYTES);
                variant.hint.est_duration_s = 0.0;
            }
            step.labels.retain(|label| !is_quick_super(label));
            variants.push(variant);
        }
    }
    cfg.steps.extend(variants);
    for step in &mut cfg.steps {
        if !step.labels.is_empty() && step.labels.iter().all(|label| is_quick_super(label)) {
            for dependency in &mut step.deps {
                if is_quick_super_variant(dependency) {
                    *dependency = quick_super_variant(dependency);
                }
            }
            step.deps.sort();
            step.deps.dedup();
        }
    }
}

/// DAG label marking a super-labelled node as pressure-tier: measured
/// nightly by the pressure sweep, excluded from the alerting super
/// selection until it has hermetic-image pass evidence (owner model
/// 2026-11-04: super is expected-pass; pressure owns the negative
/// space). Selected directly with `dagrun run --labels pressure`.
pub const PRESSURE_LABEL: &str = "pressure";

/// Super-labelled nodes with no hermetic-image pass evidence. Each is
/// a diagnostic/stress node by construction (nonblocking unmeasured
/// probes, the host-sensitive mem_race family, weekly ignored/chaos
/// cases, determinism diagnostics) or a producer only those nodes
/// consume. A node leaves this list only with retained pass evidence
/// in the pinned root, recorded in its promotion change.
const PRESSURE_NODES: &[&str] = &[
    "super-compatprep.fixtures",
    "super.chaos_hello_race_verification_diagnostic",
    "super.full_leveldb_strict_determinism",
    "super.ipc_determinism_diagnostic",
    "super.managed_jvm_strict_verify_diagnostics",
    "super.network_syscall_determinism_diagnostic",
    "super.pmu_analyze_hello_race_stress_calibrated_skid",
    "super.pmu_buck_chaos_cases",
    "super.post_fork_scheduling_diagnostics",
    "super.pselect_signal_interruption_diagnostic",
    "super.random_source_determinism_diagnostic",
    "super.record_replay_matrix_diagnostic",
    "super.relaxed_hermit_flag_matrix",
    "super.sqlite_veryquick_strict_determinism",
    "super.threaded_integration_matrix_diagnostic",
    "super.weekly_ignored_portable_chaos_cases",
    "super.weekly_pmu_parallel_memory_diagnostic_mem_race_bottom_detcore",
    "super.weekly_pmu_parallel_memory_diagnostic_mem_race_default_detcore",
    "super.weekly_pmu_parallel_memory_diagnostic_mem_race_middle_detcore",
    "super.weekly_pmu_parallel_memory_diagnostic_mem_race_top_detcore",
    "super.weekly_portable_chaos_cases",
    "super.weekly_relaxed_default_mode_cases",
    "supercompat.manifest_compat",
    "superstress.kvm_available",
    "superstress.kvm_verify",
    "superstress.ptrace_pipeline",
    "superstress.ptrace_record_replay",
    "superstress.ptrace_strict_verify",
];

fn materialize_pressure_labels(cfg: &mut DagConfig) -> Result<(), String> {
    let mut marked = 0usize;
    for step in &mut cfg.steps {
        if PRESSURE_NODES.contains(&step.tag().as_str()) {
            if !step.labels.iter().any(|label| label == "super") {
                return Err(format!(
                    "pressure node {} does not carry the super label it re-tiers from",
                    step.tag()
                ));
            }
            if !step.labels.iter().any(|label| label == PRESSURE_LABEL) {
                step.labels.push(PRESSURE_LABEL.to_string());
                step.labels.sort();
            }
            marked += 1;
        }
    }
    if marked != PRESSURE_NODES.len() {
        return Err(format!(
            "pressure re-tier marked {marked} of {} named nodes; a renamed or \
             retired node must update PRESSURE_NODES with its evidence",
            PRESSURE_NODES.len()
        ));
    }
    Ok(())
}

/// Keep direct preflight dependencies on host commands and tests so focused
/// selection cannot drop their source/gate ordering. Pinned preparation retains
/// its original pin/fetch prerequisites and can overlap the manifest audit.
/// A preflight check (group `pre`) is not given the manifest gate either: it is
/// preflight itself and consumes nothing the audit produces, so it keeps its
/// authored dependencies plus the pin gate. Given the gate, pre.cargo_lock
/// (a 900-second wall) ran after the whole portable preflight chain and moved
/// its critical path from 3900 to 4800 seconds, past the preflight job's bound.
fn materialize_focused_preflight(cfg: &mut DagConfig) -> Result<(), String> {
    for (labels, gate, pin, manifest_producer) in [
        (
            vec![
                "full",
                "portable",
                "quick",
                "super",
                "privileged",
                HOSTED_PORTABLE_LABEL,
            ],
            "gate.manifest",
            "pre.reverie_pin",
            "setup.manifest_plan",
        ),
        (
            vec![HOSTED_PRIVILEGED_LABEL],
            "gate.manifest_on_host",
            "pre.reverie_pin_on_host",
            "setup.manifest_plan_on_host",
        ),
    ] {
        let selected = select_steps_by_labels(
            cfg,
            &labels.into_iter().map(str::to_string).collect::<Vec<_>>(),
        )?;
        let executable_tags = selected
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        let preflight = dagrun::select_steps_by_tags(cfg, &[gate.into()], false)?;
        let gate_ancestors = preflight
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        let pin_preflight = dagrun::select_steps_by_tags(cfg, &[pin.into()], false)?;
        let pin_ancestors = pin_preflight
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        for step in &mut cfg.steps {
            let tag = step.tag();
            if !executable_tags.contains(&tag) {
                continue;
            }
            let pinned_preparation =
                step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX) || tag == PINNED_ROOT_FETCH_TAG;
            let preflight_check = step.group == "pre";
            if !pinned_preparation && !preflight_check && !gate_ancestors.contains(&tag) {
                step.deps.push(gate.into());
            }
            if !pin_ancestors.contains(&tag) && !gate_ancestors.contains(&tag) {
                step.deps.push(pin.into());
            }
            // Manifest commands need their canonical test-harness producer
            // even when focused selection uses other already-built artifacts.
            if is_manifest_run(step)
                || step
                    .job
                    .strip_suffix(HOSTED_VARIANT_SUFFIX)
                    .unwrap_or(&step.job)
                    == "manifest_guests"
            {
                step.deps.push(manifest_producer.into());
                if step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ") {
                    step.deps.push("setup.manifest_plan_in_pinned_root".into());
                }
            }
            step.deps.sort();
            step.deps.dedup();
        }
    }
    Ok(())
}

fn materialize_runtime_policy(cfg: &mut DagConfig) {
    for step in &mut cfg.steps {
        if step.fail_fast_family.is_none() {
            step.fail_fast_family = Some(step.tag());
        }
        // The CLI verbosity is scheduler invocation policy. Leaving a fixed
        // value on every node both duplicates that policy and prevents a
        // caller-selected level from reaching child helpers.
        step.env.remove("VALIDATE_VERBOSITY");
    }
}

fn materialize_regular_calibration_launch(cfg: &mut DagConfig) -> Result<(), String> {
    let producer = cfg
        .steps
        .iter()
        .any(|step| step.tag() == "build.rust_scripts");
    for step in &mut cfg.steps {
        match step.tag().as_str() {
            "test.regular_crates" => {
                if !producer
                    || !step.cmd.contains("--nextest-calibration")
                    || !step
                        .cmd
                        .contains("--calibration-launch-proof /run/hermit-nextest-launch.json")
                {
                    return Err(
                        "regular pinned calibration lost its explicit launch observation boundary"
                            .into(),
                    );
                }
                step.deps.push("build.rust_scripts".into());
                step.deps.sort();
                step.deps.dedup();
            }
            "test.regular_crates_on_host" => {
                const RUNNER: &str = "./ci/run-nextest-counted.sh";
                if step.cmd.matches(RUNNER).count() != 1 || step.cmd.contains("--calibration-") {
                    return Err(
                        "regular host calibration requires its explicit native command boundary"
                            .into(),
                    );
                }
                step.cmd = step
                    .cmd
                    .replace(RUNNER, &format!("{RUNNER} --calibration-host"));
                if step.cmd.matches(REGULAR_CRATES_SELECTION_END).count() != 1 {
                    return Err(format!(
                        "test.regular_crates_on_host must end its selection with \
                         `{REGULAR_CRATES_SELECTION_END}` once"
                    ));
                }
                step.cmd = step.cmd.replacen(
                    REGULAR_CRATES_SELECTION_END,
                    &format!(
                        "{REGULAR_CRATES_SELECTION_END}{}",
                        hosted_exclusion_filterset(HOSTED_PORTABLE_PMU_TIMER_REPLAY_TESTS)
                    ),
                    1,
                );
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum GeneratedPartition {
    PortableCompat,
    PortableFocusedCompat,
    SabreCompat,
    E9patchCompat,
    RrCompat,
    SuperCompat,
    SuperStress,
}

fn generated_partition(step: &Step) -> Option<GeneratedPartition> {
    match step.group.as_str() {
        // The focused lane's corpus is the static bucket node
        // portablecompat.manifest_compat; only its fixtures are generated.
        "portablecompatprep" => {
            return Some(GeneratedPartition::PortableFocusedCompat);
        }
        // The SaBRe lane's rows are the compat.yaml cells labelled
        // sabre-compat-only, run by the static node
        // sabrecompat.manifest_compat; only its fixtures are generated.
        "sabrecompatprep" => return Some(GeneratedPartition::SabreCompat),
        "e9patchcompat" | "e9patchcompatprep" => {
            return Some(GeneratedPartition::E9patchCompat);
        }
        // The rr lane's rows are the compat.yaml replay cells labelled
        // rr-compat-only, run by the static node rrcompat.manifest_compat;
        // only its fixtures are generated.
        "rrcompatprep" => return Some(GeneratedPartition::RrCompat),
        _ => {}
    }
    if step.group == "superstress" {
        return Some(GeneratedPartition::SuperStress);
    }
    // The super run type's compat rows are the compat.yaml heavy rows' ptrace
    // cells, run by the static node supercompat.manifest_compat; only their
    // fixtures are generated.
    if step.tag() == "super-compatprep.fixtures" {
        return Some(GeneratedPartition::SuperCompat);
    }
    if step.tag() == "compatprep.fixtures"
        || (step.group == "compat"
            && step
                .labels
                .iter()
                .any(|label| matches!(label.as_str(), "portable" | "full")))
    {
        return Some(GeneratedPartition::PortableCompat);
    }
    None
}

fn partition_source_tags(partition: GeneratedPartition, core_only: bool) -> BTreeSet<String> {
    use GeneratedPartition::*;
    let (prefixes, exact): (&[&str], &[&str]) = match partition {
        PortableCompat => (&["compat."], &["compatprep.fixtures"]),
        PortableFocusedCompat => (&["portablecompatprep."], &[]),
        SabreCompat => (&["sabrecompatprep."], &[]),
        E9patchCompat => (&["e9patchcompat.", "e9patchcompatprep."], &[]),
        RrCompat => (&["rrcompatprep."], &[]),
        SuperCompat => (&[], &["super-compatprep.fixtures"]),
        SuperStress => (&["superstress."], &[]),
    };
    crate::dag_source_ownership::source_partition_tags(prefixes, exact, core_only)
}
fn refresh_generated_partitions(
    mut committed: DagConfig,
    generated: DagConfig,
) -> Result<DagConfig, String> {
    // These complete original partition oracles retain their source meaning.
    // External physical producers moved to the real catalogs; their absence
    // is not turned into a smaller original assertion or a successful result.
    const ORIGINAL: &[(GeneratedPartition, usize)] = &[
        (GeneratedPartition::PortableCompat, 1),
        (GeneratedPartition::PortableFocusedCompat, 1),
        (GeneratedPartition::SabreCompat, 1),
        (GeneratedPartition::E9patchCompat, 175),
        (GeneratedPartition::RrCompat, 1),
        (GeneratedPartition::SuperCompat, 1),
        (GeneratedPartition::SuperStress, 7),
    ];
    let mut replacements = BTreeMap::<GeneratedPartition, Vec<Step>>::new();
    let mut seen = BTreeSet::new();
    for step in generated.steps {
        if !seen.insert(step.tag()) {
            return Err(format!("duplicate actual generated node {}", step.tag()));
        }
        let Some(partition) = generated_partition(&step) else {
            if step.labels == ["generator-dependency-anchor"] || step.tag() == "build.rust_scripts"
            {
                continue;
            }
            return Err(format!(
                "generated exporter emitted static-looking node {}",
                step.tag()
            ));
        };
        replacements.entry(partition).or_default().push(step);
    }
    let mut expected_partitions = BTreeSet::new();
    for &(partition, original_count) in ORIGINAL {
        let original = partition_source_tags(partition, false);
        if original.len() != original_count {
            return Err(format!(
                "original {partition:?} source partition changed: {} != {original_count}",
                original.len()
            ));
        }
        let expected = partition_source_tags(partition, true);
        let actual = replacements
            .get(&partition)
            .into_iter()
            .flatten()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        if actual != expected {
            return Err(format!(
                "actual core {partition:?} source tags changed: {actual:?} != {expected:?}"
            ));
        }
        if !expected.is_empty() {
            expected_partitions.insert(partition);
        }
    }
    let mut inserted = BTreeSet::new();
    let mut steps = Vec::with_capacity(committed.steps.len());
    for step in committed.steps {
        let Some(partition) = generated_partition(&step) else {
            steps.push(step);
            continue;
        };
        if !expected_partitions.contains(&partition) {
            return Err(format!(
                "core static source retained external partition {partition:?}"
            ));
        }
        if inserted.insert(partition) {
            steps.extend(
                replacements
                    .remove(&partition)
                    .expect("validated core partition exists"),
            );
        }
    }
    for &(partition, _) in ORIGINAL {
        if expected_partitions.contains(&partition) && inserted.insert(partition) {
            steps.extend(
                replacements
                    .remove(&partition)
                    .expect("validated core partition exists"),
            );
        }
    }
    if inserted != expected_partitions || !replacements.is_empty() {
        return Err("core generated partition placement changed".into());
    }
    committed.steps = steps;
    Ok(committed)
}

fn attach_result_ownership(cfg: &mut DagConfig, cells: &Populations) {
    for step in &mut cfg.steps {
        let structured = step
            .result_manifests
            .take()
            .unwrap_or_default()
            .into_iter()
            .filter(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
            .collect::<Vec<_>>();
        let hosted_portable = step.labels == [HOSTED_PORTABLE_LABEL];
        let portable_focused = step.tag() == PORTABLE_FOCUSED_COMPAT_TAG;
        let mut owned = cells
            .owned_by(step)
            .into_iter()
            .filter(|cell| !(hosted_portable && hosted_portable_excludes(cell)))
            .filter(|cell| !(portable_focused && portable_focused_excludes(cell)))
            .cloned()
            .collect::<Vec<_>>();
        if step.tag() == "quick.e2e_verify" {
            owned.extend(cells.iter().filter(|cell| quick_verify_cell(cell)).cloned());
        }
        owned.sort_by_key(result_identity);
        let mut manifests = owned
            .into_iter()
            .map(ResultManifest::ManifestCell)
            .collect::<Vec<_>>();
        manifests.extend(structured);
        step.result_manifests = Some(manifests);
    }
}

fn assert_structured_result_producers(cfg: &DagConfig) -> Result<(), String> {
    let mut expected = BTreeMap::<&str, StructuredResultProducerKind>::new();
    for kind in StructuredResultProducerKind::ALL {
        for tag in kind.tags() {
            if expected.insert(tag, kind).is_some() {
                return Err(format!(
                    "structured result producer registry declares {tag} more than once"
                ));
            }
        }
    }
    // 118 since the five super stress probe nodes, each writing one row per
    // repetition, joined them; 113 since rrcompat.manifest_compat, the rr
    // lane's bucket, joined them;
    // 112 since strictcompat.manifest_compat, the strict lane's bucket, joined
    // them; 111 since sabrecompat.manifest_compat, the SaBRe lane's bucket, joined
    // them; 110 since portablecompat.manifest_compat, the focused lane's corpus
    // bucket, joined them; 109 since e2e.manifest_compat and its hosted twin
    // joined the test-harness producers (2026-10-01); 120 since
    // test.detcore_time and its hosted twin were enrolled; 121 since
    // privileged-test.pmu_detcore_time_cases took the 29 tests_time cases that
    // need a PMU (https://github.com/rrnewton/hermit/issues/3663). 137 with
    // the 16 Buck import twins. 133 since test.liteinst_strict, its hosted
    // twin, liteinst.strict and super.liteinst_python3_verify_diagnostics
    // were retired with the LiteInst host hybrid
    // (https://github.com/rrnewton/hermit/issues/3520). 134 since
    // test.record_replay joined the Nextest producers. 135 since
    // test.pmu_integration_cases took the 25 external_signal_interrupt
    // ptrace cases that need the PMU timer.
    // One required local M1 target adds one Nextest result producer.
    // 137 with the additive required M2 stack consumer; all 136 prior producers remain.
    // 136 since strictcompat.manifest_compat was retired with the
    // compat/strict-<row> tests (https://github.com/rrnewton/hermit/issues/4276).
    // 137 with supercompat.manifest_compat, which runs the super run type's
    // heavy compat rows from compat.yaml (same issue).
    // test.inherited_terminal_read adds one producer for the six terminal regressions.
    // test.hermit_integration_2 and _3, the shards of the local
    // test.hermit_integration, add two; privileged-cpuid.cpu_profile_v3, the
    // must-qualify x86-64-v3 CLI cases, adds one more
    // (https://github.com/rrnewton/hermit/issues/4243).
    // test.pmu_integration_cases_2, the second PMU integration shard, adds one.
    // 145 since the isolation matrix's three nodes joined as Conformance
    // producers (2026-10-17).
    // 146 with sabrecompat.sabre_examples, the archived SaBRe suite's tests
    // outside the per-commit smoke pair (2026-10-26).
    // 147 with privileged-test.deadline_slice_cap_kvm, the KVM gap-ledger
    // producer (2026-10-30).
    // 148 with privileged-test.binder_cli_cases, the Binderfs-capable
    // privileged node for PR 4742's two host-limited Binder CLI cases.
    // 151 with the rr bucket's three producers (pinned, on-host, Buck
    // twin), the first post-split extension bucket (148 + 3); 154 with
    // the gvisor bucket's three producers.
    // 155 with test.hermit_native_exec, the native-exec cohort's counted
    // consumer (dh-10l17).
    // 156 with test.hermit_exec_stop_launcher, the exec-stop-launcher
    // cohort's counted consumer.
    // 157 with privileged-test.autofs_cases, the autofs-capable
    // privileged node for the two host-limited autofs cases (dh-b1go3k).
    // 158 with test.pty_blocking_read, the dedicated pty slave
    // completion node (dh-s0wj1y).
    // 159 with test.skid_refusal_ranking, the skid-refusal cohort's counted
    // consumer, registering a binary that no node ran.
    // 160 with super.release_barrier_held_past_thirty_seconds, the slow
    // release-barrier cli case.
    // 161 with privileged-test.autofs_bind_cases, split from autofs_cases
    // so the sudo fixture doesn't block the five bind cases.
    if expected.len() != 161 {
        return Err(format!(
            "structured result producer registry has {} entries, expected 161",
            expected.len()
        ));
    }

    let expected_core_group_counts = StructuredResultProducerKind::ALL
        .into_iter()
        .map(|kind| {
            kind.tags()
                .iter()
                .filter(|tag| crate::dag_source_ownership::is_admitted_core(tag))
                .count()
        })
        .collect::<Vec<_>>();
    expected.retain(|tag, _| crate::dag_source_ownership::is_admitted_core(tag));
    let mut seen_by_kind = BTreeMap::<StructuredResultProducerKind, usize>::new();
    for step in &cfg.steps {
        let tag = step.tag();
        let command_kinds = StructuredResultProducerKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let occurrences = step.cmd.matches(kind.command_marker()).count();
                (occurrences != 0).then_some((kind, occurrences))
            })
            .collect::<Vec<_>>();
        let command_kind = match command_kinds.as_slice() {
            [] => None,
            [(kind, 1)] => Some(*kind),
            [(kind, occurrences)] => {
                return Err(format!(
                    "{tag} invokes the {kind:?} structured result producer {occurrences} times; expected exactly once"
                ));
            }
            _ => {
                return Err(format!(
                    "{tag} invokes more than one structured result producer: {command_kinds:?}"
                ));
            }
        };
        let command = crate::nextest_build_selections::execution_command(step)?;
        if command.contains("NEXTEST_EXPECTED_EXECUTED") {
            return Err(format!(
                "{tag} declares NEXTEST_EXPECTED_EXECUTED in command text instead of typed step environment"
            ));
        }
        if command_kind == Some(StructuredResultProducerKind::Nextest)
            || command_kind == Some(StructuredResultProducerKind::KvmGapLedger)
            || step.cmd.contains("nextest-binaries.rs executable ")
        {
            crate::nextest_build_selections::assert_command_selection(step)?;
        }
        let declared = step
            .structured_test_results_manifest()
            .map_err(|error| format!("{tag}: {error}"))?;
        match (expected.remove(tag.as_str()), command_kind, declared) {
            (Some(expected_kind), Some(actual_kind), Some(manifest)) => {
                if actual_kind != expected_kind {
                    return Err(format!(
                        "{tag} is registered as {expected_kind:?} but invokes {actual_kind:?}"
                    ));
                }
                if manifest.owner != tag {
                    return Err(format!(
                        "{tag} declares structured result owner {:?}",
                        manifest.owner
                    ));
                }
                *seen_by_kind.entry(expected_kind).or_default() += 1;
            }
            (Some(expected_kind), None, _) => {
                return Err(format!(
                    "{tag} is registered as {expected_kind:?} but no longer invokes that writer"
                ));
            }
            (Some(expected_kind), Some(actual_kind), None) => {
                return Err(format!(
                    "{tag} invokes {actual_kind:?} and is registered as {expected_kind:?}, but omits its structured result declaration"
                ));
            }
            (None, Some(actual_kind), _) => {
                return Err(format!(
                    "{tag} invokes unregistered structured result producer {actual_kind:?}"
                ));
            }
            (None, None, Some(_)) => {
                return Err(format!(
                    "{tag} declares structured results but invokes no registered writer"
                ));
            }
            (None, None, None) if is_planned_test_node(step) => {
                return Err(format!(
                    "{tag} is a test node (scripts/validate.rs plans every test.*, *-test.* and *:test.* node and counts it executed only through its structured result file), but it invokes no registered structured result writer; register it, or a passing validation is never VALIDATED"
                ));
            }
            (None, None, None) => {}
        }

        // Counted populations are census-guarded by identity (see
        // validation_dag_static): no DAG step may carry a pinned
        // NEXTEST_EXPECTED_EXECUTED. The counted wrapper derives that
        // variable from the run's own inventory at run time; a value in
        // the committed DAG would be a count pin again.
        if let Some(actual) = step.env.get("NEXTEST_EXPECTED_EXECUTED") {
            return Err(format!(
                "{tag} declares retired NEXTEST_EXPECTED_EXECUTED={actual:?}; counted populations are census-guarded, never pinned"
            ));
        }
    }
    if !expected.is_empty() {
        return Err(format!(
            "registered structured result producers are absent from the DAG: {}",
            expected.keys().copied().collect::<Vec<_>>().join(", ")
        ));
    }
    let actual_group_counts = StructuredResultProducerKind::ALL
        .into_iter()
        .map(|kind| seen_by_kind.get(&kind).copied().unwrap_or_default())
        .collect::<Vec<_>>();
    // TestHarness 34 -> 36 with the compat bucket and its hosted twin, and
    // 37 with the focused lane's portablecompat.manifest_compat, and 38 with
    // the SaBRe lane's sabrecompat.manifest_compat, and 39 with the strict
    // lane's strictcompat.manifest_compat, and 40 with the rr lane's
    // rrcompat.manifest_compat. Envelope 2 -> 7 with the five super stress
    // probe nodes. Nextest 69 -> 71 when test.detcore_time and its hosted twin
    // were enrolled, and 72 with privileged-test.pmu_detcore_time_cases
    // (https://github.com/rrnewton/hermit/issues/3663). TestHarness 56 with
    // the 16 Buck import twins. Nextest 68 since test.liteinst_strict, its
    // hosted twin, liteinst.strict and super.liteinst_python3_verify_diagnostics
    // were retired with the LiteInst host hybrid
    // (https://github.com/rrnewton/hermit/issues/3520), and 69 with
    // test.record_replay, and 70 with test.pmu_integration_cases.
    // The local required allocator and stack consumers each add one Nextest writer.
    // TestHarness 55 since strictcompat.manifest_compat was retired
    // (https://github.com/rrnewton/hermit/issues/4276), and 56 with
    // supercompat.manifest_compat (same issue).
    // test.inherited_terminal_read adds the 73rd Nextest writer; other groups are unchanged.
    // The shards test.hermit_integration_2 and _3 add the 74th and 75th;
    // privileged-cpuid.cpu_profile_v3 adds the 76th
    // (https://github.com/rrnewton/hermit/issues/4243).
    // The second PMU integration shard adds the 77th Nextest writer.
    // Conformance 3: the three isolation-matrix nodes (2026-10-17).
    // sabrecompat.sabre_examples adds the 78th Nextest writer (2026-10-26).
    // test.pty_blocking_read adds the 79th Nextest writer (dh-s0wj1y).
    if actual_group_counts != expected_core_group_counts {
        return Err(format!(
            "structured result producer group counts changed: {actual_group_counts:?}"
        ));
    }
    Ok(())
}

/// The node set scripts/validate.rs `test_nodes_of` plans as test nodes: its
/// per-node coverage counts each one executed only through the structured
/// result file it writes, so every one must be a registered producer.
fn is_planned_test_node(step: &Step) -> bool {
    step.group == "test" || step.group.ends_with("-test") || step.group.ends_with(":test")
}

fn result_identity(result: &DagManifest) -> String {
    format!(
        "{}/{}/{}/{}/{}",
        result.lane,
        result.category,
        result.test.as_deref().unwrap_or(""),
        result.mode.as_deref().unwrap_or(""),
        result.backend.as_deref().unwrap_or("")
    )
}

/// The manifest-cell result selectors a step owns, borrowed.
///
/// The same population as `Step::effective_result_manifests`, which clones
/// every selector on every call: the explicit `result_manifests` cells when
/// the step declares them (an explicit empty list owns nothing), else its
/// `manifest` selector.
fn result_selectors(step: &Step) -> impl Iterator<Item = &DagManifest> + '_ {
    let explicit = step.result_manifests.as_deref();
    let fallback = if explicit.is_none() {
        step.manifest.as_ref()
    } else {
        None
    };
    explicit
        .into_iter()
        .flatten()
        .filter_map(|manifest| match manifest {
            ResultManifest::ManifestCell(cell) => Some(cell),
            ResultManifest::StructuredTestResults(_) => None,
        })
        .chain(fallback)
}

/// Selector fields in the order `DagManifest::matches_exact_result` compares
/// them: lane, category, then test, mode and backend, where `None` matches
/// any value.
type SelectorKey<'a> = (
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

/// `result_manifest_owner` for many results against one step list.
///
/// `result_manifest_owner` scans every step and clones every step's
/// selectors for each result, so checking a profile's results costs results
/// times selectors, almost all of it allocation: 1,233 by 1,233 for the full
/// profile, about seven million selector clones across the profiles and the
/// Buck E2E selection, which made `generate` 80% of the scorecard self-test's
/// CPU time. This indexes the borrowed selectors once by their
/// exact fields. A selector matches an exact result exactly when its lane
/// and category are equal and each of test, mode and backend is either unset
/// or equal, so the owners of an exact result are precisely the steps under
/// the eight keys that set each of those three fields to the result's value
/// or leave it unset.
///
/// The index alone decides only the one-owner case. An inexact result, no
/// owner, or several owners is handed to `result_manifest_owner` itself, so
/// every refusal and its text are the library's own.
struct ResultOwnerIndex<'a> {
    steps: &'a [Step],
    owners: BTreeMap<SelectorKey<'a>, Vec<usize>>,
}

impl<'a> ResultOwnerIndex<'a> {
    fn new(steps: &'a [Step]) -> Self {
        let mut owners = BTreeMap::<SelectorKey<'a>, Vec<usize>>::new();
        for (index, step) in steps.iter().enumerate() {
            for selector in result_selectors(step) {
                let key = (
                    selector.lane.as_str(),
                    selector.category.as_str(),
                    selector.test.as_deref(),
                    selector.mode.as_deref(),
                    selector.backend.as_deref(),
                );
                let steps = owners.entry(key).or_default();
                if steps.last() != Some(&index) {
                    steps.push(index);
                }
            }
        }
        Self { steps, owners }
    }

    fn owner(&self, result: &DagManifest) -> Result<&'a Step, String> {
        let lane = result.lane.as_str();
        let category = result.category.as_str();
        let (Some(test), Some(mode), Some(backend)) = (
            result.test.as_deref(),
            result.mode.as_deref(),
            result.backend.as_deref(),
        ) else {
            return result_manifest_owner(self.steps, result);
        };
        if [lane, category, test, mode, backend]
            .iter()
            .any(|field| field.is_empty())
        {
            return result_manifest_owner(self.steps, result);
        }
        let mut found = Vec::new();
        for test in [Some(test), None] {
            for mode in [Some(mode), None] {
                for backend in [Some(backend), None] {
                    if let Some(steps) = self.owners.get(&(lane, category, test, mode, backend)) {
                        found.extend_from_slice(steps);
                    }
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        match found.as_slice() {
            [owner] => Ok(&self.steps[*owner]),
            _ => result_manifest_owner(self.steps, result),
        }
    }
}

/// Manifest categories the quick profile's pinned-root verify smoke
/// (quick.e2e_verify) omits: the compatibility corpus runs programs installed
/// on the validation host and reads fixtures compatprep.fixtures prepares,
/// neither of which the quick profile has. quick.e2e_verify passes
/// `--exclude-category` for each, and neither its expected cells nor its
/// owned results include them.
pub const QUICK_EXCLUDED_CATEGORIES: &[&str] = &["compat"];

/// The exact harness command quick.e2e_verify runs, with one
/// `--exclude-category` per [`QUICK_EXCLUDED_CATEGORIES`] entry. The generator
/// requires the committed node to end with it and validate.rs requires it of
/// the raw publisher, so the omitted cells and the omitted results agree.
pub fn quick_verify_command() -> String {
    // --parity-plan-of-selected-tests: this ptrace-only run's own plan
    // holds no candidate backend for any test, so without it every cell
    // would keep auto (x86-64-v3 on a qualifying host) where a full run
    // names the parity golden's x86-64-v2 — which is how
    // c-programs/arch-prctl-determinism, a guest asserting v2's
    // normalized arch_prctl answers, drew v3 here and failed while the
    // full profile passed it explicit. With it each selected test's
    // golden is planned as a full run of that test plans it.
    let mut command =
        "target/debug/test-harness run --lane portable --mode verify --backend ptrace --ci-only --parity-plan-of-selected-tests"
            .to_string();
    for category in QUICK_EXCLUDED_CATEGORIES {
        command.push_str(" --exclude-category ");
        command.push_str(category);
    }
    command
}

fn quick_verify_cell(cell: &DagManifest) -> bool {
    cell.lane == "portable"
        && cell.mode.as_deref() == Some("verify")
        && cell.backend.as_deref() == Some("ptrace")
        && !QUICK_EXCLUDED_CATEGORIES.contains(&cell.category.as_str())
}

fn expected_for_label<'a>(label: &str, cells: &'a [DagManifest]) -> Vec<&'a DagManifest> {
    cells
        .iter()
        .filter(|cell| match label {
            "full" => true,
            "portable" => cell.lane == "portable",
            HOSTED_PORTABLE_LABEL => cell.lane == "portable" && !hosted_portable_excludes(cell),
            HOSTED_PRIVILEGED_LABEL => cell.lane == "privileged",
            "privileged" => cell.lane == "privileged",
            "quick" => quick_verify_cell(cell),
            // The corpus-only run type runs exactly the strict compatibility
            // bucket, without the backends its release build cannot run.
            "portable-strict-compat-only" => {
                cell.lane == "portable"
                    && cell.category == "compat"
                    && !portable_focused_excludes(cell)
            }
            "super" => false,
            // The import twins own every cell, as the cargo buckets do in full.
            FULL_BUCK_E2E_LABEL => true,
            _ => false,
        })
        .collect()
}

/// The extension tags the Buck E2E selection drops, pinned by name.
/// Independent of any selection: a same-count swap must fail here.
const BUCK_E2E_EXTENSION_DROPPED: [&str; 2] = ["e2e.manifest_gvisor", "e2e.manifest_rr"];

fn check_buck_e2e_extension_dropped(actual: &BTreeSet<String>) -> Result<(), String> {
    let expected = BUCK_E2E_EXTENSION_DROPPED
        .iter()
        .map(|tag| (*tag).to_string())
        .collect::<BTreeSet<_>>();
    if *actual != expected {
        return Err(format!(
            "the Buck E2E selection drops extension tags {actual:?}, expected exactly {expected:?}"
        ));
    }
    Ok(())
}

/// The Buck full selection replaces exactly the cargo E2E path and reports
/// the same cells, each owned by exactly one node.
fn assert_buck_e2e_selection(cfg: &DagConfig, cells: &[DagManifest]) -> Result<(), String> {
    let replaced = buck_replaced_tags(cfg)?;
    let mut expected_replaced = BUCK_REPLACED_PRODUCERS
        .iter()
        .map(|tag| (*tag).to_string())
        .collect::<BTreeSet<_>>();
    expected_replaced.insert(FULL_SCORECARD_TAG.into());
    for category in [
        "applications",
        "bin_c",
        "c_programs",
        "chaos_c",
        "compat",
        "data_handling",
        "debugger_c",
        "determinism_stress",
        "determinism_stress_c",
        "gvisor",
        "language_runtimes",
        "rr",
        "shared_futex_c",
        "system_utils",
        "util_c",
    ] {
        expected_replaced.insert(format!("e2e.manifest_{category}"));
    }
    for category in ["applications", "c_programs", "system_utils"] {
        expected_replaced.insert(format!("privileged-e2e.manifest_{category}"));
    }
    let selected = buck_e2e_selection(cfg)?;
    let full = select_steps_by_labels(cfg, &["full".to_string()])?;
    let full_tags = full.steps.iter().map(Step::tag).collect::<BTreeSet<_>>();
    let selected_tags = selected
        .steps
        .iter()
        .map(Step::tag)
        .collect::<BTreeSet<_>>();
    // The selection is the full profile minus the replaced nodes plus exactly
    // the full-buck-e2e nodes (on the committed DAG: 90 - 22 + 19 = 87, pinned
    // by committed_buck_e2e_selection_replaces_22_nodes_with_18, named before
    // e2e.buck_stage made the added nodes 19).
    let added = selected_tags
        .difference(&full_tags)
        .cloned()
        .collect::<BTreeSet<_>>();
    let buck_nodes = cfg
        .steps
        .iter()
        .filter(|step| step.labels == [FULL_BUCK_E2E_LABEL])
        .map(Step::tag)
        .collect::<BTreeSet<_>>();
    if added != buck_nodes {
        return Err(format!(
            "the Buck E2E selection adds {added:?}, expected the full-buck-e2e nodes {buck_nodes:?}"
        ));
    }
    let dropped = full_tags
        .difference(&selected_tags)
        .cloned()
        .collect::<BTreeSet<_>>();
    // A replaced producer may already be absent from full: since issue
    // 4997 the host compatprep.fixtures step is retired from full/portable
    // whenever its pinned-root twin exists (one writer for the shared
    // fixtures), so full cannot drop it again. It must still never be
    // selected by the Buck selection.
    let kept_replaced = replaced
        .intersection(&selected_tags)
        .cloned()
        .collect::<BTreeSet<_>>();
    if !kept_replaced.is_empty() {
        return Err(format!(
            "the Buck E2E selection still selects replaced node(s) {kept_replaced:?}"
        ));
    }
    // Extension tags present in full but absent from the selection are
    // dropped without being replaced. The expected set is pinned by
    // name, independently of the selection: deriving it from the
    // selection itself (as this code briefly did) cannot catch a swap
    // that drops a different extension tag at the same count.
    let extension_dropped = crate::dag_source_ownership::extension_tags()
        .iter()
        .filter(|tag| full_tags.contains(*tag) && !selected_tags.contains(*tag))
        .cloned()
        .collect::<BTreeSet<_>>();
    check_buck_e2e_extension_dropped(&extension_dropped)?;
    if replaced != expected_replaced {
        return Err(format!(
            "the Buck E2E selection replaces {:?}, expected {:?}",
            replaced, expected_replaced
        ));
    }
    let mut expected_dropped = replaced
        .intersection(&full_tags)
        .cloned()
        .collect::<BTreeSet<_>>();
    expected_dropped.extend(extension_dropped);
    if dropped != expected_dropped {
        return Err(format!(
            "the Buck E2E selection drops {dropped:?}, but replaces {replaced:?} (of which full had {expected_dropped:?})"
        ));
    }
    // The stage needs only the pinned Reverie, so it overlaps the producers
    // the cells wait for; the cells refuse inputs staged for another commit,
    // so they must wait for it.
    let runner_node = |tag: &str, flag: &str| {
        selected
            .steps
            .iter()
            .find(|step| step.tag() == tag)
            .filter(|step| {
                step.cmd
                    .ends_with(&format!("./ci/buck-e2e/validate-node {flag}"))
            })
            .ok_or_else(|| {
                format!("the Buck E2E selection has no {tag} running validate-node {flag}")
            })
    };
    let stage = runner_node(BUCK_STAGE_TAG, "--stage-only")?;
    if stage.deps != ["pre.reverie_pin"] {
        return Err(format!(
            "{BUCK_STAGE_TAG} depends on {:?}, expected only pre.reverie_pin",
            stage.deps
        ));
    }
    let cells_node = runner_node(BUCK_CELLS_TAG, "--cells-only")?;
    if !cells_node.deps.iter().any(|dep| dep == BUCK_STAGE_TAG) {
        return Err(format!(
            "{BUCK_CELLS_TAG} does not wait for {BUCK_STAGE_TAG}"
        ));
    }
    // Keeping the records after the cells ran must end inside the bound dagrun
    // enforces, or completed work is reaped and reported as a timeout.
    let wall = cells_node.timeout.to_string();
    if cells_node.timeout == 0 || cells_node.env.get(BUCK_STEP_WALL_ENV) != Some(&wall) {
        return Err(format!(
            "{BUCK_CELLS_TAG} sets {BUCK_STEP_WALL_ENV} to {:?}, expected its wall bound {wall:?}",
            cells_node.env.get(BUCK_STEP_WALL_ENV)
        ));
    }
    for step in &selected.steps {
        if step.labels == [FULL_BUCK_E2E_LABEL]
            && !is_buck_runner_node(step)
            && !step
                .deps
                .iter()
                .any(|dep| dep == BUCK_CELLS_TAG || dep.ends_with(BUCK_TWIN_SUFFIX))
        {
            return Err(format!("{} does not wait for the Buck rows", step.tag()));
        }
        // A twin reads rows it is handed on the host; inside the pinned root
        // $VALIDATE_RUN_STATE would not name the rows e2e.buck_cells wrote.
        if is_buck_import_twin(step)
            && (step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh")
                || step.cmd.matches("E2E_IMPORT_RESULTS=").count() != 1
                || step.cmd.contains("run-with-hermit-e2e-artifact"))
        {
            return Err(format!(
                "{} is not a host-side import of the Buck rows",
                step.tag()
            ));
        }
    }
    let expected = expected_for_label("full", cells);
    let owners = ResultOwnerIndex::new(&selected.steps);
    for result in &expected {
        owners
            .owner(result)
            .map_err(|error| format!("Buck E2E result ownership failed: {error}"))?;
    }
    let expected_ids = expected
        .into_iter()
        .map(result_identity)
        .collect::<BTreeSet<_>>();
    let actual_ids = selected
        .steps
        .iter()
        .flat_map(result_selectors)
        .map(result_identity)
        .collect::<BTreeSet<_>>();
    if actual_ids != expected_ids {
        return Err(format!(
            "the Buck E2E selection reports {} cells, the full profile {}",
            actual_ids.len(),
            expected_ids.len()
        ));
    }
    Ok(())
}

/// The pinned-root workspace producer's two nodes. The Cargo half has no path
/// to the rust-script producer, the preparation half depends directly on both,
/// nothing but the preparation half consumes the Cargo half by completion
/// (so no ordinary consumer can read target/validate before its executables
/// are listed and hashed), and the two payloads rejoin to exactly the
/// unsplit producer's payload. The one artifact consumer is the pinned E2E
/// publisher: it may snapshot the signalled Hermit binary early, and the
/// preparation half then depends on it and gates that snapshot against the
/// final staged tree.
fn assert_pinned_workspace_split(cfg: &DagConfig) -> Result<(), String> {
    let by_tag = cfg
        .steps
        .iter()
        .map(|step| (step.tag(), step))
        .collect::<BTreeMap<_, _>>();
    let find = |tag: &str| {
        by_tag
            .get(tag)
            .copied()
            .ok_or_else(|| format!("validation DAG lost {tag}"))
    };
    let compile = find(PINNED_WORKSPACE_COMPILE_TAG)?;
    let prepare = find(PINNED_WORKSPACE_PREPARE_TAG)?;
    let mut pending = compile.deps.clone();
    let mut seen = BTreeSet::new();
    while let Some(dependency) = pending.pop() {
        if dependency == PINNED_RUST_SCRIPTS_TAG {
            return Err(format!(
                "{PINNED_WORKSPACE_COMPILE_TAG} waits for {PINNED_RUST_SCRIPTS_TAG}; only the preparation half needs the rust-script tools"
            ));
        }
        if seen.insert(dependency.clone()) {
            pending.extend(find(&dependency)?.deps.iter().cloned());
        }
    }
    for required in [PINNED_WORKSPACE_COMPILE_TAG, PINNED_RUST_SCRIPTS_TAG] {
        if !prepare.deps.iter().any(|dependency| dependency == required) {
            return Err(format!(
                "{PINNED_WORKSPACE_PREPARE_TAG} must depend directly on {required}"
            ));
        }
    }
    if let Some(consumer) = cfg.steps.iter().find(|step| {
        step.tag() != PINNED_WORKSPACE_PREPARE_TAG
            && step
                .deps
                .iter()
                .any(|dependency| dependency == PINNED_WORKSPACE_COMPILE_TAG)
    }) {
        return Err(format!(
            "{} consumes {PINNED_WORKSPACE_COMPILE_TAG} directly; only {PINNED_WORKSPACE_PREPARE_TAG} may, so no consumer runs before preparation",
            consumer.tag()
        ));
    }
    if compile.publishes
        != [dagrun::model::PublishedArtifact {
            name: HERMIT_BIN_ARTIFACT.into(),
            path: Some("target/validate/hermit".into()),
        }]
    {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} must publish exactly the {HERMIT_BIN_ARTIFACT} artifact"
        ));
    }
    for step in &cfg.steps {
        for artifact_dep in &step.artifact_deps {
            if step.tag() != PINNED_E2E_ARTIFACT_TAG
                || artifact_dep.step != PINNED_WORKSPACE_COMPILE_TAG
                || artifact_dep.artifact != HERMIT_BIN_ARTIFACT
            {
                return Err(format!(
                    "{} has an unexpected artifact dependency on {}:{}; only {PINNED_E2E_ARTIFACT_TAG} may consume {PINNED_WORKSPACE_COMPILE_TAG}:{HERMIT_BIN_ARTIFACT} early",
                    step.tag(),
                    artifact_dep.step,
                    artifact_dep.artifact
                ));
            }
        }
    }
    if let Some(publisher) = by_tag.get(PINNED_E2E_ARTIFACT_TAG) {
        if publisher.artifact_deps
            != [dagrun::model::ArtifactDep {
                step: PINNED_WORKSPACE_COMPILE_TAG.into(),
                artifact: HERMIT_BIN_ARTIFACT.into(),
            }]
            || publisher
                .deps
                .iter()
                .any(|dependency| dependency == PINNED_WORKSPACE_PREPARE_TAG)
            || !publisher
                .deps
                .iter()
                .any(|dependency| dependency == "build.liteinst_runtime_in_pinned_root")
        {
            return Err(format!(
                "{PINNED_E2E_ARTIFACT_TAG} lost its early hermit-bin artifact dependency shape"
            ));
        }
        if !prepare
            .deps
            .iter()
            .any(|dependency| dependency == PINNED_E2E_ARTIFACT_TAG)
        {
            return Err(format!(
                "{PINNED_WORKSPACE_PREPARE_TAG} must gate the early snapshot from {PINNED_E2E_ARTIFACT_TAG}"
            ));
        }
        for step in &cfg.steps {
            if step
                .deps
                .iter()
                .any(|dependency| dependency == PINNED_E2E_ARTIFACT_TAG)
                && step
                    .env
                    .contains_key(crate::nextest_binaries::SELECTION_ENV)
                && !step
                    .deps
                    .iter()
                    .any(|dependency| dependency == PINNED_WORKSPACE_PREPARE_TAG)
            {
                return Err(format!(
                    "{} carries a prepared Cargo selection but does not depend on {PINNED_WORKSPACE_PREPARE_TAG} directly",
                    step.tag()
                ));
            }
        }
    }
    if compile.labels != prepare.labels {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} labels {:?} differ from {PINNED_WORKSPACE_PREPARE_TAG} labels {:?}",
            compile.labels, prepare.labels
        ));
    }
    let payload = pinned_workspace_producer_payload(cfg)?;
    let (compile_payload, prepare_payload) = split_workspace_payload(&payload)?;
    if workspace_compile_payload_with_signal(&compile_payload)
        != crate::nextest_build_selections::execution_command(compile)?
        || workspace_prepare_payload_with_gate(&prepare_payload)
            != crate::nextest_build_selections::execution_command(prepare)?
    {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} and {PINNED_WORKSPACE_PREPARE_TAG} are not the exact halves of one workspace payload"
        ));
    }
    // The Cargo half carries the unsplit producer's heavy budget, which the
    // hosted producer still runs whole. The walls are compared with their
    // authored values: the Cargo half keeps build.workspace's, and only the
    // hosted twin carries the longer hosted wall.
    if compile.timeout != crate::validation_dag_static::WORKSPACE_WALL_SECONDS {
        return Err(format!(
            "{PINNED_WORKSPACE_COMPILE_TAG} lost the workspace build's budget"
        ));
    }
    if let Some(hosted) = by_tag.get("build.workspace_on_host") {
        if hosted.timeout != crate::validation_dag_static::HOSTED_WORKSPACE_WALL_SECONDS {
            return Err(format!(
                "build.workspace_on_host has a {}s wall, not the hosted {}s",
                hosted.timeout,
                crate::validation_dag_static::HOSTED_WORKSPACE_WALL_SECONDS
            ));
        }
        if compile.cpu_timeout != hosted.cpu_timeout
            || compile.hint.rss_baseline_bytes != hosted.hint.rss_baseline_bytes
            || compile.hint.hard_mem_max_bytes != hosted.hint.hard_mem_max_bytes
            || compile.hint.classification != hosted.hint.classification
        {
            return Err(format!(
                "{PINNED_WORKSPACE_COMPILE_TAG} lost the workspace build's budget"
            ));
        }
    }
    Ok(())
}

/// check.script_unit_tests_on_host is check.script_unit_tests with only its
/// hosted identity and longer wall changed, and the local node keeps the
/// authored wall and leaves the hosted lane to its twin.
fn assert_hosted_script_unit_tests(cfg: &DagConfig) -> Result<(), String> {
    let only = |tag: &str| -> Result<&Step, String> {
        let mut found = cfg.steps.iter().filter(|step| step.tag() == tag);
        match (found.next(), found.next()) {
            (Some(step), None) => Ok(step),
            (None, _) => Err(format!("{tag} is absent")),
            (Some(_), Some(_)) => Err(format!("{tag} appears more than once")),
        }
    };
    let local = only(SCRIPT_UNIT_TESTS_TAG)?;
    let hosted = only(HOSTED_SCRIPT_UNIT_TESTS_TAG)?;
    if local.timeout != crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS {
        return Err(format!(
            "{SCRIPT_UNIT_TESTS_TAG} has a {}s wall, not its authored {}s",
            local.timeout,
            crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS
        ));
    }
    if hosted.timeout != crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS {
        return Err(format!(
            "{HOSTED_SCRIPT_UNIT_TESTS_TAG} has a {}s wall, not the hosted {}s",
            hosted.timeout,
            crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS
        ));
    }
    if local
        .labels
        .iter()
        .any(|label| label == HOSTED_PORTABLE_LABEL)
    {
        return Err(format!(
            "{SCRIPT_UNIT_TESTS_TAG} keeps the {HOSTED_PORTABLE_LABEL} label its hosted twin carries"
        ));
    }
    if hosted.labels != [HOSTED_PORTABLE_LABEL] {
        return Err(format!(
            "{HOSTED_SCRIPT_UNIT_TESTS_TAG} has labels {:?}, not only {HOSTED_PORTABLE_LABEL}",
            hosted.labels
        ));
    }
    if hosted.fail_fast_family.as_deref() != Some(HOSTED_SCRIPT_UNIT_TESTS_TAG) {
        return Err(format!(
            "{HOSTED_SCRIPT_UNIT_TESTS_TAG} is not its own fail-fast family"
        ));
    }
    // Everything else is the local node's: undo the four permitted changes and
    // the description suffix, then compare the two nodes' serialized form.
    let mut normalized = hosted.clone();
    normalized.job = local.job.clone();
    normalized.labels = local.labels.clone();
    normalized.timeout = local.timeout;
    normalized.fail_fast_family = local.fail_fast_family.clone();
    normalized.description = hosted
        .description
        .strip_suffix(crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_DESCRIPTION)
        .ok_or_else(|| format!("{HOSTED_SCRIPT_UNIT_TESTS_TAG} lost its hosted wall description"))?
        .to_string();
    let one = |step: &Step| {
        dag_to_json(&DagConfig {
            steps: vec![step.clone()],
            ..Default::default()
        })
    };
    if one(&normalized) != one(local) {
        return Err(format!(
            "{HOSTED_SCRIPT_UNIT_TESTS_TAG} differs from {SCRIPT_UNIT_TESTS_TAG} in more than its hosted identity and wall"
        ));
    }
    Ok(())
}

fn assert_rust_script_producer_contract(cfg: &DagConfig) -> Result<(), String> {
    type ProducerContract<'a> = (&'a str, &'a [&'a str], &'a [&'a str], i64, f64);
    let expected: &[ProducerContract<'_>] = &[
        (
            "build.rust_scripts",
            &["full", "hosted-portable", "portable"],
            &["pre.reverie_pin"],
            7200,
            190.0,
        ),
        (
            "build.rust_scripts_on_host",
            &["hosted-privileged"],
            &["pre.reverie_pin_on_host"],
            7200,
            190.0,
        ),
        (
            "build.rust_scripts_in_pinned_root",
            &["full", "portable"],
            &["pre.reverie_pin", "setup.pinned_root_fetch"],
            7200,
            190.0,
        ),
        (
            "quick-super-build.rust_scripts",
            &["quick", "super"],
            &["pre.reverie_pin"],
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS,
            0.0,
        ),
        (
            "quick-super-build.rust_scripts_in_pinned_root",
            &["quick", "super"],
            &["pre.reverie_pin", "setup.pinned_root_fetch"],
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS,
            0.0,
        ),
    ];
    let expected_tags = expected
        .iter()
        .map(|(tag, ..)| (*tag).to_string())
        .collect::<BTreeSet<_>>();
    let actual_producers = cfg
        .steps
        .iter()
        .filter(|step| {
            matches!(
                step.job.as_str(),
                "rust_scripts" | "rust_scripts_on_host" | "rust_scripts_in_pinned_root"
            )
        })
        .collect::<Vec<_>>();
    let actual_tags = actual_producers
        .iter()
        .map(|step| step.tag())
        .collect::<BTreeSet<_>>();
    if actual_producers.len() != expected.len() || actual_tags != expected_tags {
        return Err(format!(
            "rust-script producer identity population changed: expected={} {expected_tags:?}, actual={} {actual_tags:?}",
            expected.len(),
            actual_producers.len(),
        ));
    }

    for (tag, labels, deps, cpu_timeout, est_duration_s) in expected {
        let step = cfg
            .steps
            .iter()
            .find(|step| step.tag() == *tag)
            .ok_or_else(|| format!("committed DAG lost {tag}"))?;
        let execution_command = crate::nextest_build_selections::execution_command(step)?;
        let expected_command = if matches!(
            *tag,
            "build.rust_scripts_in_pinned_root" | "quick-super-build.rust_scripts_in_pinned_root"
        ) {
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_COMMAND
                .replacen(DAGRUN_PREPARE_COMMAND, "", 1)
                .replacen(
                    RUST_SCRIPT_PRODUCER_INVOCATION,
                    RUST_SCRIPT_PRODUCER_RELEASE_ONLY_INVOCATION,
                    1,
                )
        } else {
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_COMMAND.to_string()
        };
        let expected_labels = labels
            .iter()
            .map(|label| (*label).to_string())
            .collect::<Vec<_>>();
        let expected_deps = deps
            .iter()
            .map(|dependency| (*dependency).to_string())
            .collect::<Vec<_>>();
        let has_no_result_ownership =
            step.manifest.is_none() && matches!(step.result_manifests.as_deref(), Some([]));
        if execution_command != expected_command
            || step.labels != expected_labels
            || step.deps != expected_deps
            || !has_no_result_ownership
            || step.timeout != crate::validation_dag_static::RUST_SCRIPT_PRODUCER_WALL_SECONDS
            || step.cpu_timeout != *cpu_timeout
            || step.hint.est_duration_s != *est_duration_s
            || step.hint.rss_baseline_bytes
                != Some(crate::validation_dag_static::RUST_SCRIPT_PRODUCER_RSS_BASELINE_BYTES)
            || step.hint.hard_mem_max_bytes
                != Some(crate::validation_dag_static::RUST_SCRIPT_PRODUCER_HARD_MEM_MAX_BYTES)
            || step.hint.classification != dagrun::model::StepClass::CpuBound
            || step.hint.preferred_inner_jobs
                != Some(crate::validation_dag_static::RUST_SCRIPT_PRODUCER_INNER_JOBS)
            || step.jobs_flag.as_deref() != Some("")
            || step.jobs_env.as_deref() != Some("CARGO_BUILD_JOBS")
            || step.fail_fast_family.as_deref() != Some(*tag)
        {
            return Err(format!(
                "{tag} changed its exact rust-script producer identity or resource contract: {step:?}"
            ));
        }
    }
    Ok(())
}

fn assert_dagrun_preparation_placement(cfg: &DagConfig) -> Result<(), String> {
    let step = |tag: &str| {
        cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("committed DAG lost {tag}"))
    };
    for tag in [
        "build.rust_scripts",
        "quick-super-build.rust_scripts",
        "build.rust_scripts_on_host",
    ] {
        let command = &step(tag)?.cmd;
        let prepare = command.find(DAGRUN_PREPARE_COMMAND);
        let build = command.find("./ci/prepare-rust-scripts.sh");
        if command.matches(DAGRUN_PREPARE_COMMAND).count() != 1
            || command.matches("./ci/prepare-rust-scripts.sh").count() != 1
            || !matches!((prepare, build), (Some(prepare), Some(build)) if prepare < build)
        {
            return Err(format!(
                "{tag} must prepare dagrun exactly once before opening the rust-script Cargo build: {command}"
            ));
        }
    }
    for tag in [
        "build.rust_scripts_in_pinned_root",
        "quick-super-build.rust_scripts_in_pinned_root",
        "setup.manifest_plan",
        "quick-super-setup.manifest_plan",
        "setup.manifest_plan_on_host",
        "setup.manifest_plan_in_pinned_root",
        "quick-super-setup.manifest_plan_in_pinned_root",
    ] {
        let command = &step(tag)?.cmd;
        if command.contains(DAGRUN_PREPARE_COMMAND) {
            return Err(format!(
                "{tag} must not replant host dagrun preparation after the rust-script Cargo build begins: {command}"
            ));
        }
    }
    Ok(())
}

/// Manifest buckets whose `test-harness run` selector omits `--allow-empty`.
///
/// A node for one of these buckets that selects no cells fails with "filters
/// selected no cells" instead of passing having executed nothing. c-programs
/// joined when the backend-parity-c bucket was folded into it
/// (<https://github.com/rrnewton/hermit/issues/3301>): the fold moved 279
/// selected cells (276 portable, 3 privileged) onto its nodes, and a bucket
/// that large must not be able to report green on an empty selection. The
/// generator, the manifest DAG audit in `test-harness validate`, and the
/// validation driver's raw-publisher check all read this one list.
pub const FAIL_CLOSED_MANIFEST_BUCKETS: &[&str] = &["c-programs", "compat"];

/// The selector flags a manifest node for `category` passes after
/// `--lane <lane> --category <category>`.
/// Manifest buckets that contain diagnostic cells. Their nodes run the
/// harness with `--diagnostic-results` and declare dagrun structured-result
/// schema 4, so a diagnostic cell's failure is reported without failing the
/// node; every other bucket writes and declares schema 2, and the harness
/// refuses to run a diagnostic cell without the flag. Empty until a bucket
/// with diagnostic cells exists.
pub const DIAGNOSTIC_MANIFEST_BUCKETS: &[&str] = &["compat"];

/// The harness selection a manifest bucket node `tag` passes after
/// `test-harness run`: its lane, its category, the `--label` of the run type
/// it selects ([`manifest_run_type`]) and the category's
/// [`manifest_selector_flags`]. The generator and validate.rs's raw-census
/// check both read it.
pub fn manifest_bucket_selection(tag: &str, manifest: &DagManifest) -> String {
    let label = manifest_run_type(tag)
        .map(|label| format!(" --label {label}"))
        .unwrap_or_default();
    format!(
        "--lane {} --category {}{label} {}",
        manifest.lane,
        manifest.category,
        manifest_selector_flags(&manifest.category)
    )
}

pub fn manifest_selector_flags(category: &str) -> &'static str {
    match (
        FAIL_CLOSED_MANIFEST_BUCKETS.contains(&category),
        DIAGNOSTIC_MANIFEST_BUCKETS.contains(&category),
    ) {
        (true, true) => "--ci-only --prebuilt --diagnostic-results",
        (true, false) => "--ci-only --prebuilt",
        (false, true) => "--ci-only --allow-empty --prebuilt --diagnostic-results",
        (false, false) => "--ci-only --allow-empty --prebuilt",
    }
}

/// Every node of a [`FAIL_CLOSED_MANIFEST_BUCKETS`] bucket runs its exact
/// selector without `--allow-empty`, and every such bucket still has a node.
fn assert_fail_closed_manifest_selectors(cfg: &DagConfig) -> Result<(), String> {
    let mut covered = BTreeSet::new();
    for step in &cfg.steps {
        let Some(manifest) = step.manifest.as_ref() else {
            continue;
        };
        if !FAIL_CLOSED_MANIFEST_BUCKETS.contains(&manifest.category.as_str()) {
            continue;
        }
        let selector = format!(
            "target/debug/test-harness run {}",
            manifest_bucket_selection(&step.tag(), manifest)
        );
        if step.cmd.contains("--allow-empty") || step.cmd.matches(selector.as_str()).count() != 1 {
            return Err(format!(
                "{} must fail closed on an empty selection: it must run `{selector}` exactly once and never pass --allow-empty",
                step.tag()
            ));
        }
        covered.insert(manifest.category.as_str());
    }
    if let Some(bucket) = FAIL_CLOSED_MANIFEST_BUCKETS
        .iter()
        .find(|bucket| !covered.contains(**bucket))
    {
        return Err(format!("fail-closed manifest bucket {bucket} has no node"));
    }
    Ok(())
}

fn assert_manifest_gate_width_contract(cfg: &DagConfig) -> Result<(), String> {
    let ordinary = cfg
        .steps
        .iter()
        .find(|step| step.tag() == "gate.manifest")
        .ok_or("committed DAG lost gate.manifest")?;
    let local_cpu_seconds = crate::validation_dag_static::MANIFEST_GATE_CPU_SECONDS;
    for (tag, wall_seconds, cpu_seconds) in [
        ("gate.manifest", 900, local_cpu_seconds),
        ("quick-super-gate.manifest", 900, local_cpu_seconds),
        ("gate.manifest_on_host", 180, 600),
    ] {
        let step = cfg
            .steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("committed DAG lost {tag}"))?;
        let expected_audit_jobs = (tag != "gate.manifest_on_host").then_some("1");
        if step.hint.preferred_inner_jobs
            != Some(crate::validation_dag_static::MANIFEST_GATE_INNER_JOBS)
            || step.jobs_env.as_deref() != Some("CARGO_BUILD_JOBS")
            || step.jobs_flag.as_deref() != Some("")
            || step
                .env
                .get("HERMIT_VALIDATE_AUDIT_JOBS")
                .map(String::as_str)
                != expected_audit_jobs
            || step.cmd != ordinary.cmd
            || step.timeout != wall_seconds
            || step.cpu_timeout != cpu_seconds
        {
            return Err(format!(
                "{tag} must retain the exact audit command and {wall_seconds}s wall/{cpu_seconds}s CPU caps while reserving the two-worker width and carrying every smaller admission through CARGO_BUILD_JOBS: {step:?}"
            ));
        }
    }
    Ok(())
}

/// Every tool self-test runs as one leaf node in each profile that runs the
/// ordinary or quick/super manifest gate, after that gate, with its exact
/// command. Nothing may depend on these nodes: they test repository tooling,
/// and a product node waiting on them would put them back on its critical path.
fn assert_tool_self_test_nodes(cfg: &DagConfig) -> Result<(), String> {
    let mut expected = BTreeSet::new();
    for tool in TOOL_SELF_TESTS {
        let command = format!(
            "export PATH=\"$PWD/ci/rust-script-bin:$PATH\"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT=\"$PWD/target/ci/rust-scripts\"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; target/debug/test-harness selftest {}",
            tool.name
        );
        for (tag, labels, gate) in [
            (
                format!("{TOOL_SELF_TEST_GROUP_PREFIX}{}", tool.name),
                &["full", HOSTED_PORTABLE_LABEL, "portable"][..],
                "gate.manifest",
            ),
            (
                quick_super_variant(&format!("{TOOL_SELF_TEST_GROUP_PREFIX}{}", tool.name)),
                &["quick", "super"][..],
                "quick-super-gate.manifest",
            ),
        ] {
            let step = cfg
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .ok_or_else(|| format!("committed DAG lost tool self-test node {tag}"))?;
            if step.cmd != command
                || step.labels != labels
                || step.deps != {
                    let mut deps = [gate, "pre.reverie_pin"];
                    deps.sort_unstable();
                    deps
                }
                || step.timeout <= 0
                || step.cpu_timeout <= 0
            {
                return Err(format!(
                    "{tag} must run exactly `test-harness selftest {}` after {gate} in {labels:?} with positive caps: {step:?}",
                    tool.name
                ));
            }
            expected.insert(tag);
        }
    }
    let actual = cfg
        .steps
        .iter()
        .filter(|step| {
            step.group == TOOL_SELF_TEST_GROUP
                || step.group == quick_super_variant(TOOL_SELF_TEST_GROUP)
        })
        .map(Step::tag)
        .collect::<BTreeSet<_>>();
    if actual != expected {
        return Err(format!(
            "tool self-test nodes {actual:?} differ from TOOL_SELF_TESTS {expected:?}"
        ));
    }
    if let Some((step, dependency)) = cfg.steps.iter().find_map(|step| {
        step.deps
            .iter()
            .find(|dependency| expected.contains(*dependency))
            .map(|dependency| (step.tag(), dependency))
    }) {
        return Err(format!(
            "{step} depends on tool self-test {dependency}; self-tests must stay off every product node's critical path"
        ));
    }
    Ok(())
}

fn critical_path_wall_seconds(cfg: &DagConfig) -> Result<i64, String> {
    let by_tag = cfg
        .steps
        .iter()
        .map(|step| (step.tag(), step))
        .collect::<BTreeMap<_, _>>();
    let mut longest = BTreeMap::<String, i64>::new();
    while longest.len() < by_tag.len() {
        let mut advanced = false;
        for (tag, step) in &by_tag {
            if longest.contains_key(tag) {
                continue;
            }
            if step
                .deps
                .iter()
                .any(|dependency| !by_tag.contains_key(dependency))
            {
                return Err(format!(
                    "{tag} names a dependency outside its selected graph"
                ));
            }
            if step
                .deps
                .iter()
                .any(|dependency| !longest.contains_key(dependency))
            {
                continue;
            }
            let predecessor = step
                .deps
                .iter()
                .filter_map(|dependency| longest.get(dependency))
                .copied()
                .max()
                .unwrap_or(0);
            longest.insert(tag.clone(), predecessor + step.timeout);
            advanced = true;
        }
        if !advanced {
            return Err("selected graph contains a dependency cycle".into());
        }
    }
    longest
        .values()
        .copied()
        .max()
        .ok_or_else(|| "selected graph is empty".to_string())
}

/// Every committed node declares a wall timeout, a CPU budget (its own or the
/// config default) and a memory cap. A node without them would run unboxed
/// while scripts/validate.rs printed "cgroup boxing ACTIVE": a green that
/// verified less than it claimed. Checked here, where the committed graph is
/// made, rather than again at the start of every validation run.
fn assert_declared_caps(cfg: &DagConfig) -> Result<(), String> {
    let undeclared: Vec<String> = cfg
        .steps
        .iter()
        .filter(|step| {
            let memory =
                step.hint.hard_mem_max_bytes.is_some() || step.hint.rss_baseline_bytes.is_some();
            let cpu = step.cpu_timeout > 0 || cfg.default_step_cpu_timeout > 0;
            let wall = step.timeout > 0;
            !(memory && cpu && wall)
        })
        .map(Step::tag)
        .collect();
    if undeclared.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} node(s) lack declared resource caps (timeout, cpu_timeout and a memory hint) \
             and would run unboxed: {}",
            undeclared.len(),
            undeclared.join(", ")
        ))
    }
}

fn assert_m1_allocator_gate(cfg: &DagConfig) -> Result<(), String> {
    let find = |tag: &str| {
        cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("required M1 node missing: {tag}"))
    };
    let producer = find("build.liteinst_allocator_fixtures_in_pinned_root")?;
    let consumer = find("test.liteinst_allocator")?;
    for step in [producer, consumer] {
        if step.labels != ["full", "portable"]
            || !step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ")
        {
            return Err(format!(
                "{} lost required local pinned placement",
                step.tag()
            ));
        }
    }
    if !producer
        .cmd
        .contains("./ci/build-liteinst-allocator-fixtures.rs")
        || producer
            .deps
            .iter()
            .any(|tag| tag == "build.workspace_in_pinned_root")
    {
        return Err("M1 diagnostic producer lost its independent explicit leaf closure".into());
    }
    for required in [
        "build.e2e_artifact_in_pinned_root",
        "build.liteinst_allocator_fixtures_in_pinned_root",
        "pre.reverie_pin",
    ] {
        if !consumer.deps.iter().any(|tag| tag == required) {
            return Err(format!("M1 consumer lost prerequisite {required}"));
        }
    }
    if consumer.env.contains_key("NEXTEST_EXPECTED_EXECUTED") {
        return Err("M1 consumer declares a retired Nextest count pin".into());
    }
    if consumer.integration_test_binaries.as_deref() != Some(&["liteinst_allocator".to_owned()][..])
    {
        return Err("M1 consumer lost its allocator target population".into());
    }
    crate::nextest_build_selections::assert_command_selection(consumer)?;
    let command = crate::nextest_build_selections::execution_command(consumer)?;
    for required in [
        "HERMIT_M1_ALLOCATOR_FIXTURE_BUNDLE",
        "--print-standalone",
        "--test liteinst_allocator -j 1",
    ] {
        if !command.contains(required) {
            return Err(format!("M1 consumer lost {required}"));
        }
    }
    Ok(())
}

fn assert_m2_stack_gate(cfg: &DagConfig) -> Result<(), String> {
    let find = |tag: &str| {
        cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("required M2 node missing: {tag}"))
    };
    let producer = find("build.liteinst_allocator_fixtures_in_pinned_root")?;
    let consumer = find("test.liteinst_stacks")?;
    for step in [producer, consumer] {
        if step.labels != ["full", "portable"]
            || !step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ")
        {
            return Err(format!(
                "{} lost required local pinned placement",
                step.tag()
            ));
        }
    }
    if !producer
        .cmd
        .contains("./ci/build-liteinst-allocator-fixtures.rs")
        || producer
            .deps
            .iter()
            .any(|tag| tag == "build.workspace_in_pinned_root")
    {
        return Err("M2 diagnostic producer lost its independent explicit leaf closure".into());
    }
    for required in [
        "build.e2e_artifact_in_pinned_root",
        "build.liteinst_allocator_fixtures_in_pinned_root",
        "pre.reverie_pin",
    ] {
        if !consumer.deps.iter().any(|tag| tag == required) {
            return Err(format!("M2 consumer lost prerequisite {required}"));
        }
    }
    if consumer.env.contains_key("NEXTEST_EXPECTED_EXECUTED") {
        return Err("stack consumer declares a retired Nextest count pin".into());
    }
    if consumer.integration_test_binaries.as_deref() != Some(&["liteinst_stacks".to_owned()][..]) {
        return Err("stack consumer lost its stacks target population".into());
    }
    crate::nextest_build_selections::assert_command_selection(consumer)?;
    let command = crate::nextest_build_selections::execution_command(consumer)?;
    for required in [
        "HERMIT_M2_STACK_FIXTURE_BUNDLE",
        "HERMIT_COLD_STACK_FIXTURE_BUNDLE",
        "--print-stack-standalone",
        "--test liteinst_stacks",
    ] {
        if !command.contains(required) {
            return Err(format!("M2 consumer lost {required}"));
        }
    }
    // At most five tests at a time, all of them reserved: the width rides
    // NEXTEST_TEST_THREADS from preferred_inner_jobs, so the step's CPU quota
    // follows it, and the command names no width of its own. liteinst
    // approved up to five (2026-10-17); it was one test at a time before.
    let width = consumer.hint.preferred_inner_jobs;
    if !matches!(width, Some(1..=5))
        || consumer.jobs_env.as_deref() != Some("NEXTEST_TEST_THREADS")
        || consumer.jobs_flag.as_deref() != Some("")
        || command.contains("--test liteinst_stacks -j")
        || command.contains("--test-threads")
    {
        return Err(format!(
            "M2 consumer must run at most five tests at a time, reserved through NEXTEST_TEST_THREADS (preferred_inner_jobs {width:?}, jobs_env {:?}, jobs_flag {:?})",
            consumer.jobs_env, consumer.jobs_flag
        ));
    }
    Ok(())
}

fn assert_invariants(cfg: &DagConfig, cells: &Populations) -> Result<(), String> {
    // Backend parity is a scored comparison, not a gate
    // (https://github.com/rrnewton/hermit/issues/3301): the parity post-pass
    // measures it from retained logs, and no plan asks the harness for a
    // ptrace reference run. The harness refuses the flag, and the retained-plan
    // reader refuses a plan that passed it.
    if let Some(step) = cfg
        .steps
        .iter()
        .find(|step| step.cmd.contains("--parity-reference"))
    {
        return Err(format!(
            "{} passes --parity-reference; backend parity no longer decides a validation outcome (https://github.com/rrnewton/hermit/issues/3301)",
            step.tag()
        ));
    }
    assert_m1_allocator_gate(cfg)?;
    assert_m2_stack_gate(cfg)?;
    assert_declared_caps(cfg)?;
    crate::step_limits::assert_cpu_bounded_step_limits(cfg)?;
    assert_structured_result_producers(cfg)?;
    crate::nextest_build_selections::assert_preparation_dependencies(cfg)?;
    crate::nextest_build_selections::assert_producers_build_the_unified_selection(cfg)?;
    assert_dagrun_preparation_placement(cfg)?;
    assert_manifest_gate_width_contract(cfg)?;
    assert_tool_self_test_nodes(cfg)?;
    assert_fail_closed_manifest_selectors(cfg)?;
    assert_rust_script_producer_contract(cfg)?;
    assert_pinned_workspace_split(cfg)?;
    assert_hosted_script_unit_tests(cfg)?;
    assert_buck_e2e_selection(cfg, cells)?;
    // 1606 until test.dbt_parity and test.dbt_parity_on_host were retired
    // (slice S13 of https://github.com/rrnewton/hermit/issues/3301); 1605
    // since check.canonical_adapter_accept was added; +3 for the privileged
    // system-utils nodes; +10 for the five selftest.* nodes and their
    // quick/super variants; +2 for selftest.scorecard_commands and its
    // quick/super variant.
    // 1620 until the one-build change of 2026-09-30 removed eight Hermit
    // producers -- build.workspace, build.e2e_artifact, build.runtime_release
    // and build.liteinst_runtime_release on the host, the pinned-root and
    // hosted copies of the last two, and the unconsumed host copy of
    // privileged-only-build.privileged_tests -- and added
    // build.host_hermit_link, the hosted check.dbt_runtime_abi_on_host and the
    // e9patch lane's e9patchcompatprep.release_resources. 1616 since
    // check.script_unit_tests took the rust-script unit tests out of
    // check.lint_checks. 1240 since the 189 compat.<program> nodes and their
    // 189 hosted twins became e2e.manifest_compat and its hosted twin
    // (2026-10-01).
    // 1052 since the 189 portablecompat.<program> nodes became the one
    // bucket portablecompat.manifest_compat (1240 - 189 + 1).
    // +1 for check.e9patch_corpus when the e9patch corpus
    // left tests/backend-parity (also slice S13); -2 when
    // check.backend_parity_suites and its _on_host twin were retired with
    // tests/backend-parity (also slice S13).
    // 840 since the 212 sabrecompat.<program> probes became the one bucket
    // sabrecompat.manifest_compat (1051 - 212 + 1).
    // 648 since the 193 strictcompat.<program> probes became the one bucket
    // strictcompat.manifest_compat (840 - 193 + 1).
    // 510 since the 139 rrcompat.<program> probes became the one bucket
    // rrcompat.manifest_compat (648 - 139 + 1).
    // 415 since the 100 superstress repetition nodes became one node per
    // probe (510 - 100 + 5).
    // 417 when test.detcore_time and its hosted twin were enrolled (415 + 2).
    // 418 with privileged-test.pmu_detcore_time_cases, which runs the 29
    // tests_time cases that need a PMU (417 + 1;
    // https://github.com/rrnewton/hermit/issues/3663).
    // 436 with the 18 full-buck-e2e nodes: e2e.buck_cells, the 16 bucket
    // import twins and the scorecard twin (418 + 18).
    // 430 since the LiteInst host hybrid was retired
    // (https://github.com/rrnewton/hermit/issues/3520): test.liteinst_strict,
    // test.liteinst_strict_on_host, liteinst.strict, liteinst.hermit_release,
    // liteinst.runtime and super.liteinst_python3_verify_diagnostics (436 - 6).
    // 431 with test.record_replay (430 + 1).
    // 432 since build.workspace_in_pinned_root's Cargo half became
    // build.workspace_compile_in_pinned_root, which does not wait for the
    // rust-script tools (431 + 1).
    // 433 since e2e.buck_stage took the staging out of e2e.buck_cells, so it
    // waits only for the pinned Reverie (432 + 1).
    // 434 with check.script_unit_tests_on_host, the hosted twin of
    // check.script_unit_tests that carries the longer hosted wall (433 + 1).
    // 435 with test.pmu_integration_cases, which runs the 25
    // external_signal_interrupt ptrace cases that need the PMU timer (434 + 1).
    // M1 adds one diagnostic pinned producer and one required local consumer.
    // M2 adds one consumer of the same producer; all 437 prior nodes remain.
    // 436 since the strict-compat-only run type was retired with the
    // compat/strict-<row> tests: strictcompatprep.fixtures and
    // strictcompat.manifest_compat (438 - 2;
    // https://github.com/rrnewton/hermit/issues/4276).
    // 433 since the super run type's four generated compat.<row> nodes became
    // the one static supercompat.manifest_compat (436 - 4 + 1; same issue).
    // One full-profile counted target owns the six inherited-terminal regressions.
    // 436 since the local test.hermit_integration runs as three shards (434 + 2),
    // and 437 with privileged-cpuid.cpu_profile_v3, which runs the x86-64-v3
    // CLI cases on a host that must qualify
    // (https://github.com/rrnewton/hermit/issues/4243).
    // 438 since test.pmu_integration_cases runs as two shards (437 + 1).
    // 441 with the backend isolation matrix: test.isolation_matrix_ptrace_runtime,
    // test.isolation_matrix_dbt_in_guest and privileged-test.isolation_matrix_kvm
    // (438 + 3; https://github.com/rrnewton/hermit/issues/4009).
    // 443 with the syscall conformance check: test.syscall_conformance_ptrace
    // and privileged-test.syscall_conformance_kvm (441 + 2), and 441 again since
    // that check runs in Reverie's own validate and CI instead
    // (reverie-examples/e2e/run.sh).
    // 442 with build.liteinst_runtime_in_pinned_root, the ordinary in-guest
    // Detcore runtime's prebuild ahead of its packaging finalizer; its host
    // original has no hosted label and no local consumer, so it is retired
    // (441 + 1).
    // 443 with sabrecompat.sabre_examples, the archived SaBRe suite's tests
    // outside the per-commit smoke pair, in the SaBRe run type (442 + 1).
    // 446 with the rr bucket (e2e.manifest_rr and its on-host/Buck twins),
    // the first post-split extension nodes (443 + 3).
    // build.reverie_buck (M2 Cut 2/3) is admitted post-split through
    // POST_SPLIT_CORE_NODES, so the admitted population is frozen core + 1.
    let actual_tags = cfg.steps.iter().map(Step::tag).collect::<BTreeSet<_>>();
    let expected_tags = crate::dag_source_ownership::admitted_core_tags();
    if actual_tags != expected_tags || actual_tags.len() != cfg.steps.len() {
        return Err(format!(
            "core source owner tags differ: missing={:?}, extra={:?}",
            expected_tags.difference(&actual_tags).collect::<Vec<_>>(),
            actual_tags.difference(&expected_tags).collect::<Vec<_>>()
        ));
    }
    // manifest_guest is 20 since 2026-11-05 (12 from 2026-10-17, 8 before):
    // e2e.manifest_c_programs and e2e.manifest_compat each reserve 8, so at 12
    // they still ran one after another on the critical path. Replayed on the
    // journals of 19 full Cargo-route validations of 2026-11-04/05, 20 ends
    // the graph a median 80 s of wall earlier; 16 gains only 10 s because the
    // one-slot buckets then wait. See e2e.manifest_c_programs.
    if cfg.default_step_timeout != 600
        || cfg.resource_caps
            != BTreeMap::from([
                ("manifest_guest".into(), 20),
                ("integration_test_binaries.cli".into(), 1),
                ("integration_test_binaries.hermit_modes".into(), 1),
                ("buck_daemon".into(), 1),
            ])
    {
        return Err(format!(
            "top-level validation policy changed: default_step_timeout={} resource_caps={:?}",
            cfg.default_step_timeout, cfg.resource_caps
        ));
    }
    // One buck2 daemon per checkout: a step takes one buck_daemon unit (capped at 1 above)
    // exactly when its command reaches a Buck entry point, so two such steps of a run never
    // share, or kill, the checkout's daemon, its CPU is attributed to one step, and the steps
    // that hold the unit are the ones ci/buck-build-compare.py requires a measurement from.
    if let Some(step) = cfg.steps.iter().find(|step| {
        reaches_buck_entry_point(&step.cmd)
            != (step.hint.resources.get(BUCK_DAEMON_RESOURCE) == Some(&1))
    }) {
        return Err(format!(
            "{} reaches {} Buck entry point but its buck_daemon units are {:?}: a step takes one exactly when it runs buck2",
            step.tag(),
            if reaches_buck_entry_point(&step.cmd) {
                "a"
            } else {
                "no"
            },
            step.hint.resources.get(BUCK_DAEMON_RESOURCE)
        ));
    }
    let step = |tag: &str| {
        cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .ok_or_else(|| format!("committed DAG lost {tag}"))
    };
    // The pinned-root Cargo build moved into its compile node; the prepare
    // node keeps the same width because its CPU-wrapper build and every
    // `cargo nextest list` read CARGO_BUILD_JOBS too.
    for tag in [
        PINNED_WORKSPACE_COMPILE_TAG,
        PINNED_WORKSPACE_PREPARE_TAG,
        "build.workspace_on_host",
    ] {
        let producer = step(tag)?;
        if producer.hint.preferred_inner_jobs != Some(32)
            || producer.jobs_env.as_deref() != Some("CARGO_BUILD_JOBS")
            || producer.jobs_flag.as_deref() != Some("")
        {
            return Err(format!(
                "{tag} must expose CARGO_BUILD_JOBS so a smaller admitted CPU cap can lower its 32-worker preference"
            ));
        }
    }
    for hosted in cfg.steps.iter().filter(|step| {
        step.labels
            .iter()
            .any(|label| label == HOSTED_PORTABLE_LABEL)
            && step.hint.preferred_inner_jobs.unwrap_or(1) > 1
    }) {
        let has_width_channel = hosted
            .jobs_env
            .as_deref()
            .is_some_and(|name| !name.is_empty())
            || hosted
                .jobs_flag
                .as_deref()
                .is_some_and(|flag| !flag.is_empty());
        if !has_width_channel {
            return Err(format!(
                "{} has preferred_inner_jobs={} but no non-empty jobs_env or jobs_flag through which a smaller hosted runner can enforce its admitted width",
                hosted.tag(),
                hosted.hint.preferred_inner_jobs.unwrap()
            ));
        }
    }
    for tag in crate::validation_dag_static::PMU_MEMORY_FAILURE_FAMILY_MEMBERS {
        if step(tag)?.fail_fast_family.as_deref()
            != Some(crate::validation_dag_static::PMU_MEMORY_FAILURE_FAMILY)
        {
            return Err(format!(
                "{tag} lost the shared pre-cutover PMU failure family"
            ));
        }
    }
    let outcome_consumers = step("check.check_outcome_consumers")?;
    if outcome_consumers.cmd != OUTCOME_CONSUMERS_COMMAND {
        return Err(
            "check.check_outcome_consumers must retain its no-result classification wrapper".into(),
        );
    }
    let accept_owners = cfg
        .steps
        .iter()
        .filter(|step| step.cmd.contains("--canonical-adapter-accept-arm-only"))
        .map(Step::tag)
        .collect::<Vec<_>>();
    if accept_owners != [CANONICAL_ADAPTER_ACCEPT_TAG] {
        return Err(format!(
            "the canonical adapter accept arm must be run by exactly {CANONICAL_ADAPTER_ACCEPT_TAG}; found {accept_owners:?}"
        ));
    }
    let accept = step(CANONICAL_ADAPTER_ACCEPT_TAG)?;
    if accept.cmd != CANONICAL_ADAPTER_ACCEPT_COMMAND {
        return Err(format!(
            "{CANONICAL_ADAPTER_ACCEPT_TAG} must run the accept arm directly, not through make, so its exit 75 stays a no_result"
        ));
    }
    if accept.labels != ["full"] {
        return Err(format!(
            "{CANONICAL_ADAPTER_ACCEPT_TAG} needs the dev-hermit parent and must be labelled exactly [\"full\"]; it has {:?}",
            accept.labels
        ));
    }
    let builder = step("privileged-build.privileged_tests")?;
    for (binary, portable, privileged) in [
        ("cli", "test.cli", "privileged-test.cli_kvm"),
        (
            "hermit_modes",
            "test.hermit_modes",
            "privileged-test.pmu_buck_chaos_cases",
        ),
    ] {
        if builder.deps.iter().any(|dependency| dependency == portable) {
            return Err(format!(
                "privileged build must not depend on portable test success: {portable}"
            ));
        }
        let resource = format!("integration_test_binaries.{binary}");
        // The verifying build node holds no token: since the one-build change
        // of 2026-09-30 it only checks the binaries the workspace prepare node
        // made, so nothing it does can disturb a consumer.
        // Since 2026-10-16 privileged-test.cli_kvm (whose cli executable is
        // built with kvm-execution-tests, so is not test.cli's) and
        // privileged-test.pmu_cli_cases hold no cli token either: with no
        // relinking builder, the token only queued them behind test.cli.
        let mut expected = BTreeMap::from([(portable.to_string(), 1)]);
        if binary == "cli" {
            expected.insert("privileged-cpuid.cpu_profile_v3".into(), 1);
        } else {
            expected.insert(privileged.to_string(), 1);
        }
        let actual = cfg
            .steps
            .iter()
            .filter_map(|step| {
                step.hint
                    .resources
                    .get(&resource)
                    .map(|demand| (step.tag(), *demand))
            })
            .collect::<BTreeMap<_, _>>();
        if actual != expected {
            return Err(format!(
                "shared integration resource {resource} demanders changed: expected={expected:?}, actual={actual:?}"
            ));
        }
        if !step(privileged)?
            .deps
            .iter()
            .any(|dependency| dependency == &builder.tag())
        {
            return Err(format!(
                "{privileged} lost its privileged build prerequisite"
            ));
        }
    }
    let focused_image = step("compatprep.hermit_release_in_pinned_root")?;
    crate::dag_source_ownership::assert_producer_resources(
        focused_image,
        "compatprep.hermit_release_in_pinned_root",
    )?;
    if crate::nextest_build_selections::execution_command(focused_image)?
        != r#"scripts/release-path-remap.sh run cargo build --locked --release -p hermit-run --features liteinst && scripts/release-path-remap.sh check "${CARGO_TARGET_DIR:-target}/release/hermit""#
        || focused_image.labels != ["portable-strict-compat-only"]
        || focused_image.deps
            != [
                "build.rust_scripts_in_pinned_root",
                "gate.manifest",
                "setup.pinned_root_fetch",
            ]
        || focused_image.timeout != 420
        || focused_image.cpu_timeout != 2400
        || focused_image.hint.hard_mem_max_bytes != Some(16 * 1024 * 1024 * 1024)
        || focused_image.hint.preferred_inner_jobs != Some(8)
    {
        return Err("portable focused first-party producer changed payload, source prerequisites or measured bounds".into());
    }
    let pinned_manifest_setup = step("setup.manifest_plan_in_pinned_root")?;
    let pinned_manifest_command =
        crate::nextest_build_selections::execution_command(pinned_manifest_setup)?;
    if pinned_manifest_command
        != "export PATH=\"$PWD/ci/rust-script-bin:$PATH\"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT=\"$PWD/target/ci/rust-scripts\"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; cargo build --locked -p hermit-manifest-plan --bins"
    {
        return Err(format!(
            "pinned-root manifest setup can reacquire the shared dagrun cache lock or lost its manifest build: {pinned_manifest_command}"
        ));
    }
    for group in ["portablecompatprep", "rrcompatprep"] {
        let prep = step(&format!("{group}.fixtures"))?;
        // The SaBRe and rr run types take the validation's one build,
        // linked on the host by build.host_hermit_link, instead of a dedicated
        // release build.
        let producer = match group {
            "portablecompatprep" => "compatprep.hermit_release_in_pinned_root",
            "rrcompatprep" => HOST_HERMIT_LINK_TAG,
            _ => "compatprep.hermit_release",
        };
        if !prep.deps.iter().any(|dependency| dependency == producer)
            || prep
                .deps
                .iter()
                .any(|dependency| dependency == "build.runtime_release")
        {
            return Err(format!(
                "{group}.fixtures does not use the dedicated focused release producer"
            ));
        }
    }
    let quick_verify = step("quick.e2e_verify")?;
    if cfg
        .steps
        .iter()
        .any(|step| step.tag() == "quick.build_in_pinned_root")
        || quick_verify.deps
            != [
                "pre.reverie_pin".to_string(),
                "quick-super-build.rust_scripts_in_pinned_root".to_string(),
                "quick-super-gate.manifest".to_string(),
                "quick-super-setup.manifest_plan".to_string(),
                "quick-super-setup.manifest_plan_in_pinned_root".to_string(),
                "quick.build".to_string(),
                "setup.pinned_root_fetch".to_string(),
            ]
    {
        return Err(format!(
            "quick selection changed its single workspace-build topology: deps={:?}",
            quick_verify.deps
        ));
    }
    let canonical = dag_to_json(cfg);
    let reparsed = dag_from_json(&canonical)
        .map_err(|error| format!("generated DAG fails strict reload: {error}"))?;
    if dag_to_json(&reparsed) != canonical {
        return Err("generated DAG is not byte-stable across a strict reload".into());
    }
    let fetch = cfg
        .steps
        .iter()
        .find(|step| step.tag() == PINNED_ROOT_FETCH_TAG)
        .ok_or("committed DAG lost setup.pinned_root_fetch")?;
    if fetch.deps != ["pre.reverie_pin".to_string()] {
        return Err(format!(
            "setup.pinned_root_fetch must depend exactly on pre.reverie_pin before networked input is fetched; got {:?}",
            fetch.deps
        ));
    }
    let pin = cfg
        .steps
        .iter()
        .find(|step| step.tag() == "pre.reverie_pin")
        .ok_or("committed DAG lost pre.reverie_pin")?;
    if pin.cmd != PIN_GATE_COMMAND {
        return Err(format!(
            "pre.reverie_pin must use the portable proxy-when-present command; got {:?}",
            pin.cmd
        ));
    }
    let quick_verify = cfg
        .steps
        .iter()
        .find(|step| step.tag() == "quick.e2e_verify")
        .ok_or("committed DAG lost quick.e2e_verify")?;
    if !quick_verify
        .cmd
        .ends_with(&format!("{}'", quick_verify_command()))
    {
        return Err(format!(
            "quick.e2e_verify must run exactly `{}`; got {:?}",
            quick_verify_command(),
            quick_verify.cmd
        ));
    }
    let missing_rust_script_dep = cfg
        .steps
        .iter()
        .filter(|step| {
            is_manifest_run(step)
                && !is_hosted_variant(step)
                && !step.deps.iter().any(|dependency| {
                    let quick_super = step
                        .labels
                        .iter()
                        .any(|label| label == "quick" || label == "super");
                    dependency
                        == match (
                            HOST_MANIFEST_RUNS.contains(&step.tag().as_str())
                                || is_buck_import_twin(step),
                            quick_super,
                        ) {
                            // A host-run bucket reads the host's prepared
                            // scripts: the quick/super variant for the super
                            // run type's supercompat.manifest_compat.
                            (true, true) => "quick-super-build.rust_scripts",
                            (true, false) => "build.rust_scripts",
                            (false, true) => "quick-super-build.rust_scripts_in_pinned_root",
                            (false, false) => "build.rust_scripts_in_pinned_root",
                        }
                })
        })
        .map(Step::tag)
        .collect::<Vec<_>>();
    // The corpus-only bucket runs the release Hermit its own lane builds in the
    // pinned root, which writes under ignored/hermetic/split/target; a host
    // target/ path would run whatever stale binary the checkout holds.
    if let Some(step) = cfg
        .steps
        .iter()
        .find(|step| step.tag() == PORTABLE_FOCUSED_COMPAT_TAG)
    {
        if step.env.get("HERMIT_BIN").map(String::as_str) != Some(PORTABLE_FOCUSED_HERMIT_BIN)
            || !step
                .deps
                .iter()
                .any(|dep| dep == "portablecompatprep.fixtures")
        {
            return Err(format!(
                "portablecompat.manifest_compat must run HERMIT_BIN={PORTABLE_FOCUSED_HERMIT_BIN}, the pinned-root release build, after portablecompatprep.fixtures"
            ));
        }
        // Its owned results omit the backends that build cannot run, so its
        // selector must omit the same ones, exactly once.
        if !carries_exclusion_once(
            &step.cmd,
            PORTABLE_FOCUSED_EXCLUDED_BACKENDS,
            manifest_selector_flags("compat"),
            " ",
        ) {
            return Err(format!(
                "portablecompat.manifest_compat must carry `{}` exactly once, directly after its selector",
                exclusion_flags(PORTABLE_FOCUSED_EXCLUDED_BACKENDS).trim_start()
            ));
        }
    }
    if !missing_rust_script_dep.is_empty() {
        return Err(format!(
            "local manifest nodes lost their direct rust-script producer dependency: {}",
            missing_rust_script_dep.join(", ")
        ));
    }
    // A bucket node that selects a run type by label carries exactly that
    // run type's DAG label (plus the pressure re-tier marker when the
    // node is pressure-tier) and passes exactly that `--label`; every
    // other bucket node selects the default run type and passes none.
    for step in cfg.steps.iter().filter(|step| step.manifest.is_some()) {
        let tag = step.tag();
        match crate::validation_dag_static::manifest_run_type(&tag) {
            Some(label) => {
                let manifest = step.manifest.as_ref().expect("filtered on manifest");
                let flag = format!(" --category {} --label {label} ", manifest.category);
                let tiered = [PRESSURE_LABEL.to_string(), label.to_string()];
                if (step.labels != [label] && step.labels != tiered) || !step.cmd.contains(&flag) {
                    return Err(format!(
                        "{tag} selects run type {label}: it must carry only that DAG label and pass `{}`",
                        flag.trim()
                    ));
                }
            }
            None if step.cmd.contains(" --label ") => {
                return Err(format!(
                    "{tag} passes --label without declaring the run type it selects"
                ));
            }
            None => {}
        }
    }
    for profile in PROFILES {
        let old_direct = crate::dag_source_ownership::source_profile(profile.label, false, false)?;
        let old_selected = crate::dag_source_ownership::source_profile(profile.label, false, true)?;
        if old_direct.len() != profile.direct_steps || old_selected.len() != profile.selected_steps
        {
            return Err(format!(
                "retained source lineage for {} changed",
                profile.label
            ));
        }
        let source_direct = crate::dag_source_ownership::admitted_profile(profile.label, false)?;
        let source_selected = crate::dag_source_ownership::admitted_profile(profile.label, true)?;
        let direct = cfg
            .steps
            .iter()
            .filter(|step| step.labels.iter().any(|label| label == profile.label))
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        if direct != source_direct {
            return Err(format!(
                "{} core direct source owners changed: expected={source_direct:?}, actual={direct:?}",
                profile.label
            ));
        }
        if source_direct.is_empty() {
            if !source_selected.is_empty() {
                return Err(format!("{} has an unprovided core closure", profile.label));
            }
            // The original full lineage was asserted above. This run type is
            // required by its actual external catalog, never run as core or
            // represented by an empty successful core verification.
            continue;
        }
        let selected = select_steps_by_labels(cfg, &[profile.label.to_string()])
            .map_err(|error| format!("{} label selection failed: {error}", profile.label))?;
        let selected_tags = selected
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        // Early-publisher transfer: in the frozen source graph the E2E
        // publisher depends on the prepare node, but generation reverses
        // that edge (the publisher releases on the compile node's signal;
        // prepare gates its snapshot). A profile whose every frozen path
        // to the prepare node runs through the publisher, and which no
        // prepared-selection consumer pulls back in with a direct prepare
        // dependency, therefore no longer closes over the prepare node.
        let mut source_selected = source_selected;
        if source_selected.contains(PINNED_E2E_ARTIFACT_TAG)
            && source_selected.contains(PINNED_WORKSPACE_PREPARE_TAG)
            && !source_direct.contains(PINNED_WORKSPACE_PREPARE_TAG)
            && !crate::dag_source_ownership::source_profile_avoiding(
                profile.label,
                true,
                PINNED_E2E_ARTIFACT_TAG,
            )?
            .contains(PINNED_WORKSPACE_PREPARE_TAG)
            && !selected.steps.iter().any(|step| {
                step.env
                    .contains_key(crate::nextest_binaries::SELECTION_ENV)
                    && step
                        .deps
                        .iter()
                        .any(|dependency| dependency == PINNED_WORKSPACE_PREPARE_TAG)
            })
        {
            source_selected.remove(PINNED_WORKSPACE_PREPARE_TAG);
        }
        if selected_tags != source_selected || selected_tags.len() != selected.steps.len() {
            return Err(format!(
                "{} core dependency-closed source owners changed: expected={source_selected:?}, actual={selected_tags:?}",
                profile.label
            ));
        }
        let expected_results = cells.for_label(profile.label);
        let owners = ResultOwnerIndex::new(&selected.steps);
        for result in &expected_results {
            owners
                .owner(result)
                .map_err(|error| format!("{} result ownership failed: {error}", profile.label))?;
        }
        let expected_result_ids = expected_results
            .into_iter()
            .map(result_identity)
            .collect::<BTreeSet<_>>();
        let actual_result_ids = selected
            .steps
            .iter()
            .flat_map(result_selectors)
            .map(result_identity)
            .collect::<BTreeSet<_>>();
        if actual_result_ids != expected_result_ids {
            return Err(format!(
                "{} selected result population changed: expected={} actual={} missing={:?} extra={:?}",
                profile.label,
                expected_result_ids.len(),
                actual_result_ids.len(),
                expected_result_ids
                    .difference(&actual_result_ids)
                    .collect::<Vec<_>>(),
                actual_result_ids
                    .difference(&expected_result_ids)
                    .collect::<Vec<_>>()
            ));
        }
        // The single quick build consumes Nextest from the pinned image, and
        // the width-8 rust-script producer has a 1200-second wall boundary
        // with the measured quick/super 1200-second CPU budget. 9600 = 9180
        // plus the 120 seconds setup.manifest_plan's wall cap grew (180 to 300)
        // in https://github.com/rrnewton/hermit/issues/3381, plus the 300
        // seconds the rust-script producer's wall bound grew (900 to 1200) to
        // keep 1.5 times its largest observed wall. 7200 = 9600 minus the 2400
        // seconds quick.build's wall bound fell (3600 to 1200) to leave a
        // preparation reserve (https://github.com/rrnewton/hermit/issues/3906).
        // 6900 = 7200 minus setup.manifest_plan's 300-second wall, which since
        // 2026-10-16 runs beside the 1200-second rust-script producer instead
        // of after it. 8500 since the cell wall derivation (max(declared,
        // min(8x CPU, 600))) raised quick.e2e_verify's wall bound from 1800
        // to 3390 so two attempts of the largest resolved cell wall plus
        // grace fit inside it (require_manifest_selection_headroom).
        if profile.label == "quick" && critical_path_wall_seconds(&selected)? != 8490 {
            return Err(format!(
                "quick selected critical path differs from 8490 seconds with image-owned Nextest, the measured rust-script wall bound, setup.manifest_plan beside it and the 1200-second quick.build wall: {}",
                critical_path_wall_seconds(&selected)?
            ));
        }
        // 4920 = 4500 plus the 120 seconds setup.manifest_plan's wall cap grew
        // (180 to 300) in https://github.com/rrnewton/hermit/issues/3381, plus
        // the 300 seconds the rust-script producer's wall bound grew (900 to
        // 1200). 4740 since 2026-10-16, when setup.manifest_plan's 300 seconds
        // left the path by running beside the rust-script producer. The longest
        // path is then the pinned-root one, 180 seconds shorter: pre.submodules,
        // pre.reverie_pin, setup.pinned_root_fetch (600),
        // build.rust_scripts_in_pinned_root (1200),
        // setup.manifest_plan_in_pinned_root (300),
        // privileged-build.manifest_guests_in_pinned_root (120), then
        // privileged-only-e2e.manifest_applications and its scorecard. 5160
        // since 2026-11-02, when the step-limit recalibration (step_limits.rs)
        // gave setup.manifest_plan, whose bounds its pinned-root twin copies,
        // a 600-second wall (300 before; 210 s measured, 2100 CPU-seconds) and
        // privileged-build.manifest_guests a 240-second one (120 before: 8
        // times its 30-CPU-second floor; 21.6 s measured); the path's nodes are
        // unchanged.
        // 6410 since the cell wall derivation raised
        // privileged-only-e2e.manifest_applications' wall bound from 600 to
        // 1850 for the same retry-window reason as quick above.
        if profile.label == "privileged" && critical_path_wall_seconds(&selected)? != 6410 {
            return Err(format!(
                "local privileged selected critical path differs from 6410 seconds with the measured rust-script wall bound and setup.manifest_plan beside it: {}",
                critical_path_wall_seconds(&selected)?
            ));
        }
        if profile.label == HOSTED_PRIVILEGED_LABEL {
            let expected = [
                "build.rust_scripts_on_host",
                "gate.manifest_on_host",
                "pre.reverie_pin_on_host",
                "privileged-build.manifest_guests_on_host",
                "privileged-only-build.privileged_tests_on_host",
                "privileged-only-cpuid.faulting_on_host",
                "privileged-only-e2e.manifest_applications_on_host",
                "privileged-only-e2e.manifest_c_programs_on_host",
                "privileged-only-e2e.manifest_system_utils_on_host",
                "privileged-only-pmu.preemption_on_host",
                "privileged-only-test.cli_kvm_on_host",
                "privileged-only-test.pmu_buck_chaos_cases_on_host",
                "setup.manifest_plan_on_host",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
            let actual = selected
                .steps
                .iter()
                .map(Step::tag)
                .collect::<BTreeSet<_>>();
            if actual != expected {
                return Err(format!(
                    "hosted privileged node population changed: expected={expected:?} actual={actual:?}"
                ));
            }
            let expected_cpu = [
                ("pre.reverie_pin_on_host", 300),
                ("build.rust_scripts_on_host", 7200),
                ("setup.manifest_plan_on_host", 7200),
                ("gate.manifest_on_host", 600),
                ("privileged-only-build.privileged_tests_on_host", 7200),
                ("privileged-only-cpuid.faulting_on_host", 7200),
                ("privileged-only-pmu.preemption_on_host", 7200),
                ("privileged-only-test.pmu_buck_chaos_cases_on_host", 7200),
                ("privileged-build.manifest_guests_on_host", 7200),
                ("privileged-only-e2e.manifest_applications_on_host", 7200),
                ("privileged-only-e2e.manifest_c_programs_on_host", 7200),
                ("privileged-only-e2e.manifest_system_utils_on_host", 7200),
                ("privileged-only-test.cli_kvm_on_host", 7200),
            ]
            .into_iter()
            .map(|(tag, cpu)| (tag.to_string(), cpu))
            .collect::<BTreeMap<_, _>>();
            let actual_cpu = selected
                .steps
                .iter()
                .map(|step| (step.tag(), step.cpu_timeout))
                .collect::<BTreeMap<_, _>>();
            if actual_cpu != expected_cpu {
                return Err(format!(
                    "hosted privileged CPU budgets changed: expected={expected_cpu:?} actual={actual_cpu:?}; every hosted step must retain an explicit measured/current budget rather than dagrun's stale 10-second fallback"
                ));
            }
            if selected
                .steps
                .iter()
                .any(|step| !step.hint.resources.is_empty())
            {
                return Err("hosted privileged graph gained an unmeasured resource demand".into());
            }
            // 2400 = 2100 plus the 300 seconds the rust-script producer's
            // wall bound grew (900 to 1200). 3650 since the cell wall
            // derivation raised
            // privileged-only-e2e.manifest_applications_on_host's wall bound
            // from 600 to 1850 for the cell retry window.
            let critical = critical_path_wall_seconds(&selected)?;
            if critical != 3650 {
                return Err(format!(
                    "hosted privileged critical path differs from 3650 seconds with the measured rust-script wall bound: {critical}"
                ));
            }
        }
        // Only supercompat.manifest_compat, which runs the heavy compat rows'
        // super-labelled cells, owns manifest result rows in the super run type
        // (https://github.com/rrnewton/hermit/issues/4276).
        if profile.label == "super"
            && selected.steps.iter().any(|step| {
                !step.effective_result_manifests().is_empty()
                    && step.tag() != "supercompat.manifest_compat"
            })
        {
            return Err("super selection unexpectedly owns manifest result rows".into());
        }
        if profile.label == HOSTED_PORTABLE_LABEL {
            let pinned = selected
                .steps
                .iter()
                .filter(|step| {
                    step.tag() == PINNED_ROOT_FETCH_TAG
                        || step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
                        || step.cmd.contains("run-in-pinned-root.sh")
                })
                .map(Step::tag)
                .collect::<Vec<_>>();
            if !pinned.is_empty() {
                return Err(format!(
                    "{HOSTED_PORTABLE_LABEL} selection contains local pinned-root step(s): {}",
                    pinned.join(", ")
                ));
            }
            // The owned results above omit the excluded backends, so each
            // command that produces or verifies them must omit the same ones,
            // exactly once: `test-harness` refuses a repeated exclusion.
            let exclusion = hosted_portable_exclusion_flags();
            let unfiltered = selected
                .steps
                .iter()
                .filter(|step| {
                    if let Some(manifest) = &step.manifest {
                        // The exclusion follows the bucket's whole selector.
                        !carries_hosted_exclusion_once(
                            &step.cmd,
                            manifest_selector_flags(&manifest.category),
                            " ",
                        )
                    } else if step.tag() == "scorecard.compatibility_on_host" {
                        !carries_hosted_exclusion_once(&step.cmd, "--lanes portable", "")
                    } else {
                        false
                    }
                })
                .map(Step::tag)
                .collect::<Vec<_>>();
            if !unfiltered.is_empty() {
                return Err(format!(
                    "{HOSTED_PORTABLE_LABEL} step(s) do not carry the backend exclusion `{}` exactly once: {}",
                    exclusion.trim(),
                    unfiltered.join(", ")
                ));
            }
            let expected_resources = HOSTED_RESOURCE_TUPLES
                .iter()
                .filter(|(tag, _, _, _)| crate::dag_source_ownership::is_admitted_core(tag))
                .map(|(tag, resource, demand, capacity)| {
                    ((*tag).into(), (*resource).into(), *demand, *capacity)
                })
                .collect::<Vec<(String, String, i64, i64)>>();
            let actual_resources = hosted_resource_tuples(cfg)?;
            if actual_resources != expected_resources {
                return Err(format!(
                    "{HOSTED_PORTABLE_LABEL} effective resource tuples changed: expected={expected_resources:?}, actual={actual_resources:?}"
                ));
            }
            let rust_scripts = selected
                .steps
                .iter()
                .find(|step| step.tag() == "build.rust_scripts")
                .ok_or_else(|| format!("{HOSTED_PORTABLE_LABEL} lost build.rust_scripts"))?;
            if rust_scripts.cpu_timeout != 7200 {
                return Err(format!(
                    "{HOSTED_PORTABLE_LABEL} build.rust_scripts CPU budget is {}, expected the pre-cutover effective 7200 seconds",
                    rust_scripts.cpu_timeout
                ));
            }
        }
    }
    for profile in ["quick", "super", "portable", "full", HOSTED_PORTABLE_LABEL] {
        let selected = select_steps_by_labels(cfg, &[profile.into()])?;
        let quick_super = matches!(profile, "quick" | "super");
        let producers = selected
            .steps
            .iter()
            .filter(|step| step.job == "rust_scripts" || step.job == "rust_scripts_in_pinned_root")
            .collect::<Vec<_>>();
        let expected_count = if profile == HOSTED_PORTABLE_LABEL {
            1
        } else {
            2
        };
        let expected_cpu = if quick_super {
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS
        } else {
            7200
        };
        if producers.len() != expected_count
            || producers.iter().any(|step| {
                step.cpu_timeout != expected_cpu
                    || step.group.starts_with("quick-super-") != quick_super
            })
        {
            return Err(format!(
                "{profile} Rust-script producers must retain {expected_count} distinct producers with CPU budget {expected_cpu}: {:?}",
                producers
                    .iter()
                    .map(|step| (step.tag(), step.cpu_timeout))
                    .collect::<Vec<_>>()
            ));
        }
    }
    let known_results = cells.all().map(result_identity).collect::<BTreeSet<_>>();
    for step in &cfg.steps {
        if step.result_manifests.is_none() {
            return Err(format!("{} omits explicit result ownership", step.tag()));
        }
        if step.timeout <= 0 || step.cpu_timeout <= 0 {
            return Err(format!("{} omits an explicit wall/CPU budget", step.tag()));
        }
        for result in step.effective_result_manifests().iter() {
            let identity = result_identity(result);
            if !known_results.contains(&identity) {
                return Err(format!("{} owns unknown result {identity}", step.tag()));
            }
        }
        for forbidden in ["dagrun run", "scripts/validate.rs", "pressure-test.rs"] {
            if step.cmd.contains(forbidden) {
                return Err(format!(
                    "{} contains forbidden nested scheduler boundary {forbidden:?}",
                    step.tag()
                ));
            }
        }
    }
    Ok(())
}

/// Dispatch priority for cheap static checks: among READY steps they
/// start first, so a static red surfaces in seconds (owner 5756:
/// priorities are planner hints, never dependency edges).
pub const CHECK_PRIORITY: i64 = 100;
/// Dispatch priority for build/setup producers that test steps wait on
/// through real dependencies: ahead of ordinary work, behind checks.
pub const PRODUCER_PRIORITY: i64 = 50;
const _: () = assert!(CHECK_PRIORITY > PRODUCER_PRIORITY && PRODUCER_PRIORITY > 0);

/// The dispatch priority a generated step carries, by group. Everything
/// not named keeps dagrun's default 0 (today's order).
pub fn step_priority(step: &Step) -> i64 {
    match step.group.as_str() {
        "check" | "lint" => CHECK_PRIORITY,
        "build"
        | "privileged-build"
        | "privileged-only-build"
        | "quick-super-build"
        | "setup"
        | "quick-super-setup"
        | "pre"
        | "compatprep"
        | "portablecompatprep"
        | "rrcompatprep"
        | "super-compatprep" => PRODUCER_PRIORITY,
        _ => 0,
    }
}

/// Stamp every generated step with its [`step_priority`]. Priorities
/// only order dispatch among ready steps; this adds, removes, and
/// reorders no dependency.
pub fn apply_step_priorities(cfg: &mut DagConfig) {
    for step in &mut cfg.steps {
        step.priority = step_priority(step);
    }
}

pub fn generate(root: &Path) -> Result<DagConfig, String> {
    let static_source = crate::validation_dag_static::config();
    let scratch = Scratch::create()?;
    let mut generated = generated_plan(root, &scratch.0)?;
    for step in &mut generated.steps {
        normalize_step(step, root, &scratch.0.join("run-state"))?;
    }
    let cells = expected_cells(root)?;
    let mut refreshed = refresh_generated_partitions(static_source, generated)?;
    // The authored steps whose typed commands read the graph (the unified
    // workspace build) get them now, before any pass reads or derives from them.
    crate::recorded_compiles::render_authored_steps(&mut refreshed)?;
    crate::dag_source_ownership::transfer_diagnostic_dependencies(&mut refreshed)?;
    materialize_hosted_portable_selection(&mut refreshed);
    materialize_hosted_test_variants(&mut refreshed)?;
    materialize_shards(&mut refreshed)?;
    materialize_hosted_script_unit_tests(&mut refreshed)?;
    materialize_buck_e2e(&mut refreshed)?;
    materialize_pinned_root(&mut refreshed)?;
    materialize_cohort_producers(&mut refreshed)?;
    materialize_focused_preflight(&mut refreshed)?;
    materialize_quick_super_budgets(&mut refreshed);
    materialize_pressure_labels(&mut refreshed)?;
    materialize_runtime_policy(&mut refreshed);
    materialize_regular_calibration_launch(&mut refreshed)?;
    crate::dag_source_ownership::select_core(&mut refreshed)?;
    apply_step_priorities(&mut refreshed);
    attach_result_ownership(&mut refreshed, &cells);
    assert_invariants(&refreshed, &cells)?;
    // Last, once every command is formatted: record each compiling step's
    // Cargo compilations for typed consumers (the internal pinned compile
    // gate), and prove every one is recorded.
    crate::nextest_build_selections::record_producer_builds(&mut refreshed)?;
    crate::nextest_build_selections::assert_producer_build_records(&refreshed)?;
    for step in &refreshed.steps {
        for cell in step.effective_result_manifests().iter() {
            if matches!(cell.backend.as_deref(), Some("dbt" | "sabre")) {
                return Err(format!(
                    "core node {} retained an external result",
                    step.tag()
                ));
            }
        }
    }
    Ok(refreshed)
}

pub fn canonical_text(cfg: &DagConfig) -> String {
    format!("{}\n", dag_to_json(cfg))
}

pub fn require_fresh(committed: &str, generated: &str) -> Result<(), String> {
    if committed == generated {
        return Ok(());
    }
    let first = committed
        .lines()
        .zip(generated.lines())
        .position(|(left, right)| left != right)
        .map(|line| line + 1)
        .unwrap_or_else(|| committed.lines().count().min(generated.lines().count()) + 1);
    Err(format!(
        "{OUTPUT} is stale (first differing line {first}); regenerate with: \
         cargo run -p hermit-manifest-plan --bin generate-validation-dag -- --write \
         (adding --root DIR where Hermit is not its own Git checkout)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bash -c cmd` with SIGTERM, SIGINT and SIGHUP at their default
    /// dispositions. Bash cannot trap a signal that was ignored when it
    /// started, and a test process started under `nohup`, or with `&` from a
    /// non-interactive shell, hands SIGHUP or SIGINT down ignored. The recorder
    /// tests deliver those signals, so their shells start without that
    /// inheritance, as a dagrun node's shell does when dagrun's own signals
    /// are at their defaults.
    fn bash_with_default_signals(cmd: &str) -> Command {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new("bash");
        command.arg("-c").arg(cmd);
        // SAFETY: between fork and exec this calls only signal(2), which is
        // async-signal-safe, and allocates nothing.
        unsafe {
            command.pre_exec(|| {
                for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        command
    }

    /// Run `cmd` under `bash -c` in its own process group, wait for it to
    /// create `started`, then send `signal` to the group, as dagrun's reap
    /// does to a node it kills; return the node's exit code. A node still
    /// running 30 s later is SIGKILLed and fails the test, so a recorder that
    /// ignored the signal cannot hang it.
    fn signal_group_once_started(
        cmd: &str,
        envs: &[(&str, &std::ffi::OsStr)],
        cwd: &std::path::Path,
        started: &std::path::Path,
        signal: i32,
    ) -> Option<i32> {
        use std::os::unix::process::CommandExt;
        let _ = std::fs::remove_file(started);
        let mut child = bash_with_default_signals(cmd)
            .envs(envs.iter().copied())
            .current_dir(cwd)
            .process_group(0)
            .spawn()
            .expect("run bash");
        let group = -i32::try_from(child.id()).expect("a pid fits in i32");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !started.exists() {
            if std::time::Instant::now() >= deadline {
                // SAFETY: kill(2) on our own child's process group.
                unsafe { libc::kill(group, libc::SIGKILL) };
                let _ = child.wait();
                panic!("{cmd} never created {}", started.display());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // SAFETY: kill(2) on our own child's process group.
        assert_eq!(
            unsafe { libc::kill(group, signal) },
            0,
            "kill({group}, {signal})"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().expect("wait for bash") {
                return status.code();
            }
            if std::time::Instant::now() >= deadline {
                // SAFETY: kill(2) on our own child's process group.
                unsafe { libc::kill(group, libc::SIGKILL) };
                let _ = child.wait();
                panic!("signal {signal} did not end {cmd} within 30 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The three pinned-root steps the native-exec cohort adds: its compile
    /// and prepare producers and its counted consumer. They belong in the
    /// pinned-root forwarding inventories below because all three execute
    /// only inside the pinned root.
    const PINNED_NATIVE_EXEC_TAGS: [&str; 3] = [
        PINNED_NATIVE_EXEC_COMPILE_TAG,
        PINNED_NATIVE_EXEC_PREPARE_TAG,
        "test.hermit_native_exec",
    ];

    /// The three pinned-root steps the exec-stop-launcher cohort adds: its
    /// compile and prepare producers and its counted consumer.
    const PINNED_EXEC_STOP_LAUNCHER_TAGS: [&str; 3] = [
        PINNED_EXEC_STOP_LAUNCHER_COMPILE_TAG,
        PINNED_EXEC_STOP_LAUNCHER_PREPARE_TAG,
        "test.hermit_exec_stop_launcher",
    ];

    /// The pinned-root step the privileged autofs cases add: their counted
    /// node proves its host conditions, then runs inside the pinned root.
    const PINNED_AUTOFS_TAGS: [&str; 2] = [
        "privileged-test.autofs_cases",
        "privileged-test.autofs_bind_cases",
    ];

    /// The pinned-root step the dedicated pty slave completion node adds.
    const PINNED_PTY_BLOCKING_READ_TAGS: [&str; 1] = ["test.pty_blocking_read"];

    /// The three pinned-root steps the skid-refusal cohort adds.
    const PINNED_SKID_REFUSAL_TAGS: [&str; 3] = [
        PINNED_SKID_REFUSAL_COMPILE_TAG,
        PINNED_SKID_REFUSAL_PREPARE_TAG,
        "test.skid_refusal_ranking",
    ];

    fn expected_pinned_len(pinned: &[&Step]) -> usize {
        for tag in PINNED_NATIVE_EXEC_TAGS
            .iter()
            .chain(&PINNED_EXEC_STOP_LAUNCHER_TAGS)
            .chain(&PINNED_AUTOFS_TAGS)
            .chain(&PINNED_PTY_BLOCKING_READ_TAGS)
            .chain(&PINNED_SKID_REFUSAL_TAGS)
        {
            assert!(
                pinned.iter().any(|step| step.tag() == *tag),
                "cohort pinned step {tag} missing from pinned-root inventory"
            );
        }
        // Main's pinned-root inventory was 87 through the 5286 census
        // landing; the named cohort steps above are the only delta.
        87 + PINNED_NATIVE_EXEC_TAGS.len()
            + PINNED_EXEC_STOP_LAUNCHER_TAGS.len()
            + PINNED_AUTOFS_TAGS.len()
            + PINNED_PTY_BLOCKING_READ_TAGS.len()
            + PINNED_SKID_REFUSAL_TAGS.len()
    }

    /// The `pre` nodes that no manifest gate waits for, directly or through
    /// another node: the preflight checks [`materialize_focused_preflight`]
    /// leaves off the gate.
    fn gate_exempt_preflight(cfg: &DagConfig) -> BTreeSet<String> {
        let ahead_of_a_gate = [
            "gate.manifest",
            "gate.manifest_on_host",
            "quick-super-gate.manifest",
        ]
        .into_iter()
        .flat_map(|gate| {
            dagrun::select_steps_by_tags(cfg, &[gate.to_string()], false)
                .unwrap_or_else(|error| panic!("{gate}: {error}"))
                .steps
        })
        .map(|step| step.tag())
        .collect::<BTreeSet<_>>();
        cfg.steps
            .iter()
            .filter(|step| step.group == "pre" && !ahead_of_a_gate.contains(&step.tag()))
            .map(Step::tag)
            .collect()
    }

    /// The generator gives a `pre` node no manifest gate, and nothing then
    /// orders it after one. Today that is only the Cargo.lock freshness gate,
    /// which waits for the submodules and the Reverie pin alone. A new `pre`
    /// node that no gate waits for is reviewed here rather than exempted
    /// silently.
    #[test]
    fn the_cargo_lock_gate_is_the_only_preflight_check_ahead_of_no_manifest_gate() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_eq!(
            gate_exempt_preflight(&committed),
            BTreeSet::from(["pre.cargo_lock".to_string()])
        );
        let lock_gate = committed
            .steps
            .iter()
            .find(|step| step.tag() == "pre.cargo_lock")
            .unwrap();
        assert_eq!(lock_gate.deps, ["pre.reverie_pin", "pre.submodules"]);

        // A planted `pre` node that no gate waits for changes the set.
        let mut planted = committed.clone();
        let mut probe = lock_gate.clone();
        probe.job = "planted_probe".into();
        planted.steps.push(probe);
        assert_eq!(
            gate_exempt_preflight(&planted),
            BTreeSet::from([
                "pre.cargo_lock".to_string(),
                "pre.planted_probe".to_string()
            ])
        );
    }

    #[test]
    fn pin_gate_uses_proxy_only_when_the_runner_provides_it() {
        let scratch = Scratch::create().unwrap();
        let root = scratch.0.join("pin checkout with 'quotes'");
        let bin = root.join("ci/rust-script-bin");
        fs::create_dir_all(&bin).unwrap();
        let checker = root.join("ci/run-reverie-pin-check.sh");
        crate::exec_safe_fs::write_executable(
            &checker,
            "#!/bin/bash\nprintf 'checker\\0' >>\"$CAPTURE\"\nprintf '%s\\0' \"$@\" >>\"$CAPTURE\"\nexit \"$CHECKER_STATUS\"\n",
            0o755,
        )
        .unwrap();
        let capture = root.join("capture");
        let floor = "0123456789abcdef0123456789abcdef01234567";
        for proxied in [false, true] {
            if proxied {
                let proxy = bin.join("with-proxy");
                crate::exec_safe_fs::write_executable(&proxy, "#!/bin/bash\nprintf 'proxy\\0' >>\"$CAPTURE\"\nprintf '%s\\0' \"$@\" >>\"$CAPTURE\"\nexec \"$@\"\n", 0o755).unwrap();
            }
            for tag in ["pre.reverie_pin", "pre.reverie_pin_on_host"] {
                for admitted_floor in [None, Some(floor)] {
                    let command = admitted_pin_command(tag, admitted_floor).unwrap().unwrap();
                    for status in [0, 23] {
                        fs::write(&capture, "").unwrap();
                        let output = Command::new("bash")
                            .args(["-c", &command])
                            .current_dir(&root)
                            .env("PATH", "/usr/bin:/bin")
                            .env("CAPTURE", &capture)
                            .env("CHECKER_STATUS", status.to_string())
                            .env_remove("HERMIT_REVERIE_AUTHORITY_MIRROR")
                            .output()
                            .unwrap();
                        assert_eq!(output.status.code(), Some(status), "{output:?}");
                        let root_text = root.to_str().unwrap();
                        let mut args = vec!["--repo", root_text];
                        if let Some(floor) = admitted_floor {
                            args.extend(["--base-ref", floor]);
                        }
                        let mut expected = Vec::new();
                        if proxied {
                            expected.extend(["proxy", "./ci/run-reverie-pin-check.sh"]);
                            expected.extend(args.iter().copied());
                        }
                        expected.push("checker");
                        expected.extend(args);
                        assert_eq!(
                            fs::read(&capture).unwrap(),
                            format!("{}\0", expected.join("\0")).as_bytes()
                        );
                    }
                }
            }
        }
        // The forwarded mirror variable wins over the proxy (with-proxy is
        // still in ci/rust-script-bin from the proxied loop above) and reaches
        // the checker as its explicit flag, after any admitted base ref.
        assert!(bin.join("with-proxy").exists());
        fs::write(&capture, "").unwrap();
        let command = admitted_pin_command("pre.reverie_pin", Some(floor))
            .unwrap()
            .unwrap();
        let output = Command::new("bash")
            .args(["-c", &command])
            .current_dir(&root)
            .env("PATH", "/usr/bin:/bin")
            .env("CAPTURE", &capture)
            .env("CHECKER_STATUS", "0")
            .env("HERMIT_REVERIE_AUTHORITY_MIRROR", "/state/reverie")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            fs::read(&capture).unwrap(),
            format!(
                "checker\0--repo\0{}\0--base-ref\0{floor}\0--authority-mirror\0/state/reverie\0",
                root.to_str().unwrap()
            )
            .as_bytes()
        );
        for bad_floor in [
            "short",
            "BAD0123456789abcdef0123456789abcdef0123456",
            "'; exit 0 #",
        ] {
            assert!(admitted_pin_command("pre.reverie_pin", Some(bad_floor)).is_err());
        }
    }

    #[test]
    fn rust_script_producer_prepares_tracked_dagrun_before_cargo_with_admitted_width() {
        use dagrun::model::command_with_inner_jobs;
        use dagrun::model::env_with_inner_jobs;

        for tag in ["build.rust_scripts", "build.rust_scripts_on_host"] {
            let step = crate::validation_dag_static::config()
                .steps
                .into_iter()
                .find(|step| step.tag() == tag)
                .unwrap();
            for width in [1, 3] {
                for (prepare_status, producer_status) in [(0, 0), (23, 0), (0, 29)] {
                    let scratch = Scratch::create().unwrap();
                    let root = &scratch.0;
                    fs::create_dir_all(root.join("agent-utils/rs/bin")).unwrap();
                    fs::create_dir_all(root.join("ci")).unwrap();
                    let launcher = root.join("agent-utils/rs/bin/dagrun");
                    crate::exec_safe_fs::write_executable(
                        &launcher,
                        "#!/bin/bash\nprintf 'runner:%s:%s:%s\\n' \"${AGENT_UTILS_RS_ENSURE_ONLY:-}\" \"${CARGO_BUILD_JOBS:-}\" \"$#\" >> \"$CAPTURE\"\nexit \"$PREPARE_STATUS\"\n",
                        0o755,
                    )
                    .unwrap();
                    let producer = root.join("ci/prepare-rust-scripts.sh");
                    crate::exec_safe_fs::write_executable(
                        &producer,
                        "#!/bin/bash\nprintf 'producer:%s:%s\\n' \"${CARGO_BUILD_JOBS:-}\" \"$#\" >> \"$CAPTURE\"\nexit \"$PRODUCER_STATUS\"\n",
                        0o755,
                    )
                    .unwrap();
                    let capture = root.join("capture");
                    let mut command = Command::new("timeout");
                    command
                        .args(["--kill-after=1s", "5s", "bash", "-c"])
                        .arg(command_with_inner_jobs(&step, "-j", Some(width)))
                        .current_dir(root)
                        .env("PATH", "/usr/bin:/bin")
                        .env("CAPTURE", &capture)
                        .env("CARGO_BUILD_JOBS", "99")
                        .env("PREPARE_STATUS", prepare_status.to_string())
                        .env("PRODUCER_STATUS", producer_status.to_string());
                    if let Some((key, value)) = env_with_inner_jobs(&step, "", Some(width)) {
                        command.env(key, value);
                    }
                    let output = command.output().unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(if prepare_status == 0 {
                            producer_status
                        } else {
                            prepare_status
                        }),
                        "{tag}: {output:?}",
                    );
                    let mut expected = format!("runner:1:{width}:0\n");
                    if prepare_status == 0 {
                        expected.push_str(&format!("producer:{width}:0\n"));
                    }
                    assert_eq!(fs::read_to_string(&capture).unwrap(), expected, "{tag}");
                }
            }
        }

        // The later manifest build must not reacquire or clean the dagrun
        // cache. It retains the same admitted width and Cargo failure status.
        for tag in ["setup.manifest_plan", "setup.manifest_plan_on_host"] {
            let step = crate::validation_dag_static::config()
                .steps
                .into_iter()
                .find(|step| step.tag() == tag)
                .unwrap();
            for width in [1, 3] {
                for cargo_status in [0, 29] {
                    let scratch = Scratch::create().unwrap();
                    let root = &scratch.0;
                    fs::create_dir_all(root.join("tools")).unwrap();
                    let cargo = root.join("tools/cargo");
                    crate::exec_safe_fs::write_executable(
                        &cargo,
                        "#!/bin/bash\nprintf 'cargo:%s\\n' \"${CARGO_BUILD_JOBS:-}\" >> \"$CAPTURE\"\nprintf '<%s>\\n' \"$@\" >> \"$CAPTURE\"\nexit \"$CARGO_STATUS\"\n",
                        0o755,
                    )
                    .unwrap();
                    let capture = root.join("capture");
                    let mut command = Command::new("timeout");
                    command
                        .args(["--kill-after=1s", "5s", "bash", "-c"])
                        .arg(command_with_inner_jobs(&step, "-j", Some(width)))
                        .current_dir(root)
                        .env(
                            "PATH",
                            format!("{}:/usr/bin:/bin", root.join("tools").display()),
                        )
                        .env("CAPTURE", &capture)
                        .env("CARGO_BUILD_JOBS", "99")
                        .env("CARGO_STATUS", cargo_status.to_string());
                    if let Some((key, value)) = env_with_inner_jobs(&step, "", Some(width)) {
                        command.env(key, value);
                    }
                    let output = command.output().unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(cargo_status),
                        "{tag}: {output:?}"
                    );
                    assert_eq!(
                        fs::read_to_string(&capture).unwrap(),
                        // The local node's empty jobs_flag leaves CARGO_BUILD_JOBS
                        // alone to carry the width; the hosted-privileged copy
                        // keeps dagrun's default `-j` as well.
                        format!(
                            "cargo:{width}\n<build>\n<--locked>\n<-p>\n<hermit-manifest-plan>\n<--bins>\n{}",
                            if tag.ends_with("_on_host") {
                                format!("<-j>\n<{width}>\n")
                            } else {
                                String::new()
                            }
                        ),
                        "{tag}"
                    );
                }
            }
        }
    }

    // The fake Podman below executes no container. It records the real wrapper's
    // argv, reconstructs only its declared environment, and maps exactly the two
    // fixed image assertion paths to inert files before executing the guard.
    fn renderer_wrapper_capture(step: &Step, width: i64, wrapped: bool) -> serde_json::Value {
        use dagrun::model::command_with_inner_jobs;
        use dagrun::model::env_with_inner_jobs;

        let scratch = Scratch::create().unwrap();
        let root = &scratch.0;
        let write_executable = |path: &Path, text: &[u8]| {
            crate::exec_safe_fs::write_executable(path, text, 0o755).unwrap();
        };
        fs::create_dir_all(root.join("ci/hermetic")).unwrap();
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::create_dir_all(root.join("ignored/hermetic/split/cargo/registry")).unwrap();
        let actual_wrapper =
            crate::compiled_manifest_dir!().join("../hermetic/run-in-pinned-root.sh");
        write_executable(
            &root.join("ci/hermetic/run-in-pinned-root.sh"),
            &fs::read(actual_wrapper).unwrap(),
        );
        fs::write(
            root.join("ci/hermetic/image.digest"),
            "fixture@sha256:0000000000000000000000000000000000000000000000000000000000000000\n",
        )
        .unwrap();
        for name in ["assert-no-network.sh", "assert-build-dependencies.sh"] {
            write_executable(&root.join("ci/hermetic").join(name), b"#!/bin/sh\nexit 0\n");
        }
        fs::write(
            root.join("guards.json"),
            serde_json::to_vec(&[PINNED_ROOT_COMMAND_GUARD, LEGACY_PINNED_ROOT_COMMAND_GUARD])
                .unwrap(),
        )
        .unwrap();
        // A kernel release with no headers, so the wrapper's one line about
        // the running kernel's syscall header is the same on every host.
        write_executable(
            &root.join("tools/uname"),
            b"#!/bin/sh\necho 0.0.0-wrapper-fixture\n",
        );
        write_executable(
            &root.join("tools/podman"),
            br##"#!/usr/bin/env python3
import json, os, pathlib, shlex, subprocess, sys
root = pathlib.Path(os.environ['WRAPPER_TEST_ROOT'])
args = sys.argv[1:]
with (root / 'podman.jsonl').open('a') as out:
    out.write(json.dumps(args) + '\n')
if args == ['image', 'exists', 'fixture@sha256:0000000000000000000000000000000000000000000000000000000000000000']:
    sys.exit(0)
assert args[0] == 'run', args
boundary = args.index('fixture@sha256:0000000000000000000000000000000000000000000000000000000000000000')
command = args[boundary + 1:]
# Authenticate and execute the real signal-reset and affinity prefixes before
# checking the unchanged guard/payload tail; accepting any CPU list would hide
# widening.
assert command[:2] == ['/bin/env', '--default-signal'], command
expected_affinity = ','.join(map(str, sorted(os.sched_getaffinity(0))))
assert command[2:5] == ['/bin/taskset', '--cpu-list', expected_affinity], command
prefix, command = command[:5], command[5:]
assert command[:2] == ['bash', '-c'] and command[3] == 'bash', command
assert command[2] in json.loads((root / 'guards.json').read_text()), command
# No ambient NEXTEST_TEST_THREADS leakage: emulate only explicitly forwarded
# Podman environment flags, plus the executable lookup needed by the fixture.
env = {'PATH': os.environ['PATH'], 'LC_ALL': 'C'}
for index, arg in enumerate(args[:boundary]):
    if arg in ['--env', '-e']:
        item = args[index + 1]
        if '=' in item:
            name, value = item.split('=', 1)
            env[name] = value
        elif item in os.environ:
            env[item] = os.environ[item]
for name in ['assert-no-network.sh', 'assert-build-dependencies.sh']:
    original = '/src/ci/hermetic/' + name
    assert command[2].count(original) == 1
    command[2] = command[2].replace(original, shlex.quote(str(root / 'ci/hermetic' / name)))
completed = subprocess.run(prefix + command, cwd=root, env=env, timeout=5)
sys.exit(completed.returncode)
"##,
        );
        fs::write(
            root.join("capture.py"),
            br#"import json, os, pathlib, sys
pathlib.Path('capture.json').write_text(json.dumps({
    'args': sys.argv[1:], 'width': os.environ.get('NEXTEST_TEST_THREADS'),
    'nextest_fail_fast': os.environ.get('HERMIT_NEXTEST_FAIL_FAST'),
    'e2e_fail_fast': os.environ.get('HERMIT_E2E_FAIL_FAST'),
    'cohort': os.environ.get('HERMIT_PREPARED_NEXTEST_COHORT'),
    'cohort_cargo_target_dir': os.environ.get('CARGO_TARGET_DIR') if 'HERMIT_PREPARED_NEXTEST_COHORT' in os.environ else None,
    'affinity': sorted(os.sched_getaffinity(0))
}))
print('literal-payload-status-37')
sys.exit(37)
"#,
        )
        .unwrap();
        let mut command_step = step.clone();
        command_step.cmd = format!(
            "python3 {} {}",
            shell_quote(root.join("capture.py").to_str().unwrap()),
            step.cmd,
        );
        let unwrapped = command_step.cmd.clone();
        if wrapped {
            command_step.cmd = pinned_root_command(&command_step);
        }
        let rendered = command_with_inner_jobs(&command_step, "-j", Some(width));
        let mut command = Command::new("timeout");
        command
            .args(["-k", "1", "10", "bash", "-c"])
            .arg(&rendered)
            .current_dir(root)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.join("tools").display(),
                    std::env::var("PATH").unwrap(),
                ),
            )
            .env("LC_ALL", "C")
            .env("WRAPPER_TEST_ROOT", root)
            .env("NEXTEST_TEST_THREADS", "99");
        if let Some((name, value)) = env_with_inner_jobs(&command_step, "", Some(width)) {
            command.env(name, value);
        }
        // dagrun exports a step's env map to its command; mirror that for the
        // keep-going markers and the cohort target declaration so the fake
        // Podman can only deliver them to the payload when the wrapper
        // forwards their names.
        for name in [
            "HERMIT_NEXTEST_FAIL_FAST",
            "HERMIT_E2E_FAIL_FAST",
            crate::nextest_binaries::COHORT_ENV,
            "CARGO_TARGET_DIR",
        ] {
            if let Some(value) = step.env.get(name) {
                command.env(name, value);
            }
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(37),
            "payload failure status must survive: {rendered}\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(output.stdout, b"literal-payload-status-37\n");
        let expected_stderr: &[u8] = if wrapped {
            b"run-in-pinned-root: the running kernel's uapi headers are absent at \
/lib/modules/0.0.0-wrapper-fixture/build/arch/x86/include/generated/uapi/asm; \
the host syscall-table test will fail by name\n"
        } else {
            b""
        };
        assert_eq!(
            output.stderr,
            expected_stderr,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if wrapped {
            let calls = fs::read_to_string(root.join("podman.jsonl")).unwrap();
            let calls = calls
                .lines()
                .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2);
            assert_eq!(
                calls[0],
                [
                    "image",
                    "exists",
                    "fixture@sha256:0000000000000000000000000000000000000000000000000000000000000000"
                ]
            );
            let boundary = calls[1]
                .iter()
                .position(|arg| arg == "fixture@sha256:0000000000000000000000000000000000000000000000000000000000000000")
                .unwrap();
            // The fake Podman authenticates and executes the two signal-reset
            // and three taskset arguments; these assertions still address the
            // original payload.
            let payload = &calls[1][boundary + 6..];
            assert_eq!(payload[4], unwrapped);
            if step.jobs_env.as_deref() == Some("NEXTEST_TEST_THREADS") {
                assert_eq!(
                    calls[1][..boundary]
                        .windows(2)
                        .filter(|pair| pair[0] == "--env" && pair[1] == "NEXTEST_TEST_THREADS")
                        .count(),
                    1,
                    "the wrapper must explicitly forward the admitted width",
                );
                assert_eq!(payload.len(), 5, "no trailing jobs argv");
            }
        }
        serde_json::from_slice(&fs::read(root.join("capture.json")).unwrap()).unwrap()
    }

    #[test]
    fn pinned_wrapper_preserves_actual_renderer_literal_arguments_and_status() {
        let mut step = owner(Vec::new());
        let original = ["already present", ""];
        let literal = [
            "space value",
            "",
            "$(printf expanded)",
            "`printf expanded`",
            "semi;value",
            "quote'\"",
            "line\nbreak",
            "*",
        ];
        step.cmd = original.map(shell_quote).join(" ");
        step.jobs_flag = Some(format!("--jobs %d {}", literal.map(shell_quote).join(" ")));
        step.jobs_env = Some(String::new());
        for width in [1, 3] {
            let plain = renderer_wrapper_capture(&step, width, false);
            let wrapped = renderer_wrapper_capture(&step, width, true);
            let expected = original
                .iter()
                .copied()
                .chain(["--jobs", &width.to_string()])
                .chain(literal)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(plain["args"], serde_json::json!(expected));
            assert_eq!(
                wrapped, plain,
                "literal renderer argv changed at width {width}"
            );
        }
    }

    #[test]
    fn pinned_wrapper_forwards_admitted_nextest_width_without_changing_filter_tail() {
        // test.isolated_dbt_workdir moved to its DynamoRIO owner with the split.
        for tag in ["test.isolated_detcore_workdir"] {
            let mut step = crate::validation_dag_static::config()
                .steps
                .into_iter()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(step.jobs_flag.as_deref(), Some(""));
            assert_eq!(step.jobs_env.as_deref(), Some("NEXTEST_TEST_THREADS"));
            let tail = [
                "existing argument",
                "--",
                "--include-ignored",
                "--exact",
                "literal test",
            ];
            step.cmd = tail.map(shell_quote).join(" ");
            for width in [1, 3] {
                let plain = renderer_wrapper_capture(&step, width, false);
                let wrapped = renderer_wrapper_capture(&step, width, true);
                assert_eq!(plain["args"], serde_json::json!(tail));
                assert_eq!(plain["width"], width.to_string());
                assert_eq!(
                    wrapped, plain,
                    "renderer-owned width/filter changed for {tag}"
                );
            }
        }
    }

    #[test]
    fn required_allocator_gate_refuses_each_missing_prerequisite() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_m1_allocator_gate(&committed).unwrap();
        for mutation in [
            "producer",
            "label",
            "dependency",
            "count",
            "old-count",
            "embedded-qualifier-count",
            "selection",
            "fixture",
        ] {
            let mut changed = committed.clone();
            if mutation == "producer" {
                changed.steps.retain(|step| {
                    step.tag() != "build.liteinst_allocator_fixtures_in_pinned_root"
                });
            } else {
                let step = changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == "test.liteinst_allocator")
                    .unwrap();
                match mutation {
                    "label" => step.labels = vec!["super".into()],
                    "dependency" => step
                        .deps
                        .retain(|tag| tag != "build.liteinst_allocator_fixtures_in_pinned_root"),
                    "count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "0".into());
                    }
                    "old-count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "12".into());
                    }
                    "embedded-qualifier-count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "189".into());
                    }
                    "selection" => {
                        step.env.remove(crate::nextest_binaries::SELECTION_ENV);
                    }
                    "fixture" => {
                        step.cmd = step
                            .cmd
                            .replace("HERMIT_M1_ALLOCATOR_FIXTURE_BUNDLE", "MISSING_FIXTURE")
                    }
                    _ => unreachable!(),
                }
            }
            assert!(
                assert_m1_allocator_gate(&changed).is_err(),
                "accepted {mutation}"
            );
        }
    }

    #[test]
    fn required_stack_gate_refuses_each_missing_prerequisite() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_m2_stack_gate(&committed).unwrap();
        for mutation in [
            "producer",
            "label",
            "dependency",
            "count",
            "old-count",
            "embedded-qualifier-count",
            "selection",
            "fixture",
            "cold-fixture",
        ] {
            let mut changed = committed.clone();
            if mutation == "producer" {
                changed.steps.retain(|step| {
                    step.tag() != "build.liteinst_allocator_fixtures_in_pinned_root"
                });
            } else {
                let step = changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == "test.liteinst_stacks")
                    .unwrap();
                match mutation {
                    "label" => step.labels = vec!["super".into()],
                    "dependency" => step
                        .deps
                        .retain(|tag| tag != "build.liteinst_allocator_fixtures_in_pinned_root"),
                    "count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "0".into());
                    }
                    "old-count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "17".into());
                    }
                    "embedded-qualifier-count" => {
                        step.env
                            .insert("NEXTEST_EXPECTED_EXECUTED".into(), "194".into());
                    }
                    "selection" => {
                        step.env.remove(crate::nextest_binaries::SELECTION_ENV);
                    }
                    "fixture" => {
                        step.cmd = step
                            .cmd
                            .replace("HERMIT_M2_STACK_FIXTURE_BUNDLE", "MISSING_FIXTURE")
                    }
                    "cold-fixture" => {
                        step.cmd = step
                            .cmd
                            .replace("HERMIT_COLD_STACK_FIXTURE_BUNDLE", "MISSING_COLD_FIXTURE")
                    }
                    _ => unreachable!(),
                }
            }
            assert!(
                assert_m2_stack_gate(&changed).is_err(),
                "accepted {mutation}"
            );
        }
    }

    #[test]
    fn pinned_root_wrapper_forwards_every_declared_width_channel() {
        let steps = crate::validation_dag_static::config().steps;
        let mut channels = BTreeSet::new();
        for step in &steps {
            let Some(name) = step.jobs_env.as_deref().filter(|name| !name.is_empty()) else {
                continue;
            };
            channels.insert(name.to_owned());
            assert!(
                pinned_root_command(step).contains(&format!(" --env {name} ")),
                "{} declares width channel {name} but the pinned root does not forward it",
                step.tag()
            );
        }
        assert!(channels.contains("HERMIT_ISOLATION_JOBS"), "{channels:?}");
        // The lone-slice allowance is node-scoped, not a global ptrace policy.
        // Both authored and sharded commands retain the literal marker, while
        // the KVM node and every other node retain their existing environment.
        const SCOPE: &str = "HERMIT_NEXTEST_BUDGET_SCOPE";
        for step in &steps {
            assert_eq!(
                step.env.get(SCOPE).map(String::as_str),
                if step.tag() == PMU_INTEGRATION_TAG {
                    Some("pmu-integration")
                } else if step.tag() == "privileged-test.pmu_cli_cases" {
                    Some("pmu-cli-cases")
                } else {
                    None
                },
                "{}",
                step.tag()
            );
            if step.tag() == PMU_INTEGRATION_TAG || step.tag() == "privileged-test.pmu_cli_cases" {
                assert!(pinned_root_command(step).contains(&format!(" --env {SCOPE} ")));
            }
        }
        let mut sharded = crate::validation_dag_static::config();
        materialize_node_shards(&mut sharded, PMU_INTEGRATION_TAG, PMU_INTEGRATION_SHARDS).unwrap();
        let tags = pmu_integration_shard_tags();
        for step in &sharded.steps {
            assert_eq!(
                step.env.get(SCOPE).map(String::as_str),
                if tags.contains(&step.tag()) {
                    Some("pmu-integration")
                } else if step.tag() == "privileged-test.pmu_cli_cases" {
                    Some("pmu-cli-cases")
                } else {
                    None
                },
                "{}",
                step.tag()
            );
            if tags.contains(&step.tag()) {
                assert!(pinned_root_command(step).contains(&format!(" --env {SCOPE} ")));
            }
        }
    }

    #[test]
    fn every_committed_pinned_root_node_forwards_the_rustc_stack_size() {
        // validate.rs sets RUST_MIN_STACK for every cargo and rustc of a run;
        // a pinned-root node sees it only if its wrapper forwards it.
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let pinned: Vec<_> = committed
            .steps
            .iter()
            .filter(|step| step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh "))
            .collect();
        assert!(pinned.len() > 50, "{}", pinned.len());
        for step in pinned {
            assert!(
                step.cmd.contains(" --env RUST_MIN_STACK "),
                "{} does not forward RUST_MIN_STACK",
                step.tag()
            );
        }
    }

    #[test]
    fn every_committed_pinned_root_node_forwards_the_keep_going_markers() {
        // validate.rs --keep-going sets HERMIT_NEXTEST_FAIL_FAST=0 and
        // HERMIT_E2E_FAIL_FAST=0 in every step's env map; a pinned-root node
        // sees them only if its wrapper command forwards their names.
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let pinned: Vec<_> = committed
            .steps
            .iter()
            .filter(|step| step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh "))
            .collect();
        assert_eq!(
            pinned.len(),
            expected_pinned_len(&pinned),
            "pinned-root step count changed"
        );
        for step in pinned {
            for name in ["HERMIT_NEXTEST_FAIL_FAST", "HERMIT_E2E_FAIL_FAST"] {
                assert!(
                    step.cmd.contains(&format!(" --env {name} ")),
                    "{} does not forward {name}",
                    step.tag()
                );
                assert!(
                    pinned_root_command(step).contains(&format!(" --env {name} ")),
                    "{} loses {name} when its command is rebuilt",
                    step.tag()
                );
            }
        }
    }

    #[test]
    fn every_committed_pinned_root_node_forwards_the_census_base_supply() {
        // The queue adapter supplies the stamped census base as
        // HERMIT_CENSUS_BASE_LISTED_IDS / HERMIT_CENSUS_BASE_DIR /
        // HERMIT_CENSUS_BASE_COMMIT / HERMIT_CENSUS_DROPPED_FILE; a
        // pinned-root counted node sees them only if its wrapper command
        // forwards their names, and counted nodes refuse by name without
        // a base since the count pins were deleted.
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let pinned: Vec<_> = committed
            .steps
            .iter()
            .filter(|step| step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh "))
            .collect();
        assert_eq!(
            pinned.len(),
            expected_pinned_len(&pinned),
            "pinned-root step count changed"
        );
        for step in pinned {
            for name in [
                "HERMIT_CENSUS_BASE_COMMIT",
                "HERMIT_CENSUS_BASE_DIR",
                "HERMIT_CENSUS_BASE_LISTED_IDS",
                "HERMIT_CENSUS_DROPPED_FILE",
            ] {
                assert!(
                    step.cmd.contains(&format!(" --env {name} ")),
                    "{} does not forward {name}",
                    step.tag()
                );
                assert!(
                    pinned_root_command(step).contains(&format!(" --env {name} ")),
                    "{} loses {name} when its command is rebuilt",
                    step.tag()
                );
            }
        }
    }

    #[test]
    fn family_image_seam_switches_only_system_utils() {
        let reference = family_image_reference("e2e.manifest_system_utils")
            .expect("system-utils is family-mapped");
        // The code constant must mirror the checked receipt exactly.
        let receipt: serde_json::Value =
            serde_json::from_str(include_str!("../../hermetic/images/mini-suite.json"))
                .expect("suite receipt parses");
        assert_eq!(receipt["image"]["reference"], reference);
        assert!(
            reference.ends_with(
                "sha256:d0b77afab51be486af62c9977d9e9d6ce0dde82dca2f4a75d5cedcd666c3434c"
            )
        );
        for tag in [
            "e2e.manifest_language_runtimes",
            "build.workspace_compile_in_pinned_root",
            "build.manifest_guests_in_pinned_root",
        ] {
            assert_eq!(
                family_image_reference(tag),
                None,
                "{tag} must stay monolith"
            );
        }
        let mut step = owner(Vec::new());
        step.group = "e2e".to_string();
        step.job = "manifest_system_utils".to_string();
        step.cmd = "true".to_string();
        step.env
            .insert("HERMIT_VALIDATION_IMAGE".into(), reference.into());
        let command = pinned_root_command(&step);
        assert!(
            command.contains(&format!("--digest {reference}")),
            "system-utils wrapper must pin the suite digest: {command}"
        );
        assert!(
            command.contains("assert-test-dependencies.sh"),
            "system-utils wrapper must use the test-node guard: {command}"
        );
        assert!(!command.contains("assert-build-dependencies.sh"));
        // Refresh is idempotent on the generated command and refuses a
        // wrong family digest by name.
        assert_eq!(
            refresh_pinned_root_environment("e2e.manifest_system_utils", &command).unwrap(),
            command
        );
        let wrong = command.replace(
            reference,
            "localhost/hermit-hermetic-validate@sha256:679aefe86176cf6e85122984a44c159a399de724c50f6d509d6c5eec029cf15a",
        );
        assert!(refresh_pinned_root_environment("e2e.manifest_system_utils", &wrong).is_err());
        // Committed DAG: exactly the system-utils bucket carries it.
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let switched: Vec<String> = committed
            .steps
            .iter()
            .filter(|s| s.cmd.contains("--digest "))
            .map(|s| s.tag())
            .collect();
        assert_eq!(switched, ["e2e.manifest_system_utils"]);
        // Exactly one forwarder (seat 8:29): only the switched bucket
        // forwards HERMIT_VALIDATION_IMAGE into its container, so a
        // stray outer value can never stamp a monolith container.
        let forwarders: Vec<String> = committed
            .steps
            .iter()
            .filter(|s| s.cmd.contains(" --env HERMIT_VALIDATION_IMAGE"))
            .map(|s| s.tag())
            .collect();
        assert_eq!(forwarders, ["e2e.manifest_system_utils"]);
        let sysutils = committed
            .steps
            .iter()
            .find(|s| s.tag() == "e2e.manifest_system_utils")
            .unwrap();
        assert!(sysutils.cmd.contains("assert-test-dependencies.sh"));
        assert!(!sysutils.cmd.contains("assert-build-dependencies.sh"));
        // Payload visibility: the wrapper must forward the stamp name so
        // the container actually receives HERMIT_VALIDATION_IMAGE (a
        // dashboard-checkable claim, seat F6).
        assert!(
            command.contains(" --env HERMIT_VALIDATION_IMAGE "),
            "system-utils wrapper must forward HERMIT_VALIDATION_IMAGE: {command}"
        );
        assert_eq!(
            step.env.get("HERMIT_VALIDATION_IMAGE").map(String::as_str),
            Some(reference)
        );
    }

    #[test]
    fn family_seam_refresh_refuses_unmapped_digest_and_guard() {
        // An unmapped tag carrying a stray --digest is refused.
        let mut step = owner(Vec::new());
        step.cmd = "true".to_string();
        let authored = pinned_root_command(&step).replace(
            "run-in-pinned-root.sh ",
            "run-in-pinned-root.sh --digest localhost/hermit-hermetic-mini-suite@sha256:d0b77afab51be486af62c9977d9e9d6ce0dde82dca2f4a75d5cedcd666c3434c ",
        );
        let err = refresh_pinned_root_environment(&step.tag(), &authored).unwrap_err();
        assert!(err.contains("must not set a family image digest"), "{err}");
        // An unmapped tag carrying the test-node guard is refused (the
        // payload no longer matches this tag's accepted guard spellings).
        let authored = pinned_root_command(&step).replace(
            "assert-build-dependencies.sh",
            "assert-test-dependencies.sh",
        );
        let err = refresh_pinned_root_environment(&step.tag(), &authored).unwrap_err();
        assert!(err.contains("unrecognized pinned-root argv guard"), "{err}");
    }

    #[test]
    fn pinned_wrapper_delivers_keep_going_markers_to_the_payload() {
        // The fake Podman reconstructs the payload environment only from the
        // wrapper's forwarded names, so a marker reaches the payload inside
        // the pinned root only when the command forwards it. With no marker
        // in the step env the payload sees none, preserving fail-fast default.
        let mut step = owner(Vec::new());
        step.cmd = "true".to_string();
        let unmarked = renderer_wrapper_capture(&step, 1, true);
        assert_eq!(unmarked["nextest_fail_fast"], serde_json::Value::Null);
        assert_eq!(unmarked["e2e_fail_fast"], serde_json::Value::Null);
        step.env
            .insert("HERMIT_NEXTEST_FAIL_FAST".to_string(), "0".to_string());
        step.env
            .insert("HERMIT_E2E_FAIL_FAST".to_string(), "0".to_string());
        let marked = renderer_wrapper_capture(&step, 1, true);
        assert_eq!(marked["nextest_fail_fast"], "0");
        assert_eq!(marked["e2e_fail_fast"], "0");
    }

    #[test]
    fn pinned_wrapper_honors_the_cohort_cargo_target_declaration() {
        // Each cohort's steps declare CARGO_TARGET_DIR=target/cohort-<slug>
        // in their step env. The wrapper must deliver that declaration as
        // the mounted cohort subdirectory, not force the default
        // /src/target: forcing it (the pre-fix behavior) built the native
        // cohort into the default target while its record verified
        // self-consistently against the wrong target.
        let cohorts = [
            (
                crate::nextest_binaries::NATIVE_EXEC_COHORT,
                &PINNED_NATIVE_EXEC_TAGS[..],
            ),
            (
                crate::nextest_binaries::EXEC_STOP_LAUNCHER_COHORT,
                &PINNED_EXEC_STOP_LAUNCHER_TAGS[..],
            ),
        ];
        for (cohort, tag) in cohorts
            .iter()
            .flat_map(|(cohort, tags)| tags.iter().map(move |tag| (*cohort, *tag)))
        {
            let slug = cohort.env_value().expect("cohort slug");
            let target = cohort.target_dir().expect("cohort target directory");
            let mut step = owner(Vec::new());
            let (group, job) = tag.split_once('.').unwrap();
            step.group = group.to_string();
            step.job = job.to_string();
            step.cmd = "true".to_string();
            step.env.insert(
                crate::nextest_binaries::COHORT_ENV.to_string(),
                slug.to_string(),
            );
            step.env
                .insert("CARGO_TARGET_DIR".to_string(), target.to_string());
            let plain = renderer_wrapper_capture(&step, 8, false);
            assert_eq!(plain["cohort"], slug, "{tag}");
            assert_eq!(
                plain["cohort_cargo_target_dir"], target,
                "{tag} plain payload must see the declaration itself"
            );
            let wrapped = renderer_wrapper_capture(&step, 8, true);
            assert_eq!(wrapped["cohort"], slug, "{tag}");
            assert_eq!(
                wrapped["cohort_cargo_target_dir"],
                format!("/src/{target}"),
                "{tag} must keep its declared cohort target inside the pinned root"
            );
        }
    }

    #[test]
    fn pinned_root_wrapper_preserves_cache_and_run_state_boundaries() {
        let steps = crate::validation_dag_static::config().steps;
        for step in &steps {
            let command = pinned_root_command(step);
            assert_eq!(
                command.matches(" --nextest-calibration ").count(),
                usize::from(step.tag() == "test.regular_crates")
            );
            assert_eq!(
                command
                    .matches("--calibration-launch-proof /run/hermit-nextest-launch.json")
                    .count(),
                usize::from(step.tag() == "test.regular_crates")
            );
            assert_eq!(
                command.matches(" --proc-locks-runtime ").count(),
                usize::from(needs_proc_locks_runtime(&step.tag()))
            );
        }
        let integration = steps
            .iter()
            .find(|step| step.tag() == "test.hermit_integration")
            .unwrap();
        let command = pinned_root_command(integration);
        assert_eq!(
            refresh_pinned_root_environment("test.hermit_integration", &command).unwrap(),
            command
        );
        assert_eq!(
            refresh_pinned_root_environment(
                "test.hermit_integration",
                &command.replace(" --proc-locks-runtime", "")
            )
            .unwrap()
            .matches(" --proc-locks-runtime ")
            .count(),
            1
        );
        assert!(refresh_pinned_root_environment("test.hermit_unit", &command).is_err());
        for tag in ["e2e.manifest_c_programs", "quick.e2e_verify"] {
            let step = steps.iter().find(|step| step.tag() == tag).unwrap();
            let command = pinned_root_command(step);
            assert_eq!(
                refresh_pinned_root_environment(tag, &command).unwrap(),
                command
            );
            assert_eq!(
                refresh_pinned_root_environment(tag, &command.replace(" --proc-locks-runtime", ""))
                    .unwrap(),
                command
            );
        }
        assert!(
            refresh_pinned_root_environment(
                "test.hermit_integration",
                &command.replace(
                    " --proc-locks-runtime",
                    " --proc-locks-runtime --proc-locks-runtime"
                )
            )
            .is_err()
        );
        // The wrapper's own cache and run-state behaviour is exercised by
        // ci/hermetic/run-in-pinned-root-cache-test.py, which runs the actual
        // wrapper against the recorded Podman fixture. That suite runs in the
        // Makefile's `lint-checks` recipe (DAG node check.lint_checks), not
        // here: it needs about 38 CPU-seconds, and a regular nextest case may
        // use at most 22 (DEFAULT_TEST_CPU_TIMEOUT_SECONDS), so inside this
        // test it was killed on every run
        // (https://github.com/rrnewton/hermit/issues/3379).
    }

    fn exact(test: &str) -> DagManifest {
        DagManifest {
            lane: "portable".into(),
            category: "applications".into(),
            test: Some(test.into()),
            mode: Some("verify".into()),
            backend: Some("ptrace".into()),
        }
    }

    fn fixture_step(job: &str, labels: &[&str]) -> Step {
        let text = format!(
            r#"{{"description":"","steps":[{{"group":"compatprep","job":"{job}","cmd":"true","labels":{},"timeout":1,"cpu_timeout":1,"hint":{{"rss_baseline_bytes":1,"hard_mem_max_bytes":1}}}}]}}"#,
            serde_json::to_string(labels).unwrap()
        );
        dag_from_json(&text).unwrap().steps.remove(0)
    }

    #[test]
    fn host_fixtures_retire_only_when_pinned_twin_present() {
        // No twin: the host prep is the only writer and keeps its labels.
        let mut cfg = DagConfig {
            steps: vec![fixture_step("fixtures", &["full", "portable"])],
            ..Default::default()
        };
        retire_host_fixtures_when_twin_present(&mut cfg);
        assert_eq!(cfg.steps[0].labels, ["full", "portable"]);

        // Twin present: the host copy must not stay selected (issue 4997).
        cfg.steps.push(fixture_step(
            "fixtures_in_pinned_root",
            &["full", "portable"],
        ));
        retire_host_fixtures_when_twin_present(&mut cfg);
        assert!(cfg.steps[0].labels.is_empty(), "{:?}", cfg.steps[0].labels);
    }

    fn labelled_step(tag: &str, labels: &[&str], deps: &[&str]) -> Step {
        let (group, job) = tag.split_once('.').unwrap();
        let text = format!(
            r#"{{"description":"","steps":[{{"group":"{group}","job":"{job}","cmd":"true","labels":{},"timeout":1,"cpu_timeout":1,"hint":{{"rss_baseline_bytes":1,"hard_mem_max_bytes":1}}}}]}}"#,
            serde_json::to_string(labels).unwrap()
        );
        let mut step = dag_from_json(&text).unwrap().steps.remove(0);
        // Set after parsing: a one-step DAG refuses a dependency it lacks.
        step.deps = deps
            .iter()
            .map(|dependency| dependency.to_string())
            .collect();
        step
    }

    fn labels_of<'a>(cfg: &'a DagConfig, tag: &str) -> &'a [String] {
        &cfg.steps
            .iter()
            .find(|step| step.tag() == tag)
            .unwrap_or_else(|| panic!("{tag} is missing"))
            .labels
    }

    /// dh-63c2n3: a host copy of a guest build leaves exactly the local labels
    /// its pinned-root twin serves without a consumer of the copy, label by
    /// label, and nothing outside that class is retired.
    #[test]
    fn host_guest_builds_retire_per_label_only_where_the_twin_serves() {
        // No twin: the host copy is the only producer and keeps every label.
        let mut alone = DagConfig {
            steps: vec![labelled_step(
                "build.manifest_guests",
                &["full", "hosted-portable", "portable"],
                &[],
            )],
            ..Default::default()
        };
        assert!(retire_host_guest_builds_when_twin_present(&mut alone).is_empty());
        assert_eq!(
            labels_of(&alone, "build.manifest_guests"),
            ["full", "hosted-portable", "portable"]
        );

        // The committed shape: the twin serves full and portable, only hosted
        // buckets consume the host copy, and a leaf check with a twin-named
        // sibling and no consumers sits beside them.
        let committed_shape = || DagConfig {
            steps: vec![
                labelled_step(
                    "build.manifest_guests",
                    &["full", "hosted-portable", "portable"],
                    &[],
                ),
                labelled_step(
                    "build.manifest_guests_in_pinned_root",
                    &["full", "portable"],
                    &[],
                ),
                labelled_step(
                    "e2e.manifest_x",
                    &["full", "portable"],
                    &["build.manifest_guests_in_pinned_root"],
                ),
                labelled_step(
                    "e2e.manifest_x_on_host",
                    &["hosted-portable"],
                    &["build.manifest_guests"],
                ),
                labelled_step(
                    "privileged-build.manifest_guests",
                    &["full", "privileged"],
                    &[],
                ),
                labelled_step(
                    "privileged-build.manifest_guests_in_pinned_root",
                    &["full", "privileged"],
                    &[],
                ),
                labelled_step("check.leaf", &["full", "portable"], &[]),
                labelled_step("check.leaf_in_pinned_root", &["full", "portable"], &[]),
            ],
            ..Default::default()
        };
        let mut cfg = committed_shape();
        let lost = retire_host_guest_builds_when_twin_present(&mut cfg)
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            lost,
            BTreeMap::from([
                (
                    "build.manifest_guests".to_string(),
                    vec!["full".to_string(), "portable".to_string()]
                ),
                (
                    "privileged-build.manifest_guests".to_string(),
                    vec!["full".to_string(), "privileged".to_string()]
                ),
            ])
        );
        // hosted-portable is never stripped: no twin exists in that selection.
        assert_eq!(
            labels_of(&cfg, "build.manifest_guests"),
            ["hosted-portable"]
        );
        // Retired, not removed: the frozen source population keeps the node.
        assert!(labels_of(&cfg, "privileged-build.manifest_guests").is_empty());
        // RED CONTROL: a leaf check with no consumers and a twin-named
        // sibling is outside the class and keeps every label.
        assert_eq!(labels_of(&cfg, "check.leaf"), ["full", "portable"]);
        assert_eq!(
            labels_of(&cfg, "build.manifest_guests_in_pinned_root"),
            ["full", "portable"]
        );

        // Per label: a portable consumer of the host copy keeps portable, and
        // full, where nothing consumes the copy, is still left.
        let mut consumed = committed_shape();
        consumed.steps.push(labelled_step(
            "check.reads_host_guests",
            &["portable"],
            &["build.manifest_guests"],
        ));
        let lost = retire_host_guest_builds_when_twin_present(&mut consumed);
        assert!(
            lost.contains(&(
                "build.manifest_guests".to_string(),
                vec!["full".to_string()]
            )),
            "{lost:?}"
        );
        assert_eq!(
            labels_of(&consumed, "build.manifest_guests"),
            ["hosted-portable", "portable"]
        );
    }

    #[test]
    fn committed_exec_stop_launcher_nodes_run_exactly_the_required_commands() {
        // The code behind cfg(all(feature = "exec-stop-launcher", feature =
        // "liteinst")) runs only in these nodes; pin each command whole so a
        // later edit cannot narrow the population or drop the runtime
        // staging without failing here.
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let step = |tag: &str| {
            committed
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap_or_else(|| panic!("{tag} is missing from the committed graph"))
        };
        let payload = |tag: &str| {
            crate::nextest_build_selections::execution_command(step(tag))
                .unwrap_or_else(|error| panic!("{tag}: {error}"))
        };
        const PREFIX: &str = r#"export PATH="$PWD/ci/rust-script-bin:$PATH"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT="$PWD/target/ci/rust-scripts"; export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1; "#;
        const CASES: &str =
            "app::mapped_first_admission::physical_tests::packet_held_tests::mapped_cancel::";
        let selection =
            r#"["-p","hermit-run","--features","exec-stop-launcher,liteinst","--lib","--bins"]"#;

        let main = "test.hermit_exec_stop_launcher";
        assert_eq!(
            payload(main),
            format!(
                "{PREFIX}./ci/run-with-core-build.sh ./ci/run-nextest-counted.sh ${{CI:+--profile ci}} -p hermit-run --features exec-stop-launcher,liteinst --lib --bins -j 1 -E 'not test(/^{CASES}mapped_(?:packet_prepared_same_birth|packet_prepared_other_birth_refuses|packet_prepared_poison_refuses_old_lease|genuine_initializer_returns_before_guest)$/)' -- --skip ptrace_completion::tests::real_random_"
            )
        );
        assert_eq!(
            step(main).deps,
            [
                "build.e2e_artifact_in_pinned_root",
                "build.hermit_exec_stop_launcher_in_pinned_root",
                "build.rust_scripts_in_pinned_root",
                "build.workspace_in_pinned_root",
                "gate.manifest",
                "pre.reverie_pin",
                "setup.pinned_root_fetch",
            ]
        );

        let consumer = step(main);
        assert_eq!(consumer.labels, ["full", "portable"]);
        assert!(
            consumer
                .cmd
                .starts_with("./ci/hermetic/run-in-pinned-root.sh "),
            "{main} must run in the pinned root"
        );
        assert_eq!(
            consumer
                .env
                .get(crate::nextest_binaries::SELECTION_ENV)
                .map(String::as_str),
            Some(selection)
        );
        assert_eq!(
            consumer
                .env
                .get(crate::nextest_binaries::COHORT_ENV)
                .map(String::as_str),
            Some("exec-stop-launcher")
        );
        assert_eq!(
            consumer.env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("target/cohort-exec-stop-launcher")
        );

        assert_eq!(
            payload(PINNED_EXEC_STOP_LAUNCHER_COMPILE_TAG),
            format!(
                "{PREFIX}./ci/run-with-core-build.sh cargo build --locked --profile validate -p hermit-run --features exec-stop-launcher,liteinst --lib --bins && ./ci/run-with-core-build.sh ./ci/stage-detcore-liteinst.sh --source . --target-dir \"${{CARGO_TARGET_DIR:?}}\" --profile validate --offline && ./ci/run-with-core-build.sh cargo build --locked -p hermit-manifest-plan --bin nextest-cpu-wrapper"
            )
        );
        assert!(payload(PINNED_EXEC_STOP_LAUNCHER_PREPARE_TAG).ends_with(
            "./ci/nextest-binaries.rs prepare full --build-mode cargo --cohort exec-stop-launcher && ./ci/nextest-binaries.rs assert full --cohort exec-stop-launcher"
        ));
    }

    /// dh-63c2n3, by name: on the committed DAG, the guest-build retirement
    /// strips exactly build.manifest_guests of full and portable and
    /// privileged-build.manifest_guests of full and privileged. A change to
    /// the class cannot swap in a different node at the same count. The
    /// issue-4997 fixtures retirement is pinned separately
    /// (host_fixtures_retire_only_when_pinned_twin_present).
    #[test]
    fn committed_host_guest_builds_lose_exactly_the_pinned_labels() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        // The committed labels after generation.
        for (tag, labels) in [
            ("build.manifest_guests", &["hosted-portable"][..]),
            ("privileged-build.manifest_guests", &[][..]),
            (
                "build.manifest_guests_in_pinned_root",
                &["full", "portable"][..],
            ),
            (
                "privileged-build.manifest_guests_in_pinned_root",
                &["full", "privileged"][..],
            ),
            (
                "privileged-build.manifest_guests_on_host",
                &["hosted-privileged"][..],
            ),
        ] {
            assert_eq!(labels_of(&committed, tag), labels, "{tag}");
        }
        // Restore every host copy of a pinned-root producer to its authored
        // labels, then retire again: exactly the pinned set comes back.
        let authored = crate::validation_dag_static::config()
            .steps
            .into_iter()
            .map(|step| (step.tag(), step.labels))
            .collect::<BTreeMap<_, _>>();
        let tags = committed
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        let mut restored = committed.clone();
        let mut restored_copies = 0;
        for step in &mut restored.steps {
            let tag = step.tag();
            if is_hosted_variant(step)
                || step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
                || !tags.contains(&pinned_root_twin_tag(&tag))
            {
                continue;
            }
            if let Some(labels) = authored.get(&tag) {
                step.labels = labels.clone();
                restored_copies += 1;
            }
        }
        assert!(restored_copies > 0, "no host copy was restored");
        let lost = retire_host_guest_builds_when_twin_present(&mut restored)
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let expected = BTreeMap::from([
            (
                "build.manifest_guests".to_string(),
                vec!["full".to_string(), "portable".to_string()],
            ),
            (
                "privileged-build.manifest_guests".to_string(),
                vec!["full".to_string(), "privileged".to_string()],
            ),
        ]);
        assert_eq!(lost, expected);
        assert_eq!(
            labels_of(&restored, "build.manifest_guests"),
            ["hosted-portable"]
        );
    }

    /// Closure criterion 1 of dh-63c2n3: the cargo `full`, `portable` and
    /// `privileged` label selections run no host `test-harness build` node,
    /// and each lane's one build there is its pinned-root twin.
    #[test]
    fn local_label_selections_build_guests_only_in_the_pinned_root() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        for (label, lanes) in [
            ("full", &["portable", "privileged"][..]),
            ("portable", &["portable"][..]),
            ("privileged", &["privileged"][..]),
        ] {
            let selected = select_steps_by_labels(&committed, &[label.to_string()]).unwrap();
            let host_builds = selected
                .steps
                .iter()
                .filter(|step| {
                    step.cmd.contains("test-harness build")
                        && !step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ")
                })
                .map(Step::tag)
                .collect::<Vec<_>>();
            assert!(
                host_builds.is_empty(),
                "{label} runs host guest builds {host_builds:?}"
            );
            let mut builds = selected
                .steps
                .iter()
                .filter(|step| step.cmd.contains("test-harness build --lane "))
                .map(Step::tag)
                .collect::<Vec<_>>();
            builds.sort();
            let mut expected = lanes
                .iter()
                .map(|lane| match *lane {
                    "portable" => "build.manifest_guests_in_pinned_root".to_string(),
                    _ => "privileged-build.manifest_guests_in_pinned_root".to_string(),
                })
                .collect::<Vec<_>>();
            expected.sort();
            assert_eq!(builds, expected, "{label}");
        }
    }

    #[test]
    fn pressure_labels_mark_exactly_the_named_super_nodes() {
        // Synthetic: every named node present and super-labelled is
        // marked once; a missing or unlabelled node refuses.
        let steps: Vec<String> = PRESSURE_NODES
            .iter()
            .map(|tag| {
                let (group, job) = tag.split_once('.').unwrap();
                format!(
                    r#"{{"group":"{group}","job":"{job}","cmd":"true","labels":["super"],"timeout":1,"cpu_timeout":1,"hint":{{"rss_baseline_bytes":1,"hard_mem_max_bytes":1}}}}"#
                )
            })
            .collect();
        let text = format!(r#"{{"description":"","steps":[{}]}}"#, steps.join(","));
        let mut cfg = dag_from_json(&text).unwrap();
        materialize_pressure_labels(&mut cfg).unwrap();
        assert!(
            cfg.steps
                .iter()
                .all(|step| step.labels == [PRESSURE_LABEL.to_string(), "super".to_string()])
        );
        // Idempotent: marking twice changes nothing.
        materialize_pressure_labels(&mut cfg).unwrap();
        assert!(cfg.steps.iter().all(|step| step.labels.len() == 2));
        cfg.steps.remove(0);
        assert!(materialize_pressure_labels(&mut cfg).is_err());

        // Committed: the generated DAG carries exactly the named set.
        let committed = generated_dag();
        let marked: Vec<String> = committed
            .steps
            .iter()
            .filter(|step| step.labels.iter().any(|l| l == PRESSURE_LABEL))
            .map(|step| step.tag())
            .collect();
        let mut want: Vec<String> = PRESSURE_NODES.iter().map(|tag| tag.to_string()).collect();
        want.sort();
        let mut got = marked.clone();
        got.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn quick_super_producer_cpu_cap_covers_cold_build() {
        // Cold measurement 2026-11-04 (on the host recorded in docs/TESTING_ENVIRONMENTS.md under "Named measurement hosts", pristine worktree,
        // warm registry, width 16, host load 61-89): the producer
        // took 1319.02 user + 96.35 system CPU seconds over 147.6 s
        // wall. The musedraind front-door run at hermit 4627d1d9 was
        // CPU-killed above the former 1200 s cap in 126.53 s wall.
        // Project rule: cap is the next 300-second bucket above
        // 1.5x the largest observed use.
        const COLD_PEAK_CPU_SECONDS: f64 = 1415.37;
        let required = (COLD_PEAK_CPU_SECONDS * 1.5 / 300.0).ceil() as i64 * 300;
        assert!(
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS >= required,
            "quick/super producer CPU cap {} below 1.5x cold peak (needs {required})",
            crate::validation_dag_static::RUST_SCRIPT_PRODUCER_QUICK_SUPER_CPU_SECONDS
        );
    }

    fn owner(result_manifests: Vec<DagManifest>) -> Step {
        let text = r#"{"description":"","steps":[{"group":"e2e","job":"owner","cmd":"true","timeout":1,"cpu_timeout":1,"hint":{"rss_baseline_bytes":1,"hard_mem_max_bytes":1}}]}"#;
        let mut step = dag_from_json(text).unwrap().steps.remove(0);
        step.result_manifests = Some(
            result_manifests
                .into_iter()
                .map(ResultManifest::ManifestCell)
                .collect(),
        );
        step
    }

    /// An explicit root is canonicalized, so a relative one names the same
    /// tree from whatever working directory the test runs in, and a directory
    /// that is not a Hermit product root is refused naming each missing marker
    /// and the --root remedy. The root is built in a scratch directory, so the
    /// test depends on neither the test runner's working directory nor a
    /// compile-time CARGO_MANIFEST_DIR (Cargo and Buck differ in both).
    #[test]
    fn product_root_resolves_an_explicit_root_and_refuses_a_non_root_by_name() {
        let scratch = std::env::temp_dir().join(format!(
            "hermit-product-root-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&scratch).unwrap();
        let refusal = product_root(Some(&scratch)).unwrap_err();
        assert!(
            refusal.contains("is not a Hermit product root")
                && refusal.contains("it has no Cargo.toml, ci/manifest-plan/Cargo.toml, ci/dag/;")
                && refusal.contains("pass --root DIR"),
            "{refusal}"
        );
        // ci/dag as a file is still missing; the two files are present.
        fs::write(scratch.join("Cargo.toml"), "").unwrap();
        fs::create_dir_all(scratch.join("ci/manifest-plan")).unwrap();
        fs::write(scratch.join("ci/manifest-plan/Cargo.toml"), "").unwrap();
        fs::write(scratch.join("ci/dag"), "").unwrap();
        let refusal = product_root(Some(&scratch)).unwrap_err();
        assert!(
            refusal.contains("it has no ci/dag/;") && refusal.contains("pass --root DIR"),
            "{refusal}"
        );
        // With ci/dag a directory every marker is present: the scratch tree is a
        // product root by its absolute path, and by a relative path built from
        // this test's own working directory.
        fs::remove_file(scratch.join("ci/dag")).unwrap();
        fs::create_dir(scratch.join("ci/dag")).unwrap();
        let root = fs::canonicalize(&scratch).unwrap();
        assert_eq!(product_root(Some(&scratch)).unwrap(), root);
        let cwd = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let mut relative = std::path::PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative.push("..");
        }
        relative.push(root.strip_prefix("/").unwrap());
        assert!(relative.is_relative(), "{}", relative.display());
        assert_eq!(product_root(Some(&relative)).unwrap(), root);
        let absent = scratch.join("absent");
        let refusal = product_root(Some(&absent)).unwrap_err();
        assert!(
            refusal.starts_with(&format!("cannot resolve --root {}", absent.display()))
                && refusal.contains("pass --root DIR"),
            "{refusal}"
        );
        fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn freshness_is_exact_and_detects_every_contract_axis() {
        let baseline = r#"{
  "cmd": "run",
  "deps": ["build.x"],
  "labels": ["portable"],
  "cpu_timeout": 30,
  "result_manifests": [{"lane":"portable"}],
  "resource_caps": {"guest": 1}
}
"#;
        assert!(require_fresh(baseline, baseline).is_ok());
        for (from, to) in [
            ("\"run\"", "\"run changed\""),
            ("build.x", "build.y"),
            ("portable", "quick"),
            ("30", "31"),
            ("manifest", "manifest_changed"),
            ("\"guest\": 1", "\"guest\": 2"),
        ] {
            let changed = baseline.replacen(from, to, 1);
            assert!(
                require_fresh(baseline, &changed).is_err(),
                "mutation {from:?} passed"
            );
        }
    }

    /// The generated DAG, read from the committed ci/dag/validate.json compiled
    /// into this test binary. full_generator_refuses_static_artifact_mutations
    /// asserts that `generate` emits exactly these bytes, so the other tests read
    /// them rather than regenerating. Regenerating runs scripts/validate.rs, which
    /// outside validate (where it is prebuilt) rust-script compiles first: 67 s wall
    /// for a cold export at load ~265 on 2026-10-06, against nextest's 57 s limit.
    fn generated_dag() -> DagConfig {
        dag_from_json(include_str!("../../dag/validate.json")).unwrap()
    }

    #[test]
    fn generated_priorities_dispatch_checks_and_producers_first() {
        // Owner 5756: no artificial sequential dependencies; priorities
        // are dispatch hints among READY steps only. Cheap static checks
        // outrank build/setup producers, which outrank everything else;
        // the committed artifact carries exactly what step_priority
        // assigns, and no dependency is created or removed by it.
        let cfg = generated_dag();
        let mut saw_check = false;
        let mut saw_producer = false;
        for step in &cfg.steps {
            assert_eq!(
                step.priority,
                step_priority(step),
                "{} priority drifted from the generator rule",
                step.tag()
            );
            match step.group.as_str() {
                "check" | "lint" => {
                    saw_check = true;
                    assert_eq!(step.priority, CHECK_PRIORITY, "{}", step.tag());
                }
                "build" | "setup" => {
                    saw_producer = true;
                    assert_eq!(step.priority, PRODUCER_PRIORITY, "{}", step.tag());
                }
                "test" | "e2e" => assert_eq!(step.priority, 0, "{}", step.tag()),
                _ => {}
            }
        }
        assert!(saw_check && saw_producer);
    }

    #[test]
    fn generated_manifest_plan_steps_carry_the_measured_memory_cap() {
        // 2026-11-05: across 195 retained runs the median measured peak sat
        // AT the old 4 GiB hard cap (176 of 195 at >= 3.99 GiB, cgroup
        // memory.events `max` to 15032), so the true peak was censored; an
        // Fresh uncapped cold builds at this head (j8, fresh target,
        // cache-inclusive memory.peak): 5.00, 4.54 and 4.28 GiB, anonymous
        // at most 1.46 GiB polled. Baseline 5 GiB (worst observed). The
        // 2026-11-25 look-back over retained dagrun profiles then found
        // real-build peaks to 6.26 GB in this family (setup.manifest_plan
        // worst 6,258,323,456 B), so the shared hard cap is now 9 GiB (at
        // least 1.5x each node's worst uncensored peak), on the host step
        // and its pinned-root twin alike. setup.manifest_plan_on_host is
        // excluded: its spec records that the local twin's measurements do
        // not apply on the hosted-privileged runner.
        let cfg = generated_dag();
        let mut saw = false;
        for step in &cfg.steps {
            if matches!(
                step.job.as_str(),
                "manifest_plan" | "manifest_plan_in_pinned_root"
            ) {
                saw = true;
                assert_eq!(
                    step.hint.rss_baseline_bytes,
                    Some(5 * 1024 * 1024 * 1024),
                    "{}",
                    step.tag()
                );
                assert_eq!(
                    step.hint.hard_mem_max_bytes,
                    Some(9 * 1024 * 1024 * 1024),
                    "{}",
                    step.tag()
                );
            }
        }
        assert!(saw, "no setup.manifest_plan step in the generated DAG");
    }

    #[test]
    fn full_generator_refuses_static_artifact_mutations() {
        let root = crate::git_environment::checkout_root();
        let generated = canonical_text(&generate(&root).unwrap());
        let committed = include_str!("../../dag/validate.json");
        assert_eq!(committed, generated);
        for mutate in ["command", "dependency", "cap"] {
            let mut changed = dag_from_json(committed).unwrap();
            match mutate {
                "command" => changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == "quick.run_smoke")
                    .unwrap()
                    .cmd
                    .push_str(" --planted"),
                "dependency" => changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == "quick.run_smoke")
                    .unwrap()
                    .deps
                    .clear(),
                "cap" => changed.default_step_timeout += 1,
                _ => unreachable!(),
            }
            let changed = canonical_text(&changed);
            assert!(
                require_fresh(&changed, &generated).is_err(),
                "{mutate} mutation was accepted as fresh"
            );
        }
    }

    #[test]
    fn result_ownership_accepts_one_owner_and_refuses_zero_or_two() {
        let result = exact("applications/echo");
        let first = owner(vec![result.clone()]);
        assert_eq!(
            result_manifest_owner(std::slice::from_ref(&first), &result)
                .unwrap()
                .tag(),
            "e2e.owner"
        );
        assert!(
            result_manifest_owner(&[owner(Vec::new())], &result)
                .unwrap_err()
                .contains("no owning step")
        );
        let mut second = first.clone();
        second.job = "duplicate".into();
        assert!(
            result_manifest_owner(&[first, second], &result)
                .unwrap_err()
                .contains("multiple owning steps")
        );
    }

    #[test]
    fn result_owner_index_answers_exactly_what_result_manifest_owner_answers() {
        let selector =
            |category: &str, test: Option<&str>, mode: Option<&str>, backend: Option<&str>| {
                DagManifest {
                    lane: "portable".into(),
                    category: category.into(),
                    test: test.map(Into::into),
                    mode: mode.map(Into::into),
                    backend: backend.map(Into::into),
                }
            };
        let named = |job: &str, result_manifests: Vec<DagManifest>| {
            let mut step = owner(result_manifests);
            step.job = job.into();
            step
        };
        // Every wildcard shape, a duplicate selector inside one step, two
        // steps that overlap, the `manifest` fallback, and an explicit empty
        // list that must not fall back.
        let exact_echo = selector("applications", Some("echo"), Some("verify"), Some("ptrace"));
        let mut fallback = named("fallback", Vec::new());
        fallback.result_manifests = None;
        fallback.manifest = Some(selector("fallback", None, None, None));
        let mut explicit_empty = named("explicit_empty", Vec::new());
        explicit_empty.manifest = Some(selector("unowned", None, None, None));
        let steps = vec![
            named("exact", vec![exact_echo.clone(), exact_echo.clone()]),
            named(
                "any_test",
                vec![selector("applications", None, Some("run"), Some("kvm"))],
            ),
            named(
                "any_mode_backend",
                vec![selector("applications", Some("cat"), None, None)],
            ),
            named(
                "overlap",
                vec![selector("applications", Some("echo"), None, Some("ptrace"))],
            ),
            named(
                "any_mode",
                vec![selector("tools", Some("ls"), None, Some("kvm"))],
            ),
            fallback,
            explicit_empty,
        ];
        let mut results = Vec::new();
        for category in ["applications", "tools", "fallback", "unowned", ""] {
            for test in [Some("echo"), Some("cat"), Some("ls"), Some(""), None] {
                for mode in [Some("verify"), Some("run"), None] {
                    for backend in [Some("ptrace"), Some("kvm"), Some(""), None] {
                        results.push(selector(category, test, mode, backend));
                    }
                }
            }
        }
        let index = ResultOwnerIndex::new(&steps);
        let mut outcomes = BTreeSet::new();
        for result in &results {
            match (index.owner(result), result_manifest_owner(&steps, result)) {
                (Ok(indexed), Ok(scanned)) => {
                    assert!(std::ptr::eq(indexed, scanned), "{result:?}");
                    outcomes.insert("one owner");
                }
                (Err(indexed), Err(scanned)) => {
                    assert_eq!(indexed, scanned, "{result:?}");
                    for class in [
                        "no owning step",
                        "multiple owning steps",
                        "not an exact identity",
                    ] {
                        if scanned.contains(class) {
                            outcomes.insert(class);
                        }
                    }
                }
                (indexed, scanned) => panic!("{result:?}: index {indexed:?}, scan {scanned:?}"),
            }
        }
        assert_eq!(
            outcomes,
            BTreeSet::from([
                "one owner",
                "no owning step",
                "multiple owning steps",
                "not an exact identity",
            ])
        );
    }

    #[test]
    fn refresh_replaces_generated_mutations_but_preserves_static_edits() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let generated = committed.with_steps(
            committed
                .steps
                .iter()
                .filter(|step| generated_partition(step).is_some())
                .cloned()
                .collect(),
        );

        let mut generated_mutation = committed.clone();
        generated_mutation
            .steps
            .iter_mut()
            .find(|step| step.tag() == "compatprep.fixtures")
            .unwrap()
            .cmd
            .push_str(" --planted-generated-mutation");
        let refreshed =
            refresh_generated_partitions(generated_mutation, generated.clone()).unwrap();
        assert!(
            !refreshed
                .steps
                .iter()
                .find(|step| step.tag() == "compatprep.fixtures")
                .unwrap()
                .cmd
                .contains("planted-generated-mutation")
        );

        let mut static_edit = committed;
        static_edit
            .steps
            .iter_mut()
            .find(|step| step.tag() == "quick.run_smoke")
            .unwrap()
            .description = "intentional static edit".into();
        let refreshed = refresh_generated_partitions(static_edit, generated).unwrap();
        assert_eq!(
            refreshed
                .steps
                .iter()
                .find(|step| step.tag() == "quick.run_smoke")
                .unwrap()
                .description,
            "intentional static edit"
        );
    }

    /// The compatibility website export refuses any text containing "/home/",
    /// and every finalized-proof carrier embeds the run's whole plan, so a
    /// node description that merely mentions that prefix breaks every site
    /// rebuild from a full plan. Name the offending field in the source and
    /// the committed DAG, then check the whole committed file, since the
    /// carrier holds every field. "/users/" is checked case-insensitively
    /// because the site's per-string owner-path pattern ignores case.
    #[test]
    fn no_dag_text_names_a_user_home_path() {
        fn refuse(origin: &str, field: &str, text: &str) {
            for needle in ["/home/", "/users/"] {
                let line = text
                    .lines()
                    .find(|line| line.to_ascii_lowercase().contains(needle));
                assert!(
                    line.is_none(),
                    "{origin}: {field} names {needle:?}: {}",
                    line.unwrap_or_default()
                );
            }
        }
        let text = include_str!("../../dag/validate.json");
        let committed = dag_from_json(text).unwrap();
        for (origin, dag) in [
            (
                "validation_dag_static",
                crate::validation_dag_static::config(),
            ),
            (OUTPUT, committed),
        ] {
            refuse(origin, "the DAG description", &dag.description);
            for step in &dag.steps {
                let tag = step.tag();
                refuse(origin, &format!("{tag} desc"), &step.desc);
                refuse(origin, &format!("{tag} description"), &step.description);
            }
        }
        refuse(OUTPUT, "the file", text);
    }

    /// The PMU analyze node retains exactly the ten other ignored
    /// integrations (the six refusal/workspace/timeout cases, the
    /// racewrite selfcheck regression, the race finder's fd_reuse
    /// case and the verdict change's two) plus the resume change's
    /// one and the undecodable-record refusal's one, while hello-race
    /// pinpointing and the race-candidates case are excluded for their
    /// tracked reasons.
    #[test]
    fn the_pmu_analyze_node_runs_the_ignored_analyze_integrations() {
        let source = include_str!("../../../hermit-cli/tests/analyze.rs");
        let cases = [
            "bisect_rejects_a_timed_out_replay",
            "analyze_stops_on_a_refused_trial",
            "analyze_ends_with_a_refused_target_run",
            "analyze_keeps_its_workspace_after_an_error",
            "analyze_cleans_up_when_a_signal_stops_it",
            "analyze_stops_a_run_whose_init_has_not_armed",
            "analyze_racewrite_nostdlib",
            // The race finder's.
            "analyze_names_the_close_racing_the_reused_descriptor",
            // The verdict change's.
            "bisect_exits_2_when_its_good_schedule_meets_the_target",
            "analyze_reports_a_target_met_without_chaos_as_reproduced_without_the_schedule",
            // The resume change's.
            "a_budget_ends_analyze_with_a_partial_report_that_resume_finishes",
            // The undecodable-record refusal's (analyze and bisect).
            "analyze_and_bisect_refuse_an_undecodable_stream_record_by_its_header",
            // The prefix boundary's recorded continuation.
            "a_recorded_prefix_continuation_carries_no_forged_address",
        ];
        for case in cases {
            assert!(
                source.contains(&format!("fn {case}()")),
                "{case} is not in hermit-cli/tests/analyze.rs"
            );
        }
        assert!(source.contains("fn analyze_hello_race()"));
        // The excluded race-candidates case stays in the source as a
        // hand-runnable ignored test (dh-zr6yo tracks its re-inclusion).
        assert!(
            source
                .contains("fn analyze_checks_the_race_candidates_and_says_what_each_edit_moved()"),
            "excluded rpc case must remain in hermit-cli/tests/analyze.rs"
        );
        let expected_filter = cases
            .iter()
            .map(|case| format!("test(={case})"))
            .collect::<Vec<_>>()
            .join(" | ");
        for (origin, dag) in [
            (
                "validation_dag_static",
                crate::validation_dag_static::config(),
            ),
            (
                OUTPUT,
                dag_from_json(include_str!("../../dag/validate.json")).unwrap(),
            ),
        ] {
            let step = dag
                .steps
                .iter()
                .find(|step| step.tag() == "super.pmu_analyze_hello_race_stress_calibrated_skid")
                .unwrap();
            assert_eq!(step.cmd.matches(" -E '").count(), 1, "{origin}");
            let (_, filter_tail) = step.cmd.rsplit_once(" -E '").unwrap();
            assert_eq!(
                filter_tail,
                format!("{expected_filter}' -- --ignored"),
                "{origin}"
            );
            assert!(
                !step.env.contains_key("NEXTEST_EXPECTED_EXECUTED"),
                "{origin}: counted populations are census-guarded, never pinned"
            );
            assert!(
                !step.cmd.contains("test(=analyze_hello_race)"),
                "{origin}: excluded hello-race must not run"
            );
            assert!(
                !step.cmd.contains(
                    "test(=analyze_checks_the_race_candidates_and_says_what_each_edit_moved)"
                ),
                "{origin}: excluded race-candidates case must not run"
            );
            assert!(
                step.description.contains("dh-zr6yo"),
                "{origin}: missing race-candidates exclusion tracking"
            );
            assert!(
                step.description
                    .contains("https://github.com/rrnewton/hermit/issues/5115"),
                "{origin}: missing exclusion reason"
            );
            for case in cases {
                assert!(
                    step.description.contains(case),
                    "{origin}: {case} description"
                );
            }
        }
    }

    /// This guest spins without committing calls: only a PMU preemption
    /// ends its slice. Both authored and generated DAGs must select it in
    /// the PMU lane and exclude it from the ordinary CLI lanes.
    #[test]
    fn fair_continuation_cli_case_runs_only_with_pmu() {
        let case = "a_fair_continuation_does_not_hand_a_spinner_a_timeslice_per_write";
        for (origin, dag) in [
            (
                "validation_dag_static",
                crate::validation_dag_static::config(),
            ),
            (
                OUTPUT,
                dag_from_json(include_str!("../../dag/validate.json")).unwrap(),
            ),
        ] {
            for tag in ["test.cli", "test.cli_on_host"] {
                let step = dag.steps.iter().find(|step| step.tag() == tag).unwrap();
                assert!(
                    step.cmd.contains(&format!("--skip {case}")),
                    "{origin}: {tag}"
                );
            }
            let pmu = dag
                .steps
                .iter()
                .find(|step| step.tag() == "privileged-test.pmu_cli_cases")
                .unwrap();
            assert!(
                pmu.cmd.contains(&format!("test(={case})")),
                "{origin}: PMU filter"
            );
            assert!(
                !pmu.cmd.contains(&format!("--skip {case}")),
                "{origin}: PMU skip"
            );
            assert!(pmu.description.contains(case), "{origin}: PMU description");
        }
    }

    /// Authored filtersets are command text, so nothing parses them until a
    /// node runs: an extra closing paren shipped in the PMU integration
    /// filter, and a renamed v3 case kept its old name in the node that
    /// requires the host to qualify. Both are cheap to refuse here.
    #[test]
    fn authored_filtersets_balance_and_the_v3_case_keeps_its_current_name() {
        let dag = crate::validation_dag_static::config();
        let mut filters = 0;
        for step in &dag.steps {
            for tail in step.cmd.split(" -E '").skip(1) {
                let filter = tail.split('\'').next().unwrap();
                filters += 1;
                let mut depth = 0i32;
                for byte in filter.bytes() {
                    match byte {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    assert!(depth >= 0, "{}: {filter}", step.tag());
                }
                assert_eq!(depth, 0, "{}: {filter}", step.tag());
            }
        }
        assert!(filters > 0);
        // The PMU node and the ordinary node's exclusion stay complements,
        // apart from the one DBT case the ordinary description names.
        let cases = |tag: &str| {
            let step = dag.steps.iter().find(|s| s.tag() == tag).unwrap();
            step.cmd
                .split("test(=")
                .skip(1)
                .filter_map(|tail| tail.split(')').next())
                .map(str::to_string)
                .collect::<BTreeSet<_>>()
        };
        let pmu = cases("test.pmu_integration_cases");
        let excluded = cases("test.hermit_integration");
        assert!(
            pmu.is_subset(&excluded),
            "{:?}",
            pmu.difference(&excluded).collect::<Vec<_>>()
        );
        assert_eq!(
            excluded.difference(&pmu).collect::<Vec<_>>(),
            ["ppoll_waits_use_nonblocking_probes_and_verify"]
        );
        // The renamed cache case runs where v3 is required, under its
        // current name, and stays in the portable CLI selection behind its
        // runtime named skip, as the v3 node's description decides.
        let case = "cpu_profile_v3_caches_a_decided_verdict_per_boot";
        let v3 = dag
            .steps
            .iter()
            .find(|s| s.tag() == "privileged-cpuid.cpu_profile_v3")
            .unwrap();
        assert!(v3.cmd.contains(&format!("test(={case})")), "{}", v3.cmd);
        assert_eq!(
            v3.env
                .get("HERMIT_TEST_REQUIRE_CPU_PROFILE_V3")
                .map(String::as_str),
            Some("1")
        );
        for tag in ["test.cli", "test.cli_on_host"] {
            let step = dag.steps.iter().find(|s| s.tag() == tag).unwrap();
            assert!(!step.cmd.contains(&format!("--skip {case}")), "{tag}");
        }
        assert!(
            dag.steps.iter().all(|s| !s
                .cmd
                .contains("cpu_profile_v3_qualifies_the_host_once_and_reuses_the_verdict")),
            "the stale v3 name must not select anything"
        );
    }

    #[test]
    fn steps_sharing_a_result_file_never_run_in_one_run_type() {
        // e2e.manifest_compat, portablecompat.manifest_compat,
        // supercompat.manifest_compat, rrcompat.manifest_compat,
        // e2e.manifest_compat_on_host and the full-buck-e2e import twin
        // e2e.manifest_compat_buck all write
        // $E2E_RESULT_ROOT/portable/manifest_compat/results.jsonl. That is safe
        // only while no run type selects two of them: a run selects one label,
        // so their label sets must be non-empty and pairwise disjoint.
        let dag = generated_dag();
        let mut writers: BTreeMap<String, Vec<&Step>> = BTreeMap::new();
        for step in &dag.steps {
            for flag in ["--results", "--junit"] {
                if let Some((_, rest)) = step.cmd.split_once(&format!("{flag} \"")) {
                    let path = rest.split('"').next().unwrap().to_string();
                    writers.entry(path).or_default().push(step);
                }
            }
        }
        let shared = writers
            .get("$E2E_RESULT_ROOT/portable/manifest_compat/results.jsonl")
            .map_or(0, Vec::len);
        assert_eq!(
            shared, 6,
            "the five core manifest_compat buckets and the Buck import twin share one result file \
             (sabrecompat.manifest_compat moved to the patching owner with the split)"
        );
        for (path, steps) in &writers {
            for (index, first) in steps.iter().enumerate() {
                for second in &steps[index + 1..] {
                    assert!(
                        !first.labels.is_empty()
                            && !second.labels.is_empty()
                            && !first
                                .labels
                                .iter()
                                .any(|label| second.labels.contains(label)),
                        "{} and {} both write {path} and can run in one run type ({:?} vs {:?})",
                        first.tag(),
                        second.tag(),
                        first.labels,
                        second.labels
                    );
                }
            }
        }
    }

    #[test]
    fn new_plans_never_request_a_ptrace_parity_reference() {
        let root = crate::git_environment::checkout_root();
        let dag = generated_dag();
        assert_eq!(
            dag.steps
                .iter()
                .filter(|step| step.cmd.contains("--parity-reference"))
                .map(|step| step.tag())
                .collect::<Vec<_>>(),
            Vec::<String>::new(),
            "https://github.com/rrnewton/hermit/issues/3301 removed the ptrace reference run from every generated step"
        );
        // The former parity selectors were folded into the c-programs pair
        // (slice S6 of https://github.com/rrnewton/hermit/issues/3301). That
        // pair keeps its width and resources, carries no reference flag, and
        // fails closed on an empty selection.
        for retired in [
            "e2e.manifest_backend_parity_c",
            "e2e.manifest_backend_parity_c_on_host",
        ] {
            assert!(
                dag.steps.iter().all(|step| step.tag() != retired),
                "{retired} must stay folded into c-programs"
            );
        }
        // The hosted selector also omits KVM, liteinst and in-guest-trap
        // cells: GitHub-hosted runners have no PMU and no CPUID faulting
        // (HOSTED_PORTABLE_EXCLUDED_BACKENDS).
        let selectors = [
            (
                "e2e.manifest_c_programs",
                "--category c-programs --ci-only --prebuilt --results",
            ),
            (
                "e2e.manifest_c_programs_on_host",
                "--category c-programs --ci-only --prebuilt --exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap --results",
            ),
        ];
        for (tag, selector_argv) in selectors {
            let step = dag.steps.iter().find(|step| step.tag() == tag).unwrap();
            assert!(step.cmd.contains(selector_argv), "{tag}");
            assert!(!step.cmd.contains("--allow-empty"));
            assert_eq!(step.jobs_flag.as_deref(), Some("--jobs"));
            assert_eq!(step.hint.preferred_inner_jobs, Some(8));
            let selector = step.manifest.as_ref().unwrap();
            assert_eq!(selector.lane, "portable");
            assert_eq!(selector.category, "c-programs");
            assert_eq!(selector.test, None);
            assert_eq!(selector.mode, None);
            assert_eq!(selector.backend, None);
            assert_eq!(step.hint.resources.get("manifest_guest"), Some(&8));
            assert!(!step.cmd.contains("--probe-disabled"));
        }
        // A planted reference flag on either selector is refused by the
        // generator's own invariants, with the reason named.
        let cells = expected_cells(&root).unwrap();
        assert_invariants(&dag, &cells).unwrap();
        for (tag, _) in selectors {
            let mut planted = dag.clone();
            let step = planted
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(step.cmd.matches(" --results ").count(), 1);
            step.cmd = step
                .cmd
                .replace(" --results ", " --parity-reference ptrace --results ");
            assert_eq!(
                assert_invariants(&planted, &cells).unwrap_err(),
                format!(
                    "{tag} passes --parity-reference; backend parity no longer decides a validation outcome (https://github.com/rrnewton/hermit/issues/3301)"
                )
            );
        }
    }

    /// Exactly the committed steps that run buck2 hold the one buck_daemon unit, in both
    /// directions: a Buck step that drops it, a step that holds it but runs no buck2, and a
    /// cap other than 1 are each refused by name.
    #[test]
    fn exactly_the_buck_steps_take_the_one_buck_daemon_unit() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_invariants(&committed, &cells).unwrap();
        assert_eq!(committed.resource_caps.get(BUCK_DAEMON_RESOURCE), Some(&1));
        let holders: BTreeSet<String> = committed
            .steps
            .iter()
            .filter(|step| step.hint.resources.get(BUCK_DAEMON_RESOURCE) == Some(&1))
            .map(|step| step.tag())
            .collect();
        // The three committed steps that run buck2. e2e.buck_stage stages with Cargo, and the
        // E2E publishers only install the verified binary.
        assert_eq!(
            holders,
            BTreeSet::from([
                "build.buck_release_artifact".to_string(),
                "build.reverie_buck".to_string(),
                "e2e.buck_cells".to_string(),
            ])
        );
        for tag in [
            "build.reverie_buck",
            "e2e.buck_cells",
            "build.buck_release_artifact",
        ] {
            let mut planted = committed.clone();
            planted
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .expect("the committed DAG should have this Buck step")
                .hint
                .resources
                .remove(BUCK_DAEMON_RESOURCE);
            let error = assert_invariants(&planted, &cells).unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "{tag} reaches a Buck entry point but its buck_daemon units are None"
                )),
                "{error}"
            );
        }
        for tag in ["e2e.buck_stage", "build.e2e_artifact_in_pinned_root"] {
            let mut planted = committed.clone();
            planted
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .expect("the committed DAG should have this step")
                .hint
                .resources
                .insert(BUCK_DAEMON_RESOURCE.into(), 1);
            let error = assert_invariants(&planted, &cells).unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "{tag} reaches no Buck entry point but its buck_daemon units are Some(1)"
                )),
                "{error}"
            );
        }
        let mut planted = committed.clone();
        planted.resource_caps.insert(BUCK_DAEMON_RESOURCE.into(), 2);
        let error = assert_invariants(&planted, &cells).unwrap_err();
        assert!(
            error.starts_with("top-level validation policy changed"),
            "{error}"
        );
    }

    /// The command text decides it: validate-node in every form but --stage-only, the
    /// harvest, and the release build, but not the release install.
    #[test]
    fn buck_entry_points_are_the_commands_that_run_buck2() {
        for cmd in [
            "./ci/buck-e2e/validate-node --cells-only",
            "./ci/buck-e2e/validate-node",
            "case x in buck) ./ci/harvest-reverie-buck.sh ;; esac",
            "./ci/buck-e2e/measure-release-build ./scripts/build-buck-release.rs --validate-dag-build --dotslash x",
        ] {
            assert!(reaches_buck_entry_point(cmd), "{cmd} runs buck2");
        }
        for cmd in [
            "./ci/buck-e2e/validate-node --stage-only",
            "buck) ./scripts/build-buck-release.rs --validate-dag-install && x ;;",
            "./ci/run-nextest-counted.sh -p hermit-run",
        ] {
            assert!(!reaches_buck_entry_point(cmd), "{cmd} runs no buck2");
        }
    }

    /// GitHub-hosted runners have no PMU and no CPUID faulting, so the
    /// hosted-portable profile omits KVM, liteinst and in-guest-trap cells from
    /// every command, owned result, and expected population, while the local
    /// profiles keep requiring them.
    #[test]
    fn hosted_portable_omits_the_excluded_backends_everywhere_and_locally_keeps_them() {
        assert_eq!(
            HOSTED_PORTABLE_EXCLUDED_BACKENDS,
            ["kvm", "liteinst", "in-guest-trap"]
        );
        let flags = hosted_portable_exclusion_flags();
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        let excluded = |cell: &DagManifest| hosted_portable_excludes(cell);
        let portable = expected_for_label("portable", &cells);
        let hosted = expected_for_label(HOSTED_PORTABLE_LABEL, &cells);
        let omitted = portable.iter().filter(|cell| excluded(cell)).count();
        assert!(omitted > 0, "the corpus has no portable cell to omit");
        // Each excluded backend has portable cells, so no part of the
        // exclusion is vacuous.
        for backend in HOSTED_PORTABLE_EXCLUDED_BACKENDS {
            assert!(
                portable
                    .iter()
                    .any(|cell| cell.backend.as_deref() == Some(*backend)),
                "the corpus has no portable {backend} cell to omit"
            );
        }
        assert_eq!(hosted.len() + omitted, portable.len());
        assert!(hosted.iter().all(|cell| !excluded(cell)));
        assert!(
            expected_for_label("full", &cells)
                .iter()
                .any(|cell| excluded(cell)),
            "the local full profile must still require the excluded backends' cells"
        );

        let owned = |step: &Step| {
            step.effective_result_manifests()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut hosted_owned = 0;
        let mut local_omitted = 0;
        for step in committed
            .steps
            .iter()
            .filter(|step| step.manifest.is_some() && step.labels == [HOSTED_PORTABLE_LABEL])
        {
            let category = &step.manifest.as_ref().unwrap().category;
            assert!(
                step.cmd
                    .contains(&format!("{}{flags} ", manifest_selector_flags(category))),
                "{}: {}",
                step.tag(),
                step.cmd
            );
            assert_eq!(
                step.cmd.matches("--exclude-backend").count(),
                HOSTED_PORTABLE_EXCLUDED_BACKENDS.len(),
                "{}: {}",
                step.tag(),
                step.cmd
            );
            let local_tag = step
                .tag()
                .strip_suffix(HOSTED_VARIANT_SUFFIX)
                .unwrap()
                .to_string();
            let local = committed
                .steps
                .iter()
                .find(|candidate| candidate.tag() == local_tag)
                .unwrap();
            assert!(!local.cmd.contains("--exclude-backend"), "{local_tag}");
            let hosted_cells = owned(step);
            let local_cells = owned(local);
            assert!(
                hosted_cells.iter().all(|cell| !excluded(cell)),
                "{}",
                step.tag()
            );
            assert_eq!(
                hosted_cells,
                local_cells
                    .iter()
                    .filter(|cell| !excluded(cell))
                    .cloned()
                    .collect::<Vec<_>>(),
                "{}",
                step.tag()
            );
            hosted_owned += hosted_cells.len();
            local_omitted += local_cells.len() - hosted_cells.len();
        }
        assert_eq!(hosted_owned, hosted.len());
        assert_eq!(local_omitted, omitted);
        let scorecard = |tag: &str| {
            committed
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap()
                .cmd
                .clone()
        };
        assert!(
            scorecard("scorecard.compatibility_on_host").ends_with(&format!(
                "verify-results --results \"$E2E_RESULT_ROOT\" --lanes portable{flags}"
            ))
        );
        assert!(scorecard("scorecard.compatibility").ends_with("--lanes portable"));

        let mut planted = committed.clone();
        let step = planted
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_c_programs_on_host")
            .unwrap();
        step.cmd = step.cmd.replace(&flags, "");
        assert_eq!(
            assert_invariants(&planted, &cells).unwrap_err(),
            "hosted-portable step(s) do not carry the backend exclusion `--exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap` exactly once: e2e.manifest_c_programs_on_host"
        );
        let mut planted = committed.clone();
        let step = planted
            .steps
            .iter_mut()
            .find(|step| step.tag() == "scorecard.compatibility_on_host")
            .unwrap();
        step.cmd = step.cmd.replace(&flags, "");
        assert_eq!(
            assert_invariants(&planted, &cells).unwrap_err(),
            "hosted-portable step(s) do not carry the backend exclusion `--exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap` exactly once: scorecard.compatibility_on_host"
        );

        // A repeated exclusion still contains the anchored substring, but
        // `test-harness` refuses it ("--exclude-backend kvm was given twice"),
        // so the step would fail when run. The invariant counts the flag.
        for (tag, anchor) in [
            (
                "e2e.manifest_bin_c_on_host",
                "--prebuilt --exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap",
            ),
            (
                "scorecard.compatibility_on_host",
                "--lanes portable --exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap",
            ),
        ] {
            let mut planted = committed.clone();
            let step = planted
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(step.cmd.matches(anchor).count(), 1, "{tag}");
            step.cmd = step
                .cmd
                .replace(anchor, &format!("{anchor} --exclude-backend kvm"));
            assert_eq!(
                step.cmd.matches("--exclude-backend kvm").count(),
                2,
                "{tag}"
            );
            assert_eq!(
                assert_invariants(&planted, &cells).unwrap_err(),
                format!(
                    "hosted-portable step(s) do not carry the backend exclusion `--exclude-backend kvm --exclude-backend liteinst --exclude-backend in-guest-trap` exactly once: {tag}"
                )
            );
        }

        // The shell consumers of ci/expected-e2e-plan.json apply the same list.
        let filter = format!(
            "select(.lane == \"portable\"{})",
            HOSTED_PORTABLE_EXCLUDED_BACKENDS
                .iter()
                .map(|backend| format!(" and .backend != \"{backend}\""))
                .collect::<String>()
        );
        for (path, text) in [
            (
                ".github/workflows/ci-portable.yml",
                include_str!("../../../.github/workflows/ci-portable.yml"),
            ),
            (
                "ci/check-shard-coverage.sh",
                include_str!("../../check-shard-coverage.sh"),
            ),
            (
                "ci/hermetic/run-split-validate.sh",
                include_str!("../../hermetic/run-split-validate.sh"),
            ),
        ] {
            assert_eq!(
                text.matches(&filter).count(),
                1,
                "{path} must apply `{filter}` once"
            );
            assert!(
                !text.contains("[.cells[] | select(.lane == \"portable\")]")
                    && !text.contains("[.cells[] | select(.lane == \"portable\")\n"),
                "{path} still counts the unfiltered portable population"
            );
        }
    }

    #[test]
    fn hosted_selection_is_complete_and_excludes_local_pinned_root_steps() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let selected =
            select_steps_by_labels(&committed, &[HOSTED_PORTABLE_LABEL.to_string()]).unwrap();
        // 67 since test.liteinst_strict_on_host was retired with the LiteInst
        // host hybrid (https://github.com/rrnewton/hermit/issues/3520);
        // 68 since test.detcore_time_on_host was enrolled;
        // 67 since check.backend_parity_suites_on_host was retired with
        // tests/backend-parity (slice S13 of
        // https://github.com/rrnewton/hermit/issues/3301); 68 since
        // check.e9patch_corpus was added when the e9patch corpus left
        // tests/backend-parity (also slice S13);
        // 67 since the 189 per-program compat.<label>_on_host nodes were
        // folded into the one bucket e2e.manifest_compat_on_host (fold 1 of
        // https://github.com/rrnewton/hermit/issues/3448: 255 - 189 + 1);
        // 255 since check.script_unit_tests left check.lint_checks;
        // 254 since the one-build change of 2026-09-30 retired the hosted
        // copies of build.runtime_release and build.liteinst_runtime_release
        // (check.dbt_runtime_abi became check.dbt_runtime_abi_on_host);
        // 256 since selftest.scorecard_commands split from selftest.scorecard;
        // 255 since the five selftest.<name> nodes left gate.manifest
        // (https://github.com/rrnewton/hermit/issues/3381); 250 since
        // test.dbt_parity_on_host was retired (slice S13); 251 before.
        crate::dag_source_ownership::assert_profile_population(
            HOSTED_PORTABLE_LABEL,
            67,
            selected.steps.iter().map(Step::tag).collect(),
        )
        .unwrap();
        let legacy_variants = [
            "test.cli_on_host",
            "test.hermit_modes_on_host",
            "e2e.manifest_applications_on_host",
            "e2e.manifest_bin_c_on_host",
            "e2e.manifest_c_programs_on_host",
            "e2e.manifest_chaos_c_on_host",
            "e2e.manifest_data_handling_on_host",
            "e2e.manifest_debugger_c_on_host",
            "e2e.manifest_determinism_stress_c_on_host",
            "e2e.manifest_determinism_stress_on_host",
            "e2e.manifest_language_runtimes_on_host",
            "e2e.manifest_gvisor_on_host",
            "e2e.manifest_rr_on_host",
            "e2e.manifest_shared_futex_c_on_host",
            "e2e.manifest_system_utils_on_host",
            "e2e.manifest_util_c_on_host",
            "e2e.manifest_compat_on_host",
            "scorecard.compatibility_on_host",
        ];
        let shared_tests = [
            "app_strict_verify",
            "applications_e2e",
            "arbitrary_binaries",
            "command_strict_verify",
            "detcore_misc",
            "detcore_parallel",
            "detcore_time",
            "detcore_unit",
            "envelope_levels",
            "hermit_integration",
            "hermit_unit",
            "ignored_syscall_regressions",
            "regular_crates",
            "rr_suite_contract",
            "sabre_examples",
        ];
        // The strict compatibility corpus has no per-program node left: its
        // hosted twin is the manifest bucket listed above.
        assert!(
            committed
                .steps
                .iter()
                .all(|step| step.group != "compat"
                    || step.labels.iter().all(|label| label == "super"))
        );
        let mut new_variants = BTreeSet::new();
        new_variants.extend(shared_tests.map(|job| format!("test.{job}_on_host")));
        new_variants.extend([
            "build.e2e_artifact_on_host".into(),
            "build.workspace_on_host".into(),
            "check.dbt_runtime_abi_on_host".into(),
            "compatprep.fixtures_on_host".into(),
            "doc.doctests_on_host".into(),
            "doc.rustdoc_on_host".into(),
            "lint.clippy_on_host".into(),
            "check.script_unit_tests_on_host".into(),
        ]);
        // 23 since check.script_unit_tests_on_host took the hosted lane's copy
        // of check.script_unit_tests, with its longer hosted wall;
        // 22 since test.liteinst_strict_on_host was retired with the LiteInst
        // host hybrid (https://github.com/rrnewton/hermit/issues/3520);
        // 23 since test.detcore_time_on_host was enrolled;
        // 22 since check.backend_parity_suites_on_host was retired with
        // tests/backend-parity (slice S13 of
        // https://github.com/rrnewton/hermit/issues/3301);
        // 23 since the 189 compat.<label>_on_host nodes became the one
        // manifest bucket e2e.manifest_compat_on_host, counted with the other
        // bucket twins above (fold 1 of
        // https://github.com/rrnewton/hermit/issues/3448);
        // 212 before that, since test.dbt_parity_on_host was retired with its
        // pinned twin (also slice S13), and still 212 after the one-build
        // change of 2026-09-30 retired build.liteinst_runtime_release_on_host
        // and moved check.dbt_runtime_abi into the pinned root, which gave it
        // the hosted twin check.dbt_runtime_abi_on_host.
        assert_eq!(new_variants.len(), 23);
        let mut expected = legacy_variants
            .map(str::to_string)
            .into_iter()
            .collect::<BTreeSet<_>>();
        // 16 since e2e.manifest_compat_on_host replaced the per-program
        // compat.<label>_on_host nodes; 15 since
        // e2e.manifest_backend_parity_c_on_host was folded into
        // e2e.manifest_c_programs_on_host (slice S6 of
        // https://github.com/rrnewton/hermit/issues/3301).
        // 17 with e2e.manifest_rr_on_host, the first post-split extension
        // twin; 18 with e2e.manifest_gvisor_on_host.
        assert_eq!(expected.len(), 18);
        assert!(expected.is_disjoint(&new_variants));
        expected.extend(new_variants);
        expected.retain(|tag| crate::dag_source_ownership::is_admitted_core(tag));
        assert_eq!(
            selected
                .steps
                .iter()
                .filter(|step| is_hosted_variant(step))
                .map(Step::tag)
                .collect::<BTreeSet<_>>(),
            expected
        );
        assert!(selected.steps.iter().all(|step| {
            step.tag() != PINNED_ROOT_FETCH_TAG
                && !step.job.ends_with(PINNED_ROOT_TWIN_SUFFIX)
                && !step.cmd.contains("run-in-pinned-root.sh")
        }));
        assert_eq!(
            hosted_resource_tuples(&committed).unwrap(),
            HOSTED_RESOURCE_TUPLES
                .iter()
                .map(|(tag, resource, demand, capacity)| {
                    ((*tag).into(), (*resource).into(), *demand, *capacity)
                })
                .collect::<Vec<(String, String, i64, i64)>>(),
        );
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        for result in expected_for_label(HOSTED_PORTABLE_LABEL, &cells) {
            result_manifest_owner(&selected.steps, result).unwrap();
        }

        let mut planted_pinned_command = committed.clone();
        planted_pinned_command
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_applications_on_host")
            .unwrap()
            .cmd
            .push_str(" && ./ci/hermetic/run-in-pinned-root.sh");
        let error = assert_invariants(&planted_pinned_command, &cells).unwrap_err();
        assert!(error.contains("local pinned-root step"), "{error}");

        let mut planted_early_fetch = committed.clone();
        planted_early_fetch
            .steps
            .iter_mut()
            .find(|step| step.tag() == PINNED_ROOT_FETCH_TAG)
            .unwrap()
            .deps
            .clear();
        let error = assert_invariants(&planted_early_fetch, &cells).unwrap_err();
        assert!(
            error.contains("must depend exactly on pre.reverie_pin"),
            "{error}"
        );

        let mut planted_unconditional_proxy = committed.clone();
        planted_unconditional_proxy
            .steps
            .iter_mut()
            .find(|step| step.tag() == "pre.reverie_pin")
            .unwrap()
            .cmd = "with-proxy ./ci/run-reverie-pin-check.sh --repo \"$PWD\"".into();
        let error = assert_invariants(&planted_unconditional_proxy, &cells).unwrap_err();
        assert!(error.contains("portable proxy-when-present"), "{error}");

        let mut planted_missing_rust_script_dep = committed.clone();
        planted_missing_rust_script_dep
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_applications")
            .unwrap()
            .deps
            .retain(|dependency| dependency != "build.rust_scripts_in_pinned_root");
        let error = assert_invariants(&planted_missing_rust_script_dep, &cells).unwrap_err();
        assert!(
            error.ends_with(
                "lost their direct rust-script producer dependency: e2e.manifest_applications"
            ),
            "{error}"
        );
        // Since 2026-10-30 the compat bucket runs in the pinned root, so its
        // required producer is build.rust_scripts_in_pinned_root.
        let mut planted_missing_host_rust_script_dep = committed.clone();
        planted_missing_host_rust_script_dep
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_compat")
            .unwrap()
            .deps
            .retain(|dependency| dependency != "build.rust_scripts_in_pinned_root");
        let error = assert_invariants(&planted_missing_host_rust_script_dep, &cells).unwrap_err();
        assert!(
            error.ends_with(
                "lost their direct rust-script producer dependency: e2e.manifest_compat"
            ),
            "{error}"
        );

        let mut planted_stale_release = committed.clone();
        planted_stale_release
            .steps
            .iter_mut()
            .find(|step| step.tag() == "portablecompat.manifest_compat")
            .unwrap()
            .env
            .insert("HERMIT_BIN".into(), "target/release/hermit".into());
        let error = assert_invariants(&planted_stale_release, &cells).unwrap_err();
        assert!(
            error.starts_with("portablecompat.manifest_compat must run HERMIT_BIN="),
            "{error}"
        );

        let mut planted_coverage_loss = committed;
        planted_coverage_loss
            .steps
            .iter_mut()
            .find(|step| step.tag() == "check.dagrun_naming")
            .unwrap()
            .labels
            .retain(|label| label != HOSTED_PORTABLE_LABEL);
        let error = assert_invariants(&planted_coverage_loss, &cells).unwrap_err();
        let source_direct =
            crate::dag_source_ownership::source_profile(HOSTED_PORTABLE_LABEL, true, false)
                .unwrap();
        let mut missing_direct = source_direct.clone();
        assert!(missing_direct.remove("check.dagrun_naming"));
        let expected_error = format!(
            "{HOSTED_PORTABLE_LABEL} core direct source owners changed: expected={source_direct:?}, actual={missing_direct:?}"
        );
        assert!(
            // Losing one declared core owner must report the exact changed owner sets.
            error == expected_error,
            "{error}"
        );
    }

    #[test]
    fn hosted_nextest_selections_keep_local_cases_and_failure_limits() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let mut checked = BTreeSet::new();
        for hosted in committed.steps.iter().filter(|step| {
            step.group == "test"
                && step.job.ends_with(HOSTED_VARIANT_SUFFIX)
                && step.cmd.contains("run-nextest-counted.sh")
        }) {
            let local_tag = hosted
                .tag()
                .strip_suffix(HOSTED_VARIANT_SUFFIX)
                .unwrap()
                .to_owned();
            checked.insert(local_tag.clone());
            let local = committed
                .steps
                .iter()
                .find(|step| step.tag() == local_tag)
                .unwrap();
            let payload = |step: &Step| -> String {
                if step.cmd.starts_with("./ci/hermetic/run-in-pinned-root.sh ") {
                    let argv = shell_words::split(&step.cmd).unwrap();
                    let boundary = argv.iter().position(|arg| arg == "--").unwrap();
                    assert_eq!(argv[boundary + 3], PINNED_ROOT_COMMAND_GUARD);
                    argv[boundary + 5].clone()
                } else {
                    step.cmd.clone()
                }
            };
            let local_payload = payload(local);
            // The local Hermit integration node runs in shards. Each runs the
            // hosted twin's command with the authored filter narrowed to its
            // own binaries; together they select every binary once. Each
            // counted node (shards and twin alike) is census-guarded on its
            // own listed IDs; no pinned total relates them any more.
            assert!(
                !hosted.env.contains_key("NEXTEST_EXPECTED_EXECUTED")
                    && !local.env.contains_key("NEXTEST_EXPECTED_EXECUTED"),
                "{} declares a retired Nextest count pin",
                hosted.tag()
            );
            let local_payload = if local_tag == HERMIT_INTEGRATION_TAG {
                let mut unsharded = BTreeSet::new();
                let mut selected = Vec::new();
                for shard_tag in hermit_integration_shard_tags() {
                    let shard = committed
                        .steps
                        .iter()
                        .find(|step| step.tag() == shard_tag)
                        .unwrap();
                    let shard_payload = payload(shard);
                    let (head, rest) = shard_payload.split_once(" -E '(").unwrap();
                    let (binaries, tail) = rest.split_once(") & (").unwrap();
                    let authored = tail.strip_suffix(")'").unwrap();
                    selected.extend(binaries.split(" | ").map(|term| {
                        term.strip_prefix("binary(=")
                            .and_then(|term| term.strip_suffix(')'))
                            .unwrap()
                            .to_owned()
                    }));
                    unsharded.insert(format!("{head} -E '{authored}'"));
                    assert_eq!(
                        shard.timeout, local.timeout,
                        "{shard_tag} changed its timeout"
                    );
                    assert_eq!(
                        shard.env.get(crate::nextest_binaries::SELECTION_ENV),
                        local.env.get(crate::nextest_binaries::SELECTION_ENV),
                        "{shard_tag} changed its prepared selection"
                    );
                    assert!(
                        !shard.env.contains_key("NEXTEST_EXPECTED_EXECUTED"),
                        "{shard_tag} declares a retired Nextest count pin"
                    );
                }
                assert_eq!(
                    Some(&selected),
                    local.integration_test_binaries.as_ref(),
                    "the Hermit integration shards must select every binary once, in order"
                );
                assert_eq!(
                    unsharded.len(),
                    1,
                    "the shards differ outside their binaries"
                );
                unsharded.pop_first().unwrap()
            } else {
                local_payload
            };
            let expected_host_payload = if local_tag == "test.regular_crates" {
                const PINNED: &str = "--calibration-launch-proof /run/hermit-nextest-launch.json";
                assert_eq!(local_payload.matches(PINNED).count(), 1);
                assert_eq!(hosted.cmd.matches("--calibration-host").count(), 1);
                assert!(local.deps.iter().any(|dep| dep == "build.rust_scripts"));
                // The hosted twin also excludes exactly the PMU-timer replay
                // cases, which the local selection must keep running.
                assert!(!local_payload.contains(" -E "));
                const SPLIT_FIXTURE: &str = "trace_replay_split_just_spin";
                assert!(
                    !HOSTED_PORTABLE_PMU_TIMER_REPLAY_TESTS.contains(&SPLIT_FIXTURE),
                    "the split fixture's comparisons must still run without a PMU"
                );
                assert!(!hosted.cmd.contains(SPLIT_FIXTURE));
                assert!(!local_payload.contains(SPLIT_FIXTURE));
                assert!(HOSTED_PORTABLE_PMU_TIMER_REPLAY_TESTS.iter().all(|name| {
                    !name.starts_with("split_trace::tests::")
                        && *name != "split_trace_coverage_failure_is_recorded_after_skid_retry"
                }));
                assert_eq!(
                    local_payload.matches(REGULAR_CRATES_SELECTION_END).count(),
                    1
                );
                local_payload
                    .replace(PINNED, "--calibration-host")
                    .replacen(
                        REGULAR_CRATES_SELECTION_END,
                        &format!(
                            "{REGULAR_CRATES_SELECTION_END}{}",
                            hosted_exclusion_filterset(HOSTED_PORTABLE_PMU_TIMER_REPLAY_TESTS)
                        ),
                        1,
                    )
            } else if local_tag == "test.cli" {
                // The hosted twin excludes exactly the CPUID-faulting cases,
                // by exact name, which the local selection must keep running:
                // no local filter names one, and no local substring --skip
                // matches one.
                let local_argv = shell_words::split(&local_payload).unwrap();
                assert!(!local_argv.iter().any(|arg| arg == "-E"));
                for name in HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS {
                    assert!(
                        !local_payload.contains(name),
                        "test.cli must keep running {name}"
                    );
                    for pattern in local_argv
                        .windows(2)
                        .filter(|pair| pair[0] == "--skip")
                        .map(|pair| &pair[1])
                    {
                        assert!(
                            !name.contains(pattern.as_str()),
                            "test.cli's --skip {pattern} skips {name}"
                        );
                    }
                }
                assert_eq!(local_payload.matches(" -- ").count(), 1);
                local_payload.replacen(
                    " -- ",
                    &format!(
                        "{} -- ",
                        hosted_exclusion_filterset(HOSTED_PORTABLE_CPUID_FAULTING_CLI_TESTS)
                    ),
                    1,
                )
            } else if local_tag == "test.hermit_unit" {
                // The hosted twin excludes exactly the forced-gate harness
                // rows, by exact name, which the local selection must keep
                // running: no local filter names one, and no local substring
                // --skip matches one.
                let local_argv = shell_words::split(&local_payload).unwrap();
                assert!(!local_argv.iter().any(|arg| arg == "-E"));
                for name in HOSTED_PORTABLE_CPUID_FAULTING_HERMIT_UNIT_TESTS {
                    assert!(
                        !local_payload.contains(name),
                        "test.hermit_unit must keep running {name}"
                    );
                    for pattern in local_argv
                        .windows(2)
                        .filter(|pair| pair[0] == "--skip")
                        .map(|pair| &pair[1])
                    {
                        assert!(
                            !name.contains(pattern.as_str()),
                            "test.hermit_unit's --skip {pattern} skips {name}"
                        );
                    }
                }
                assert_eq!(local_payload.matches(HERMIT_UNIT_ARGUMENTS).count(), 1);
                local_payload.replacen(
                    HERMIT_UNIT_ARGUMENTS,
                    &format!(
                        "{}{HERMIT_UNIT_ARGUMENTS}",
                        hosted_exclusion_filterset(
                            HOSTED_PORTABLE_CPUID_FAULTING_HERMIT_UNIT_TESTS
                        )
                    ),
                    1,
                )
            } else if local_tag == "test.rr_suite_contract" {
                // The hosted twin excludes exactly the PMU-timer rr cases,
                // which the local selection must keep running.
                assert!(!local_payload.contains(" -E "));
                for name in HOSTED_PORTABLE_PMU_TIMER_RR_TESTS {
                    assert!(
                        !local_payload.contains(name),
                        "test.rr_suite_contract must keep running {name}"
                    );
                }
                assert_eq!(local_payload.matches(RR_SUITE_SELECTION).count(), 1);
                local_payload.replacen(
                    RR_SUITE_SELECTION,
                    &format!(
                        "--test rr_suite{} -j 1",
                        hosted_exclusion_filterset(HOSTED_PORTABLE_PMU_TIMER_RR_TESTS)
                    ),
                    1,
                )
            } else {
                local_payload
            };
            assert_eq!(
                hosted.cmd,
                expected_host_payload,
                "{} changed its test selection",
                hosted.tag()
            );
            assert_eq!(
                hosted.timeout,
                local.timeout,
                "{} changed its timeout",
                hosted.tag()
            );
            assert_eq!(
                hosted.cpu_timeout,
                local.cpu_timeout,
                "{} changed its CPU timeout",
                hosted.tag()
            );
            assert_eq!(
                hosted.env.get(crate::nextest_binaries::SELECTION_ENV),
                local.env.get(crate::nextest_binaries::SELECTION_ENV),
                "{} changed {}",
                hosted.tag(),
                crate::nextest_binaries::SELECTION_ENV
            );
            // The hosted-only exclusions above are exact test(=NAME) terms:
            // each names at most one listed test, and the payload equality
            // just asserted leaves nothing else excluded. How many tests
            // that leaves is the census's business (listed IDs vs the last
            // landed population), not a pinned total here.
        }
        assert_eq!(
            checked,
            BTreeSet::from(
                [
                    "test.app_strict_verify",
                    "test.arbitrary_binaries",
                    "test.cli",
                    "test.command_strict_verify",
                    "test.detcore_misc",
                    "test.detcore_parallel",
                    "test.detcore_time",
                    "test.detcore_unit",
                    "test.hermit_integration",
                    "test.hermit_modes",
                    "test.hermit_unit",
                    "test.ignored_syscall_regressions",
                    "test.regular_crates",
                    "test.rr_suite_contract",
                ]
                .map(str::to_owned)
            ),
            // test.sabre_examples moved to the patching owner with the split.
            "every hosted Nextest selection must be compared to its local selection"
        );
        let local = committed
            .steps
            .iter()
            .find(|step| step.tag() == "e2e.manifest_c_programs")
            .unwrap();
        let hosted = committed
            .steps
            .iter()
            .find(|step| step.tag() == "e2e.manifest_c_programs_on_host")
            .unwrap();
        // 900 s covers the 104 folded backend-parity-c tests (slice S6 of
        // https://github.com/rrnewton/hermit/issues/3301); the two buckets
        // measured 128.62 s and 75.76 s of wall time in one run. 1080 since
        // 2026-11-02: 61 runs under concurrent validations peaked at 707 s
        // (step_limits.rs). 1450 since the cell wall derivation
        // (max(declared, min(8x CPU, 600))): two attempts of the largest
        // resolved cell wall at CPU 1.25x/wall 1.5x plus grace need 1412 s
        // (require_manifest_selection_headroom).
        assert_eq!(local.timeout, 1450);
        assert_eq!(hosted.timeout, local.timeout);
    }

    #[test]
    fn buck_e2e_extension_dropped_check_refuses_a_same_count_swap() {
        let exact: BTreeSet<String> = BUCK_E2E_EXTENSION_DROPPED
            .iter()
            .map(|tag| (*tag).to_string())
            .collect();
        check_buck_e2e_extension_dropped(&exact).unwrap();
        // Same count, one tag swapped for another extension tag: the
        // selection-derived check this replaces could not see this.
        let mut swapped = exact.clone();
        swapped.remove("e2e.manifest_rr");
        swapped.insert("build.reverie_buck".to_string());
        assert_eq!(swapped.len(), exact.len());
        let error = check_buck_e2e_extension_dropped(&swapped).unwrap_err();
        assert!(error.contains("e2e.manifest_rr"), "{error}");
        // A missing tag (smaller set) refuses too.
        let mut subset = exact.clone();
        subset.remove("e2e.manifest_gvisor");
        assert!(check_buck_e2e_extension_dropped(&subset).is_err());
    }

    // s1 is s0 plus the applications category: the same plan with every s0
    // node renamed to s1, plus the applications import twin. Its nodes are
    // labelled and named for s1, and a subset file is read only under its own
    // name.
    #[test]
    fn buck_s1_selection_is_s0_plus_the_applications_twin() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let s0 =
            BuckSubset::from_json("s0", include_str!("../../buck-e2e/subsets/s0.json")).unwrap();
        let s1 =
            BuckSubset::from_json("s1", include_str!("../../buck-e2e/subsets/s1.json")).unwrap();
        assert_eq!((&s1.lanes, &s1.backends), (&s0.lanes, &s0.backends));
        let mut categories = s0.categories.clone();
        categories.push("applications".into());
        categories.sort();
        let mut s1_categories = s1.categories.clone();
        s1_categories.sort();
        assert_eq!(s1_categories, categories);
        let plan: serde_json::Value =
            serde_json::from_str(include_str!("../../expected-e2e-plan.json")).unwrap();
        let backends = plan["cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cell| cell["backend"].as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        let selected_s0 = buck_subset_selection(&committed, &s0, &backends).unwrap();
        let selected_s1 = buck_subset_selection(&committed, &s1, &backends).unwrap();
        let renamed = selected_s0
            .steps
            .iter()
            .map(|step| step.tag().replace("_s0", "_s1"))
            .collect::<BTreeSet<_>>();
        let tags = selected_s1
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        assert!(renamed.is_subset(&tags), "{renamed:?} vs {tags:?}");
        assert_eq!(
            tags.difference(&renamed).cloned().collect::<Vec<_>>(),
            vec!["e2e.manifest_applications_buck_s1".to_string()]
        );
        for step in &selected_s1.steps {
            assert_eq!(step.labels, vec!["buck-s1".to_string()], "{}", step.tag());
            assert!(!step.tag().contains("s0"), "{}", step.tag());
            assert!(
                !step.description.contains("--buck-s0"),
                "{}: {}",
                step.tag(),
                step.description
            );
        }
        let records = selected_s1
            .steps
            .iter()
            .find(|step| step.tag() == "pre.buck_s1_records")
            .unwrap();
        assert!(
            records.cmd.contains("pre.buck_s1_records: "),
            "{}",
            records.cmd
        );
        // A subset file is read only under its own name, and only a known
        // subset is read at all.
        assert!(
            BuckSubset::from_json("s1", include_str!("../../buck-e2e/subsets/s0.json")).is_err()
        );
        assert!(
            BuckSubset::from_json("s9", include_str!("../../buck-e2e/subsets/s0.json")).is_err()
        );
    }

    // dagrun appends a step's inner-parallelism arguments to the END of its
    // command (dagrun::model::command_with_inner_jobs), so a recorded command
    // must keep its program last. Every s0 node is rendered as dagrun renders it
    // with 8 inner jobs, and every twin's rendered command runs against a stub
    // harness: the stub must see the appended arguments, the node must exit with
    // the stub's status, and the twin's record must hold that status.
    #[test]
    fn buck_s0_rendered_commands_keep_inner_jobs_on_the_program_and_record_its_status() {
        use std::os::unix::fs::PermissionsExt;
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let subset =
            BuckSubset::from_json("s0", include_str!("../../buck-e2e/subsets/s0.json")).unwrap();
        let plan: serde_json::Value =
            serde_json::from_str(include_str!("../../expected-e2e-plan.json")).unwrap();
        let backends = plan["cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cell| cell["backend"].as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        let selected = buck_subset_selection(&committed, &subset, &backends).unwrap();
        for step in &selected.steps {
            let rendered =
                dagrun::model::command_with_inner_jobs(step, &selected.default_jobs_flag, Some(8));
            assert!(
                rendered.starts_with(step.cmd.as_str()),
                "{}: dagrun no longer appends: {rendered}",
                step.tag()
            );
            // Nothing may end a command before the arguments dagrun appends.
            assert!(
                !step.cmd.trim_end().ends_with("exit $rc"),
                "{}: {}",
                step.tag(),
                step.cmd
            );
        }
        let twins = selected
            .steps
            .iter()
            .filter(|step| step.job.ends_with("_buck_s0"))
            .collect::<Vec<_>>();
        // The case the seat found: the c-programs twin declares --jobs 8, and
        // dagrun renders it with that count, unforced.
        let c_programs = twins
            .iter()
            .find(|step| step.tag() == "e2e.manifest_c_programs_buck_s0")
            .unwrap();
        assert_eq!(c_programs.jobs_flag.as_deref(), Some("--jobs"));
        assert_eq!(c_programs.hint.preferred_inner_jobs, Some(8));
        let real = dagrun::model::command_with_inner_jobs(
            c_programs,
            &selected.default_jobs_flag,
            c_programs.hint.preferred_inner_jobs,
        );
        assert!(real.ends_with(" --jobs 8"), "{real}");

        let fixture = std::env::temp_dir().join(format!("buck-s0-rendered-{}", std::process::id()));
        let bin = fixture.join("ci/buck-e2e/staged/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            fixture.join("ci/buck-e2e/staged/SOURCE_SHA"),
            format!("{}\n", "0".repeat(40)),
        )
        .unwrap();
        let harness = bin.join("test-harness");
        std::fs::write(
            &harness,
            "#!/bin/bash\nprintf '%s\\n' \"$@\" > \"$STUB_ARGV\"\n[ -z \"${STUB_SLEEP:-}\" ] || sleep \"$STUB_SLEEP\"\nexit \"$STUB_EXIT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o755)).unwrap();
        let state = fixture.join("run-buck-s0-1-2");
        std::fs::create_dir_all(&state).unwrap();
        let argv = fixture.join("argv");
        for twin in &twins {
            let tag = twin.tag();
            let rendered =
                dagrun::model::command_with_inner_jobs(twin, &selected.default_jobs_flag, Some(8));
            let appended = shell_words::split(&rendered[twin.cmd.len()..]).unwrap();
            assert!(
                !appended.is_empty(),
                "{tag}: nothing appended to {rendered}"
            );
            let record = state.join(format!("twin-status/{tag}.rc"));
            for status in [0, 3] {
                let _ = std::fs::remove_file(&argv);
                let _ = std::fs::remove_file(&record);
                let output = Command::new("bash")
                    .arg("-c")
                    .arg(&rendered)
                    .env("VALIDATE_RUN_STATE", &state)
                    .env("E2E_RESULT_ROOT", fixture.join("results"))
                    .env("STUB_ARGV", &argv)
                    .env("STUB_EXIT", status.to_string())
                    .current_dir(&fixture)
                    .output()
                    .expect("run bash");
                assert_eq!(
                    output.status.code(),
                    Some(status),
                    "{tag}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    std::fs::read_to_string(&record).unwrap(),
                    format!("{status}\n"),
                    "{tag}"
                );
                let seen = std::fs::read_to_string(&argv).unwrap();
                let seen = seen.lines().collect::<Vec<_>>();
                let tail = appended.iter().map(String::as_str).collect::<Vec<_>>();
                assert!(
                    seen.ends_with(&tail),
                    "{tag}: the harness saw {seen:?}, which does not end in {tail:?}"
                );
            }
            // Killed by dagrun: SIGTERM to the node's process group at a wall
            // or CPU breach or a cancellation, and SIGINT and SIGHUP alike.
            // The record holds the signal's status, never the 0 of the
            // command's earlier `export`.
            let results = fixture.join("results");
            for (signal, status) in [
                (libc::SIGTERM, 143),
                (libc::SIGINT, 130),
                (libc::SIGHUP, 129),
            ] {
                let _ = std::fs::remove_file(&record);
                let code = signal_group_once_started(
                    &rendered,
                    &[
                        ("VALIDATE_RUN_STATE", state.as_os_str()),
                        ("E2E_RESULT_ROOT", results.as_os_str()),
                        ("STUB_ARGV", argv.as_os_str()),
                        ("STUB_EXIT", std::ffi::OsStr::new("0")),
                        ("STUB_SLEEP", std::ffi::OsStr::new("60")),
                    ],
                    &fixture,
                    &argv,
                    signal,
                );
                assert_eq!(code, Some(status), "{tag}: signal {signal}");
                assert_eq!(
                    std::fs::read_to_string(&record).unwrap(),
                    format!("{status}\n"),
                    "{tag}: signal {signal}"
                );
            }
        }
        // The last node's wait refuses a killed twin's record: no verdict.
        let c_tag = c_programs.tag();
        let killed = signal_group_once_started(
            &real,
            &[
                ("VALIDATE_RUN_STATE", state.as_os_str()),
                ("E2E_RESULT_ROOT", fixture.join("results").as_os_str()),
                ("STUB_ARGV", argv.as_os_str()),
                ("STUB_EXIT", std::ffi::OsStr::new("0")),
                ("STUB_SLEEP", std::ffi::OsStr::new("60")),
            ],
            &fixture,
            &argv,
            libc::SIGTERM,
        );
        assert_eq!(killed, Some(143));
        let gate = Command::new("bash")
            .arg("-c")
            .arg(buck_no_cargo_wait_then_check(
                "gate.no_cargo_t",
                std::slice::from_ref(&c_tag),
                0,
            ))
            .env("VALIDATE_RUN_STATE", &state)
            .current_dir(&fixture)
            .output()
            .expect("run bash");
        let stderr = String::from_utf8_lossy(&gate.stderr);
        assert_eq!(gate.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "the import twin {c_tag} was killed by a signal (exit 143"
            )) && stderr.contains("no verdict"),
            "{stderr}"
        );
        std::fs::remove_dir_all(&fixture).expect("remove the rendered-command fixture");
        // A command that would drop or falsify its record is refused: any trap
        // of its own, the signal traps included, or an exec.
        for cmd in [
            "trap 'x' EXIT; y",
            "trap 'exit 0' TERM; y",
            "trap '' INT; y",
            "y; trap - HUP",
            "a; exec b",
        ] {
            assert!(refuse_record_breakers("t", cmd).is_err(), "{cmd}");
        }
        for cmd in [
            "a; \\exec b",
            "a; \"exec\" b",
            "eval 'exec b'",
            "x=exec; $x b",
            "source ./lib.sh; y",
        ] {
            assert!(refuse_record_breakers("t", cmd).is_err(), "{cmd}");
        }
        assert!(refuse_record_breakers("t", "harness run --exec-mode x").is_ok());
        // A trap planted in a committed twin's command is refused when the
        // selection is built, before the run could lose or falsify a record.
        let mut planted = committed.clone();
        let source = planted
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_c_programs_buck")
            .expect("the committed c-programs import twin");
        source.cmd = format!("trap '' TERM; {}", source.cmd);
        let refused = buck_subset_selection(&planted, &subset, &backends).unwrap_err();
        assert!(
            refused.contains("e2e.manifest_c_programs_buck_s0's command runs `trap`"),
            "{refused}"
        );
    }

    #[test]
    fn buck_recorder_sets_its_signal_traps_before_its_exit_trap_so_no_signal_records_zero() {
        let state = std::env::temp_dir().join(format!(
            "buck-recorder-order-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let dir = state
            .to_str()
            .expect("a UTF-8 temporary directory")
            .to_string();
        let record = state.join("t.rc");
        let recorded = recording_status("true", &dir, "t");
        let exit_trap_end = recorded.find("' EXIT; ").expect("an EXIT trap") + "' EXIT; ".len();
        // A signal at each point of the prologue, delivered deterministically:
        // the shell sends it to itself, and handles it before its next command.
        // It leaves no record or the signal's status, never the 0 of the
        // last completed command.
        let mut boundaries = vec![0];
        for marker in [" TERM; ", " INT; ", " HUP; "] {
            boundaries.push(recorded.find(marker).unwrap() + marker.len());
        }
        boundaries.push(exit_trap_end);
        for (signal, status) in [("TERM", 143), ("INT", 130), ("HUP", 129)] {
            for (at, &boundary) in boundaries.iter().enumerate() {
                let _ = std::fs::remove_file(&record);
                let spliced = format!(
                    "{}kill -s {signal} $$; {}",
                    &recorded[..boundary],
                    &recorded[boundary..]
                );
                let output = bash_with_default_signals(&spliced)
                    .output()
                    .expect("run bash");
                assert_ne!(output.status.code(), Some(0), "{signal} at {at}: {spliced}");
                match std::fs::read_to_string(&record) {
                    Ok(text) => assert_eq!(text, format!("{status}\n"), "{signal} at {at}"),
                    Err(error) => {
                        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
                        // Once the EXIT trap is set, a signal must be recorded.
                        assert!(
                            boundary < exit_trap_end,
                            "{signal} after the EXIT trap left no record"
                        );
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&state);
        // The order itself: every signal trap, then the EXIT trap, then the
        // command, last.
        assert!(
            recorded.starts_with(
                "trap 'exit 143' TERM; trap 'exit 130' INT; trap 'exit 129' HUP; trap 'rc=$?;"
            ),
            "{recorded}"
        );
        assert_eq!(&recorded[exit_trap_end..], "true");
    }

    #[test]
    fn buck_s0_selection_runs_no_cargo_and_judges_exactly_the_subset() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let subset =
            BuckSubset::from_json("s0", include_str!("../../buck-e2e/subsets/s0.json")).unwrap();
        let plan: serde_json::Value =
            serde_json::from_str(include_str!("../../expected-e2e-plan.json")).unwrap();
        let backends = plan["cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cell| cell["backend"].as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        let selected = buck_subset_selection(&committed, &subset, &backends).unwrap();
        let tags = selected.steps.iter().map(Step::tag).collect::<Vec<_>>();
        let mut expected = vec![
            "pre.buck_s0_records".to_string(),
            "pre.submodules".into(),
            "pre.reverie_pin".into(),
            "e2e.buck_s0".into(),
            "gate.manifest_s0".into(),
        ];
        for category in &subset.categories {
            expected.push(format!(
                "e2e.manifest_{}_buck_s0",
                category.replace('-', "_")
            ));
        }
        expected.push("gate.no_cargo_s0".into());
        assert_eq!(tags, expected);
        for step in &selected.steps {
            assert!(
                !runs_cargo(&step.cmd),
                "{} runs cargo: {}",
                step.tag(),
                step.cmd
            );
            assert_eq!(step.labels, vec![BUCK_S0_LABEL.to_string()]);
            // The refusing cargo shim is first on every node's PATH.
            assert!(
                step.cmd.starts_with(BUCK_S0_NO_CARGO_PATH),
                "{}: {}",
                step.tag(),
                step.cmd
            );
            for dep in &step.deps {
                assert!(tags.contains(dep), "{} needs unselected {dep}", step.tag());
            }
        }
        let excluded = backends
            .iter()
            .filter(|backend| !subset.backends.contains(*backend))
            .collect::<Vec<_>>();
        assert!(!excluded.is_empty());
        for twin in selected
            .steps
            .iter()
            .filter(|step| step.job.ends_with("_buck_s0"))
        {
            assert!(twin.cmd.contains(BUCK_S0_HARNESS), "{}", twin.cmd);
            for backend in &excluded {
                assert!(
                    twin.cmd.contains(&format!("--exclude-backend {backend}")),
                    "{} does not exclude {backend}",
                    twin.tag()
                );
            }
            assert_eq!(
                twin.deps,
                vec![
                    "e2e.buck_s0".to_string(),
                    "gate.manifest_s0".into(),
                    "pre.reverie_pin".into()
                ],
                "{}: its verdict waits on the cells, the gate and pre.reverie_pin",
                twin.tag()
            );
        }
        let pin = &selected.steps[2];
        assert_eq!(pin.tag(), "pre.reverie_pin");
        assert!(pin.cmd.contains(BUCK_S0_PIN_CHECK_ROOT), "{}", pin.cmd);
        assert!(
            BUCK_S0_PIN_CHECK_ROOT.contains("HERMIT_REVERIE_GRAPH_CACHE_ROOT="),
            "the graph cache follows its own variable, not CARGO_TARGET_DIR"
        );
        // One node stages and runs the cells beside the preflight, and waits
        // for the preflight's recorded exit statuses before any cell.
        assert_eq!(pin.deps, vec!["pre.submodules".to_string()]);
        let (submodules, node) = (&selected.steps[1], &selected.steps[3]);
        // Both the preflight and the node start only after the first node's
        // clear of an earlier execution's records.
        assert_eq!(node.deps, vec!["pre.buck_s0_records".to_string()]);
        assert_eq!(submodules.deps, vec!["pre.buck_s0_records".to_string()]);
        assert!(
            node.cmd.ends_with("./ci/buck-e2e/validate-node"),
            "{}",
            node.cmd
        );
        assert_eq!(
            node.env[BUCK_S0_AWAIT_PREFLIGHT_ENV],
            "pre.submodules pre.reverie_pin"
        );
        assert_eq!(
            node.env[BUCK_S0_AWAIT_PREFLIGHT_SECONDS_ENV],
            (submodules.timeout + pin.timeout).to_string()
        );
        assert_eq!(node.env[BUCK_STEP_WALL_ENV], node.timeout.to_string());
        // The daemon's scope is bounded by the node's CPU budget and the
        // measured memory, and the node is admitted for that memory.
        assert_eq!(
            node.env[BUCK_S0_DAEMON_CPU_SECONDS_ENV],
            node.cpu_timeout.to_string()
        );
        assert_eq!(
            node.env[BUCK_S0_DAEMON_MEMORY_MAX_ENV],
            BUCK_S0_DAEMON_MEMORY_MAX_BYTES.to_string()
        );
        assert_eq!(
            node.hint.rss_baseline_bytes,
            Some(BUCK_S0_DAEMON_MEMORY_MAX_BYTES)
        );
        // The gate runs after the node, with the staged harness, and refuses
        // on any refused cargo call.
        let gate = &selected.steps[4];
        assert_eq!(gate.deps, vec!["e2e.buck_s0".to_string()]);
        for needle in [BUCK_GATE_VALIDATE, BUCK_S0_CARGO_REFUSED_LOG] {
            assert!(
                gate.cmd.contains(needle),
                "gate lost {needle}: {}",
                gate.cmd
            );
        }
        // validate is the command's last program, and dagrun appends nothing
        // after it (gate.manifest's jobs_flag is empty), so no extra word
        // reaches the harness's parser.
        assert!(gate.cmd.ends_with(BUCK_GATE_VALIDATE), "{}", gate.cmd);
        assert_eq!(
            dagrun::model::command_with_inner_jobs(
                gate,
                &selected.default_jobs_flag,
                gate.hint.preferred_inner_jobs
            ),
            gate.cmd
        );
        // The full gate.manifest keeps the Cargo-built harness's whole
        // validate, the footprint check included.
        let full_gate = committed
            .steps
            .iter()
            .find(|step| step.tag() == "gate.manifest")
            .unwrap();
        assert!(
            full_gate
                .cmd
                .ends_with("; target/debug/test-harness validate"),
            "{}",
            full_gate.cmd
        );
        assert!(!full_gate.cmd.contains("--without-footprint-check"));
        for step in [submodules, pin] {
            assert!(
                step.cmd
                    .contains(&format!("{BUCK_S0_PREFLIGHT_STATUS_DIR}/{}.rc", step.tag())),
                "{}",
                step.cmd
            );
        }
        // validate-node reads the statuses where the preflight writes them,
        // and the daemon bounds the plan passes.
        let validate_node = include_str!("../../buck-e2e/validate-node");
        for needle in [
            BUCK_S0_AWAIT_PREFLIGHT_ENV,
            BUCK_S0_AWAIT_PREFLIGHT_SECONDS_ENV,
            "$VALIDATE_RUN_STATE/preflight/$tag.rc",
            BUCK_S0_DAEMON_MEMORY_MAX_ENV,
            BUCK_S0_DAEMON_CPU_SECONDS_ENV,
            "source \"$here/daemon-bound.sh\"",
        ] {
            assert!(
                validate_node.contains(needle),
                "validate-node lost {needle}"
            );
        }
        // The bound kills the daemon's scope after `buck2 kill`
        // (ci/buck-e2e/test-daemon-bound.sh runs its paths).
        assert!(include_str!("../../buck-e2e/daemon-bound.sh").contains("/cgroup.kill\""));
        // The shim finds the log from its own path, not from VALIDATE_RUN_STATE,
        // which the stage's fixture builds override and buck2 clears for cells.
        let shim = include_str!("../../buck-e2e/no-cargo/cargo");
        assert!(
            shim.contains(BUCK_S0_CARGO_REFUSED_LOG) && shim.contains(BUCK_S0_NO_CARGO_SHIM),
            "the shim writes the log the gates read"
        );
        assert!(!shim.contains("$VALIDATE_RUN_STATE"), "{shim}");
        assert!(BUCK_S0_NO_CARGO_PATH.contains(&format!("CARGO=\"$PWD/{BUCK_S0_NO_CARGO_SHIM}\"")));
        // The last node checks the log again after every twin. It waits for
        // each twin's recorded exit status instead of depending on the twins,
        // so a failed twin, whose dependents dagrun skips, does not leave the
        // no-cargo question without a verdict.
        let last = selected.steps.last().unwrap();
        let twin_steps = selected
            .steps
            .iter()
            .filter(|step| step.job.ends_with("_buck_s0"))
            .collect::<Vec<_>>();
        assert_eq!(last.tag(), "gate.no_cargo_s0");
        assert_eq!(last.deps, vec!["gate.manifest_s0".to_string()]);
        assert!(last.cmd.contains(BUCK_S0_CARGO_REFUSED_LOG), "{}", last.cmd);
        // The longest twin wall plus a minute, not the sum, so the gate stays
        // shorter than the cells node and inside gate.manifest's old wall.
        let wait_bound = twin_steps.iter().map(|step| step.timeout).max().unwrap() + 60;
        let cells_node = selected
            .steps
            .iter()
            .find(|step| step.tag() == "e2e.buck_s0")
            .unwrap();
        assert!(
            last.timeout < cells_node.timeout,
            "{} >= {}",
            last.timeout,
            cells_node.timeout
        );
        assert!(
            last.cmd
                .contains(&format!("deadline=$((SECONDS + {wait_bound}))")),
            "{}",
            last.cmd
        );
        assert!(
            last.timeout > wait_bound,
            "{} <= {wait_bound}",
            last.timeout
        );
        for twin in &twin_steps {
            let tag = twin.tag();
            assert!(last.cmd.contains(&format!(" {tag}")), "{tag}: {}", last.cmd);
            assert!(
                twin.cmd
                    .contains(&format!("{BUCK_TWIN_STATUS_DIR}/{tag}.rc")),
                "{tag} records no exit status: {}",
                twin.cmd
            );
        }
        // The wait-then-check itself: every record present reports each twin's
        // status and passes on an empty refusal log, whatever the twins'
        // statuses; a refused call fails it; a missing record leaves no verdict.
        let fixture = std::env::temp_dir().join(format!("buck-s0-no-cargo-{}", std::process::id()));
        let state = fixture.join("run-buck-s0-1-2");
        std::fs::create_dir_all(state.join("twin-status")).unwrap();
        std::fs::write(state.join("twin-status/e2e.a.rc"), "0\n").unwrap();
        std::fs::write(state.join("twin-status/e2e.b.rc"), "1\n").unwrap();
        let check = |twins: &[String], bound: i64| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(buck_no_cargo_wait_then_check(
                    "gate.no_cargo_t",
                    twins,
                    bound,
                ))
                .env("VALIDATE_RUN_STATE", &state)
                .current_dir(&fixture)
                .output()
                .expect("run bash")
        };
        let both = ["e2e.a".to_string(), "e2e.b".to_string()];
        let passed = check(&both, 0);
        let stdout = String::from_utf8_lossy(&passed.stdout);
        assert_eq!(passed.status.code(), Some(0), "{stdout}");
        assert!(stdout.contains("e2e.a=0 e2e.b=1"), "{stdout}");
        assert!(
            stdout.contains("the no-cargo shim refused no call"),
            "{stdout}"
        );
        let missing = check(&["e2e.a".to_string(), "e2e.c".to_string()], 0);
        assert_eq!(missing.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(
            stderr.contains("the import twin e2e.c wrote no exit status")
                && stderr.contains("no verdict"),
            "{stderr}"
        );
        std::fs::create_dir_all(fixture.join("ignored/validation")).unwrap();
        std::fs::write(fixture.join(BUCK_S0_CARGO_REFUSED_LOG), "cargo build\n").unwrap();
        let refused = check(&both, 0);
        assert_eq!(refused.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("cargo build"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        std::fs::remove_dir_all(&fixture).expect("remove the no-cargo fixture");
        // The record holds the command's own status, an `exit` inside it
        // included, and a `set -e` inside it holds; the node exits with that
        // status.
        let state =
            std::env::temp_dir().join(format!("buck-s0-preflight-status-{}", std::process::id()));
        for (cmd, status) in [
            ("true", 0),
            ("exit 3", 3),
            ("false; exit 0", 0),
            ("set -e; false; true", 1),
            ("echo 'quoted' \"$HOME\" >/dev/null", 0),
        ] {
            let output = std::process::Command::new("bash")
                .arg("-c")
                .arg(recording_preflight_status(cmd, "pre.check"))
                .env("VALIDATE_RUN_STATE", &state)
                .output()
                .expect("run bash");
            assert_eq!(output.status.code(), Some(status), "{cmd}");
            assert_eq!(
                std::fs::read_to_string(state.join("preflight/pre.check.rc")).unwrap(),
                format!("{status}\n"),
                "{cmd}"
            );
        }
        std::fs::remove_dir_all(&state).expect("remove the status fixture");
        // The first node removes an earlier execution's records, so a stale 0
        // no longer passes validate-node's preflight wait (its own
        // await_preflight, run here); only the preflight child goes, and a bad
        // VALIDATE_RUN_STATE is refused with nothing deleted.
        let records = &selected.steps[0];
        assert_eq!(records.tag(), "pre.buck_s0_records");
        assert!(records.deps.is_empty(), "{:?}", records.deps);
        let start = validate_node
            .find("\nawait_preflight() {\n")
            .expect("validate-node defines await_preflight")
            + 1;
        let end = start
            + validate_node[start..]
                .find("\n}\n")
                .expect("await_preflight ends")
            + 3;
        let await_preflight = &validate_node[start..end];
        let fixture = std::env::temp_dir().join(format!("buck-s0-records-{}", std::process::id()));
        let plant = |dir: &std::path::Path| {
            std::fs::create_dir_all(dir.join("preflight")).unwrap();
            for tag in BUCK_S0_PREFLIGHT {
                std::fs::write(dir.join(format!("preflight/{tag}.rc")), "0\n").unwrap();
            }
            std::fs::create_dir_all(dir.join("twin-status")).unwrap();
            std::fs::write(dir.join("twin-status/e2e.a.rc"), "0\n").unwrap();
        };
        let wait = |dir: &std::path::Path| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(format!("step() {{ :; }}\n{await_preflight}await_preflight"))
                .env(BUCK_S0_AWAIT_PREFLIGHT_ENV, BUCK_S0_PREFLIGHT.join(" "))
                .env(BUCK_S0_AWAIT_PREFLIGHT_SECONDS_ENV, "1")
                .env("VALIDATE_RUN_STATE", dir)
                .output()
                .expect("run bash")
        };
        let clear = |value: &str| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(&records.cmd)
                .env("VALIDATE_RUN_STATE", value)
                .current_dir(&fixture)
                .output()
                .expect("run bash")
        };
        let state = fixture.join("run-buck-s0-12-34");
        plant(&state);
        std::fs::write(state.join("kept"), "").unwrap();
        assert_eq!(
            wait(&state).status.code(),
            Some(0),
            "a stale record passes the wait"
        );
        let cleared = clear(state.to_str().unwrap());
        assert_eq!(
            cleared.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&cleared.stderr)
        );
        assert!(!state.join("preflight").exists());
        assert!(!state.join("twin-status").exists());
        assert!(
            state.join("kept").exists(),
            "only the preflight and twin-status children are removed"
        );
        let waited = wait(&state);
        assert_eq!(waited.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&waited.stderr).contains("wrote no exit status"),
            "{}",
            String::from_utf8_lossy(&waited.stderr)
        );
        // A preflight dagrun kills (SIGTERM to its process group, here after
        // an `export` completed, whose 0 the record must not take) records
        // 143, and the wait refuses it: no cell runs, even under -k.
        plant(&state);
        let started = fixture.join("preflight-started");
        let killed = signal_group_once_started(
            &recording_preflight_status(
                "export HERMIT_FIXTURE=1; touch \"$STARTED\"; sleep 60",
                BUCK_S0_PREFLIGHT[0],
            ),
            &[
                ("VALIDATE_RUN_STATE", state.as_os_str()),
                ("STARTED", started.as_os_str()),
            ],
            &fixture,
            &started,
            libc::SIGTERM,
        );
        assert_eq!(killed, Some(143));
        assert_eq!(
            std::fs::read_to_string(state.join(format!("preflight/{}.rc", BUCK_S0_PREFLIGHT[0])))
                .unwrap(),
            "143\n"
        );
        let refused = wait(&state);
        assert_eq!(refused.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(&format!(
                "the preflight node {} failed (exit 143)",
                BUCK_S0_PREFLIGHT[0]
            )),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        let export = fixture.join("export/run-state");
        plant(&export);
        assert_eq!(clear(export.to_str().unwrap()).status.code(), Some(0));
        assert!(!export.join("preflight").exists());
        assert!(!export.join("twin-status").exists());
        let unnamed = fixture.join("not-a-run-state");
        plant(&unnamed);
        let relative = "run-buck-s0-56-78";
        plant(&fixture.join(relative));
        let missing = fixture.join("run-buck-s0-90-12");
        for (value, why) in [
            ("", "is unset or empty"),
            ("/", "is not named like a run state"),
            (relative, "is not an absolute path"),
            (unnamed.to_str().unwrap(), "is not named like a run state"),
            (missing.to_str().unwrap(), "is not an existing directory"),
        ] {
            let refused = clear(value);
            assert_eq!(refused.status.code(), Some(2), "{value:?}");
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(
                stderr.contains(why) && stderr.contains("nothing was deleted"),
                "{value:?}: {stderr}"
            );
        }
        for dir in [unnamed, fixture.join(relative)] {
            for tag in BUCK_S0_PREFLIGHT {
                assert!(
                    dir.join(format!("preflight/{tag}.rc")).exists(),
                    "a refusal deleted {}",
                    dir.display()
                );
            }
            assert!(
                dir.join("twin-status/e2e.a.rc").exists(),
                "a refusal deleted {}'s twin-status",
                dir.display()
            );
        }
        std::fs::remove_dir_all(&fixture).expect("remove the records fixture");
        // A subset naming a backend the plan lacks is refused, never shrunk.
        let mut typo = subset.clone();
        typo.backends.push("ptrace2".into());
        assert!(buck_subset_selection(&committed, &typo, &backends).is_err());
        // The cargo check sees cargo however it is spelled in a command.
        assert!(runs_cargo("export X=1; cargo build --locked"));
        assert!(runs_cargo("target/debug/test-harness run"));
        assert!(runs_cargo("x && ./scripts/check-no-v3.rs --all"));
        assert!(runs_cargo("rust-script scripts/x"));
        assert!(!runs_cargo(
            "CARGO_TARGET_DIR=x ./ci/run-reverie-pin-check.sh"
        ));
        // A command naming the shim, its directory or its log runs no cargo;
        // cargo named anywhere else still does.
        assert!(!runs_cargo(&format!(
            "{BUCK_S0_NO_CARGO_PATH}cat \"$PWD/{BUCK_S0_CARGO_REFUSED_LOG}\""
        )));
        assert!(runs_cargo(&format!("{BUCK_S0_NO_CARGO_PATH}cargo build")));
        assert!(runs_cargo("CARGO=\"$PWD/other/cargo\" make"));
        // Every node keeps the committed rust-script PATH prefix, which runs nothing.
        assert!(!runs_cargo(
            "export PATH=\"$PWD/ci/rust-script-bin:$PATH\"; export HERMIT_RUST_SCRIPT_ARTIFACT_ROOT=\"$PWD/target/ci/rust-scripts\"; ./ci/verify-submodules.sh"
        ));
    }

    #[test]
    fn buck_e2e_selection_refuses_a_planted_same_count_extension_swap() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_buck_e2e_selection(&committed, &cells).unwrap();
        // Plant: keep e2e.manifest_rr selected (remove its Buck twin so
        // it is not replaced) and drop a different extension tag,
        // build.reverie_buck, instead (a fake twin makes it replaced).
        // The dropped extension count is unchanged at two; the pinned
        // named set must refuse, naming the expected set.
        let mut planted = committed.clone();
        let mut fake_twin = planted
            .steps
            .iter()
            .find(|step| step.tag() == "e2e.manifest_rr_buck")
            .unwrap()
            .clone();
        planted
            .steps
            .retain(|step| step.tag() != "e2e.manifest_rr_buck");
        // A kept cargo bucket must not still need the replaced
        // producers, or the selection derivation itself refuses first.
        let rr = planted
            .steps
            .iter_mut()
            .find(|step| step.tag() == "e2e.manifest_rr")
            .unwrap();
        rr.deps.retain(|dep| {
            dep != "build.manifest_guests_in_pinned_root"
                && dep != "setup.manifest_plan_in_pinned_root"
        });
        fake_twin.group = "build".into();
        fake_twin.job = "reverie_buck_buck".into();
        planted.steps.push(fake_twin);
        let error = assert_buck_e2e_selection(&planted, &cells).unwrap_err();
        assert!(
            error.contains("expected exactly {\"e2e.manifest_gvisor\", \"e2e.manifest_rr\"}"),
            "{error}"
        );
    }

    #[test]
    fn committed_buck_e2e_selection_replaces_22_nodes_with_18() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_buck_e2e_selection(&committed, &cells).unwrap();
        // The name predates e2e.buck_stage: 19 full-buck-e2e nodes since
        // the stage left e2e.buck_cells, 18 before.
        // 90 full nodes (89 before build.workspace_compile_in_pinned_root
        // split the Cargo half out of build.workspace_in_pinned_root, 88
        // before test.record_replay joined full, 89 before
        // test.liteinst_strict was retired with the LiteInst host hybrid,
        // https://github.com/rrnewton/hermit/issues/3520; 87 before
        // test.detcore_time joined full, 88 before
        // privileged-test.pmu_detcore_time_cases did) - 22 replaced + 19
        // full-buck-e2e nodes (18, and 86 in all, before e2e.buck_stage).
        // 88 since test.pmu_integration_cases joined full (91 full
        // nodes). 90 since build.liteinst_allocator_fixtures and
        // test.liteinst_allocator joined full (93 full nodes).
        // 91 with the additive required M2 stack node (94 full nodes).
        // The inherited-terminal target stays required beside the Buck cells.
        // 94 since the local test.hermit_integration runs as three shards,
        // and 95 with privileged-cpuid.cpu_profile_v3 (98 full nodes;
        // https://github.com/rrnewton/hermit/issues/4243), and 96 since
        // test.pmu_integration_cases runs as two shards (99 full nodes),
        // and 99 with the three backend isolation matrix nodes (102 full
        // nodes), and 101 with the two syscall conformance nodes (104), and
        // 99 again since that check runs in Reverie's own validate and CI
        // (102 full nodes), and 100 with build.liteinst_runtime_in_pinned_root
        // (103 full nodes), and 103 since e2e.manifest_compat moved into the
        // pinned root on compatprep.fixtures_in_pinned_root (106 full nodes),
        // and 101 since the host fixtures route through build.host_hermit_link
        // and the retired base producers stay retired (104 full nodes), and
        // 102 with privileged-test.deadline_slice_cap_kvm (105 full nodes).
        // 100 since the host copies of the guest builds, build.manifest_guests
        // and privileged-build.manifest_guests, left full (103 full nodes;
        // dh-63c2n3): the Buck selection never replaced them, so it loses
        // the same two nodes full does.
        // build.reverie_buck (M2) is a post-split extension node, not a
        // frozen core tag, so it is filtered from `expected` by is_core and
        // must not appear in the Buck selection population either.
        // The Buck profile composes the full profile with Cargo owners replaced,
        // rather than selecting the Buck label alone.
        let original_full =
            crate::dag_source_ownership::source_profile("full", false, true).unwrap();
        let original_buck =
            crate::dag_source_ownership::source_profile(FULL_BUCK_E2E_LABEL, false, true).unwrap();
        let replaced = buck_replaced_tags(&committed).unwrap();
        let original = original_full
            .difference(&replaced)
            .cloned()
            .chain(original_buck)
            .collect::<BTreeSet<_>>();
        assert_eq!(original.len(), 100);
        let mut expected = original
            .into_iter()
            .filter(|tag| crate::dag_source_ownership::is_core(tag))
            .collect::<BTreeSet<_>>();
        // Post-split extension nodes join the selection through the
        // extension registry, not the frozen source lineage: their Buck
        // twins (e2e.manifest_rr_buck, e2e.manifest_gvisor_buck) and
        // full-profile members that are not replaced
        // (check.gvisor_vendoring).
        let core_full = crate::dag_source_ownership::source_profile("full", true, true).unwrap();
        expected.extend(
            crate::dag_source_ownership::extension_tags()
                .into_iter()
                .filter(|tag| {
                    tag.ends_with("_buck") || (core_full.contains(tag) && !replaced.contains(tag))
                }),
        );
        let actual = buck_e2e_selection(&committed)
            .unwrap()
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);

        fn twin(cfg: &mut DagConfig) -> &mut Step {
            cfg.steps
                .iter_mut()
                .find(|step| step.tag() == "e2e.manifest_c_programs_buck")
                .unwrap()
        }
        let mut wrapped = committed.clone();
        let cmd = twin(&mut wrapped).cmd.clone();
        twin(&mut wrapped).cmd = format!("./ci/hermetic/run-in-pinned-root.sh -- {cmd}");
        let error = assert_buck_e2e_selection(&wrapped, &cells).unwrap_err();
        assert!(error.contains("not a host-side import"), "{error}");

        let mut unlabelled = committed.clone();
        twin(&mut unlabelled).labels.clear();
        let error = assert_buck_e2e_selection(&unlabelled, &cells).unwrap_err();
        assert!(error.contains("Buck E2E"), "{error}");
    }

    /// ci-hub's whole-run budget for a validation
    /// (`hermit_run_timeout_seconds` in dev-hermit
    /// ci-hub/validate/start_unit.py, for its 4800 s lock child deadline).
    /// It does not depend on the selection: a quick, envelope-only or
    /// qemu-l2-only run gets the same 4200 s as a full one.
    const CI_HUB_RUN_BUDGET_S: i64 = 4200;
    /// Preparation every committed selection must survive: scripts/validate.rs
    /// anchors the run epoch before locks, freshness checks, plan construction
    /// and the cgroup re-exec, and hands dagrun only what is left, while a
    /// committed selection's node budgets are never clamped to it. Measured
    /// preparation on one development host: 65 s and 134 s typically, 734 s at
    /// worst (https://github.com/rrnewton/hermit/issues/3896).
    // 800 since quick.e2e_verify's wall bound rose to 3400 for the cell
    // retry window (two attempts of the largest resolved cell wall at
    // CPU 1.25x/wall 1.5x plus grace, 3380 s): the reserve must leave
    // that node inside the 4200 s budget, and 800 still covers the
    // measured worst preparation (734 s, issue 3896).
    const PREPARATION_RESERVE_S: i64 = 800;

    #[test]
    fn every_committed_node_declares_its_caps_and_an_uncapped_one_is_refused() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_declared_caps(&committed).unwrap();
        for (what, edit) in [
            (
                "wall",
                &(|step: &mut Step| step.timeout = 0) as &dyn Fn(&mut Step),
            ),
            ("memory", &|step: &mut Step| {
                step.hint.hard_mem_max_bytes = None;
                step.hint.rss_baseline_bytes = None;
            }),
        ] {
            let mut broken = committed.clone();
            edit(&mut broken.steps[0]);
            let error = assert_declared_caps(&broken).unwrap_err();
            assert!(
                error.contains(&broken.steps[0].tag()) && error.contains("would run unboxed"),
                "{what}: {error}"
            );
        }
        let mut no_cpu = committed.clone();
        no_cpu.default_step_cpu_timeout = 0;
        no_cpu.steps[0].cpu_timeout = 0;
        assert!(assert_declared_caps(&no_cpu).is_err());
    }

    #[test]
    fn committed_selections_survive_a_slow_preparation() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let labels: BTreeSet<&str> = committed
            .steps
            .iter()
            .flat_map(|step| step.labels.iter().map(String::as_str))
            .collect();
        let mut selections = vec![(
            "full with the Buck runner".to_string(),
            buck_e2e_selection(&committed).unwrap(),
        )];
        for label in &labels {
            selections.push((
                format!("label {label}"),
                select_steps_by_labels(&committed, &[label.to_string()]).unwrap(),
            ));
        }
        // The three focused profiles that carried a 3600 s build node
        // (https://github.com/rrnewton/hermit/issues/3906) must stay covered.
        for label in ["full", "quick", "envelope-only", "qemu-l2-only"] {
            assert!(
                labels.contains(label),
                "the committed DAG lost label {label}"
            );
        }
        for (name, selection) in &selections {
            // The refusal of https://github.com/rrnewton/hermit/issues/3896:
            // 734 s of preparation left 3466 s, and dagrun refused every node
            // because e2e.buck_cells declared 3600 s.
            let after_734 = dagrun::scheduler::steps_violating_run_timeout(
                selection,
                CI_HUB_RUN_BUDGET_S - 734,
            );
            assert!(
                after_734.is_empty(),
                "{name}: after 734 s of preparation dagrun refuses {after_734:?}"
            );
            let after_reserve = dagrun::scheduler::steps_violating_run_timeout(
                selection,
                CI_HUB_RUN_BUDGET_S - PREPARATION_RESERVE_S,
            );
            assert!(
                after_reserve.is_empty(),
                "{name}: these committed nodes leave less than {PREPARATION_RESERVE_S} s of the \
                 {CI_HUB_RUN_BUDGET_S} s run budget for preparation, so a slow preparation \
                 makes dagrun refuse the whole run: {after_reserve:?}"
            );
        }
    }

    #[test]
    fn buck_cells_hand_validate_node_their_wall_bound() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        fn cells_node(cfg: &mut DagConfig) -> &mut Step {
            cfg.steps
                .iter_mut()
                .find(|step| step.tag() == BUCK_CELLS_TAG)
                .unwrap()
        }
        let mut committed_cells = committed.clone();
        let node = cells_node(&mut committed_cells);
        assert_eq!(node.timeout, 2400);
        assert_eq!(
            node.env.get(BUCK_STEP_WALL_ENV).map(String::as_str),
            Some("2400")
        );

        let mut missing = committed.clone();
        cells_node(&mut missing).env.remove(BUCK_STEP_WALL_ENV);
        let mut longer = committed.clone();
        cells_node(&mut longer)
            .env
            .insert(BUCK_STEP_WALL_ENV.into(), "2401".into());
        let mut shortened = committed.clone();
        cells_node(&mut shortened).timeout = 900;
        let mut unbounded = committed.clone();
        cells_node(&mut unbounded).timeout = 0;
        cells_node(&mut unbounded)
            .env
            .insert(BUCK_STEP_WALL_ENV.into(), "0".into());
        for planted in [missing, longer, shortened, unbounded] {
            let error = assert_buck_e2e_selection(&planted, &cells).unwrap_err();
            assert!(error.contains(BUCK_STEP_WALL_ENV), "{error}");
        }
    }

    #[test]
    fn c_programs_nodes_refuse_an_empty_selection() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_invariants(&committed, &cells).unwrap();
        let c_programs = committed
            .steps
            .iter()
            .filter(|step| {
                step.manifest
                    .as_ref()
                    .is_some_and(|manifest| manifest.category == "c-programs")
            })
            .map(|step| step.tag())
            .collect::<Vec<_>>();
        assert_eq!(
            c_programs,
            [
                "e2e.manifest_c_programs",
                "privileged-e2e.manifest_c_programs",
                "privileged-only-e2e.manifest_c_programs",
                "e2e.manifest_c_programs_on_host",
                "privileged-only-e2e.manifest_c_programs_on_host",
                // The full-buck-e2e import twins of the two full buckets.
                "e2e.manifest_c_programs_buck",
                "privileged-e2e.manifest_c_programs_buck",
            ]
            .map(str::to_owned)
        );
        assert_eq!(
            manifest_selector_flags("c-programs"),
            "--ci-only --prebuilt"
        );
        assert_eq!(
            manifest_selector_flags("bin-c"),
            "--ci-only --allow-empty --prebuilt"
        );
        for tag in &c_programs {
            let mut planted = committed.clone();
            let step = planted
                .steps
                .iter_mut()
                .find(|step| &step.tag() == tag)
                .unwrap();
            assert!(!step.cmd.contains("--allow-empty"), "{tag}");
            assert_eq!(step.cmd.matches("--ci-only --prebuilt").count(), 1);
            step.cmd = step
                .cmd
                .replace("--ci-only --prebuilt", "--ci-only --allow-empty --prebuilt");
            let error = assert_fail_closed_manifest_selectors(&planted).unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "{tag} must fail closed on an empty selection: it must run `target/debug/test-harness run --lane "
                )) && error.ends_with("--category c-programs --ci-only --prebuilt` exactly once and never pass --allow-empty"),
                "{error}"
            );
        }
        let mut dropped = committed.clone();
        dropped.steps.retain(|step| {
            step.manifest
                .as_ref()
                .is_none_or(|manifest| manifest.category != "c-programs")
        });
        assert_eq!(
            assert_fail_closed_manifest_selectors(&dropped).unwrap_err(),
            "fail-closed manifest bucket c-programs has no node"
        );
    }

    #[test]
    fn profile_producers_retain_distinct_measured_cpu_limits() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_invariants(&committed, &cells).unwrap();
        for (tag, wrong_cpu) in [
            ("quick-super-build.rust_scripts", 900),
            ("quick-super-build.rust_scripts_in_pinned_root", 900),
            ("build.rust_scripts", 1200),
            ("build.rust_scripts_in_pinned_root", 1200),
        ] {
            let mut changed = committed.clone();
            changed
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap()
                .cpu_timeout = wrong_cpu;
            let error = assert_invariants(&changed, &cells).unwrap_err();
            assert!(
                error.contains("rust-script producer identity or resource contract"),
                "{tag}: {error}"
            );
        }
    }

    #[test]
    fn rust_script_producers_retain_exact_identity_and_measured_resources() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_rust_script_producer_contract(&committed).unwrap();
        let tags = [
            "build.rust_scripts",
            "build.rust_scripts_on_host",
            "build.rust_scripts_in_pinned_root",
            "quick-super-build.rust_scripts",
            "quick-super-build.rust_scripts_in_pinned_root",
        ];
        type ResourceMutation = fn(&mut Step, &str);
        let old_resource_mutations: [(&str, ResourceMutation); 3] = [
            ("wall", |step, _| step.timeout = 300),
            ("baseline", |step, tag| {
                step.hint.rss_baseline_bytes = Some(if tag.starts_with("quick-super-") {
                    2 * 1024 * 1024 * 1024
                } else {
                    1024 * 1024 * 1024
                })
            }),
            ("hard cap", |step, _| {
                step.hint.hard_mem_max_bytes = Some(2 * 1024 * 1024 * 1024)
            }),
        ];
        for tag in tags {
            for (name, mutate) in old_resource_mutations {
                let mut changed = committed.clone();
                let step = changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == tag)
                    .unwrap();
                mutate(step, tag);
                let error = assert_rust_script_producer_contract(&changed).unwrap_err();
                assert!(error.contains(tag), "{name} mutation: {error}");
            }
        }

        let mut changed_command = committed.clone();
        changed_command
            .steps
            .iter_mut()
            .find(|step| step.tag() == "build.rust_scripts")
            .unwrap()
            .cmd
            .push_str(" --planted");
        assert!(
            assert_rust_script_producer_contract(&changed_command)
                .unwrap_err()
                .contains("build.rust_scripts")
        );

        let mut changed_deps = committed.clone();
        changed_deps
            .steps
            .iter_mut()
            .find(|step| step.tag() == "build.rust_scripts_in_pinned_root")
            .unwrap()
            .deps
            .clear();
        assert!(
            assert_rust_script_producer_contract(&changed_deps)
                .unwrap_err()
                .contains("build.rust_scripts_in_pinned_root")
        );

        let mut changed_ownership = committed.clone();
        changed_ownership
            .steps
            .iter_mut()
            .find(|step| step.tag() == "build.rust_scripts_on_host")
            .unwrap()
            .result_manifests = None;
        assert!(
            assert_rust_script_producer_contract(&changed_ownership)
                .unwrap_err()
                .contains("build.rust_scripts_on_host")
        );

        let mut changed_population = committed;
        changed_population
            .steps
            .retain(|step| step.tag() != "quick-super-build.rust_scripts");
        assert!(
            assert_rust_script_producer_contract(&changed_population)
                .unwrap_err()
                .contains("identity population")
        );
    }

    #[test]
    fn dagrun_preparation_stays_before_host_rust_script_build_only() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_dagrun_preparation_placement(&committed).unwrap();

        for tag in ["setup.manifest_plan", "build.rust_scripts_in_pinned_root"] {
            let mut replanted = committed.clone();
            replanted
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap()
                .cmd
                .push_str(&format!("; {DAGRUN_PREPARE_COMMAND} true"));
            let error = assert_dagrun_preparation_placement(&replanted).unwrap_err();
            assert!(
                error.contains(tag) && error.contains("must not replant"),
                "{tag}: {error}"
            );
        }

        let mut reordered = committed;
        let producer = reordered
            .steps
            .iter_mut()
            .find(|step| step.tag() == "build.rust_scripts")
            .unwrap();
        producer.cmd = producer.cmd.replacen(DAGRUN_PREPARE_COMMAND, "", 1);
        producer
            .cmd
            .push_str(&format!(" && {DAGRUN_PREPARE_COMMAND} true"));
        let error = assert_dagrun_preparation_placement(&reordered).unwrap_err();
        assert!(
            error.contains("build.rust_scripts") && error.contains("before opening"),
            "{error}"
        );
    }

    /// Only the scorecard's regression tier takes the prepared helper: its
    /// tracked-output check would otherwise build `hermit-manifest-plan`
    /// with Cargo inside selftest.scorecard's 30-CPU-second cap, and the
    /// commands tier refuses the variable because its brackets check the
    /// helper Cargo builds.
    #[test]
    fn only_the_scorecard_regression_tier_takes_the_prepared_helper() {
        assert_eq!(
            TOOL_SELF_TESTS
                .iter()
                .filter(|tool| tool.manifest_plan_helper)
                .map(|tool| tool.name)
                .collect::<Vec<_>>(),
            ["scorecard"]
        );
    }

    #[test]
    fn tool_self_test_guard_refuses_each_planted_drift() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_tool_self_test_nodes(&committed).unwrap();
        let step_mut = |cfg: &mut DagConfig, tag: &str| -> usize {
            cfg.steps.iter().position(|step| step.tag() == tag).unwrap()
        };
        let refused = |mutate: &dyn Fn(&mut DagConfig), expected: &[&str]| {
            let mut planted = committed.clone();
            mutate(&mut planted);
            let error = assert_tool_self_test_nodes(&planted).unwrap_err();
            for fragment in expected {
                assert!(
                    error.contains(fragment),
                    "{fragment:?} missing from {error}"
                );
            }
        };
        // A product node that waits on a self-test puts it back on the
        // critical path, which is the defect this layout removed.
        refused(
            &|cfg| {
                let index = step_mut(cfg, "build.workspace_in_pinned_root");
                cfg.steps[index].deps.push("selftest.scorecard".into());
            },
            &[
                "build.workspace_in_pinned_root depends on tool self-test selftest.scorecard",
                "critical path",
            ],
        );
        refused(
            &|cfg| {
                let index = step_mut(cfg, "selftest.pressure_test");
                cfg.steps.remove(index);
            },
            &["lost tool self-test node selftest.pressure_test"],
        );
        refused(
            &|cfg| {
                let index = step_mut(cfg, "selftest.validate_rs");
                cfg.steps[index].labels.retain(|label| label != "portable");
            },
            &["selftest.validate_rs must run exactly"],
        );
        refused(
            &|cfg| {
                let index = step_mut(cfg, "quick-super-selftest.core_build");
                cfg.steps[index].cmd = "true".into();
            },
            &["quick-super-selftest.core_build must run exactly"],
        );
        refused(
            &|cfg| {
                let index = step_mut(cfg, "selftest.scorecard");
                cfg.steps[index].cpu_timeout = 0;
            },
            &["selftest.scorecard must run exactly", "positive caps"],
        );
        refused(
            &|cfg| {
                let index = step_mut(cfg, "selftest.manifest_cli");
                let mut extra = cfg.steps[index].clone();
                extra.job = "bogus".into();
                cfg.steps.push(extra);
            },
            &["selftest.bogus", "differ from TOOL_SELF_TESTS"],
        );
    }

    #[test]
    fn manifest_gate_carries_a_one_core_admission_over_inherited_build_width() {
        use dagrun::model::command_with_inner_jobs;
        use dagrun::model::env_with_inner_jobs;

        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_manifest_gate_width_contract(&committed).unwrap();
        for tag in [
            "gate.manifest",
            "quick-super-gate.manifest",
            "gate.manifest_on_host",
        ] {
            let step = committed
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap();
            assert_eq!(
                env_with_inner_jobs(step, "", Some(2)),
                Some(("CARGO_BUILD_JOBS".into(), "2".into())),
                "{tag} must expose both admitted workers on an unconstrained host"
            );
            assert_eq!(
                env_with_inner_jobs(step, "", Some(1)),
                Some(("CARGO_BUILD_JOBS".into(), "1".into())),
                "{tag} must replace an inherited CARGO_BUILD_JOBS=4 when admitted to one core"
            );
            assert_eq!(
                command_with_inner_jobs(step, "-j", Some(2)),
                step.cmd,
                "{tag} must suppress dagrun's default -j argument and preserve the exact test-harness command"
            );
            assert_eq!(
                command_with_inner_jobs(step, "-j", Some(1)),
                step.cmd,
                "{tag} must preserve the exact test-harness command at a reduced admission"
            );

            let mut unbound = step.clone();
            unbound.jobs_env = None;
            let inherited = ("CARGO_BUILD_JOBS".to_string(), "4".to_string());
            let opponent = env_with_inner_jobs(&unbound, "", Some(1)).unwrap_or(inherited);
            assert_eq!(
                opponent,
                ("CARGO_BUILD_JOBS".into(), "4".into()),
                "the opponent must preserve the RUN1902 oversubscription mechanism"
            );
            let mut broken = committed.clone();
            broken
                .steps
                .iter_mut()
                .find(|candidate| candidate.tag() == tag)
                .unwrap()
                .jobs_env = None;
            assert!(
                assert_manifest_gate_width_contract(&broken)
                    .unwrap_err()
                    .contains(tag)
            );

            // The local gates carry MANIFEST_GATE_CPU_SECONDS; the
            // hosted-privileged variant keeps 600. Swapping either value fails.
            let mut recapped = committed.clone();
            recapped
                .steps
                .iter_mut()
                .find(|candidate| candidate.tag() == tag)
                .unwrap()
                .cpu_timeout = if tag == "gate.manifest_on_host" {
                crate::validation_dag_static::MANIFEST_GATE_CPU_SECONDS
            } else {
                600
            };
            assert!(
                assert_manifest_gate_width_contract(&recapped)
                    .unwrap_err()
                    .contains(tag)
            );
        }
    }

    #[test]
    fn result_classification_and_failure_families_retain_their_pre_cutover_policy() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        assert_invariants(&committed, &cells).unwrap();

        let mut changed_family = committed.clone();
        changed_family
            .steps
            .iter_mut()
            .find(|step| {
                step.tag() == crate::validation_dag_static::PMU_MEMORY_FAILURE_FAMILY_MEMBERS[0]
            })
            .unwrap()
            .fail_fast_family = Some("independent family".into());
        let error = assert_invariants(&changed_family, &cells).unwrap_err();
        assert!(
            error.contains("shared pre-cutover PMU failure family"),
            "{error}"
        );

        let mut bypassed = committed;
        bypassed
            .steps
            .iter_mut()
            .find(|step| step.tag() == "check.check_outcome_consumers")
            .unwrap()
            .cmd = OUTCOME_CONSUMERS_COMMAND.replace(
            "./ci/check-outcome-consumers-node.sh",
            "./scripts/test-check-status-outcome.sh && ./scripts/check-merge-gate-policy.sh",
        );
        let error = assert_invariants(&bypassed, &cells).unwrap_err();
        assert!(
            error.contains("no-result classification wrapper"),
            "{error}"
        );

        fn accept_step(cfg: &mut DagConfig) -> &mut Step {
            cfg.steps
                .iter_mut()
                .find(|step| step.tag() == CANONICAL_ADAPTER_ACCEPT_TAG)
                .unwrap()
        }
        let base = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let mut hosted = base.clone();
        accept_step(&mut hosted)
            .labels
            .push(HOSTED_PORTABLE_LABEL.into());
        let error = assert_invariants(&hosted, &cells).unwrap_err();
        assert!(error.contains("labelled exactly"), "{error}");

        let mut unscheduled = base.clone();
        accept_step(&mut unscheduled).labels.clear();
        let error = assert_invariants(&unscheduled, &cells).unwrap_err();
        assert!(error.contains("labelled exactly"), "{error}");

        let mut through_make = base.clone();
        accept_step(&mut through_make).cmd = CANONICAL_ADAPTER_ACCEPT_COMMAND.replace(
            "python3 ./scripts/test_validate_stop_paths.py --canonical-adapter-accept-arm-only",
            "make lint-parent-checks # --canonical-adapter-accept-arm-only",
        );
        let error = assert_invariants(&through_make, &cells).unwrap_err();
        assert!(error.contains("not through make"), "{error}");

        let mut doubled = base;
        doubled
            .steps
            .iter_mut()
            .find(|step| step.tag() == "check.lint_checks")
            .unwrap()
            .cmd
            .push_str(" && python3 ./scripts/test_validate_stop_paths.py --canonical-adapter-accept-arm-only");
        let error = assert_invariants(&doubled, &cells).unwrap_err();
        assert!(
            error.contains("exactly check.canonical_adapter_accept"),
            "{error}"
        );
    }

    #[test]
    fn structured_result_registry_is_exact_and_bijective() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_structured_result_producers(&committed).unwrap();

        for kind in StructuredResultProducerKind::ALL {
            let tag = kind.tags()[0];
            let mut missing = committed.clone();
            missing
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap()
                .result_manifests
                .as_mut()
                .unwrap()
                .retain(|manifest| !matches!(manifest, ResultManifest::StructuredTestResults(_)));
            let error = assert_structured_result_producers(&missing).unwrap_err();
            assert!(error.contains(tag) && error.contains("omits"), "{error}");

            let mut changed_writer = committed.clone();
            let step = changed_writer
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap();
            step.cmd = step
                .cmd
                .replace(kind.command_marker(), "removed-structured-result-writer");
            let error = assert_structured_result_producers(&changed_writer).unwrap_err();
            assert!(
                error.contains(tag) && error.contains("no longer invokes"),
                "{error}"
            );
        }

        // A test node that writes no structured results is refused at plan
        // time: validate's coverage would list it absent in every run, and no
        // passing validation would be VALIDATED (2026-10-15 to 2026-10-17).
        for group in ["test", "privileged-test", "lane:test"] {
            let mut uncounted = committed.clone();
            let mut step = uncounted
                .steps
                .iter()
                .find(|step| step.tag() == "test.regular_crates")
                .unwrap()
                .clone();
            step.group = group.into();
            step.job = "uncounted_checker".into();
            step.cmd = "./tests/some-checker.rs".into();
            step.env.remove("NEXTEST_EXPECTED_EXECUTED");
            step.result_manifests = None;
            uncounted.steps.push(step);
            let error = assert_structured_result_producers(&uncounted).unwrap_err();
            assert!(
                error.contains(&format!("{group}.uncounted_checker"))
                    && error.contains("is a test node"),
                "{error}"
            );
        }

        let template = committed
            .steps
            .iter()
            .find(|step| step.tag() == "test.regular_crates")
            .unwrap()
            .result_manifests
            .as_ref()
            .unwrap()
            .iter()
            .find(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
            .unwrap()
            .clone();

        let mut extra = committed.clone();
        let extra_step = extra
            .steps
            .iter_mut()
            .find(|step| step.tag() == "quick.run_smoke")
            .unwrap();
        let mut extra_manifest = template.clone();
        let ResultManifest::StructuredTestResults(declaration) = &mut extra_manifest else {
            unreachable!()
        };
        declaration.owner = extra_step.tag();
        extra_step
            .result_manifests
            .as_mut()
            .unwrap()
            .push(extra_manifest);
        let error = assert_structured_result_producers(&extra).unwrap_err();
        assert!(
            error.contains("quick.run_smoke") && error.contains("declares"),
            "{error}"
        );

        let mut duplicate = committed.clone();
        duplicate
            .steps
            .iter_mut()
            .find(|step| step.tag() == "test.regular_crates")
            .unwrap()
            .result_manifests
            .as_mut()
            .unwrap()
            .push(template.clone());
        let error = assert_structured_result_producers(&duplicate).unwrap_err();
        assert!(error.contains("more than once"), "{error}");

        let mut wrong_owner = committed.clone();
        let ResultManifest::StructuredTestResults(declaration) = wrong_owner
            .steps
            .iter_mut()
            .find(|step| step.tag() == "test.regular_crates")
            .unwrap()
            .result_manifests
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
            .unwrap()
        else {
            unreachable!()
        };
        declaration.owner = "other.step".into();
        let error = assert_structured_result_producers(&wrong_owner).unwrap_err();
        assert!(error.contains("owner 'other.step'"), "{error}");
    }

    #[test]
    fn structured_result_wire_contract_refuses_wrong_schema_and_path() {
        let committed =
            canonical_text(&dag_from_json(include_str!("../../dag/validate.json")).unwrap());
        let declaration = |field: &str, value: serde_json::Value| {
            let mut document: serde_json::Value = serde_json::from_str(&committed).unwrap();
            let steps = document["steps"].as_array_mut().unwrap();
            let step = steps
                .iter_mut()
                .find(|step| step["group"] == "test" && step["job"] == "regular_crates")
                .unwrap();
            let manifest = step["result_manifests"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|manifest| manifest["kind"] == "structured-test-results")
                .unwrap();
            manifest[field] = value;
            serde_json::to_string(&document).unwrap()
        };
        let wrong_schema = declaration("schema", serde_json::Value::from(99));
        let error = dag_from_json(&wrong_schema).unwrap_err().to_string();
        assert!(error.contains("schema") && error.contains("99"), "{error}");
        let wrong_path = declaration("path_env", serde_json::Value::from("OTHER"));
        let error = dag_from_json(&wrong_path).unwrap_err().to_string();
        assert!(error.contains("path_env"), "{error}");
    }

    #[test]
    fn structured_result_counts_and_ownership_survive_generation_transforms() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        // No counted step carries a pinned total any more: declaring the
        // retired variable, on a counted node or any other, is refused by
        // name. (The unmutated committed DAG passing is asserted by every
        // caller of this function, e.g. the generation checks above.)
        for (tag, value) in [("test.cli", "999"), ("quick.run_smoke", "1")] {
            let mut changed = committed.clone();
            changed
                .steps
                .iter_mut()
                .find(|step| step.tag() == tag)
                .unwrap()
                .env
                .insert("NEXTEST_EXPECTED_EXECUTED".into(), value.into());
            let error = assert_structured_result_producers(&changed).unwrap_err();
            assert!(error.contains(tag) && error.contains("retired"), "{error}");
        }

        let mut inline_count = committed.clone();
        inline_count
            .steps
            .iter_mut()
            .find(|step| step.tag() == "test.cli")
            .unwrap()
            .cmd
            .insert_str(0, "NEXTEST_EXPECTED_EXECUTED=71 ");
        let error = assert_structured_result_producers(&inline_count).unwrap_err();
        assert!(
            error.contains("test.cli") && error.contains("command text"),
            "{error}"
        );

        let mut duplicate_writer = committed.clone();
        duplicate_writer
            .steps
            .iter_mut()
            .find(|step| step.tag() == "test.regular_crates")
            .unwrap()
            .cmd
            .push_str("; ./ci/run-nextest-counted.sh -p duplicate");
        let error = assert_structured_result_producers(&duplicate_writer).unwrap_err();
        assert!(
            error.contains("test.regular_crates") && error.contains("2 times"),
            "{error}"
        );
        let mut normalized = committed
            .steps
            .iter()
            .find(|step| step.tag() == "test.regular_crates")
            .unwrap()
            .clone();
        let before_normalize = normalized
            .result_manifests
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
            .cloned()
            .collect::<Vec<_>>();
        normalize_step(&mut normalized, Path::new("/repo"), Path::new("/run-state")).unwrap();
        let after_normalize = normalized
            .result_manifests
            .as_deref()
            .unwrap_or_default()
            .to_vec();
        assert_eq!(before_normalize, after_normalize);
        assert!(normalized.effective_result_manifests().is_empty());

        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        let mut reattached = committed.clone();
        let before = reattached
            .steps
            .iter()
            .map(|step| (step.tag(), step.result_manifests.clone()))
            .collect::<BTreeMap<_, _>>();
        attach_result_ownership(&mut reattached, &cells);
        for step in &reattached.steps {
            let before_structured = before[&step.tag()]
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
                .collect::<Vec<_>>();
            let after_structured = step
                .result_manifests
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|manifest| matches!(manifest, ResultManifest::StructuredTestResults(_)))
                .collect::<Vec<_>>();
            assert_eq!(before_structured, after_structured, "{}", step.tag());
        }
        assert_structured_result_producers(&reattached).unwrap();
    }

    #[test]
    fn host_manifest_plan_build_does_not_wait_for_the_rust_script_tools() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let full = select_steps_by_labels(&committed, &["full".to_string()]).unwrap();
        let deps = |tag: &str| {
            full.steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap()
                .deps
                .clone()
        };
        // The Cargo build starts beside build.rust_scripts, directly and
        // transitively, and keeps the rust-script environment, so a script
        // added to it fails at once instead of running unprepared.
        assert_eq!(deps("setup.manifest_plan"), ["pre.reverie_pin"]);
        assert_eq!(deps("pre.reverie_pin"), ["pre.submodules"]);
        let setup = full
            .steps
            .iter()
            .find(|step| step.tag() == "setup.manifest_plan")
            .unwrap();
        assert!(
            setup
                .cmd
                .contains("export HERMIT_PREBUILT_RUST_SCRIPTS_REQUIRED=1;")
        );
        // gate.manifest, which runs the binaries and the rust-script tools,
        // waits for both, and every product node waits for gate.manifest.
        assert_eq!(
            deps("gate.manifest"),
            ["build.rust_scripts", "setup.manifest_plan"]
        );
    }

    /// The dev-profile pinned-root consumers start without waiting for the
    /// validate-profile build's e2e artifact; their hosted twins keep that order.
    #[test]
    fn dev_profile_pinned_consumers_do_not_wait_for_the_e2e_artifact() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let deps = |tag: &str| {
            committed
                .steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap_or_else(|| panic!("validation DAG lost {tag}"))
                .deps
                .clone()
        };
        for tag in DEV_PROFILE_PINNED_CONSUMERS {
            let local = deps(tag);
            assert!(
                !local
                    .iter()
                    .any(|dep| dep.starts_with("build.e2e_artifact")),
                "{tag} waits for the e2e artifact: {local:?}"
            );
            assert!(
                local.iter().any(|dep| dep == "setup.pinned_root_fetch"),
                "{tag}: {local:?}"
            );
            let hosted = deps(&format!("{tag}{HOSTED_VARIANT_SUFFIX}"));
            assert!(
                hosted.iter().any(|dep| dep == "build.e2e_artifact_on_host"),
                "the hosted twin of {tag} lost its order behind the workspace build: {hosted:?}"
            );
        }
    }

    #[test]
    fn pinned_workspace_compile_does_not_wait_for_the_rust_script_tools() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        let find = |cfg: &DagConfig, tag: &str| {
            cfg.steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap()
                .clone()
        };
        let full = select_steps_by_labels(&committed, &["full".to_string()]).unwrap();
        let compile = find(&full, PINNED_WORKSPACE_COMPILE_TAG);
        let prepare = find(&full, PINNED_WORKSPACE_PREPARE_TAG);
        assert_eq!(compile.job, PINNED_WORKSPACE_COMPILE_JOB);
        // The chain-B edge is gone from the Cargo half, directly and
        // transitively, and the preparation half carries it and the compile
        // edge.
        assert!(
            !compile
                .deps
                .iter()
                .any(|dep| dep == PINNED_RUST_SCRIPTS_TAG)
        );
        assert_eq!(compile.deps, ["pre.reverie_pin", "setup.pinned_root_fetch"]);
        for required in [PINNED_RUST_SCRIPTS_TAG, PINNED_WORKSPACE_COMPILE_TAG] {
            assert!(prepare.deps.iter().any(|dep| dep == required), "{required}");
        }
        assert_pinned_workspace_split(&committed).unwrap();

        // The two payloads concatenate to exactly the unsplit producer's
        // payload, under one wrapper argv (env names, --out, --cargo-home and
        // the pinned-root guard). That payload is build.workspace's canonical
        // typed command, rendered with the committed graph (its unified build
        // reads the graph's selections; the static config keeps the authored
        // marker until generation renders it).
        let mut producer = find(&crate::validation_dag_static::config(), "build.workspace");
        assert_eq!(producer.cmd, crate::recorded_compiles::AUTHORED_COMMAND);
        producer.cmd =
            crate::recorded_compiles::authored_command("build.workspace", &committed).unwrap();
        let joined = pinned_workspace_producer_payload(&committed).unwrap();
        assert_eq!(joined, producer.cmd);
        let compile_payload = crate::nextest_build_selections::execution_command(&compile).unwrap();
        let prepare_payload = crate::nextest_build_selections::execution_command(&prepare).unwrap();
        assert!(prepare_payload.ends_with(&format!(
            "./ci/nextest-binaries.rs prepare full --build-mode \"${{HERMIT_VALIDATE_BUILD_MODE:-cargo}}\" && target/validate/stage-detcore-liteinst --source-copy target{EARLY_ARTIFACT_GATE_SUFFIX}"
        )));
        assert!(!compile_payload.contains("nextest-binaries.rs"));
        assert!(compile_payload.ends_with(HERMIT_BIN_SIGNAL_SUFFIX));
        let (split_compile, split_prepare) = split_workspace_payload(&producer.cmd).unwrap();
        assert_eq!(
            (
                workspace_compile_payload_with_signal(&split_compile),
                workspace_prepare_payload_with_gate(&split_prepare)
            ),
            (compile_payload.clone(), prepare_payload.clone())
        );
        assert_eq!(
            join_workspace_payloads(&compile_payload, &prepare_payload).unwrap(),
            producer.cmd
        );
        // Only the compile half forwards the artifact-ready channel; every
        // other wrapper argument must stay identical between the halves.
        let wrapper = |step: &Step| {
            let mut argv = shell_words::split(&step.cmd).unwrap();
            argv.pop();
            let mut normalized = Vec::with_capacity(argv.len());
            let mut index = 0;
            while index < argv.len() {
                if argv[index] == "--env"
                    && matches!(
                        argv.get(index + 1).map(String::as_str),
                        Some("DAGRUN_ARTIFACT_READY_DIR" | "DAGRUN_OUTER_RUN")
                    )
                {
                    index += 2;
                } else {
                    normalized.push(std::mem::take(&mut argv[index]));
                    index += 1;
                }
            }
            normalized
        };
        for name in ["DAGRUN_ARTIFACT_READY_DIR", "DAGRUN_OUTER_RUN"] {
            assert!(compile.cmd.contains(&format!("--env {name}")), "{name}");
            assert!(!prepare.cmd.contains(name), "{name}");
        }
        assert_eq!(wrapper(&compile), wrapper(&prepare));
        for needle in [
            "--out",
            "ignored/hermetic/split",
            "--cargo-home",
            "ignored/hermetic/split/cargo",
            PINNED_ROOT_COMMAND_GUARD,
        ] {
            assert!(
                wrapper(&compile).iter().any(|arg| arg == needle),
                "{needle}"
            );
        }

        // The cut refuses a payload without the boundary and one with two.
        let missing = producer.cmd.replacen(
            WORKSPACE_PREPARATION_BOUNDARY,
            " ; ./ci/nextest-binaries.rs prepare ",
            1,
        );
        assert!(
            split_workspace_payload(&missing)
                .unwrap_err()
                .contains("exact Nextest preparation boundary")
        );
        let duplicated = format!("{} && ./ci/nextest-binaries.rs prepare full", producer.cmd);
        assert!(
            split_workspace_payload(&duplicated)
                .unwrap_err()
                .contains("exact Nextest preparation boundary")
        );
        // The twin splitter, which receives the unwrapped payload, refuses too.
        let mut twin = find(&committed, PINNED_WORKSPACE_PREPARE_TAG);
        twin.cmd = duplicated;
        assert!(split_pinned_workspace_twin(twin.clone()).is_err());
        twin.cmd = missing;
        assert!(split_pinned_workspace_twin(twin).is_err());

        // The graph assertion refuses each way of undoing the split's contract.
        let mutated = |tag: &str, edit: &dyn Fn(&mut Step)| {
            let mut changed = committed.clone();
            edit(
                changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == tag)
                    .unwrap(),
            );
            assert_pinned_workspace_split(&changed).unwrap_err()
        };
        let waits = mutated(PINNED_WORKSPACE_COMPILE_TAG, &|step| {
            step.deps.push(PINNED_RUST_SCRIPTS_TAG.into())
        });
        assert!(waits.contains("waits for"), "{waits}");
        // Through an intermediate pinned-root producer that itself waits for
        // the rust-script tools.
        let waits_transitively = mutated(PINNED_WORKSPACE_COMPILE_TAG, &|step| {
            step.deps.push("setup.manifest_plan_in_pinned_root".into())
        });
        assert!(
            waits_transitively.contains("waits for"),
            "{waits_transitively}"
        );
        let unordered = mutated(PINNED_WORKSPACE_PREPARE_TAG, &|step| {
            step.deps.retain(|dep| dep != PINNED_WORKSPACE_COMPILE_TAG)
        });
        assert!(unordered.contains("must depend directly"), "{unordered}");
        let unscripted = mutated(PINNED_WORKSPACE_PREPARE_TAG, &|step| {
            step.deps.retain(|dep| dep != PINNED_RUST_SCRIPTS_TAG)
        });
        assert!(unscripted.contains("must depend directly"), "{unscripted}");
        let bypass = mutated("build.e2e_artifact_in_pinned_root", &|step| {
            step.deps.push(PINNED_WORKSPACE_COMPILE_TAG.into())
        });
        assert!(bypass.contains("no consumer runs before"), "{bypass}");
        let rerooted = mutated(PINNED_WORKSPACE_COMPILE_TAG, &|step| {
            step.cmd = step.cmd.replacen(
                "ignored/hermetic/split/cargo",
                "ignored/hermetic/other/cargo",
                1,
            )
        });
        assert!(
            rerooted.contains("different pinned-root wrappers"),
            "{rerooted}"
        );
        let relabeled = mutated(PINNED_WORKSPACE_COMPILE_TAG, &|step| {
            step.labels.pop();
        });
        assert!(relabeled.contains("labels"), "{relabeled}");
        // The Cargo half keeps build.workspace's authored wall and the hosted
        // twin keeps the hosted wall; neither may take the other's, and the
        // hosted twin's CPU bound stays the Cargo half's.
        let compile_wall = mutated(PINNED_WORKSPACE_COMPILE_TAG, &|step| {
            step.timeout = crate::validation_dag_static::HOSTED_WORKSPACE_WALL_SECONDS
        });
        assert!(
            compile_wall.contains("lost the workspace build's budget"),
            "{compile_wall}"
        );
        let hosted_wall = mutated("build.workspace_on_host", &|step| {
            step.timeout = crate::validation_dag_static::WORKSPACE_WALL_SECONDS
        });
        assert!(
            hosted_wall.contains("not the hosted 3300s"),
            "{hosted_wall}"
        );
        let hosted_cpu = mutated("build.workspace_on_host", &|step| step.cpu_timeout += 1);
        assert!(
            hosted_cpu.contains("lost the workspace build's budget"),
            "{hosted_cpu}"
        );
        // The assertion is wired into the generator's invariant set.
        let mut changed = committed.clone();
        changed
            .steps
            .iter_mut()
            .find(|step| step.tag() == PINNED_WORKSPACE_COMPILE_TAG)
            .unwrap()
            .deps
            .push(PINNED_RUST_SCRIPTS_TAG.into());
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        let error = assert_invariants(&changed, &cells).unwrap_err();
        assert!(error.contains("waits for"), "{error}");
    }

    #[test]
    fn hosted_script_unit_tests_twin_changes_only_its_identity_and_wall() {
        let committed = dag_from_json(include_str!("../../dag/validate.json")).unwrap();
        assert_hosted_script_unit_tests(&committed).unwrap();
        let find = |cfg: &DagConfig, tag: &str| {
            cfg.steps
                .iter()
                .find(|step| step.tag() == tag)
                .unwrap()
                .clone()
        };
        let local = find(&committed, SCRIPT_UNIT_TESTS_TAG);
        let hosted = find(&committed, HOSTED_SCRIPT_UNIT_TESTS_TAG);
        // Literal on purpose: a wall change must trip a test, not restate
        // the constant under test. The message pins below derive.
        assert_eq!(local.timeout, 2400);
        assert_eq!(hosted.timeout, 2400);
        assert_eq!(hosted.cpu_timeout, local.cpu_timeout);
        assert_eq!(hosted.cmd, local.cmd);
        assert_eq!(hosted.deps, local.deps);

        // Each lane selects exactly one of the two nodes.
        let tags = |labels: &[&str]| {
            select_steps_by_labels(
                &committed,
                &labels
                    .iter()
                    .map(|label| label.to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .steps
            .iter()
            .map(Step::tag)
            .collect::<BTreeSet<_>>()
        };
        for (labels, selected, absent) in [
            (
                &[HOSTED_PORTABLE_LABEL][..],
                HOSTED_SCRIPT_UNIT_TESTS_TAG,
                SCRIPT_UNIT_TESTS_TAG,
            ),
            (
                &["full"][..],
                SCRIPT_UNIT_TESTS_TAG,
                HOSTED_SCRIPT_UNIT_TESTS_TAG,
            ),
            (
                &["portable"][..],
                SCRIPT_UNIT_TESTS_TAG,
                HOSTED_SCRIPT_UNIT_TESTS_TAG,
            ),
        ] {
            let chosen = tags(labels);
            assert!(chosen.contains(selected), "{labels:?}");
            assert!(!chosen.contains(absent), "{labels:?}");
        }

        // The pass rebuilds the committed twin from the authored node.
        let mut authored = committed.clone();
        authored
            .steps
            .retain(|step| step.tag() != HOSTED_SCRIPT_UNIT_TESTS_TAG);
        let original = authored
            .steps
            .iter_mut()
            .find(|step| step.tag() == SCRIPT_UNIT_TESTS_TAG)
            .unwrap();
        original.labels.push(HOSTED_PORTABLE_LABEL.into());
        original.labels.sort();
        let mut rebuilt = authored.clone();
        materialize_hosted_script_unit_tests(&mut rebuilt).unwrap();
        let one = |step: &Step| {
            dag_to_json(&DagConfig {
                steps: vec![step.clone()],
                ..Default::default()
            })
        };
        assert_eq!(
            one(&find(&rebuilt, HOSTED_SCRIPT_UNIT_TESTS_TAG)),
            one(&hosted)
        );
        assert_eq!(one(&find(&rebuilt, SCRIPT_UNIT_TESTS_TAG)), one(&local));
        // It refuses a node that no longer runs in the hosted lane or no
        // longer carries the authored wall.
        let error = materialize_hosted_script_unit_tests(&mut committed.clone()).unwrap_err();
        assert!(error.contains("lost its hosted-portable label"), "{error}");
        let mut rewalled = authored.clone();
        rewalled
            .steps
            .iter_mut()
            .find(|step| step.tag() == SCRIPT_UNIT_TESTS_TAG)
            .unwrap()
            .timeout = 900;
        let error = materialize_hosted_script_unit_tests(&mut rewalled).unwrap_err();
        assert!(
            error.contains(&format!(
                "not its authored {}s",
                crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS
            )),
            "{error}"
        );

        // The assertion refuses each way of undoing the twin's contract.
        let mutated = |tag: &str, edit: &dyn Fn(&mut Step)| {
            let mut changed = committed.clone();
            edit(
                changed
                    .steps
                    .iter_mut()
                    .find(|step| step.tag() == tag)
                    .unwrap(),
            );
            assert_hosted_script_unit_tests(&changed).unwrap_err()
        };
        let hosted_wall = mutated(HOSTED_SCRIPT_UNIT_TESTS_TAG, &|step| step.timeout = 900);
        assert!(
            hosted_wall.contains(&format!(
                "not the hosted {}s",
                crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS
            )),
            "{hosted_wall}"
        );
        let local_wall = mutated(SCRIPT_UNIT_TESTS_TAG, &|step| step.timeout = 900);
        assert!(
            local_wall.contains(&format!(
                "not its authored {}s",
                crate::validation_dag_static::SCRIPT_UNIT_TESTS_WALL_SECONDS
            )),
            "{local_wall}"
        );
        for (what, edit) in [
            (
                "command",
                &(|step: &mut Step| step.cmd.push_str(" --skip-fixture")) as &dyn Fn(&mut Step),
            ),
            ("CPU bound", &|step: &mut Step| step.cpu_timeout += 1),
            ("dependencies", &|step: &mut Step| {
                step.deps.pop();
            }),
            ("memory hint", &|step: &mut Step| {
                step.hint.hard_mem_max_bytes = step.hint.hard_mem_max_bytes.map(|bytes| bytes + 1)
            }),
            ("environment", &|step: &mut Step| {
                step.env
                    .insert("HERMIT_SCRIPT_TEST_JOBS".into(), "1".into());
            }),
            ("authored description", &|step: &mut Step| {
                step.description.insert(0, 'x')
            }),
        ] {
            let error = mutated(HOSTED_SCRIPT_UNIT_TESTS_TAG, edit);
            assert!(
                error.contains("in more than its hosted identity"),
                "{what}: {error}"
            );
        }
        let relabeled_local = mutated(SCRIPT_UNIT_TESTS_TAG, &|step| {
            step.labels.push(HOSTED_PORTABLE_LABEL.into())
        });
        assert!(
            relabeled_local.contains("keeps the hosted-portable label"),
            "{relabeled_local}"
        );
        let relabeled_hosted = mutated(HOSTED_SCRIPT_UNIT_TESTS_TAG, &|step| {
            step.labels.push("full".into())
        });
        assert!(
            relabeled_hosted.contains("has labels"),
            "{relabeled_hosted}"
        );
        let family = mutated(HOSTED_SCRIPT_UNIT_TESTS_TAG, &|step| {
            step.fail_fast_family = Some(SCRIPT_UNIT_TESTS_TAG.into())
        });
        assert!(family.contains("fail-fast family"), "{family}");
        let undescribed = mutated(HOSTED_SCRIPT_UNIT_TESTS_TAG, &|step| {
            step.description = step
                .description
                .replace(" HOSTED WALL BOUND 2026-10-06:", " HOSTED WALL 2026-10-06:")
        });
        assert!(
            undescribed.contains("lost its hosted wall description"),
            "{undescribed}"
        );
        let mut duplicated = committed.clone();
        duplicated.steps.push(hosted.clone());
        let error = assert_hosted_script_unit_tests(&duplicated).unwrap_err();
        assert!(error.contains("appears more than once"), "{error}");
        let mut missing = committed.clone();
        missing
            .steps
            .retain(|step| step.tag() != HOSTED_SCRIPT_UNIT_TESTS_TAG);
        let error = assert_hosted_script_unit_tests(&missing).unwrap_err();
        assert!(error.contains("is absent"), "{error}");

        // The assertion is wired into the generator's invariant set.
        let mut changed = committed.clone();
        changed
            .steps
            .iter_mut()
            .find(|step| step.tag() == HOSTED_SCRIPT_UNIT_TESTS_TAG)
            .unwrap()
            .timeout = 900;
        let cells = expected_cells(&crate::git_environment::checkout_root()).unwrap();
        let error = assert_invariants(&changed, &cells).unwrap_err();
        assert!(
            error.contains(&format!(
                "not the hosted {}s",
                crate::validation_dag_static::HOSTED_SCRIPT_UNIT_TESTS_WALL_SECONDS
            )),
            "{error}"
        );
    }
}
