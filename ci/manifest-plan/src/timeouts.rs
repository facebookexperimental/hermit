/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

pub const MANIFEST_SCHEMA: u64 = 3;
pub const DEFAULTS_FILE: &str = "defaults.yaml";
pub const MIN_TIMEOUT_SECONDS: u64 = 1;
pub const MAX_TIMEOUT_SECONDS: u64 = 1800;
/// Owner-approved ordinary-cell CPU bound: ceil(1.5 * 14.298 s) = 22 s.
pub const DEFAULT_TEST_CPU_TIMEOUT_SECONDS: u64 = 22;
/// Owner-approved ordinary-test wall backstop (policy 2026-11-01): 8x the
/// 22 s default CPU base, matching tests/e2e/manifests/defaults.yaml (180 s).
/// It was ceil(4 * 14.019 s) = 57 s until the timeout audit found cells whose
/// p99 wall sat at 57 s under contention while their CPU stayed within cap.
pub const DEFAULT_TEST_WALL_TIMEOUT_SECONDS: u64 = 180;
pub const TEST_CPU_TIMEOUT_MULTIPLIER_ENV: &str = "HERMIT_TEST_CPU_TIMEOUT_MULTIPLIER";
pub const TEST_WALL_TIMEOUT_MULTIPLIER_ENV: &str = "HERMIT_TEST_WALL_TIMEOUT_MULTIPLIER";

/// Frozen retained-data census used to calibrate the per-test policy.
pub const TIMEOUT_CALIBRATION_CUTOFF_UTC: &str = "2026-09-03T02:18:30Z";
pub const CALIBRATED_CI_CELL_COUNT: usize = 494;
pub const DEFAULT_COVERED_CI_CELL_COUNT: usize = 487;
pub const NON_CI_CELL_COUNT: usize = 173;
/// Additional selected cells covered by the KVM qualification evidence.
pub const KVM_RATCHET_CALIBRATION_SHA: &str = "92bacf12deba6a717f77cfcbd6afefc5ffb383f2";
pub const KVM_RATCHET_CALIBRATION_COMPLETED_UTC: &str = "2026-09-04T04:39:00Z";
pub const KVM_RATCHET_CI_CELL_COUNT: usize = 183;
pub const KVM_RATCHET_DEFAULT_COVERED_CI_CELL_COUNT: usize = 182;
pub const KVM_TIMED_PROGRESS_BAR_REQUALIFICATION_SHA: &str =
    "f190205a7b3e65e7ebf347ba0875b668fd72d9a7";
pub const KVM_TIMED_PROGRESS_BAR_REQUALIFICATION_COMPLETED_UTC: &str = "2026-09-05T03:43:05Z";
/// Cells removed from full selection after RUN1709 did not pass on the first attempt.
pub const KVM_RUN_1709_CI_REMOVAL_COUNT: usize = 10;
/// Cells selected after each passed three first-attempt canonical KVM L2 runs
/// with zero retries in the pinned glibc 2.42 validation image.
pub const KVM_PINNED_IMAGE_QUALIFIED_CI_CELL_COUNT: usize = 15;
/// Further KVM cells selected after three first-attempt canonical L2 passes
/// with zero retries in the pinned glibc 2.42 validation image.
pub const KVM_NEXT40_QUALIFICATION_SHA: &str = "4d8f866102882b6eeabdf99cc7e81433cc3c95c5";
pub const KVM_NEXT40_QUALIFICATION_COMPLETED_UTC: &str = "2026-09-04T20:26:39Z";
pub const KVM_NEXT40_QUALIFIED_CI_CELL_COUNT: usize = 30;
pub const KVM_NEXT40_DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS: u64 = 3;
pub const KVM_NEXT40_DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS: u64 = 7;
/// Further KVM cells selected after three first-attempt strict verification
/// passes with no retries in the pinned glibc 2.42 validation image.
pub const KVM_2026_09_08_EVIDENCE_SHA: &str = "9d4bb692ddfe02241e6341a2faeb83782215e1a5";
pub const KVM_2026_09_08_EVIDENCE_COMPLETED_UTC: &str = "2026-09-08T14:03:16Z";
pub const KVM_2026_09_08_SELECTED_CI_CELL_COUNT: usize = 21;
pub const KVM_2026_09_08_MAX_REQUIRED_CPU_SECONDS: u64 = 7;
pub const KVM_2026_09_08_MAX_REQUIRED_WALL_SECONDS: u64 = 20;
/// One ptrace chaos cell promoted after re-measuring its observation diversity
/// against its own UNCHANGED floor of `assert.min_distinct: 16`.
///
/// `c-programs/ipc-determinism` chaos/ptrace was held because a 2026-08-25 run
/// saw only 6 distinct observation classes. Re-measurement contradicts that: the
/// cell's 32 seeds produce 32 distinct status-plus-stdout classes, twice the
/// floor, with 32 of 32 same-seed strict comparisons matching. The floor was not
/// lowered; a control run with the floor raised to 33 fails, so the assertion is
/// live rather than decorative.
pub const IPC_DETERMINISM_CHAOS_EVIDENCE_SHA: &str = "0b26fb782192e017ef9103e27d017f8c73ceeeb4";
pub const IPC_DETERMINISM_CHAOS_EVIDENCE_COMPLETED_UTC: &str = "2026-09-15T22:07:28Z";
pub const IPC_DETERMINISM_CHAOS_SELECTED_CI_CELL_COUNT: usize = 1;
/// Four ptrace verify cells promoted after their quarantine causes were fixed:
/// `c-programs/nanosleep-threads-simple`, `c-programs/resource-determinism`,
/// `shared-futex-c/qemu-hello` and `util-c/pmu-skid`.
///
/// Three of them end with a deterministic nonzero guest disposition and now
/// declare it through `expected_guest_exit`, which is checked only after the
/// unchanged canonical L2 match; `resource-determinism` needed a guest loop long
/// enough to cross one virtual `times()` tick. Each cell passed five
/// consecutive strict verify runs on the ptrace backend at the evidence SHA.
///
/// Since 2026-09-27 that guest loop waits for two system-CPU ticks instead of
/// one, so the elapsed-clock check no longer depends on tick phase. Under
/// ptrace strict verify the loop now ends after 362 (parent) and 398 (child)
/// iterations, identical across 5 runs, and each of 11 whole verify runs took
/// 0.9 to 3.2 s of wall time, far inside the unchanged 57 s default wall timeout.
pub const PTRACE_2026_09_24_EVIDENCE_SHA: &str = "17effafddad25b445d21beb33fd74bc4bf5c7bf1";
pub const PTRACE_2026_09_24_EVIDENCE_COMPLETED_UTC: &str = "2026-09-25T03:15:24Z";
pub const PTRACE_2026_09_24_SELECTED_CI_CELL_COUNT: usize = 4;
/// One ptrace verify cell re-selected after the guest mount model excluded
/// ephemeral host FUSE seed mounts (`fuse.squashfuse_ll` mounts whose last
/// path component is a host seed name, `<hex>-seed-<seed>-ns-<digits>`, with
/// `<seed>` a per-process `nspid<digits>_cgpid<digits>` or a named host tool):
/// `system-utils/procfs-sanitized-paths` passed 60 of 60 `test-harness run`
/// repetitions with the harness retry, and 60 of 60 at the first attempt, at
/// the evidence head under its manifest comparison profile
/// (`compare_io_buffers: true, rcb_time: false`), 2026-10-04 09:38:46Z to
/// 09:41:42Z. A mountinfo monitor running alongside saw one row change, an
/// excluded per-process seed mount added at 09:41:31Z during repetition 56,
/// which matched. The 60-repetition window contained no guest-visible host
/// mount churn. Guest-visible host mount churn outside the excluded class,
/// such as `/run/user/<uid>` tmpfs mounts
/// (<https://github.com/rrnewton/hermit/issues/1820>), can still fail a first
/// attempt: 180 repetitions at the previous grammar
/// (d547b64d3b9f9976232aa1bb71ea7773b7f73d1a) passed 180 of 180 with the
/// retry and 177 of 180 at the first attempt, with two mountinfo-read
/// divergences, one of them coinciding with a `/run/user/0` unmount, and one
/// unrelated host-directory `newfstatat` size change. The real fix is one
/// shared mount snapshot (<https://github.com/rrnewton/hermit/issues/3627>).
/// Evidence SHA is the tree the measurement binary was built from. The
/// result rows record `source_tree_dirty: true` only because the slot's
/// `reverie` submodule checkout (51186070) differed from the pinned gitlink;
/// Cargo builds Reverie from the pinned git rev in `Cargo.lock`, which at the
/// measurement was d646498e4c5ec2fbdd48d9eb0cfc26dfb4468918, not from that
/// checkout. Later heads pin a newer Reverie (034ebf29 when this landed); its
/// three intervening commits change KVM timestamp classes and launch-time
/// descriptor allocation, not mount or procfs handling.
pub const PROCFS_MOUNTINFO_2026_09_25_EVIDENCE_SHA: &str =
    "ab7f0dd15120aeecea647940feca712741ec214d";
pub const PROCFS_MOUNTINFO_2026_09_25_EVIDENCE_COMPLETED_UTC: &str = "2026-10-04T09:41:42Z";
pub const PROCFS_MOUNTINFO_2026_09_25_SELECTED_CI_CELL_COUNT: usize = 1;
/// Cells slice S13 of <https://github.com/rrnewton/hermit/issues/3301> selected
/// when it replaced `tests/backend-parity/run_matrix.py --backend dbt` with
/// manifest cells: 26 DBT verify cells, one ptrace verify cell for each of the
/// 13 tests it declared, and the DBT and ptrace custom cells of
/// `c-programs/io-uring-fallback`.
///
/// Each of the 41 passed twice through `test-harness run` on the
/// `hermit-strict` binary built from the evidence SHA (binary_sha256
/// 037ad220fb4928cea94d79b0f77020001cb6140bf1feb3e929e28bfd9fce2560) with the
/// S13 manifests: once in the repository working directory and once in the
/// isolated `/test` working directory inside a rootless user and mount
/// namespace. The largest of the 82 samples took 1537 ms of wall time and
/// 1062 ms of CPU time, so the ordinary 22 s CPU and 57 s wall bounds cover
/// them without an override.
pub const DBT_MATRIX_2026_09_29_EVIDENCE_SHA: &str = "12371d6cbf8a56c69175baea5baeb7507ca7e9cf";
pub const DBT_MATRIX_2026_09_29_EVIDENCE_COMPLETED_UTC: &str = "2026-09-29T06:09:53Z";
pub const DBT_MATRIX_2026_09_29_SELECTED_CI_CELL_COUNT: usize = 41;
pub const DBT_MATRIX_2026_09_29_MAX_MEASURED_CPU_MILLIS: u64 = 1062;
pub const DBT_MATRIX_2026_09_29_MAX_MEASURED_WALL_MILLIS: u64 = 1537;
/// Three of those DBT verify cells were already enabled with `ci: false` before
/// S13, so they leave the enabled-but-unselected census.
pub const DBT_MATRIX_2026_09_29_PROMOTED_CI_FALSE_TESTS: [&str; 3] = [
    "c-programs/listmount-enosys",
    "c-programs/process-vm-readv-refusal-probe",
    "c-programs/process-vm-writev-refusal-probe",
];
/// S13 also enabled one DBT verify cell with `ci: false`, so it joins that
/// census: `c-programs/io-uring-fallback` fails DBT verification because of
/// <https://github.com/rrnewton/reverie/issues/764>, and its custom DBT cell
/// carries the matrix case instead.
pub const DBT_MATRIX_2026_09_29_ENABLED_CI_FALSE_TESTS: [&str; 1] =
    ["c-programs/io-uring-fallback"];
/// Fold 1 of <https://github.com/rrnewton/hermit/issues/3448> moved the
/// portable strict compatibility corpus out of 189 generated `compat.<label>`
/// validation nodes and into `tests/e2e/manifests/compat.yaml`: one ptrace
/// verify cell per program. These cells are not new coverage; each one ran as
/// its own node, and passed, in the full validation of the evidence SHA. They
/// keep those nodes' wall bounds (60 s, and 20 s for the five diagnostic rows)
/// rather than the ordinary 22/57 bounds. The nodes' 120 s CPU cap cannot be
/// stated because a cell's CPU budget must stay below its wall bound, so the
/// CPU budgets are 59 s and 19 s; the slowest program used 2.9 s.
pub const STRICT_COMPAT_FOLD_2026_10_01_EVIDENCE_SHA: &str =
    "76980bac89901c3ecefbefc816ed47bcf099eda6";
/// Since 2026-10-13 the full run also selects the ptrace verify cells of 25
/// rows that were sabre-compat-only, with the same 59/60 s bounds, so that
/// parity compares them (<https://github.com/rrnewton/hermit/issues/4269>):
/// 189 + 25.
pub const STRICT_COMPAT_FOLD_2026_10_01_SELECTED_CI_CELL_COUNT: usize = 214;
/// Since 2026-10-20 the full run also has the compat corpus's ptrace replay
/// cells (`replay.full` in `tests/e2e/manifests/compat.yaml`), with the rr run
/// type's 59/60 s bounds, except the java/javac compile+run rows and rustc at
/// 59/177 (the replay section's `slow` group, 2026-10-21): 212 selected after
/// two clean nightly pressure sweeps, and 3 enabled with `ci: false` (lsof,
/// cscope and zip-unzip). The 338-cell flip of 2026-10-30 selected df, lua
/// and perl as well: 215 selected, 218 enabled. The java/javac compile+run
/// split of 2026-11-05 adds two net rows: 217 selected, 220 enabled.
pub const COMPAT_REPLAY_FULL_2026_10_20_ENABLED_CELL_COUNT: usize = 220;
/// Ptrace replay cells selected when
/// <https://github.com/rrnewton/hermit/pull/3580> taught the recorder and
/// replayer `select` and `pselect6`. Before it, replay of both programs
/// diverged; each passed five consecutive replay runs on the ptrace backend at
/// Hermit 1dd202e847ccf0fa149a442701f23b2ae1c3ede6. They keep the ordinary
/// 22/57 bounds.
pub const SELECT_REPLAY_2026_10_03_TESTS: [&str; 2] = [
    "c-programs/poll-readiness",
    "c-programs/pselect6-simulation",
];
pub const SELECT_REPLAY_2026_10_03_SELECTED_CI_CELL_COUNT: usize = 2;
/// SaBRe verify cells selected after ten clean first-attempt strict
/// verification repetitions each, with retries off, at the evidence SHA
/// (`ci/compat-envelope/pressure-test.rs run --probe-disabled --backend sabre
/// --repetitions 10 --no-retry`, runs `sabre-promote-c3f7b2bcfa00-20261003`
/// and `sabre-promote-red-c3f7b2bcfa00-20261003`). 120 of them had SaBRe
/// under `backends_disabled`; the 8 in
/// [`SABRE_2026_10_03_PROMOTED_CI_FALSE_TESTS`] were enabled with
/// `ci.sabre: false` after timing out at the former 15-second cell limit.
///
/// The 1,280 verify invocations took at most 2,697 ms of wall time. The
/// largest whole cell, test harness included, used 5,819 ms of CPU time and
/// 6,283 ms of wall time, so the ordinary 22 s CPU and 57 s wall bounds cover
/// them without an override.
pub const SABRE_2026_10_03_EVIDENCE_SHA: &str = "c3f7b2bcfa0061d1cc6a308ac51761ff0ed29101";
pub const SABRE_2026_10_03_EVIDENCE_COMPLETED_UTC: &str = "2026-10-03T20:42:34Z";
pub const SABRE_2026_10_03_SELECTED_CI_CELL_COUNT: usize = 128;
pub const SABRE_2026_10_03_MAX_MEASURED_CPU_MILLIS: u64 = 5819;
pub const SABRE_2026_10_03_MAX_MEASURED_WALL_MILLIS: u64 = 6283;
/// The SaBRe verify cells among those 128 that were already enabled with
/// `ci: false`, so they leave the enabled-but-unselected census.
pub const SABRE_2026_10_03_PROMOTED_CI_FALSE_TESTS: [&str; 8] = [
    "c-programs/dbt-copied-tiocgpgrp",
    "c-programs/dbt-wait-lifecycle",
    "c-programs/get-robust-list-child",
    "c-programs/pidfd-waitid-child",
    "c-programs/ptrace-attach-eperm",
    "c-programs/ptrace-seize-eperm",
    "c-programs/remap-file-pages-tmpfile-enosys",
    "c-programs/so-incoming-cpu-tcp4",
];
/// LiteInst host-hybrid cells selected after ten clean first-attempt strict
/// verification repetitions each. Keep this evidence separate from the frozen
/// census and the KVM qualifications; the ordinary 22/57 bounds are unchanged.
/// This group and the 2026-09-17 group below are history: the owner reset of
/// 2026-10-04 switched every LiteInst cell off
/// (<https://github.com/rrnewton/hermit/issues/3745>).
pub const LITEINST_2026_09_16_EVIDENCE_SHA: &str = "ed99e05133b00058fafed7f3dfaf48ab8fd334e6";
pub const LITEINST_2026_09_16_EVIDENCE_COMPLETED_UTC: &str = "2026-09-16T22:31:37Z";
pub const LITEINST_2026_09_16_SELECTED_CI_CELL_COUNT: usize =
    LITEINST_2026_09_16_TIMEOUT_CALIBRATIONS.len();
/// Previously disabled LiteInst host-hybrid cells selected from ten clean
/// first-attempt strict repetitions each at the recorded historical source.
/// The current shared Detcore robust-exit change is disclosed in the dated
/// qualification report; this is not a fresh measurement of that runtime.
pub const LITEINST_2026_09_17_EVIDENCE_SHA: &str = "26bda94103ad20cf1d572bac5bc50217826eebed";
pub const LITEINST_2026_09_17_EVIDENCE_DETCORE_TREE: &str =
    "779213274890cd37daafae32ea5a73c1f84090a6";
pub const LITEINST_2026_09_17_EVIDENCE_COMPLETED_UTC: &str = "2026-09-17T00:18:06Z";
pub const LITEINST_2026_09_17_SELECTED_CI_CELL_COUNT: usize =
    LITEINST_2026_09_17_TIMEOUT_CALIBRATIONS.len();
/// Among the 182 KVM ratchet cells covered by the ordinary defaults, retained
/// passing evidence has one to three samples per cell. These are the largest
/// bounds produced by the owner-approved formula.
pub const KVM_RATCHET_DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS: u64 = 5;
pub const KVM_RATCHET_DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS: u64 = 22;
/// Among the 487 calibrated cells without an explicit override, these are the
/// largest bounds produced by the owner-approved formula.
pub const DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS: u64 = 12;
pub const DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS: u64 = 49;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimeoutCalibration {
    pub test: &'static str,
    pub mode: &'static str,
    pub backend: &'static str,
    pub samples: usize,
    pub p90_cpu_usec: u64,
    pub p90_wall_millis: u64,
    pub required_cpu_seconds: u64,
    pub required_wall_seconds: u64,
    pub configured_cpu_seconds: u64,
    pub configured_wall_seconds: u64,
}

/// The only selected cells whose retained p90-derived bounds exceed at least
/// one ordinary default at [`TIMEOUT_CALIBRATION_CUTOFF_UTC`].
pub const EXPLICIT_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 7] = [
    // The gVisor batch-2 qualification allowance (2026-11-07): the only
    // selected cell whose measured bound exceeds a default. Samples are
    // the low-concurrency retries in the pinned hermetic image; the
    // configured CPU bound is ceil(1.5 x 21.23) and wall 8x it, the same
    // measured-allowance pattern as the entries below.
    TimeoutCalibration {
        test: "gvisor/eventfd-eventfdtest-notifynonzero",
        mode: "verify",
        backend: "ptrace",
        samples: 1,
        p90_cpu_usec: 21_230_000,
        p90_wall_millis: 24_370,
        required_cpu_seconds: 32,
        required_wall_seconds: 98,
        configured_cpu_seconds: 32,
        configured_wall_seconds: 256,
    },
    TimeoutCalibration {
        test: "applications/kvm-python-examples",
        mode: "verify",
        backend: "kvm",
        samples: 58,
        p90_cpu_usec: 16_656_796,
        p90_wall_millis: 18_271,
        required_cpu_seconds: 25,
        required_wall_seconds: 74,
        configured_cpu_seconds: 25,
        configured_wall_seconds: 74,
    },
    TimeoutCalibration {
        test: "applications/timed-progress-bar",
        mode: "verify",
        backend: "ptrace",
        samples: 60,
        p90_cpu_usec: 20_710_660,
        p90_wall_millis: 22_531,
        required_cpu_seconds: 32,
        required_wall_seconds: 91,
        configured_cpu_seconds: 32,
        configured_wall_seconds: 91,
    },
    // The identical user-facing example workload (dh-1j6br, 2026-11-08):
    // 291 completed retained verify/ptrace rows from the seven days
    // before the fix give the p90 below, while loaded attempts were
    // censored at the ordinary 22 CPU-s cap (maximum recorded value
    // 22.073927 CPU-s). The configured CPU bound follows the censored
    // allowance pattern, ceil(1.5 x 22.07) = 34, and configured wall is
    // the owner policy's 8x that CPU bound. Required bounds remain the
    // ordinary p90 formulas.
    TimeoutCalibration {
        test: "applications/example-timed-progress-bar",
        mode: "verify",
        backend: "ptrace",
        samples: 291,
        p90_cpu_usec: 15_707_994,
        p90_wall_millis: 18_619,
        required_cpu_seconds: 24,
        required_wall_seconds: 75,
        configured_cpu_seconds: 34,
        configured_wall_seconds: 272,
    },
    TimeoutCalibration {
        test: "c-programs/fp-reduction-nondeterminism",
        mode: "chaos",
        backend: "ptrace",
        samples: 59,
        p90_cpu_usec: 30_251_855,
        p90_wall_millis: 34_964,
        required_cpu_seconds: 46,
        required_wall_seconds: 105,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 105,
    },
    TimeoutCalibration {
        test: "data-handling/dd-partial-transfers",
        mode: "verify",
        backend: "ptrace",
        samples: 60,
        p90_cpu_usec: 12_732_855,
        p90_wall_millis: 14_275,
        required_cpu_seconds: 20,
        required_wall_seconds: 58,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 58,
    },
    TimeoutCalibration {
        test: "data-handling/zstd-multithread",
        mode: "verify",
        backend: "ptrace",
        samples: 59,
        p90_cpu_usec: 37_109_853,
        p90_wall_millis: 39_112,
        required_cpu_seconds: 56,
        required_wall_seconds: 118,
        configured_cpu_seconds: 56,
        configured_wall_seconds: 118,
    },
];

/// KVM cells whose qualification evidence needs a bound above the ordinary
/// default. This is separate from the earlier full retained-data census so its
/// source revision and sample count stay explicit.
/// Three cells the 338-cell flip of 2026-10-30 made required with measured
/// bounds above the ordinary default, from local samples on the host named in
/// docs/TESTING_ENVIRONMENTS.md under "Named measurement hosts", at the flip
/// head (test-harness run, 2026-10-30); each cell was also CLEAN on the
/// nightly pressure sweeps of 2026-10-29 and 2026-10-30. Configured bounds
/// follow the manifest-declared rules recorded in each cell's reason:
/// ceil(1.5x measured CPU) and ceil(3x measured wall). The third cell,
/// python-io-subprocess-time, left the blocking validate on 2026-10-31
/// (deselected with python-dict-hash-iteration under the owner's
/// deselect-and-fix-forward rule after its CPU cost inside full validates
/// reached 2.6x solo; root cause:
/// <https://github.com/rrnewton/hermit/issues/4996>), so its calibration is
/// removed with the cell; its measurements stay in that issue and in the
/// manifest git history.
pub const FLIP_2026_10_30_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 2] = [
    TimeoutCalibration {
        test: "applications/kvm-python-examples",
        mode: "verify",
        backend: "ptrace",
        samples: 1,
        p90_cpu_usec: 40_920_000,
        p90_wall_millis: 42_271,
        required_cpu_seconds: 62,
        required_wall_seconds: 127,
        configured_cpu_seconds: 62,
        configured_wall_seconds: 127,
    },
    TimeoutCalibration {
        test: "data-handling/zstd-multithread",
        mode: "verify",
        backend: "dbt",
        samples: 2,
        p90_cpu_usec: 27_269_000,
        p90_wall_millis: 29_307,
        required_cpu_seconds: 41,
        required_wall_seconds: 88,
        configured_cpu_seconds: 41,
        configured_wall_seconds: 88,
    },
];

pub const KVM_RATCHET_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] = [TimeoutCalibration {
    test: "applications/timed-progress-bar",
    mode: "verify",
    backend: "kvm",
    samples: 3,
    p90_cpu_usec: 12_809_181,
    p90_wall_millis: 13_753,
    required_cpu_seconds: 20,
    required_wall_seconds: 56,
    configured_cpu_seconds: 24,
    configured_wall_seconds: 80,
}];

/// The KVM verify cell of rustc-hello, given a measured budget by fd5b1cc1
/// ("Give rustc-hello verify/kvm a measured budget for the Reverie 1319 CPU
/// regression") when Reverie PR 1319 made the KVM memory model track every
/// mapping change; the fix is tracked in minibeads dh-ss1l0, which restores
/// the default bound. CPU: the three validate-profile runs that commit
/// recorded (26.31/26.82/27.15 CPU s), so ceil(1.5 x 27.15) = 41. Wall: that
/// commit recorded no wall times, so the wall sample is the one passing
/// queue validation of e4c69917 on 2026-11-09 (35.607 s; that run used
/// 29.83 CPU s, 73% of the cap). The configured wall is 8 x the CPU cap
/// under the owner's 2026-11-01 rule, not the p90 wall formula, so this
/// table stays out of the formula-drift check, like the 2026-10-30 table.
pub const KVM_2026_11_08_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] = [TimeoutCalibration {
    test: "language-runtimes/rustc-hello",
    mode: "verify",
    backend: "kvm",
    samples: 3,
    p90_cpu_usec: 27_150_000,
    p90_wall_millis: 35_607,
    required_cpu_seconds: 41,
    required_wall_seconds: 328,
    configured_cpu_seconds: 41,
    configured_wall_seconds: 328,
}];

/// The KVM verify cell of node-v8-jit, re-based from the look-back over 83
/// validate-profile post-land validations (2026-11-22 to 2026-11-26): 38
/// final PASS rows, max 21.622 CPU s, earliest-10 PASS median 19.204 and
/// latest-10 median 17.235 (flat, ratio 0.897), while identical hermit
/// bytes span 10.636..20.584 CPU s under load and 7 runs were killed at
/// the default 22. The p90 fields are the nearest-rank p90 over those 38
/// final PASS rows' `cpu_usage_usec` and `duration_ms` in each run's
/// `e2e/portable/manifest_language_runtimes/results.jsonl` under
/// `ignored/validate/artifacts/` on the validation host; the look-back record
/// (table.md/data.json, cited in the commit) carries those exact fields
/// per row, so both p90s recompute from it alone. The configured CPU
/// bound is ceil(1.5 x 21.622) = 33, the 1.5x measured-max rule; the
/// configured wall is 8 x 33 = 264, which covers the p90 wall formula's
/// 90 s.
pub const KVM_2026_11_26_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] = [TimeoutCalibration {
    test: "language-runtimes/node-v8-jit",
    mode: "verify",
    backend: "kvm",
    samples: 38,
    p90_cpu_usec: 20_889_544,
    p90_wall_millis: 22_430,
    required_cpu_seconds: 32,
    required_wall_seconds: 90,
    configured_cpu_seconds: 33,
    configured_wall_seconds: 264,
}];

/// The KVM verify cell of compat/rustc, given its sibling replay
/// cell's slow class as a point fix (lead 2026-11-27). Its own KVM
/// charges are censored at the ordinary 22 CPU s in 57 of 59
/// attempts since 2026-11-22, so the retained samples are the
/// sibling replay/ptrace cell's 30 passes (charge equal to wait4
/// total, max 40.37 CPU s); KVM's charge over its own wait4 on
/// readable kills is at most 11.15 CPU s, bounding a completed
/// KVM charge near 51.5. The p90 fields are the sibling passes'
/// nearest-rank p90, so the required bounds recompute from them;
/// the configured bounds are the sibling slow class itself: about
/// 18% over the roughly 50 CPU-s worst case, BELOW the 1.5x rule,
/// because the class already exists for this workload.
/// Falsifier: completed KVM charges repeatedly above 51.5 CPU-s
/// (the bound argument's own maximum: the sibling's 40.37 plus
/// KVM's extra 11.15) mean real KVM-path growth to chase, and
/// the parked measuring runs return; no budget is raised again
/// first.
pub const KVM_2026_11_27_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] = [TimeoutCalibration {
    test: "compat/rustc",
    mode: "verify",
    backend: "kvm",
    samples: 30,
    p90_cpu_usec: 36_430_000,
    p90_wall_millis: 39_100,
    required_cpu_seconds: 55,
    required_wall_seconds: 118,
    configured_cpu_seconds: 59,
    configured_wall_seconds: 177,
}];

/// The six ptrace chaos cells a full Buck sweep stopped at the ordinary
/// 22 CPU s on 2026-12-22, every one on its second attempt with its charge
/// censored just over the line (22.01-22.09 CPU s). The 22 was never
/// derived for them, which is the provenance this table replaces:
/// `DEFAULT_TEST_CPU_TIMEOUT_SECONDS` is ceil(1.5 x 14.298), and 14.298
/// CPU s is the single completing `data-handling/dd-partial-transfers`
/// sample that prompted the policy (`docs/TIMEOUT_LADDER.md`). In the
/// retained census through [`TIMEOUT_CALIBRATION_CUTOFF_UTC`] the other
/// 487 selected cells required at most
/// [`DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS`] CPU s, and
/// `c-programs/ipc-determinism` chaos wasn't selected until 2026-09-15,
/// on diversity evidence with no CPU figure ([`IPC_DETERMINISM_CHAOS_EVIDENCE_SHA`]).
///
/// Measured on 2026-12-23 on the host named in
/// `docs/TESTING_ENVIRONMENTS.md` ("Named measurement hosts"), optimized
/// Buck bundle, through `test-harness run` as `ci/buck-e2e/cell.sh` invokes
/// it. Stock, the six cells in one `buck2 test` all passed on attempt 1 at
/// 9.915-11.688 CPU s. Alone at a 4x CPU multiplier, three repeats each,
/// typical cost was 11-14 CPU s (about 0.36 CPU s per seed's verify pair;
/// a chaos cell is 32 seeds times two strict runs plus a comparison over a
/// tiny guest, so the guest work was never the cost), and every repeat
/// passed with an identical diversity histogram. CPU time itself inflates
/// with concurrent Hermit invocations, though: exactly 4, 8 and 16 copies
/// of `determinism-stress/order-violation` at once gave medians of 14.083,
/// 15.350 and 23.413 CPU s, with every one of the 16 between 22.699 and
/// 24.060, and a neighbor spike took `thread-contention` alone to 33.885
/// and then 40.593 CPU s at host load 106-112, its schedule bit-identical.
/// Local cells declare no Buck resources, so a sweep starts every runnable
/// local cell at once; KVM has a concurrency slot in `cell.sh` for a
/// measured global kernel lock, and ptrace has none.
///
/// How 46 follows from those numbers, with one treatment of the spike.
/// The counted arm alone gives ceil(1.5 x 24.060) = 37 by the ordinary
/// rule, and that number is already falsified: `thread-contention`
/// completed at 40.593 CPU s alone during a neighbor spike, so counted
/// copies of my own aren't the worst regime these cells meet on a shared
/// host. The spike counts, then, and the bound has to cover it. Applying
/// 1.5x to it gives 61, past the 60 CPU-s ceiling, and it would size
/// every run to a contention event rather than to work: the spike's excess
/// over the cell's 12.467 CPU s quiet repeat was other tenants, with an
/// identical schedule. 46 is the departure stated plainly — 13% over the
/// worst case observed anywhere in the session, 1.9x the counted worst
/// case at 16 copies, and under the ceiling. Whether it clears a full
/// sweep on a hotter day isn't known, because sixteen copies of one cell
/// isn't a sweep with ordinary verify cells as neighbors and the knee
/// between 8 and 16 says inflation isn't linear. The seventh chaos cell's
/// bound carries none of this argument: its 46 dates from a September p90
/// of a guest that shrank fourfold in November, and it measured
/// 14.134-14.393 CPU s here.
///
/// One number for six cells is the honest shape, at a price worth naming.
/// The cost is the shared 64 Hermit startups, the guests are negligible,
/// and the alone repeats ran cell by cell while host load decayed, so cell
/// and time are fully confounded and per-cell bounds would encode who ran
/// during a spike. But 46 is 3.4-3.8x the alone maximum for four of the
/// six, and the same budget governs the cargo validate flow, which runs
/// far fewer cells at once than a Buck sweep. It doesn't work as a tight
/// inner cap any more: a real doubling of per-invocation cost would still
/// pass alone. Falsifier, observable under the cap: exactly 16 copies of
/// `order-violation` at once completing with a maximum above 37 CPU s
/// (ceil(1.5 x the 24.060 measured here) means real per-invocation
/// growth or a missing ptrace slot to chase, and no budget is raised
/// again first. Alone repeats can't carry a falsifier of their own,
/// since `thread-contention`'s alone median here was already 33.885
/// CPU s under neighbor load.
///
/// What's not known: whether per-invocation cost grew since September.
/// The census is recorded as counts only, so nothing in the source shows
/// whether five of these six were in it; if they were, their p90 was at
/// most 8 CPU s, against 11.4-14.4 alone now, with route, host and load
/// all differing. That doesn't prove growth, and it doesn't prove its
/// absence either. The concurrency arm has one batch per width, run in
/// ascending order while background load rose, and nobody has profiled
/// ptrace to name a lock; the tightness inside each width makes a width
/// effect the best explanation, and the KVM comparison is an analogy.
///
/// The p90 fields are the nearest rank over three alone repeats, which is
/// the maximum, not a percentile of a distribution. These five recompute
/// exactly by the ordinary formulas and their configured bounds cover
/// their required ones, so they join the formula-drift check like any
/// ordinary entry. `thread-contention` sits apart below, because it's
/// the first entry in any calibration table configured below its required
/// bound and no existing table is precedent for that: the flip tables and
/// `KVM_2026_11_08` stay out of the drift check over their wall formula,
/// with every entry still configured at or above required.
pub const CHAOS_2026_12_23_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 5] = [
    TimeoutCalibration {
        test: "chaos-c/lock-granularity",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 20_937_744,
        p90_wall_millis: 46_981,
        required_cpu_seconds: 32,
        required_wall_seconds: 141,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "c-programs/ipc-determinism",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 13_596_104,
        p90_wall_millis: 27_705,
        required_cpu_seconds: 21,
        required_wall_seconds: 111,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "c-programs/thread-sync-determinism",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 13_380_740,
        p90_wall_millis: 32_482,
        required_cpu_seconds: 21,
        required_wall_seconds: 98,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "determinism-stress/order-violation",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 13_455_077,
        p90_wall_millis: 35_494,
        required_cpu_seconds: 21,
        required_wall_seconds: 107,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "determinism-stress/thread-interleaving",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 12_035_449,
        p90_wall_millis: 28_741,
        required_cpu_seconds: 19,
        required_wall_seconds: 115,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
];

/// `thread-contention`, the one chaos cell the neighbor spike landed on,
/// kept out of the formula-drift check by name rather than by table. Its
/// required bound is ceil(1.5 x 40.593) = 61 and its configured bound is
/// the shared 46, for the reasons above; the runner audit still holds its
/// manifest exception equal to this entry.
pub const CHAOS_CONTENTION_2026_12_23_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] =
    [TimeoutCalibration {
        test: "determinism-stress-c/thread-contention",
        mode: "chaos",
        backend: "ptrace",
        samples: 3,
        p90_cpu_usec: 40_593_243,
        p90_wall_millis: 111_796,
        required_cpu_seconds: 61,
        required_wall_seconds: 336,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    }];

/// The seven KVM chaos cells, measured alone before anyone selected them.
/// The catalogue called chaos unsupported by KVM long after the backend grew
/// Detcore's scheduler and a real preemption timer, so a census probed each
/// disabled cell three times at a 4x CPU multiplier, first attempt only,
/// beside one ptrace control per cell. Measured 2026-12-26 on the host named
/// in `docs/TESTING_ENVIRONMENTS.md` ("Named measurement hosts"), optimized
/// Buck bundle, through `test-harness run --probe-disabled --no-retry`:
/// every repeat passed, and each cell's class histogram and every seed's
/// status and stdout matched its ptrace control exactly. Alone cost was
/// 10.3-13.3 CPU s, in ptrace's range, because a chaos cell is 64 Hermit
/// startups over a tiny guest either way. One lock-granularity repeat took
/// 110.0 wall seconds at 10.392 CPU s under neighbor load, its schedule
/// unchanged; that spike is why its required wall is 330.
///
/// One number for seven cells, and the same number ptrace carries, though
/// the first arm argued for less. Sixteen KVM copies of order-violation
/// alone on a quiet host read a median of 19.065 CPU s and a maximum of
/// 19.319, but that batch wasn't the sweep regime: `cell.sh` puts its KVM
/// pool inside a 32-wide tracing pool, and the cargo route has no KVM slot
/// at all. The mixed batch that followed ran exactly 16 copies of
/// fp-reduction, the dearest cell alone, on KVM beside 16 ptrace chaos
/// neighbors, uncensored at a 4x multiplier on a busier host. Every copy
/// passed, and the charges came out equal across backends, 37.251-38.674
/// CPU s on KVM against the neighbors' 37.589-38.754, roughly double the
/// quiet arm. One batch can't separate pool width from neighbor load, and
/// this chain doesn't pretend to; a sweep day looks like that batch rather
/// than the quiet one either way.
///
/// Forty-six is a stated departure, about 1.19x the observed worst case for
/// both backends. The ordinary factor would give ceil(1.5 x 38.674) = 59,
/// just under the 60 ceiling above and too loose to work as an inner cap,
/// which is the shape ptrace's chain already departed from. Wall stays 368
/// because lock-granularity's required wall is 330 from the spike above.
/// Ten fresh first attempts per cell passed alone at charges of 13.103 or
/// less, and the seven cells then passed as local Buck tests. The p90 fields
/// are the nearest rank over three alone repeats, which is the maximum.
/// Falsifier, observable under the cap: exactly 16 copies of
/// `c-programs/fp-reduction-nondeterminism` on KVM beside 16 ptrace chaos
/// neighbors completing above 38.674 CPU s by more than neighbor noise, or
/// a KVM chaos cell stopped at the bound in a sweep, means real
/// per-invocation growth or a missing concurrency bound to chase, and no
/// budget is raised again first.
pub const KVM_CHAOS_2026_12_26_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 7] = [
    TimeoutCalibration {
        test: "c-programs/fp-reduction-nondeterminism",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 13259010,
        p90_wall_millis: 25139,
        required_cpu_seconds: 20,
        required_wall_seconds: 101,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "c-programs/ipc-determinism",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 13006088,
        p90_wall_millis: 32536,
        required_cpu_seconds: 20,
        required_wall_seconds: 98,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "c-programs/thread-sync-determinism",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 12235031,
        p90_wall_millis: 27426,
        required_cpu_seconds: 19,
        required_wall_seconds: 110,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "chaos-c/lock-granularity",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 10594284,
        p90_wall_millis: 110000,
        required_cpu_seconds: 16,
        required_wall_seconds: 330,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "determinism-stress-c/thread-contention",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 12835917,
        p90_wall_millis: 41172,
        required_cpu_seconds: 20,
        required_wall_seconds: 124,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "determinism-stress/order-violation",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 12061377,
        p90_wall_millis: 26591,
        required_cpu_seconds: 19,
        required_wall_seconds: 107,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
    TimeoutCalibration {
        test: "determinism-stress/thread-interleaving",
        mode: "chaos",
        backend: "kvm",
        samples: 3,
        p90_cpu_usec: 11048399,
        p90_wall_millis: 24001,
        required_cpu_seconds: 17,
        required_wall_seconds: 97,
        configured_cpu_seconds: 46,
        configured_wall_seconds: 368,
    },
];

/// The DBT verify cell of the Python random example, from its 249 passing
/// result rows in coordinator-launched full validations of 2026-10-11 to
/// 2026-10-25 (row-level `cpu_usage_usec` and `duration_ms`), after the
/// default CPU bound stopped the validation of f8adb23a at 22.0 CPU seconds.
/// The configured CPU bound covers that stop (ceil(1.5 x 22.0) = 33).
pub const DBT_2026_10_25_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 1] = [TimeoutCalibration {
    test: "language-runtimes/example-python-random",
    mode: "verify",
    backend: "dbt",
    samples: 249,
    p90_cpu_usec: 17_274_987,
    p90_wall_millis: 23_556,
    required_cpu_seconds: 26,
    required_wall_seconds: 95,
    configured_cpu_seconds: 33,
    configured_wall_seconds: 95,
}];

/// Five DBT verify cells the 288-cell flip made required and full validation
/// stopped at the default 22 CPU s. The validation of 77635530182d stopped
/// compat/git, compat/ld, compat/pkg-config and language-runtimes/node-v8-jit;
/// the landed flip's validation of 330a8b849db3 then stopped compat/node on its
/// local Buck route (22.093 CPU s recorded at the kill). Local single samples
/// on the host named in docs/TESTING_ENVIRONMENTS.md under "Named measurement
/// hosts", at the flip head (test-harness run, 4x timeout multiplier,
/// 2026-10-27) measured the first four cells' CPU/wall below; five Buck-cell
/// runs of compat/node at 25d8071f6aa measured 13.487-14.242 CPU s (max wall
/// 24.838 s). The configured CPU bound is ceil(1.5 x 22.0) = 33, the same rule
/// as DBT_2026_10_25 above, because the validate-context measurement is the
/// 22.0 stop itself. Wall stays at the 57 s default: every measured wall sample
/// is at most 31.5 s and the cells are CPU-bound.
pub const DBT_FLIP_2026_10_27_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 5] = [
    TimeoutCalibration {
        test: "compat/git",
        mode: "verify",
        backend: "dbt",
        samples: 1,
        p90_cpu_usec: 12_464_774,
        p90_wall_millis: 13_744,
        required_cpu_seconds: 19,
        required_wall_seconds: 21,
        configured_cpu_seconds: 33,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "compat/ld",
        mode: "verify",
        backend: "dbt",
        samples: 1,
        p90_cpu_usec: 14_867_876,
        p90_wall_millis: 16_055,
        required_cpu_seconds: 23,
        required_wall_seconds: 25,
        configured_cpu_seconds: 33,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "compat/pkg-config",
        mode: "verify",
        backend: "dbt",
        samples: 1,
        p90_cpu_usec: 13_171_550,
        p90_wall_millis: 14_464,
        required_cpu_seconds: 20,
        required_wall_seconds: 22,
        configured_cpu_seconds: 33,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "compat/node",
        mode: "verify",
        backend: "dbt",
        samples: 5,
        p90_cpu_usec: 14_242_037,
        p90_wall_millis: 24_838,
        required_cpu_seconds: 22,
        required_wall_seconds: 38,
        configured_cpu_seconds: 33,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "language-runtimes/node-v8-jit",
        mode: "verify",
        backend: "dbt",
        samples: 1,
        p90_cpu_usec: 20_172_896,
        p90_wall_millis: 31_470,
        required_cpu_seconds: 31,
        required_wall_seconds: 48,
        configured_cpu_seconds: 33,
        configured_wall_seconds: 57,
    },
];

/// Per-cell nearest-rank p90 from ten schema-4 result rows, using row-level
/// CPU microseconds and wall milliseconds, including reported preparation.
/// See docs/LITEINST_QUALIFICATION_20260916.md for retained evidence and limits.
pub const LITEINST_2026_09_16_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 22] = [
    TimeoutCalibration {
        test: "c-programs/aio-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_662_030,
        p90_wall_millis: 3_013,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/cwd-roundtrip",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_782_568,
        p90_wall_millis: 3_048,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/event-delivery-ordering",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_757_211,
        p90_wall_millis: 3_174,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/eventfd-semantics",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_810_155,
        p90_wall_millis: 3_137,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fcntl-owner",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_720_047,
        p90_wall_millis: 3_170,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/file-io-roundtrip",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_773_049,
        p90_wall_millis: 3_126,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/membarrier-query",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_759_121,
        p90_wall_millis: 3_083,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mkdir-rmdir",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_726_751,
        p90_wall_millis: 3_025,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/o-tmpfile-anon",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_836_947,
        p90_wall_millis: 3_233,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/personality-domain",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_692_162,
        p90_wall_millis: 3_048,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pipe-capacity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_800_792,
        p90_wall_millis: 3_190,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/record-lock",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_788_952,
        p90_wall_millis: 3_126,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/sendfile-copy",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_683_977,
        p90_wall_millis: 3_031,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/set-tid-address",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_647_848,
        p90_wall_millis: 2_982,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/signal-delivery-sequence",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 2_136_272,
        p90_wall_millis: 3_621,
        required_cpu_seconds: 4,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/symlink-ops",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_752_774,
        p90_wall_millis: 3_212,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/umask-mode",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 2_053_977,
        p90_wall_millis: 3_551,
        required_cpu_seconds: 4,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/vectored-io",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_680_463,
        p90_wall_millis: 3_065,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/ioctl-fioclex",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_924_698,
        p90_wall_millis: 3_265,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pause-alarm-interrupt",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 2_014_495,
        p90_wall_millis: 3_393,
        required_cpu_seconds: 4,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "system-utils/clock-determinism",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_809_704,
        p90_wall_millis: 3_229,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "system-utils/record-getpid",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_714_785,
        p90_wall_millis: 3_090,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
];

/// Per-cell nearest-rank p90 from ten original schema-4 result rows, including
/// preparation in row-level wall time. All raw sample hashes are retained in
/// the separately bound calibration evidence; ordinary 22/57 bounds stay fixed.
/// See docs/LITEINST_QUALIFICATION_20260917.md for source and runtime limits.
pub const LITEINST_2026_09_17_TIMEOUT_CALIBRATIONS: [TimeoutCalibration; 96] = [
    TimeoutCalibration {
        test: "c-programs/append-pwrite",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_832_898,
        p90_wall_millis: 3_580,
        required_cpu_seconds: 3,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/bind-getsockname",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_688_604,
        p90_wall_millis: 3_108,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/cachestat-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_769_174,
        p90_wall_millis: 3_105,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/child-subreaper-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_680_221,
        p90_wall_millis: 3_026,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/close-range-fds",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_689_260,
        p90_wall_millis: 3_062,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/copy-file-range-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_744_373,
        p90_wall_millis: 3_130,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/cpu-virtualization",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_811_671,
        p90_wall_millis: 3_129,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dup-shared-offset",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_728_572,
        p90_wall_millis: 3_149,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/epoll-pwait2",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_677_649,
        p90_wall_millis: 3_049,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/epoll-readiness",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_650_912,
        p90_wall_millis: 3_008,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/faccessat2-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_693_160,
        p90_wall_millis: 3_014,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fadvise-hints",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_779_288,
        p90_wall_millis: 3_213,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fallocate-extents",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_794_049,
        p90_wall_millis: 3_238,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fchmod-bits",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_818_502,
        p90_wall_millis: 3_567,
        required_cpu_seconds: 3,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fchmodat2-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_614_199,
        p90_wall_millis: 2_943,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fd-duplication",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_677_753,
        p90_wall_millis: 3_131,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/file-backed-mmap",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_738_160,
        p90_wall_millis: 3_118,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/flock-lifecycle",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_773_037,
        p90_wall_millis: 3_127,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fsync-durability",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_881_428,
        p90_wall_millis: 3_191,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/ftruncate-sparse",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_682_296,
        p90_wall_millis: 3_105,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/getcpu-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_851_621,
        p90_wall_millis: 3_219,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/getpriority-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_603_569,
        p90_wall_millis: 2_991,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/hardware-trap-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_906_337,
        p90_wall_millis: 5_682,
        required_cpu_seconds: 3,
        required_wall_seconds: 23,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/host-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_594_430,
        p90_wall_millis: 2_846,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/inline-syscall-sites",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_624_046,
        p90_wall_millis: 2_909,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/inotify-watch",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_859_000,
        p90_wall_millis: 3_110,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/ioctl-fionread",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_851_234,
        p90_wall_millis: 3_220,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/kcmp-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_681_324,
        p90_wall_millis: 3_074,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/linkat-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_770_012,
        p90_wall_millis: 3_107,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/lseek-positioning",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_697_584,
        p90_wall_millis: 3_016,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mce-kill-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_773_989,
        p90_wall_millis: 3_103,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/memfd-create",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_774_282,
        p90_wall_millis: 3_210,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mempolicy-default",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_700_178,
        p90_wall_millis: 3_183,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mincore-residency",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_698_075,
        p90_wall_millis: 3_033,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mixed-inline-and-libc-syscalls",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_763_313,
        p90_wall_millis: 3_096,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/mknod-special",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_951_363,
        p90_wall_millis: 3_257,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/msync-writeback",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_729_079,
        p90_wall_millis: 3_147,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/name-to-handle-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_929_776,
        p90_wall_millis: 3_258,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/no-new-privs-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_695_564,
        p90_wall_millis: 3_055,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/numa-node-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_871_997,
        p90_wall_millis: 3_227,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/openat-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_665_762,
        p90_wall_millis: 3_164,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/openat2-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_786_933,
        p90_wall_millis: 3_109,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/path-file-ops",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_711_247,
        p90_wall_millis: 3_111,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pidfd-open-self-pair",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_752_879,
        p90_wall_millis: 3_185,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pipe-capacity-pin",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_866_925,
        p90_wall_millis: 3_277,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pipe-ipc",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_668_560,
        p90_wall_millis: 3_023,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pipe2-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_746_333,
        p90_wall_millis: 3_111,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/poll-readiness",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_709_153,
        p90_wall_millis: 3_047,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/prctl-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_709_577,
        p90_wall_millis: 3_032,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/prctl-pdeathsig",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_883_598,
        p90_wall_millis: 3_148,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/preadv2-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_824_312,
        p90_wall_millis: 3_161,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/pthread-lifecycle",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_780_677,
        p90_wall_millis: 3_541,
        required_cpu_seconds: 3,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/readdir-entries",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_740_023,
        p90_wall_millis: 3_503,
        required_cpu_seconds: 3,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/readdir-order-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 9_500_190,
        p90_wall_millis: 12_415,
        required_cpu_seconds: 15,
        required_wall_seconds: 50,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/rename-ops",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_707_139,
        p90_wall_millis: 3_114,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/renameat2-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_666_763,
        p90_wall_millis: 3_012,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/rlimit-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_749_417,
        p90_wall_millis: 3_042,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/robust-list",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_796_965,
        p90_wall_millis: 3_101,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/sched-getaffinity-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_781_854,
        p90_wall_millis: 3_595,
        required_cpu_seconds: 3,
        required_wall_seconds: 15,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/seccomp-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_622_968,
        p90_wall_millis: 2_926,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/short-io-split-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_703_127,
        p90_wall_millis: 3_021,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/shutdown-socketpair",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_602_921,
        p90_wall_millis: 2_990,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/signal-waitstatus-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_729_651,
        p90_wall_millis: 5_832,
        required_cpu_seconds: 3,
        required_wall_seconds: 24,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/signalfd-create",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_707_936,
        p90_wall_millis: 3_155,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/socket-epoll-ordering",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_870_409,
        p90_wall_millis: 3_764,
        required_cpu_seconds: 3,
        required_wall_seconds: 16,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/socket-options",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_648_150,
        p90_wall_millis: 3_057,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/socketpair-flags",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_690_636,
        p90_wall_millis: 2_995,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/sockname-unnamed",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_771_363,
        p90_wall_millis: 3_203,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/statfs-free-determinism",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_630_318,
        p90_wall_millis: 3_027,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/statx-metadata",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_602_812,
        p90_wall_millis: 2_950,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/sync-file-range",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_670_801,
        p90_wall_millis: 3_046,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/sysv-ipc-refusal",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_758_770,
        p90_wall_millis: 3_042,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/thp-disable",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_591_929,
        p90_wall_millis: 2_912,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/uname-identity",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_665_613,
        p90_wall_millis: 3_070,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/utimensat-determinism",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_753_246,
        p90_wall_millis: 3_118,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/vectored-file-io",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_748_805,
        p90_wall_millis: 3_043,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/acct-refusal-probe",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_863_522,
        p90_wall_millis: 3_158,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/add-key-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_736_037,
        p90_wall_millis: 3_033,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/adjtimex-deterministic",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_666_804,
        p90_wall_millis: 3_106,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/bpf-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_802_251,
        p90_wall_millis: 3_360,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/cachestat-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_762_500,
        p90_wall_millis: 3_060,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/clock-adjtime-deterministic",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_711_479,
        p90_wall_millis: 3_083,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/clone",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_673_058,
        p90_wall_millis: 3_021,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/copy-file-range-refusal-probe",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_718_281,
        p90_wall_millis: 3_037,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-copied-tiocgpgrp",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_752_948,
        p90_wall_millis: 3_427,
        required_cpu_seconds: 3,
        required_wall_seconds: 14,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-exec-failure",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_677_976,
        p90_wall_millis: 2_999,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-mmap-exec",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_678_470,
        p90_wall_millis: 3_172,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-prlimit-self",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_684_683,
        p90_wall_millis: 2_999,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-self-sigqueue",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_799_892,
        p90_wall_millis: 3_173,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/dbt-wait-lifecycle",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 2_060_224,
        p90_wall_millis: 3_936,
        required_cpu_seconds: 4,
        required_wall_seconds: 16,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/fp-reduction-nondeterminism",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 2_423_709,
        p90_wall_millis: 3_946,
        required_cpu_seconds: 4,
        required_wall_seconds: 16,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/futex-requeue-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_754_734,
        p90_wall_millis: 3_233,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/futex-waitv-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_648_814,
        p90_wall_millis: 3_011,
        required_cpu_seconds: 3,
        required_wall_seconds: 13,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/futex-wake-enosys",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_661_738,
        p90_wall_millis: 2_960,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/get-robust-list-child",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_593_175,
        p90_wall_millis: 2_902,
        required_cpu_seconds: 3,
        required_wall_seconds: 12,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
    TimeoutCalibration {
        test: "c-programs/cpuid-probe",
        mode: "verify",
        backend: "liteinst",
        samples: 10,
        p90_cpu_usec: 1_772_262,
        p90_wall_millis: 5_897,
        required_cpu_seconds: 3,
        required_wall_seconds: 24,
        configured_cpu_seconds: 22,
        configured_wall_seconds: 57,
    },
];

const fn ceil_ratio(numerator: u64, denominator: u64) -> u64 {
    let quotient = numerator / denominator;
    if numerator.is_multiple_of(denominator) {
        quotient
    } else {
        quotient + 1
    }
}

pub const fn cpu_bound_from_p90_usec(p90_cpu_usec: u64) -> u64 {
    ceil_ratio(p90_cpu_usec.saturating_mul(3), 2_000_000)
}

pub const fn wall_bound_from_p90_millis(p90_wall_millis: u64) -> u64 {
    let four_x = p90_wall_millis.saturating_mul(4);
    let scaled = if four_x > 120_000 {
        p90_wall_millis.saturating_mul(3)
    } else {
        four_x
    };
    ceil_ratio(scaled, 1_000)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeoutMultipliers {
    pub cpu: f64,
    pub wall: f64,
}

impl Default for TimeoutMultipliers {
    fn default() -> Self {
        Self {
            cpu: 1.0,
            wall: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolvedTestTimeouts {
    pub cpu_seconds: u64,
    pub wall_seconds: u64,
}

pub fn validate_timeout_multiplier(value: f64, name: &str) -> Result<f64, String> {
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err(format!(
            "{name} must be finite and greater than zero, got {value}"
        ))
    }
}

pub fn parse_timeout_multiplier(value: Option<&str>, name: &str) -> Result<f64, String> {
    let Some(value) = value else {
        return Ok(1.0);
    };
    let parsed = value.parse::<f64>().map_err(|error| {
        format!("{name} must be a positive finite number, got {value:?}: {error}")
    })?;
    validate_timeout_multiplier(parsed, name)
}

pub fn timeout_multiplier_from_env(name: &str) -> Result<f64, String> {
    match std::env::var(name) {
        Ok(value) => parse_timeout_multiplier(Some(&value), name),
        Err(std::env::VarError::NotPresent) => parse_timeout_multiplier(None, name),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

pub fn timeout_multipliers_from_env() -> Result<TimeoutMultipliers, String> {
    Ok(TimeoutMultipliers {
        cpu: timeout_multiplier_from_env(TEST_CPU_TIMEOUT_MULTIPLIER_ENV)?,
        wall: timeout_multiplier_from_env(TEST_WALL_TIMEOUT_MULTIPLIER_ENV)?,
    })
}

/// Scale a positive whole-second bound conservatively: any fractional result rounds upward.
pub fn scale_timeout_seconds(base: u64, multiplier: f64, name: &str) -> Result<u64, String> {
    validate_timeout_seconds(base, name)?;
    validate_timeout_multiplier(multiplier, name)?;
    let scaled = (base as f64 * multiplier).ceil();
    if scaled > u64::MAX as f64 {
        return Err(format!(
            "{name} overflows whole seconds after applying x{multiplier}"
        ));
    }
    Ok((scaled as u64).max(1))
}

/// The wall backstop for a cell, from its CPU budget (owner rule
/// 2026-11-01): eight times the CPU cap, at most 600 s. The wall is
/// only a backstop for a near-zero-CPU wedge; the CPU cap is the
/// primary bound. Deriving it from the CPU budget instead of an
/// independently authored wall keeps the two from drifting apart:
/// fp-reduction-nondeterminism carried a 46 CPU-s budget and a 105 s
/// wall (about 2.3x), so at load 381 the starved cell hit the wall
/// with most of its CPU budget unspent and failed a healthy run.
pub fn wall_backstop_seconds(cpu_seconds: u64) -> u64 {
    cpu_seconds.saturating_mul(8).min(600)
}

pub fn resolve_test_timeouts(
    cpu_base_seconds: u64,
    wall_base_seconds: u64,
    multipliers: TimeoutMultipliers,
) -> Result<ResolvedTestTimeouts, String> {
    let cpu_seconds = scale_timeout_seconds(cpu_base_seconds, multipliers.cpu, "CPU timeout")?;
    // Floor the derived wall at the declared wall (walls are generous:
    // never shorter than the cell declared). The 600 s cap lives in
    // wall_backstop_seconds, on the derivation from the scaled CPU;
    // the wall multiplier then scales the result, so a heavy cell
    // (CPU 599, declared wall 600) keeps wall > CPU under a CPU
    // multiplier instead of being capped back below its own CPU.
    let derived = wall_base_seconds.max(wall_backstop_seconds(cpu_seconds));
    let wall_seconds = scale_timeout_seconds(derived, multipliers.wall, "wall timeout")?;
    if wall_seconds <= cpu_seconds {
        return Err(format!(
            "scaled wall timeout must remain greater than scaled CPU timeout, got wall={wall_seconds}s cpu={cpu_seconds}s"
        ));
    }
    Ok(ResolvedTestTimeouts {
        cpu_seconds,
        wall_seconds,
    })
}

#[allow(dead_code)]
pub fn validate_timeout_seconds(value: u64, context: &str) -> Result<u64, String> {
    if (MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&value) {
        Ok(value)
    } else {
        Err(format!(
            "{context}: timeout_seconds must be {MIN_TIMEOUT_SECONDS}..={MAX_TIMEOUT_SECONDS}"
        ))
    }
}

pub fn resolve_timeout_seconds(
    global_default: u64,
    bucket_override: Option<u64>,
    cell_override: Option<u64>,
) -> u64 {
    cell_override.or(bucket_override).unwrap_or(global_default)
}

/// The formula-drift check over every retained timeout calibration:
/// each table's required bounds recompute from its p90s, its
/// configured bounds cover them, and the dated evidence counts and
/// ceilings still say what they said when they were measured.
///
/// This is a library function rather than only a unit test because
/// fbsource has no target for this crate's unit tests (they need
/// inputs outside the package; ci/manifest-plan/BUCK), and a budget
/// change lands there first. The unit test below and the fbsource
/// contract check (fb-only/contract_checks) both call this, so
/// neither tree keeps its own copy. It returns how many calibrations
/// the formula loop checked, and it panics by cell name on drift.
pub fn check_retained_p90_calibrations() -> usize {
    fn assert_covers(configured: u64, required: u64) {
        assert!(configured >= required);
    }

    assert_eq!(TIMEOUT_CALIBRATION_CUTOFF_UTC, "2026-09-03T02:18:30Z");
    assert_eq!(
        CALIBRATED_CI_CELL_COUNT,
        DEFAULT_COVERED_CI_CELL_COUNT + EXPLICIT_TIMEOUT_CALIBRATIONS.len()
    );
    assert_eq!(
        KVM_RATCHET_CALIBRATION_SHA,
        "92bacf12deba6a717f77cfcbd6afefc5ffb383f2"
    );
    assert_eq!(
        KVM_RATCHET_CALIBRATION_COMPLETED_UTC,
        "2026-09-04T04:39:00Z"
    );
    assert_eq!(
        KVM_TIMED_PROGRESS_BAR_REQUALIFICATION_SHA,
        "f190205a7b3e65e7ebf347ba0875b668fd72d9a7"
    );
    assert_eq!(
        KVM_TIMED_PROGRESS_BAR_REQUALIFICATION_COMPLETED_UTC,
        "2026-09-05T03:43:05Z"
    );
    assert_eq!(
        KVM_RATCHET_CI_CELL_COUNT,
        KVM_RATCHET_DEFAULT_COVERED_CI_CELL_COUNT + KVM_RATCHET_TIMEOUT_CALIBRATIONS.len()
    );
    assert_covers(
        DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
        DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS,
    );
    assert_covers(
        DEFAULT_TEST_WALL_TIMEOUT_SECONDS,
        DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS,
    );
    assert_covers(
        DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
        KVM_RATCHET_DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS,
    );
    assert_covers(
        DEFAULT_TEST_WALL_TIMEOUT_SECONDS,
        KVM_RATCHET_DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS,
    );
    assert_eq!(
        KVM_NEXT40_QUALIFICATION_SHA,
        "4d8f866102882b6eeabdf99cc7e81433cc3c95c5"
    );
    assert_eq!(
        KVM_NEXT40_QUALIFICATION_COMPLETED_UTC,
        "2026-09-04T20:26:39Z"
    );
    assert_eq!(KVM_NEXT40_QUALIFIED_CI_CELL_COUNT, 30);
    assert_covers(
        DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
        KVM_NEXT40_DEFAULT_COVERED_MAX_REQUIRED_CPU_SECONDS,
    );
    assert_covers(
        DEFAULT_TEST_WALL_TIMEOUT_SECONDS,
        KVM_NEXT40_DEFAULT_COVERED_MAX_REQUIRED_WALL_SECONDS,
    );
    assert_eq!(
        KVM_2026_09_08_EVIDENCE_SHA,
        "9d4bb692ddfe02241e6341a2faeb83782215e1a5"
    );
    assert_eq!(
        KVM_2026_09_08_EVIDENCE_COMPLETED_UTC,
        "2026-09-08T14:03:16Z"
    );
    assert_eq!(KVM_2026_09_08_SELECTED_CI_CELL_COUNT, 21);
    assert_covers(
        DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
        KVM_2026_09_08_MAX_REQUIRED_CPU_SECONDS,
    );
    assert_covers(
        DEFAULT_TEST_WALL_TIMEOUT_SECONDS,
        KVM_2026_09_08_MAX_REQUIRED_WALL_SECONDS,
    );
    assert_eq!(
        IPC_DETERMINISM_CHAOS_EVIDENCE_SHA,
        "0b26fb782192e017ef9103e27d017f8c73ceeeb4"
    );
    assert_eq!(
        IPC_DETERMINISM_CHAOS_EVIDENCE_COMPLETED_UTC,
        "2026-09-15T22:07:28Z"
    );
    assert_eq!(IPC_DETERMINISM_CHAOS_SELECTED_CI_CELL_COUNT, 1);
    assert_eq!(
        PTRACE_2026_09_24_EVIDENCE_SHA,
        "17effafddad25b445d21beb33fd74bc4bf5c7bf1"
    );
    assert_eq!(
        PTRACE_2026_09_24_EVIDENCE_COMPLETED_UTC,
        "2026-09-25T03:15:24Z"
    );
    assert_eq!(PTRACE_2026_09_24_SELECTED_CI_CELL_COUNT, 4);
    assert_eq!(
        PROCFS_MOUNTINFO_2026_09_25_EVIDENCE_SHA,
        "ab7f0dd15120aeecea647940feca712741ec214d"
    );
    assert_eq!(
        PROCFS_MOUNTINFO_2026_09_25_EVIDENCE_COMPLETED_UTC,
        "2026-10-04T09:41:42Z"
    );
    assert_eq!(PROCFS_MOUNTINFO_2026_09_25_SELECTED_CI_CELL_COUNT, 1);
    assert_eq!(
        SELECT_REPLAY_2026_10_03_SELECTED_CI_CELL_COUNT,
        SELECT_REPLAY_2026_10_03_TESTS.len()
    );
    assert_eq!(
        DBT_MATRIX_2026_09_29_EVIDENCE_SHA,
        "12371d6cbf8a56c69175baea5baeb7507ca7e9cf"
    );
    assert_eq!(
        DBT_MATRIX_2026_09_29_EVIDENCE_COMPLETED_UTC,
        "2026-09-29T06:09:53Z"
    );
    assert_eq!(DBT_MATRIX_2026_09_29_SELECTED_CI_CELL_COUNT, 41);
    const {
        assert!(
            DBT_MATRIX_2026_09_29_MAX_MEASURED_CPU_MILLIS < DEFAULT_TEST_CPU_TIMEOUT_SECONDS * 1000
        );
        assert!(
            DBT_MATRIX_2026_09_29_MAX_MEASURED_WALL_MILLIS
                < DEFAULT_TEST_WALL_TIMEOUT_SECONDS * 1000
        );
    }
    assert_eq!(
        SABRE_2026_10_03_EVIDENCE_SHA,
        "c3f7b2bcfa0061d1cc6a308ac51761ff0ed29101"
    );
    assert_eq!(
        SABRE_2026_10_03_EVIDENCE_COMPLETED_UTC,
        "2026-10-03T20:42:34Z"
    );
    assert_eq!(SABRE_2026_10_03_SELECTED_CI_CELL_COUNT, 128);
    assert_eq!(SABRE_2026_10_03_PROMOTED_CI_FALSE_TESTS.len(), 8);
    const {
        assert!(SABRE_2026_10_03_MAX_MEASURED_CPU_MILLIS < DEFAULT_TEST_CPU_TIMEOUT_SECONDS * 1000);
        assert!(
            SABRE_2026_10_03_MAX_MEASURED_WALL_MILLIS < DEFAULT_TEST_WALL_TIMEOUT_SECONDS * 1000
        );
    }
    assert_eq!(NON_CI_CELL_COUNT, 173);
    let mut checked = 0;
    for calibration in EXPLICIT_TIMEOUT_CALIBRATIONS
        .iter()
        .chain(&KVM_2026_11_26_TIMEOUT_CALIBRATIONS)
        .chain(&KVM_2026_11_27_TIMEOUT_CALIBRATIONS)
        .chain(&KVM_RATCHET_TIMEOUT_CALIBRATIONS)
        .chain(&DBT_2026_10_25_TIMEOUT_CALIBRATIONS)
        .chain(&LITEINST_2026_09_16_TIMEOUT_CALIBRATIONS)
        .chain(&LITEINST_2026_09_17_TIMEOUT_CALIBRATIONS)
        .chain(&CHAOS_2026_12_23_TIMEOUT_CALIBRATIONS)
        .chain(&KVM_CHAOS_2026_12_26_TIMEOUT_CALIBRATIONS)
        .copied()
    {
        check_timeout_calibration(calibration);
        checked += 1;
    }
    checked
}

/// One calibration entry against the ordinary formulas. Split out
/// so the contract check can plant a drifted entry and require the
/// refusal, rather than trusting a loop nobody has seen fail.
pub fn check_timeout_calibration(calibration: TimeoutCalibration) {
    assert!(calibration.samples > 0);
    assert_eq!(
        calibration.required_cpu_seconds,
        cpu_bound_from_p90_usec(calibration.p90_cpu_usec),
        "{} {}/{} CPU formula drifted",
        calibration.test,
        calibration.mode,
        calibration.backend
    );
    assert_eq!(
        calibration.required_wall_seconds,
        wall_bound_from_p90_millis(calibration.p90_wall_millis),
        "{} {}/{} wall formula drifted",
        calibration.test,
        calibration.mode,
        calibration.backend
    );
    assert!(calibration.configured_cpu_seconds >= calibration.required_cpu_seconds);
    assert!(calibration.configured_wall_seconds >= calibration.required_wall_seconds);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_resolution_is_global_then_bucket_then_cell() {
        assert_eq!(resolve_timeout_seconds(15, None, None), 15);
        assert_eq!(resolve_timeout_seconds(15, Some(20), None), 20);
        assert_eq!(resolve_timeout_seconds(15, Some(20), Some(30)), 30);
    }

    #[test]
    fn timeout_bounds_are_closed() {
        assert_eq!(validate_timeout_seconds(1, "fixture").unwrap(), 1);
        assert_eq!(validate_timeout_seconds(1800, "fixture").unwrap(), 1800);
        assert!(validate_timeout_seconds(0, "fixture").is_err());
        assert!(validate_timeout_seconds(1801, "fixture").is_err());
    }

    #[test]
    fn owner_defaults_are_the_conservative_ceilings() {
        assert_eq!(DEFAULT_TEST_CPU_TIMEOUT_SECONDS, 22);
        // Wall is now the 8x-CPU backstop (policy 2026-11-01), not the old
        // measured ceiling; the derivation helpers below are unchanged.
        assert_eq!(DEFAULT_TEST_WALL_TIMEOUT_SECONDS, 180);
        assert_eq!(cpu_bound_from_p90_usec(14_298_000), 22);
        assert_eq!(wall_bound_from_p90_millis(14_019), 57);
    }

    #[test]
    fn retained_p90_calibrations_recompute_and_cover_every_exception() {
        assert!(check_retained_p90_calibrations() > 0);
    }

    #[test]
    fn machine_scaling_is_independent_and_rounds_up() {
        assert_eq!(scale_timeout_seconds(22, 1.01, "CPU").unwrap(), 23);
        assert_eq!(scale_timeout_seconds(57, 1.01, "wall").unwrap(), 58);
        let policy = resolve_test_timeouts(
            22,
            180,
            TimeoutMultipliers {
                cpu: 1.5,
                wall: 2.0,
            },
        )
        .unwrap();
        assert_eq!(policy.cpu_seconds, 33);
        // Derived wall max(180 declared, 8 x 33) = 264, scaled by the
        // wall multiplier and capped at 600.
        assert_eq!(policy.wall_seconds, 528);
    }

    #[test]
    fn wall_backstop_is_eight_times_cpu_capped_at_600() {
        // The ratio is pinned (owner rule 2026-11-01): a cell can never
        // again carry a wall that is a small multiple of its CPU cap,
        // and the derived wall is never shorter than the declared one.
        for (cpu, declared, wall) in [
            (22, 180, 180),
            (46, 105, 368),
            (22, 57, 176),
            (75, 180, 600),
            (100, 180, 600),
        ] {
            let policy =
                resolve_test_timeouts(cpu, declared, TimeoutMultipliers::default()).unwrap();
            assert_eq!(policy.cpu_seconds, cpu);
            assert_eq!(policy.wall_seconds, wall, "cpu={cpu} declared={declared}");
        }
        assert_eq!(wall_backstop_seconds(46), 368);
    }

    #[test]
    fn invalid_scaled_policy_is_refused() {
        for multiplier in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(scale_timeout_seconds(57, multiplier, "wall").is_err());
        }
        assert!(
            resolve_test_timeouts(
                22,
                180,
                TimeoutMultipliers {
                    cpu: 3.0,
                    wall: 0.0,
                },
            )
            .is_err()
        );
        // A CPU multiplier that pushes the scaled CPU past the 600 s
        // wall cap leaves wall <= CPU and is refused.
        assert!(
            resolve_test_timeouts(
                22,
                180,
                TimeoutMultipliers {
                    cpu: 30.0,
                    wall: 1.0,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn multiplier_values_default_independently_and_refuse_bad_input() {
        assert_eq!(parse_timeout_multiplier(None, "CPU").unwrap(), 1.0);
        assert_eq!(parse_timeout_multiplier(Some("1.25"), "CPU").unwrap(), 1.25);
        assert_eq!(parse_timeout_multiplier(Some("2"), "wall").unwrap(), 2.0);
        for value in ["", "nope", "0", "-1", "NaN", "inf"] {
            assert!(
                parse_timeout_multiplier(Some(value), "fixture multiplier").is_err(),
                "accepted {value:?}"
            );
        }
    }
}
