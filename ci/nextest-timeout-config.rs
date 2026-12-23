#!/usr/bin/env -S rust-script --force
//! Produce a nextest configuration with independent per-test CPU and wall
//! bounds scaled by their machine-specific multipliers.
//!
//! ```cargo
//! [dependencies]
//! toml_edit = "0.22.27"
//! serde = { version = "1", features = ["derive"] }
//! serde_json = "1"
//! sha2 = "0.10"
//! ```

use std::env;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use sha2::Digest;
use sha2::Sha256;
use toml_edit::Array;
use toml_edit::ArrayOfTables;
use toml_edit::DocumentMut;
use toml_edit::InlineTable;
use toml_edit::Item;
use toml_edit::Table;
use toml_edit::Value;
use toml_edit::value;

#[path = "../scripts/lib/rust_script_prelude.rs"]
mod rust_script_prelude;

#[allow(dead_code)]
#[path = "manifest-plan/src/timeouts.rs"]
mod timeouts;

#[allow(dead_code)]
#[path = "manifest-plan/src/nextest_cpu.rs"]
mod nextest_cpu;

use nextest_cpu::BudgetCalibration;
use nextest_cpu::BudgetContext;
use nextest_cpu::ResolvedBudget;
use nextest_cpu::ResolvedBudgets;

const CPU_WRAPPER_BIN_ENV: &str = "HERMIT_NEXTEST_CPU_WRAPPER_BIN";
/// Executor early-exit selector: unset or `1` stops the nextest batch at
/// the first failing test (the default); `0` is the run-everything opt-in
/// validate records on every step of a keep-going run.
const FAIL_FAST_ENV: &str = "HERMIT_NEXTEST_FAIL_FAST";
const CPU_WRAPPER_NAME: &str = "hermit-per-test-cpu";
const PMU_INTEGRATION_BUDGET_ENV: &str = "HERMIT_NEXTEST_BUDGET_SCOPE";
const PMU_INTEGRATION_BUDGET_SCOPE: &str = "pmu-integration";
const PMU_CLI_BUDGET_SCOPE: &str = "pmu-cli-cases";
const DETCORE_ALLOCATOR_WRAPPER_NAME: &str = "hermit-detcore-allocator-cpu";
const DETCORE_CONSTRUCTOR_WRAPPER_NAME: &str = "hermit-detcore-constructor-cpu";
const STANDALONE_ALLOCATOR_WRAPPER_NAME: &str = "hermit-standalone-allocator-cpu";
const DETCORE_STACK_WRAPPER_NAME: &str = "hermit-detcore-stack-cpu";
// Whole-attempt observations and all 24 fixture decisions are retained in
// ci/liteinst-fixture-cpu-budgets.md. Every prepared stacks test has a separate
// 8x-CPU wall backstop (owner policy 2026-11-01: wall = 8x the CPU cap, capped at 600s; CPU caps stay <= 60s so 8x never reaches the cap); unrelated wall policies stay unchanged.
// prior CPU timeouts remain censored, not successful old-cap completion samples.
// Detcore allocator completed maximum 20.754169s: ceil(1.5 * max) = 32.
// That quiet-host calibration no longer covers full validates: the leaf
// passes alone but inside full validates it repeatedly died on the 32s CPU
// cap (exit 124 at 43.578s wall on b8a477b3 and 59.570s on d5c04a82, while
// the same test completed at 55.194s wall in another full validate), so its
// completion cost under that load is censored at 32. Following the
// standalone conservative precedent below, the cap is ceil(1.5 * 32) = 48:
// not a claim of 50% headroom over an observed completion under that load.
// Uncensored diagnostics at b8a477b3 (validate profile, wrapper cgroup CPU)
// complete at 8.43s quiet and 8.76-9.16s under pinned 8-core contention;
// see ci/liteinst-fixture-cpu-budgets.md.
const DETCORE_ALLOCATOR_CPU_SECONDS: u64 = 48;
// The detcore allocator leaf gets the same 8x-CPU wall backstop as the
// constructor and stacks identities: at 694f5df2 it passes alone (wall
// 21.545s and 37.366s in admitted tight loops, CPU within the old 32s cap)
// but inside full validates the unchanged wall backstop killed it at
// 43.990s (exit 124) while -j16 neighbours competed; the wall has since
// been 8x the CPU cap, so a runaway still dies on CPU and the wall stays a
// backstop derived from the CPU budget, not a raised wall guess.
const DETCORE_ALLOCATOR_WALL_SECONDS: u64 = 8 * DETCORE_ALLOCATOR_CPU_SECONDS;
// Detcore constructor completed maximum 36.113714s: ceil(1.5 * max) = 55.
const DETCORE_CONSTRUCTOR_CPU_SECONDS: u64 = 55;
// Separately approved host-load backstop, not measured wall headroom.
// The earlier f141 wall timeout remains a failed run.
const DETCORE_CONSTRUCTOR_WALL_SECONDS: u64 = 8 * DETCORE_CONSTRUCTOR_CPU_SECONDS;
// Retained d7efd4cb/da86dfbe standalone diagnostic N=3 at CPU44/wall57:
// 17.718674, 17.632669, 17.573148s. The completed-sample formula would give 27.
// Use 33 conservatively after the concurrent CPU22 timeout at 22.799306s;
// that censored failure has unknown completion cost. Wall and cleanup stay unchanged.
const STANDALONE_ALLOCATOR_CPU_SECONDS: u64 = 33;
// Detcore stack completed maximum 27.542858s gave ceil(1.5 * max) = 42 at one test at a time.
// With the node at five tests at once (2026-10-17), its completed maximum is 33.721186s
// (validation of c63f1d21): ceil(1.5 * max) = 51.
// Earlier CPU22 timeouts stay censored, not successful completion samples.
const DETCORE_STACK_CPU_SECONDS: u64 = 51;
const RENDERED_PROCFS_WRAPPER_NAME: &str = "hermit-rendered-procfs-cpu";
// hermit-run::cli detcore_renders_its_procfs_files_on_dbt_as_on_ptrace runs
// DBT's --verify of one guest and ptrace's, to compare them. Until 2026-10-26
// both ran in detcore_renders_its_procfs_files_on_every_backend, which also
// verified the guest on KVM and e9patch and ran a DBT chroot run and a forged
// placeholder run on each backend; that test now leaves DBT's verified run to
// this one and DBT's other two runs to a third
// (https://github.com/rrnewton/hermit/issues/4783). This test does a part of
// the whole test's work, so the whole test's measurements below bound it.
// Measured 2026-10-26, one test at a time: quiet, the whole test took 18.1 s
// and 5.9 CPU seconds, this part 14.9 s and 3.9; pinned to 2 CPUs shared with
// 16 CPU-bound spinners, the whole test took 54.9 to 58.1 s (three of five
// runs past 57 s, the one under nextest stopped there), this part 35.4 to
// 36.8 s. The whole test's completed cgroup CPU seconds in the 13 full
// validations of 2026-10-15/16 that ran it: 4.5 to 14.9 (12.8, 12.9 and 14.6
// at 2f640c23, 90dec733 and d7efd4cb), at 18-24 s wall. dbbbdc86's was stopped by the
// 22-second cap at 23.6 (32.9 s wall), in a run where every DBT test cost more
// (detcore_fixes_the_virtual_kernel_files_on_dbt 17.6 against 14.0-15.6).
// ceil(1.5 * 23.6) = 36 covers that censored run with half again; the
// completed-sample formula would give 23. At that run's 0.72 CPU per wall
// second, 36 CPU seconds take 50 s, inside the unchanged 57-second wall.
const RENDERED_PROCFS_CPU_SECONDS: u64 = 36;
const CPU_PROFILE_V3_LOADER_WRAPPER_NAME: &str = "hermit-cpu-profile-v3-loader-cpu";
// hermit-run::cli cpu_profile_v3_host_loader_sees_exactly_x86_64_v3 runs the host
// glibc loader under `--cpu-profile x86-64-v3` several times
// (--list-diagnostics, --help and more). Recorded cgroup attempts under
// ignored/validate on 2026-10-15/17: 110 completed at 3.01 to 17.22 CPU
// seconds, median 3.91, at most 18.5 s wall (17.22 in a buck-cargo repro
// validation, 13.10 at 2f0d048a, 12.85 at 81cccd55). 9eb80258's full
// validation, at a host load around 330, was stopped by the 22-second cap at
// 23.995 (35.5 s wall); c59f758a's then completed it at 4.86, and six
// --only runs of the node at 9eb80258 at loads of 260 to 300 at 3.11 to 6.07.
// ceil(1.5 * 23.995) = 36 covers that censored run with half again; the
// completed-sample formula would give 26. Its wall backstop is eight times
// the cap, as for the liteinst_stacks identities: a host-load policy.
const CPU_PROFILE_V3_LOADER_CPU_SECONDS: u64 = 36;
const RR_THREAD_STRESS_WRAPPER_NAME: &str = "hermit-rr-thread-stress-cpu";
// hermit-run::rr_suite rr_thread_stress records rr's thread_stress program
// under ptrace, mostly system time. Its 36 recorded cgroup attempts under
// ignored/validate on 2026-10-19/21: 35 completed at 8.0 to 21.10 CPU
// seconds (8.0 to 9.3 in the host's ops-tick validations, 15.3 to 21.10 in
// its coordinator validations, at most 23.2 s wall; host in
// docs/TESTING_ENVIRONMENTS.md, "Named measurement hosts"); 73805952's
// full validation was stopped by the 22-second cap at 22.16 (23.7 s wall,
// 16.2 s of it system time). ceil(1.5 * 22.16) = 34 covers that censored
// run with half again; the completed-sample formula would give 32. At its
// 0.93 CPU per wall second, 34 CPU seconds take 37 s, inside the unchanged
// 57-second wall.
const RR_THREAD_STRESS_CPU_SECONDS: u64 = 34;
// The allowances below come from the same 2026-10-18 to 2026-10-22 records:
// the cgroup CPU of every attempt in the 122 to 128 full validations recorded
// under ignored/validate that ran each test, all on one host
// (docs/TESTING_ENVIRONMENTS.md, "Named measurement hosts"). Its coordinator
// validations, which share the host with other work, cost two to four times
// its ops-tick validations, mostly in system time. Each cap is
// ceil(1.5 * the largest observation), a CPU-cap stop at 22 seconds counting
// as an observation of at least what it had used (censored, so half again).
// Wall bounds stay the profile's 57 seconds.
//
// hermit-run::external_signal_interrupt's four
// ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_* tests run a
// guest poll to its virtual deadline under ptrace, about one CPU second per
// wall second. Per test, 123 or 124 of 127 attempts completed at 4.28 to
// 21.84 CPU seconds (4.5 to 7.5 in ops-tick validations, 8.7 to 21.84 in
// coordinator validations, at most 28.3 s wall); the 13 others were stopped
// by the 22-second cap at 22.00 to 22.02 (22.1 to 29.6 s wall).
// ceil(1.5 * 22.02) = 34.
// Recalibrated 2026-10-31: under full-validation load the two
// without-namespace tests now cost more than that sample. The full
// validations at fd59b85c73 and 4892f76e6a each stopped both of them at the
// 34-second cap (34.08 to 34.14 s wall) in their third cell, the first two
// cells completing with their correct RESULT lines at 10.8 to 11.7 s of
// host wall per 10-second deadline poll; the same tests completed at
// 17.6 s wall in e7c3643d52's full validation and at 20.4 s in
// 185c2c1d3c's focused node, so the assertions are unchanged and only the
// bound moved. A cap stop counts as an observation of at least the cap:
// ceil(1.5 * 34) = 51. The per-cell cost under full load is about twice
// the calibration sample's per-cell share; that rise is the poll owners'
// to explain, and this cap remains a hang guard, not a measurement of it.
const ESI_POLL_DEADLINE_CPU_SECONDS: u64 = 51;
const ESI_POLL_DEADLINE_TESTS: [(&str, &str); 4] = [
    (
        "hermit-esi-poll-deadline-resize-namespace-cpu",
        "ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_a_resize_in_a_namespace",
    ),
    (
        "hermit-esi-poll-deadline-resize-cpu",
        "ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_a_resize_without_a_namespace",
    ),
    (
        "hermit-esi-poll-deadline-sighup-namespace-cpu",
        "ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_sighup_in_a_namespace",
    ),
    (
        "hermit-esi-poll-deadline-sighup-cpu",
        "ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_sighup_without_a_namespace",
    ),
];
const LIT_CHAOS_VERIFY_WRAPPER_NAME: &str = "hermit-lit-chaos-verify-cpu";
// hermit-run::lit lit_scheduler_strategies_chaos_verify: 123 of 127 attempts
// completed at 5.34 to 21.92 CPU seconds (at most 51.4 s wall); 4 were stopped
// by the cap at 22.16 to 23.33 (25.1 to 34.5 s wall). ceil(1.5 * 23.33) = 35.
const LIT_CHAOS_VERIFY_CPU_SECONDS: u64 = 35;
const DBT_VIRTUAL_KERNEL_FILES_WRAPPER_NAME: &str = "hermit-dbt-virtual-kernel-files-cpu";
// hermit-run::cli detcore_fixes_the_virtual_kernel_files_on_dbt: 120 of 122
// completed at 4.75 to 20.21 CPU seconds (at most 42.2 s wall); 2 were stopped
// by the cap at 22.30 and 22.70 (41.7 and 36.7 s wall). ceil(1.5 * 22.70) = 35.
// At those runs' 0.53 to 0.62 CPU per wall second the 57-second wall comes
// first, so the cap only stops a test that spends CPU faster than that.
const DBT_VIRTUAL_KERNEL_FILES_CPU_SECONDS: u64 = 35;
const CPU_PROFILE_V3_GUEST_WRAPPER_NAME: &str = "hermit-cpu-profile-v3-guest-cpu";
// hermit-run::cli cpu_profile_v3_guest_sees_the_v3_cpu_at_bitwise_parity: 127
// of 128 completed at 1.17 to 4.35 CPU seconds (at most 4.7 s wall); d1f777df's
// was stopped by the cap at 23.99 (25.4 s wall), five times the completed
// maximum, beside cpu_profile_v3_cpuinfo_matches_cpuid at 23.2 s wall in the
// same node. ceil(1.5 * 23.99) = 36.
const CPU_PROFILE_V3_GUEST_CPU_SECONDS: u64 = 36;
// hermit-run::cli a_signal_linux_discards_when_sent_ends_no_wait_and_reaches_no_take
// had a 33-second allowance here: as one test of 45 Hermit verify rows, 121 of
// 122 runs completed at 6.47 to 21.81 CPU seconds (at most 45.4 s wall). Its
// rows are now split across three tests of 15, each about a third of that
// cost, so all three keep the ordinary 22-second cap.
const PARITY_POST_PASS_NO_GUEST_WRAPPER_NAME: &str = "hermit-parity-post-pass-no-guest-cpu";
// hermit-manifest-plan's test-harness
// tests::the_parity_post_pass_changes_no_determinism_output_and_runs_no_guest
// (node test.regular_crates): 123 of 124 completed at 5.83 to 21.62 CPU seconds
// (at most 35.7 s wall); 64f898eb's was stopped by the cap at 22.28 (32.4 s
// wall). ceil(1.5 * 22.28) = 34.
const PARITY_POST_PASS_NO_GUEST_CPU_SECONDS: u64 = 34;
// Two more on the same host, from the 164 full validations recorded from
// 2026-10-18 to 2026-10-23 (dev-hermit minibeads dh-dbjdh). Each runs Hermit
// under ptrace strict verification many times in one test, so its CPU grows
// with host contention as the ones above do.
//
// hermit-run::epoll_determinism epoll_pwait2_polls_under_run_strict runs 15
// `run --strict --verify` modes of tests/c/epoll_pwait_temporary_mask.c: 157
// of 163 attempts completed at 5.20 to 21.87 CPU seconds (5.2 to 8.7 in
// ops-tick validations, 8.8 to 21.87 in coordinator validations, at most 56.4
// s wall); 4 were stopped by the 22-second cap at 22.01 to 22.78 (26.8 to
// 30.2 s wall) and 2 by the 57-second wall at 13.74 and 15.85 CPU seconds.
// ceil(1.5 * 22.78) = 35. Its 12-mode sibling
// epoll_pwait_sleeps_under_its_temporary_mask: 162 of 163 completed at up to
// 18.47 (at most 54.6 s wall), 1 stopped by the cap at 22.03.
// ceil(1.5 * 22.03) = 34.
const EPOLL_PWAIT2_STRICT_WRAPPER_NAME: &str = "hermit-epoll-pwait2-strict-cpu";
const EPOLL_PWAIT2_STRICT_CPU_SECONDS: u64 = 35;
const EPOLL_PWAIT_MASK_WRAPPER_NAME: &str = "hermit-epoll-pwait-mask-cpu";
const EPOLL_PWAIT_MASK_CPU_SECONDS: u64 = 34;
// hermit-run::cli a_cross_process_sigkill_notification_verifies_at_bitwise_parity
// had a 34-second allowance here: as one test of 15 modes (45 verified runs),
// 155 of 158 runs completed at 6.76 to 21.77 CPU seconds (at most 53.5 s
// wall). Its modes are now split across three tests of 5, each about a third
// of that cost, so all three keep the ordinary 22-second cap
// (https://github.com/rrnewton/hermit/issues/4783).
// hermit-run::deadline_slice_cap skipped_slice_ends_survive_the_backstop
// (node test.pmu_integration_cases) runs the lone_spin_then_race fixture's
// "long" mode skipping lone slice-end stops, again with a stop at every end
// (--eager-lone-preemptions, about 3.4 microseconds of ptrace work per
// retired branch), and once more to count backstop events. Its eager run can
// end in the typed skid-overshoot refusal that the test retries
// (https://github.com/rrnewton/hermit/issues/1845), and each retry repeats
// that whole run. Measured 2026-10-27, one test at a time on a 316-CPU AMD
// EPYC development host (name withheld): before the counting run, 12 runs, 9
// without a retry at 8.4 to 9.3 CPU seconds and 3 with one retry at 16.9 to
// 17.1; with it, 6 runs without a retry at 8.8 to 9.2. Two retries, about a
// 6% chance per execution at that rate, would take about 26 and pass the
// 22-second cap. ceil(1.5 * 17.1) = 26 would leave two retries no
// room for host contention, which costs this host's ptrace tests two to four
// times their quiet CPU (above), so this takes the 34 seconds most
// contended-host allowances here carry.
const LONE_BACKSTOP_WRAPPER_NAME: &str = "hermit-lone-backstop-cpu";
const LONE_BACKSTOP_CPU_SECONDS: u64 = 34;
// hermit-run::cli run_ptrace_signal_permits_are_per_thread runs fifteen
// modes of the signal-permits-per-thread guest, each as a
// `run --strict --verify --verify-strict` pair (thirty Hermit executions)
// in one test. Measured 2026-10-31 at Hermit 4304385b11 on the
// measurement host named in docs/TESTING_ENVIRONMENTS.md, with the
// validate-profile binaries the counted node runs: three solo attempts
// completed at 10.3 to 11.5 CPU seconds (11.2 to 12.7 s wall). The full
// validations of 6d34a412 and 5d111b3e stopped it at the ordinary
// 22-second cap (24.955 s wall at 5d111b3e), the same censored-stop shape
// as the poll-deadline allowances above: ceil(1.5 * 22.05) = 34. Wall
// stays the profile's 57 seconds.
const SIGNAL_PERMITS_WRAPPER_NAME: &str = "hermit-signal-permits-cpu";
const SIGNAL_PERMITS_CPU_SECONDS: u64 = 34;
// hermit-run::cli another_processs_io_reads_with_a_full_descriptor_table_on_every_backend
// runs five `run --strict --verify --verify-strict` legs (ptrace, sabre,
// liteinst, in-guest-trap, e9patch), each running the guest twice. CALIBRATION
// 2026-11-01 (coordinator-approved stopgap, not a root-cause fix): measured
// alone in the pinned root at Hermit 8a9d035ec7 it completes at 11.20 s wall
// and 11.19 CPU s (4.39 user, 6.80 sys), and every leg passes alone at
// bitwise parity. In four consecutive full validates (three at 8a9d035ec7,
// one at d192e5d72) it was stopped by the ordinary 22-second cap at 23.2,
// 23.6, 23.6 and 24.1 s wall, at host loads from 21 to 123, serial group or
// not: about 3x its solo cost, spent inside its own Hermit legs. The cause
// is not yet known (tracked in the Hermit issue filed with this change).
// ceil(1.5 * 24.1) = 36. Wall stays the profile's 57 seconds.
const FULL_TABLE_IO_WRAPPER_NAME: &str = "hermit-full-table-io-cpu";
const FULL_TABLE_IO_CPU_SECONDS: u64 = 36;
// Measured 2026-11-07 from the per-test CPU files of that day's queue
// validations (338 .cpu.json files under ignored/validate on the
// measurement host named in docs/TESTING_ENVIRONMENTS.md, "Named
// measurement hosts"), ordinary tests only: every test whose p90 CPU
// exceeded the 22-second base cap divided by 1.5 and which had no
// allowance yet (dh-5p14j). Each cap is ceil(1.5 * the largest
// completed observation that day); wall is eight times the cap, as
// for the other measured allowances. Attempts that day:
// hermit-run::cli a_schedule_replay_keeps_the_clock_of_a_thread_that_
// yields_beside_a_computing_one (n=12, max 33.7) -> 51;
// chaos_instruction_offset_splits_a_branch_free_window (n=12, max
// 29.4) -> 45; a_chaos_instruction_offset_run_verifies_and_replays_
// at_its_offsets (n=12, max 21.0) -> 32;
// a_schedule_replay_keeps_the_long_slices_of_a_preemption_replay
// (n=10, max 19.7) -> 30;
// chaos_change_points_come_within_a_timeslice_of_turn_charges (n=13,
// max 19.4) -> 30;
// posix_timer_signal_rows_are_delivered_as_on_linux_at_bitwise_parity
// (n=13, max 17.3) -> 26; hermit-verify::replay_modes
// trace_replay_split_just_spin (n=13, max 18.4) -> 28 and
// chaos_replay_shell_par_work (n=13, max 15.7) -> 24;
// hermit-run::rr_suite rr_vdso_time_stack (n=14, max 15.8) -> 24,
// rr_vdso_gettimeofday_stack (n=14, max 15.9) -> 24 and
// rr_vdso_clock_gettime_stack (n=14, max 15.4) -> 24;
// hermit-manifest-plan shipped_export_is_deterministic_and_matches_
// the_comparable_projection (n=13, max 17.3) -> 26.
const SCHEDULE_REPLAY_CLOCK_WRAPPER_NAME: &str = "hermit-schedule-replay-clock-cpu";
const SCHEDULE_REPLAY_CLOCK_CPU_SECONDS: u64 = 51;
const CHAOS_OFFSET_SPLIT_WRAPPER_NAME: &str = "hermit-chaos-offset-split-cpu";
const CHAOS_OFFSET_SPLIT_CPU_SECONDS: u64 = 45;
const CHAOS_OFFSET_VERIFY_WRAPPER_NAME: &str = "hermit-chaos-offset-verify-cpu";
const CHAOS_OFFSET_VERIFY_CPU_SECONDS: u64 = 32;
const SCHEDULE_REPLAY_LONG_SLICES_WRAPPER_NAME: &str = "hermit-schedule-replay-long-slices-cpu";
const SCHEDULE_REPLAY_LONG_SLICES_CPU_SECONDS: u64 = 30;
const CHAOS_CHANGE_POINTS_WRAPPER_NAME: &str = "hermit-chaos-change-points-cpu";
// Re-measured 2026-11-08 from the queue's retained per-test CPU rows
// (last 14 merge-queue runs): chaos_change_points largest completed
// 24.7 CPU-s (n=10, one attempt capped at the old 30) -> ceil(1.5*24.7) = 38;
// shipped_export largest completed 22.8 CPU-s (n=11, two attempts capped
// at the old 26) -> ceil(1.5*22.8) = 35. Walls stay 8x the cap.
const CHAOS_CHANGE_POINTS_CPU_SECONDS: u64 = 38;
const POSIX_TIMER_SIGNAL_ROWS_WRAPPER_NAME: &str = "hermit-posix-timer-signal-rows-cpu";
const POSIX_TIMER_SIGNAL_ROWS_CPU_SECONDS: u64 = 26;
const TRACE_REPLAY_SPLIT_WRAPPER_NAME: &str = "hermit-trace-replay-split-cpu";
const TRACE_REPLAY_SPLIT_CPU_SECONDS: u64 = 28;
const CHAOS_REPLAY_SHELL_WRAPPER_NAME: &str = "hermit-chaos-replay-shell-cpu";
// Re-based 2026-11-29 under the look-back rule: the cap is
// ceil(1.5 * the WORST observed per-case wrapper CPU for this case
// on this node and metric), over every like-for-like source:
// (1) pinned root at 05d22b48 through test.regular_crates' own
// counted command, x8 uncensored, load1 129-140: 10 of 10 completed,
// wrapper CPU 20.702207, 15.477732, 15.633574, 21.704790, 18.909414,
// 16.974709, 16.573178, 18.731305, 22.111925, 18.757344 (max 22.111925;
// run summary sha256 7e411022, log 3446df1e);
// (2) the same node's A/B measurement of 2026-11-24 (ab-results-d.json
// sha256 2cb425b5): 20 completed wrapper charges spanning load1
// 86.4-193.06, arm maxima 30.598 at load1 171.27 and 30.072 at
// load1 189.82 -- the observed worst is 30.598;
// (3) the 05d22b48 full-validation re-run (validate-super-rerun-hand-
// 05d22b48 artifacts, file .dagrun-test-counts-2801736-20-2801736:90:
// 1795871739349851825:test.regular_crates.json.cpu.json; load not
// recorded in the report): this case killed at the old cap on 3 of 3
// attempts (24.671891, 24.408799, 26.021561), censored lower bounds
// that alone floor the cap at 40. (The chaos-replay divergence is a
// separate bug: https://github.com/facebookexperimental/hermit/issues/560
// "Chaos replay can diverge in post-syscall register observations under
// host load"; it fails loudly at any budget.)
// Cap is ceil(1.5 * 30.598) = 46, inside the 60 CPU-s owner ceiling;
// wall stays 8x the cap (368). This supersedes the 2026-11-07 cohort
// line above (n=13, max 15.7 -> 24). If any run kills this case at 46,
// that is a measurement for the next re-cut, never a silent raise.
// Falsifier: completed per-case charges repeatedly above the observed
// worst 30.598 mean real cost growth to chase, not another re-base.
const CHAOS_REPLAY_SHELL_CPU_SECONDS: u64 = 46;
const RR_VDSO_TIME_WRAPPER_NAME: &str = "hermit-rr-vdso-time-cpu";
const RR_VDSO_TIME_CPU_SECONDS: u64 = 24;
const RR_VDSO_GETTIMEOFDAY_WRAPPER_NAME: &str = "hermit-rr-vdso-gettimeofday-cpu";
const RR_VDSO_GETTIMEOFDAY_CPU_SECONDS: u64 = 24;
const RR_VDSO_CLOCK_GETTIME_WRAPPER_NAME: &str = "hermit-rr-vdso-clock-gettime-cpu";
const RR_VDSO_CLOCK_GETTIME_CPU_SECONDS: u64 = 24;
const SHIPPED_EXPORT_WRAPPER_NAME: &str = "hermit-shipped-export-cpu";
const SHIPPED_EXPORT_CPU_SECONDS: u64 = 35;
// hermit-detcore-tests::tests_misc
// post_crash::a_recovered_lineage_does_not_take_another_crashs_switch now
// execs this test binary as its no-op instead of /bin/true (CentOS 10
// binaries declare x86-64-v3, which the run's x86-64-v2 profile refuses at
// exec). The exec happens in the recovered, unswitched lineage, so the
// binary's dynamic-loader start-up (about 327k relocations) runs at the
// test's fine bound. Measured in this repository's validation cohort (the
// counted runner with test.detcore_misc's command, the case alone, caps
// raised, 3 runs): before this change 4.331, 4.262 and 4.687 CPU seconds
// (median 4.33, wall median 4.07 s); with it 27.20, 24.30 and 26.63 (median
// 26.6, wall median 24.3 s), all above the 22-second default.
// 41 = ceil(1.5 * 27.20), the largest; the wall is eight times the cap, 328,
// as for the other measured allowances.
const POST_CRASH_RECOVERED_LINEAGE_WRAPPER_NAME: &str = "hermit-post-crash-recovered-lineage-cpu";
const POST_CRASH_RECOVERED_LINEAGE_CPU_SECONDS: u64 = 41;
// hermit-run::cli KVM signal family (node privileged-test.cli_kvm), measured
// 2026-11-22 at Hermit 8da0bfc6 on the measurement host named in
// docs/TESTING_ENVIRONMENTS.md: uncensored counted runs at a diagnostic CPU
// multiplier of 8 (measurement only) — the three runnable tests and the
// sibling-exit test had 10 solo (-j1) + 5 full-node (-j8) first attempts
// each; the temporary-mask and kernel-sent tests had 5 full-node first
// attempts here (the temporary-mask test's 20 solo runs at nearby heads
// and the validation history complete their samples, CPU-cap kills at
// 22 seconds counting only as lower bounds). User time is tight in every
// regime; system time carries the variance and tracks host contention (the
// sibling-exit first-attempt median as gauge: 6.07 over all validation,
// 13.00 in the 12 runs that ran the runnable tests, 14.05 solo and 12.29
// at node width here). Each CPU
// cap below is ceil(1.5 * the largest uncensored completion), or, where a
// cap stop censors that maximum, half again on the stop (the file's
// censored rule, marked per test); wall is eight times the cap, as for
// the other measured allowances.
// run_kvm_a_wait_under_a_temporary_mask_ends_as_on_linux: current record
// 162 attempts, 142 passes (maximum 21.809; node maximum here 18.82) and
// 20 cap stops at 22.02-24.021, so censored, half again on 24.021 -> 37
// (from a censored lower bound, not a measured maximum).
// ..._by_pidfd_match_linux: cap stop at 24.02 above its 23.15 largest
// completion, so censored, half again -> 37 (likewise a lower bound).
// ..._by_sigqueue_or_tgsigqueue_match_linux: largest 24.50 -> 37 (the
// censored rule on its 24.02 stop gives the same).
// run_kvm_a_kernel_sent_process_signal_reaches_the_thread_linux_chooses:
// node largest 22.355 (n=5, median 19.999) -> 34; validation first
// attempts p90 21.59 (n=30) with cap stops at 22.012 and 22.054, plus
// 22.32 and 22.342 on retries (the censored rule gives 34 as well).
// run_kvm_a_sibling_may_exit_while_its_signal_is_taken: validation
// maximum 20.594 -> 31; last-10 first-attempt p90 19.44 passes the 14.7
// inclusion threshold (solo maximum here 17.00, node p90 13.68).
// ..._by_kill_tgkill_or_tkill_match_linux (3 runnable cases): combined n=15
// median 27.11, largest 40.61, so the formula gives 61, above the owner's
// 60-second maximum: 60 at the cap (1.48x the largest against the usual
// 1.5x, 2.21x the median, the family's weakest regression trip). The
// per-call split in dh-r0v58y restores the full formula margin.
const KVM_TMPMASK_WRAPPER_NAME: &str = "hermit-kvm-tmpmask-cpu";
const KVM_TMPMASK_CPU_SECONDS: u64 = 37;
const KVM_XPROC_KILL_WRAPPER_NAME: &str = "hermit-kvm-xproc-kill-cpu";
const KVM_XPROC_KILL_CPU_SECONDS: u64 = 60;
const KVM_XPROC_PIDFD_WRAPPER_NAME: &str = "hermit-kvm-xproc-pidfd-cpu";
const KVM_XPROC_PIDFD_CPU_SECONDS: u64 = 37;
const KVM_XPROC_SIGQUEUE_WRAPPER_NAME: &str = "hermit-kvm-xproc-sigqueue-cpu";
const KVM_XPROC_SIGQUEUE_CPU_SECONDS: u64 = 37;
const KVM_KERNEL_SENT_WRAPPER_NAME: &str = "hermit-kvm-kernel-sent-cpu";
const KVM_KERNEL_SENT_CPU_SECONDS: u64 = 34;
const KVM_SIBLING_EXIT_WRAPPER_NAME: &str = "hermit-kvm-sibling-exit-cpu";
const KVM_SIBLING_EXIT_CPU_SECONDS: u64 = 31;
const CPU_TERMINATION_GRACE_SECONDS: u64 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MeasuredCpuAllowance {
    wrapper_name: &'static str,
    package: &'static str,
    binary: &'static str,
    test: &'static str,
    cpu_seconds: u64,
    wall_seconds: Option<u64>,
}

impl MeasuredCpuAllowance {
    const fn stack(wrapper_name: &'static str, test: &'static str, cpu_seconds: u64) -> Self {
        Self {
            wrapper_name,
            package: "hermit-run",
            binary: "hermit-run::liteinst_stacks",
            test,
            cpu_seconds,
            wall_seconds: Some(8 * cpu_seconds),
        }
    }

    fn identity(self) -> nextest_cpu::AttemptIdentity {
        nextest_cpu::AttemptIdentity {
            package: self.package.into(),
            binary: self.binary.into(),
            test: self.test.into(),
            attempt: 1,
        }
    }
}

// Lead decision, 2026-11-04: widen only this PMU-node case to 40 CPU / 320 wall
// seconds. Four diagnostics at a 60-second CPU cap completed in 22.56–26.05 CPU
// seconds; the twelve earlier 22-second CPU timeouts remain censored failures.
// This fixed allowance is a new resource policy, not the old measured-max formula.
// KVM and other invocations of the same test keep their existing bounds.
const PMU_LONE_REPLAY_ALLOWANCE: MeasuredCpuAllowance = MeasuredCpuAllowance {
    wrapper_name: "hermit-pmu-lone-slice-replay-cpu",
    package: "hermit-run",
    binary: "hermit-run::deadline_slice_cap",
    test: "replays_take_recorded_lone_slice_ends_the_same_way",
    cpu_seconds: 40,
    wall_seconds: Some(320),
};

// hermit-run::cli
// an_instruction_offset_record_replays_from_its_schedule_and_analyze_verifies_its_endpoints
// at seed 4 and 30,000 iterations used 33.03, 28.06 and 28.39 CPU
// seconds in its cgroup in the validation profile (the d005dfbdc512
// sample of 36.780064 CPU seconds was an earlier seeds 1-8 search
// variant). The case screens seeds 1-12 for one that loses an update,
// because which seed loses follows the host toolchain that builds the
// guest; each probe measured a median 1.264 CPU seconds, so a first hit
// at seed 12 plus the control puts the case near 48 CPU seconds, tight
// against this cap rather than comfortable. Its PMU CLI node applies a CPU
// multiplier of 4, so a base allowance of 13 seconds yields an actual
// 52-second cap: above ceil(1.5 * 33.03) = 50, below the owner's
// 60-second maximum and below the node's ordinary scaled 88-second cap.
const PMU_SCHEDULE_OFFSET_WRAPPER_NAME: &str = "hermit-pmu-schedule-offset-cpu";
const PMU_SCHEDULE_OFFSET_CPU_SECONDS: u64 = 13;
const PMU_SCHEDULE_OFFSET_ALLOWANCE: MeasuredCpuAllowance = MeasuredCpuAllowance {
    wrapper_name: PMU_SCHEDULE_OFFSET_WRAPPER_NAME,
    package: "hermit-run",
    binary: "hermit-run::cli",
    test: "an_instruction_offset_record_replays_from_its_schedule_and_analyze_verifies_its_endpoints",
    cpu_seconds: PMU_SCHEDULE_OFFSET_CPU_SECONDS,
    wall_seconds: None,
};

const MEASURED_CPU_ALLOWANCES: [MeasuredCpuAllowance; 52] = [
    MeasuredCpuAllowance {
        wrapper_name: DETCORE_ALLOCATOR_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::liteinst_allocator",
        test: "genuine_detcore_leaf_keeps_scope_free_work_private",
        cpu_seconds: DETCORE_ALLOCATOR_CPU_SECONDS,
        wall_seconds: Some(DETCORE_ALLOCATOR_WALL_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: DETCORE_CONSTRUCTOR_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::liteinst_stacks",
        test: "cold_constructor::genuine_detcore_constructor_uses_retained_disjoint_bootstrap_stack",
        cpu_seconds: DETCORE_CONSTRUCTOR_CPU_SECONDS,
        wall_seconds: Some(DETCORE_CONSTRUCTOR_WALL_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: STANDALONE_ALLOCATOR_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::liteinst_allocator",
        test: "genuine_standalone_leaf_keeps_scope_free_work_private",
        cpu_seconds: STANDALONE_ALLOCATOR_CPU_SECONDS,
        wall_seconds: Some(8 * STANDALONE_ALLOCATOR_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: RENDERED_PROCFS_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "detcore_renders_its_procfs_files_on_dbt_as_on_ptrace",
        cpu_seconds: RENDERED_PROCFS_CPU_SECONDS,
        wall_seconds: Some(8 * RENDERED_PROCFS_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: DETCORE_STACK_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::liteinst_stacks",
        test: "genuine_detcore_reaches_fixed_guarded_callback_and_altstack",
        cpu_seconds: DETCORE_STACK_CPU_SECONDS,
        wall_seconds: Some(8 * DETCORE_STACK_CPU_SECONDS),
    },
    MeasuredCpuAllowance::stack(
        "hermit-stack-exact-got-cpu",
        "artifact::tests::credits_exact_local_relative_got_route_and_direct_tailcall",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-allocator-endpoints-cpu",
        "artifact::tests::inline_endpoints_require_owned_allocator_allocation_methods",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-build-finished-cpu",
        "artifact::tests::missing_build_finished_is_a_failed_current_artifact_selection",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-tls-recipes-cpu",
        "artifact::tests::observed_integrated_detcore_e8_tls_whole_recipes",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-symbol-versions-cpu",
        "artifact::tests::refuses_new_or_unrecognized_guest_symbol_versions",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-indirect-calls-cpu",
        "artifact::tests::unresolved_or_preemptible_indirect_calls_do_not_earn_a_path",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-caller-stack-cpu",
        "cold_constructor::caller_stack_samples_never_receive_constructor_placement_credit",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-guard-alias-cpu",
        "cold_constructor::later_guard_cannot_alias_the_retained_bootstrap_extent",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-standalone-altstack-cpu",
        "genuine_standalone_registers_fixed_guarded_altstack_without_continuation",
        47,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-inert-preload-cpu",
        "inert_preload_does_not_reserve_or_register_runtime_stacks",
        49,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-foreign-callback-cpu",
        "stack_observation::tests::rejects_foreign_and_unreached_callback_records",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-readable-guards-cpu",
        "stack_observation::tests::rejects_unprobed_and_readable_guards",
        22,
    ),
    MeasuredCpuAllowance::stack(
        "hermit-stack-disabled-altstack-cpu",
        "standalone_altstack_disabled_receives_no_owned_stack_credit",
        46,
    ),
    MeasuredCpuAllowance {
        wrapper_name: CPU_PROFILE_V3_LOADER_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "cpu_profile_v3_host_loader_sees_exactly_x86_64_v3",
        cpu_seconds: CPU_PROFILE_V3_LOADER_CPU_SECONDS,
        wall_seconds: Some(8 * CPU_PROFILE_V3_LOADER_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: RR_THREAD_STRESS_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::rr_suite",
        test: "rr_thread_stress",
        cpu_seconds: RR_THREAD_STRESS_CPU_SECONDS,
        wall_seconds: Some(8 * RR_THREAD_STRESS_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: ESI_POLL_DEADLINE_TESTS[0].0,
        package: "hermit-run",
        binary: "hermit-run::external_signal_interrupt",
        test: ESI_POLL_DEADLINE_TESTS[0].1,
        cpu_seconds: ESI_POLL_DEADLINE_CPU_SECONDS,
        wall_seconds: Some(8 * ESI_POLL_DEADLINE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: ESI_POLL_DEADLINE_TESTS[1].0,
        package: "hermit-run",
        binary: "hermit-run::external_signal_interrupt",
        test: ESI_POLL_DEADLINE_TESTS[1].1,
        cpu_seconds: ESI_POLL_DEADLINE_CPU_SECONDS,
        wall_seconds: Some(8 * ESI_POLL_DEADLINE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: ESI_POLL_DEADLINE_TESTS[2].0,
        package: "hermit-run",
        binary: "hermit-run::external_signal_interrupt",
        test: ESI_POLL_DEADLINE_TESTS[2].1,
        cpu_seconds: ESI_POLL_DEADLINE_CPU_SECONDS,
        wall_seconds: Some(8 * ESI_POLL_DEADLINE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: ESI_POLL_DEADLINE_TESTS[3].0,
        package: "hermit-run",
        binary: "hermit-run::external_signal_interrupt",
        test: ESI_POLL_DEADLINE_TESTS[3].1,
        cpu_seconds: ESI_POLL_DEADLINE_CPU_SECONDS,
        wall_seconds: Some(8 * ESI_POLL_DEADLINE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: LIT_CHAOS_VERIFY_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::lit",
        test: "lit_scheduler_strategies_chaos_verify",
        cpu_seconds: LIT_CHAOS_VERIFY_CPU_SECONDS,
        wall_seconds: Some(8 * LIT_CHAOS_VERIFY_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: DBT_VIRTUAL_KERNEL_FILES_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "detcore_fixes_the_virtual_kernel_files_on_dbt",
        cpu_seconds: DBT_VIRTUAL_KERNEL_FILES_CPU_SECONDS,
        wall_seconds: Some(8 * DBT_VIRTUAL_KERNEL_FILES_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: CPU_PROFILE_V3_GUEST_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "cpu_profile_v3_guest_sees_the_v3_cpu_at_bitwise_parity",
        cpu_seconds: CPU_PROFILE_V3_GUEST_CPU_SECONDS,
        wall_seconds: Some(8 * CPU_PROFILE_V3_GUEST_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: PARITY_POST_PASS_NO_GUEST_WRAPPER_NAME,
        package: "hermit-manifest-plan",
        binary: "hermit-manifest-plan::bin/test-harness",
        test: "tests::the_parity_post_pass_changes_no_determinism_output_and_runs_no_guest",
        cpu_seconds: PARITY_POST_PASS_NO_GUEST_CPU_SECONDS,
        wall_seconds: Some(8 * PARITY_POST_PASS_NO_GUEST_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: EPOLL_PWAIT2_STRICT_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::epoll_determinism",
        test: "epoll_pwait2_polls_under_run_strict",
        cpu_seconds: EPOLL_PWAIT2_STRICT_CPU_SECONDS,
        wall_seconds: Some(8 * EPOLL_PWAIT2_STRICT_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: EPOLL_PWAIT_MASK_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::epoll_determinism",
        test: "epoll_pwait_sleeps_under_its_temporary_mask",
        cpu_seconds: EPOLL_PWAIT_MASK_CPU_SECONDS,
        wall_seconds: Some(8 * EPOLL_PWAIT_MASK_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: LONE_BACKSTOP_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::deadline_slice_cap",
        test: "skipped_slice_ends_survive_the_backstop",
        cpu_seconds: LONE_BACKSTOP_CPU_SECONDS,
        wall_seconds: Some(8 * LONE_BACKSTOP_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: SIGNAL_PERMITS_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_ptrace_signal_permits_are_per_thread",
        cpu_seconds: SIGNAL_PERMITS_CPU_SECONDS,
        wall_seconds: Some(8 * SIGNAL_PERMITS_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: FULL_TABLE_IO_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "another_processs_io_reads_with_a_full_descriptor_table_on_every_backend",
        cpu_seconds: FULL_TABLE_IO_CPU_SECONDS,
        wall_seconds: Some(8 * FULL_TABLE_IO_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: SCHEDULE_REPLAY_CLOCK_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "a_schedule_replay_keeps_the_clock_of_a_thread_that_yields_beside_a_computing_one",
        cpu_seconds: SCHEDULE_REPLAY_CLOCK_CPU_SECONDS,
        wall_seconds: Some(8 * SCHEDULE_REPLAY_CLOCK_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: CHAOS_OFFSET_SPLIT_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "chaos_instruction_offset_splits_a_branch_free_window",
        cpu_seconds: CHAOS_OFFSET_SPLIT_CPU_SECONDS,
        wall_seconds: Some(8 * CHAOS_OFFSET_SPLIT_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: CHAOS_OFFSET_VERIFY_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "a_chaos_instruction_offset_run_verifies_and_replays_at_its_offsets",
        cpu_seconds: CHAOS_OFFSET_VERIFY_CPU_SECONDS,
        wall_seconds: Some(8 * CHAOS_OFFSET_VERIFY_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: SCHEDULE_REPLAY_LONG_SLICES_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "a_schedule_replay_keeps_the_long_slices_of_a_preemption_replay",
        cpu_seconds: SCHEDULE_REPLAY_LONG_SLICES_CPU_SECONDS,
        wall_seconds: Some(8 * SCHEDULE_REPLAY_LONG_SLICES_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: CHAOS_CHANGE_POINTS_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "chaos_change_points_come_within_a_timeslice_of_turn_charges",
        cpu_seconds: CHAOS_CHANGE_POINTS_CPU_SECONDS,
        wall_seconds: Some(8 * CHAOS_CHANGE_POINTS_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: POSIX_TIMER_SIGNAL_ROWS_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "posix_timer_signal_rows_are_delivered_as_on_linux_at_bitwise_parity",
        cpu_seconds: POSIX_TIMER_SIGNAL_ROWS_CPU_SECONDS,
        wall_seconds: Some(8 * POSIX_TIMER_SIGNAL_ROWS_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: TRACE_REPLAY_SPLIT_WRAPPER_NAME,
        package: "hermit-verify",
        binary: "hermit-verify::replay_modes",
        test: "trace_replay_split_just_spin",
        cpu_seconds: TRACE_REPLAY_SPLIT_CPU_SECONDS,
        wall_seconds: Some(8 * TRACE_REPLAY_SPLIT_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: CHAOS_REPLAY_SHELL_WRAPPER_NAME,
        package: "hermit-verify",
        binary: "hermit-verify::replay_modes",
        test: "chaos_replay_shell_par_work",
        cpu_seconds: CHAOS_REPLAY_SHELL_CPU_SECONDS,
        wall_seconds: Some(8 * CHAOS_REPLAY_SHELL_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: RR_VDSO_TIME_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::rr_suite",
        test: "rr_vdso_time_stack",
        cpu_seconds: RR_VDSO_TIME_CPU_SECONDS,
        wall_seconds: Some(8 * RR_VDSO_TIME_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: RR_VDSO_GETTIMEOFDAY_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::rr_suite",
        test: "rr_vdso_gettimeofday_stack",
        cpu_seconds: RR_VDSO_GETTIMEOFDAY_CPU_SECONDS,
        wall_seconds: Some(8 * RR_VDSO_GETTIMEOFDAY_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: RR_VDSO_CLOCK_GETTIME_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::rr_suite",
        test: "rr_vdso_clock_gettime_stack",
        cpu_seconds: RR_VDSO_CLOCK_GETTIME_CPU_SECONDS,
        wall_seconds: Some(8 * RR_VDSO_CLOCK_GETTIME_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: SHIPPED_EXPORT_WRAPPER_NAME,
        package: "hermit-manifest-plan",
        binary: "hermit-manifest-plan",
        test: "manifest_metadata::tests::shipped_export_is_deterministic_and_matches_the_comparable_projection",
        cpu_seconds: SHIPPED_EXPORT_CPU_SECONDS,
        wall_seconds: Some(8 * SHIPPED_EXPORT_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: POST_CRASH_RECOVERED_LINEAGE_WRAPPER_NAME,
        package: "hermit-detcore-tests",
        binary: "hermit-detcore-tests::tests_misc",
        test: "post_crash::a_recovered_lineage_does_not_take_another_crashs_switch",
        cpu_seconds: POST_CRASH_RECOVERED_LINEAGE_CPU_SECONDS,
        wall_seconds: Some(8 * POST_CRASH_RECOVERED_LINEAGE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_TMPMASK_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_a_wait_under_a_temporary_mask_ends_as_on_linux",
        cpu_seconds: KVM_TMPMASK_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_TMPMASK_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_XPROC_KILL_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_guest_signals_to_another_process_by_kill_tgkill_or_tkill_match_linux",
        cpu_seconds: KVM_XPROC_KILL_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_XPROC_KILL_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_XPROC_PIDFD_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_guest_signals_to_another_process_by_pidfd_match_linux",
        cpu_seconds: KVM_XPROC_PIDFD_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_XPROC_PIDFD_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_XPROC_SIGQUEUE_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_guest_signals_to_another_process_by_sigqueue_or_tgsigqueue_match_linux",
        cpu_seconds: KVM_XPROC_SIGQUEUE_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_XPROC_SIGQUEUE_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_KERNEL_SENT_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_a_kernel_sent_process_signal_reaches_the_thread_linux_chooses",
        cpu_seconds: KVM_KERNEL_SENT_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_KERNEL_SENT_CPU_SECONDS),
    },
    MeasuredCpuAllowance {
        wrapper_name: KVM_SIBLING_EXIT_WRAPPER_NAME,
        package: "hermit-run",
        binary: "hermit-run::cli",
        test: "run_kvm_a_sibling_may_exit_while_its_signal_is_taken",
        cpu_seconds: KVM_SIBLING_EXIT_CPU_SECONDS,
        wall_seconds: Some(8 * KVM_SIBLING_EXIT_CPU_SECONDS),
    },
];

fn usage() -> &'static str {
    "usage: nextest-timeout-config.rs SOURCE MULTIPLIER OUTPUT"
}

fn parse_period_seconds(period: &str) -> Result<u64, String> {
    let digits = period.strip_suffix('s').ok_or_else(|| {
        format!("slow-timeout.period must be a positive whole-second duration, got {period:?}")
    })?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "slow-timeout.period must be a positive whole-second duration, got {period:?}"
        ));
    }
    let seconds = digits
        .parse::<u64>()
        .map_err(|error| format!("invalid slow-timeout.period {period:?}: {error}"))?;
    if seconds == 0 {
        return Err("slow-timeout.period must be greater than zero".into());
    }
    Ok(seconds)
}

fn scale_period_value(period: &mut Value, multiplier: f64) -> Result<u64, String> {
    let source = period
        .as_str()
        .ok_or_else(|| "slow-timeout.period must be a quoted duration string".to_string())?;
    let base_seconds = parse_period_seconds(source)?;
    let scaled = timeouts::scale_timeout_seconds(base_seconds, multiplier, "wall multiplier")?;
    *period = Value::from(format!("{scaled}s"));
    Ok(scaled)
}

fn scale_inline_timeout(table: &mut InlineTable, multiplier: f64) -> Result<Option<u64>, String> {
    let terminate_after = table.get("terminate-after").cloned();
    let period = table
        .get_mut("period")
        .ok_or_else(|| "slow-timeout table is missing period".to_string())?;
    let period = scale_period_value(period, multiplier)?;
    termination_bound(period, terminate_after.as_ref())
}

fn scale_table_timeout(table: &mut Table, multiplier: f64) -> Result<Option<u64>, String> {
    let terminate_after = table
        .get("terminate-after")
        .and_then(Item::as_value)
        .cloned();
    let period = table
        .get_mut("period")
        .ok_or_else(|| "slow-timeout table is missing period".to_string())?
        .as_value_mut()
        .ok_or_else(|| "slow-timeout.period must be a scalar value".to_string())?;
    let period = scale_period_value(period, multiplier)?;
    termination_bound(period, terminate_after.as_ref())
}

// Nextest inherits the complete slow-timeout value. A present table without
// terminate-after warns indefinitely; it does not inherit that field alone.
fn termination_bound(period: u64, terminate_after: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(value) = terminate_after else {
        return Ok(None);
    };
    let count = value
        .as_integer()
        .filter(|value| *value > 0)
        .ok_or("slow-timeout.terminate-after must be a positive integer")? as u64;
    period
        .checked_mul(count)
        .map(Some)
        .ok_or_else(|| "slow-timeout termination bound overflows seconds".into())
}

fn scale_timeout_item(item: &mut Item, multiplier: f64) -> Result<Option<u64>, String> {
    match item {
        Item::Value(Value::InlineTable(table)) => scale_inline_timeout(table, multiplier),
        Item::Table(table) => scale_table_timeout(table, multiplier),
        _ => Err("slow-timeout must be a TOML table".into()),
    }
}

fn visit_table(
    table: &mut Table,
    multiplier: f64,
    wall_deadlines: &mut Vec<Option<u64>>,
) -> Result<(), String> {
    for (key, item) in table.iter_mut() {
        if key == "slow-timeout" {
            wall_deadlines.push(scale_timeout_item(item, multiplier)?);
        } else {
            visit_item(item, multiplier, wall_deadlines)?;
        }
    }
    Ok(())
}

fn visit_array_of_tables(
    tables: &mut ArrayOfTables,
    multiplier: f64,
    wall_deadlines: &mut Vec<Option<u64>>,
) -> Result<(), String> {
    for table in tables.iter_mut() {
        visit_table(table, multiplier, wall_deadlines)?;
    }
    Ok(())
}

fn visit_item(
    item: &mut Item,
    multiplier: f64,
    wall_deadlines: &mut Vec<Option<u64>>,
) -> Result<(), String> {
    match item {
        Item::Table(table) => visit_table(table, multiplier, wall_deadlines),
        Item::ArrayOfTables(tables) => visit_array_of_tables(tables, multiplier, wall_deadlines),
        Item::None | Item::Value(_) => Ok(()),
    }
}

fn run_wrapper_count(document: &DocumentMut, profile: &str) -> Result<usize, String> {
    let Some(profile_table) = document
        .get("profile")
        .and_then(Item::as_table)
        .and_then(|profiles| profiles.get(profile))
        .and_then(Item::as_table)
    else {
        return Ok(0);
    };
    let Some(scripts) = profile_table.get("scripts") else {
        return Ok(0);
    };
    let scripts = scripts
        .as_array_of_tables()
        .ok_or_else(|| format!("profile.{profile}.scripts must be an array of tables"))?;
    Ok(scripts
        .iter()
        .filter(|script| script.contains_key("run-wrapper"))
        .count())
}

fn add_cpu_wrapper(
    document: &mut DocumentMut,
    wrapper_bin: &Path,
    cpu_budget_usec: u64,
    measured_budgets: &[(MeasuredCpuAllowance, u64)],
) -> Result<(), String> {
    if !wrapper_bin.is_absolute() {
        return Err("nextest CPU wrapper executable must be absolute".into());
    }
    for profile in ["default", "ci"] {
        let count = run_wrapper_count(document, profile)?;
        if count != 0 {
            return Err(format!(
                "profile.{profile} already defines {count} run-wrapper rule(s); refusing to make per-test CPU measurement partial or ambiguous"
            ));
        }
    }

    let experimental = document
        .entry("experimental")
        .or_insert_with(|| Item::Value(Value::Array(Array::new())))
        .as_array_mut()
        .ok_or_else(|| "experimental must be an array".to_string())?;
    let wrapper_feature_count = experimental
        .iter()
        .filter(|value| value.as_str() == Some("wrapper-scripts"))
        .count();
    if wrapper_feature_count > 1 {
        return Err("experimental contains wrapper-scripts more than once".into());
    }
    if wrapper_feature_count == 0 {
        experimental.push("wrapper-scripts");
    }

    for name in std::iter::once(CPU_WRAPPER_NAME)
        .chain(
            MEASURED_CPU_ALLOWANCES
                .iter()
                .map(|allowance| allowance.wrapper_name),
        )
        .chain(
            measured_budgets
                .iter()
                .map(|(allowance, _)| allowance.wrapper_name),
        )
    {
        if document
            .get("scripts")
            .and_then(Item::as_table)
            .and_then(|scripts| scripts.get("wrapper"))
            .and_then(Item::as_table)
            .is_some_and(|wrappers| wrappers.contains_key(name))
        {
            return Err(format!("scripts.wrapper.{name} is already defined"));
        }
    }
    let wrapper_path = wrapper_bin
        .to_str()
        .ok_or_else(|| "nextest CPU wrapper executable path is not UTF-8".to_string())?;
    // Only a prepared, selected exact identity enables these predicates: Nextest
    // rejects unknown binary/package predicates even inside their complement.
    let mut rules = measured_budgets
        .iter()
        .map(|(allowance, budget)| {
            (
                allowance.wrapper_name,
                exact_filter(&allowance.identity()),
                *budget,
            )
        })
        .collect::<Vec<_>>();
    let default_filter = if rules.is_empty() {
        "all()".into()
    } else {
        format!(
            "!({})",
            rules
                .iter()
                .map(|(_, filter, _)| filter.as_str())
                .collect::<Vec<_>>()
                .join(" | ")
        )
    };
    rules.insert(0, (CPU_WRAPPER_NAME, default_filter, cpu_budget_usec));
    for (name, filter, budget) in &rules {
        let mut command = InlineTable::new();
        // An argv array preserves spaces and shell punctuation in a target path.
        let mut argv = Array::new();
        argv.push(wrapper_path);
        argv.push("--cpu-timeout-usec");
        argv.push(budget.to_string());
        argv.push("--termination-grace-ms");
        argv.push((CPU_TERMINATION_GRACE_SECONDS * 1000).to_string());
        argv.push("--");
        command.insert("command-line", Value::Array(argv));
        command.insert("relative-to", Value::from("none"));
        let scripts = document
            .entry("scripts")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| "scripts must be a table".to_string())?;
        let wrappers = scripts
            .entry("wrapper")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| "scripts.wrapper must be a table".to_string())?;
        let mut wrapper = Table::new();
        wrapper["command"] = value(command);
        wrapper["target-runner"] = value("within-wrapper");
        wrappers.insert(name, Item::Table(wrapper));

        let scripts = &mut document["profile"]["default"]["scripts"];
        if scripts.is_none() {
            *scripts = Item::ArrayOfTables(ArrayOfTables::new());
        }
        let scripts = scripts
            .as_array_of_tables_mut()
            .ok_or_else(|| "profile.default.scripts must be an array of tables".to_string())?;
        let mut binding = Table::new();
        binding["filter"] = value(filter.as_str());
        binding["run-wrapper"] = value(*name);
        scripts.push(binding);
    }

    if run_wrapper_count(document, "default")? != rules.len()
        || run_wrapper_count(document, "ci")? != 0
    {
        return Err(format!(
            "generated nextest config does not define exactly {} inherited run wrappers for default and ci",
            rules.len()
        ));
    }
    let bindings = document["profile"]["default"]["scripts"]
        .as_array_of_tables()
        .ok_or("generated default scripts are missing")?;
    let actual = bindings
        .iter()
        .filter(|binding| binding.contains_key("run-wrapper"))
        .map(|binding| (binding["run-wrapper"].as_str(), binding["filter"].as_str()))
        .collect::<Vec<_>>();
    let expected = rules
        .iter()
        .map(|(name, filter, _)| (Some(*name), Some(filter.as_str())))
        .collect::<Vec<_>>();
    if actual != expected {
        return Err(
            "generated nextest CPU wrapper filters differ from their exact partition".into(),
        );
    }
    Ok(())
}

// Exact selected identities only. Put the wall policy before existing rules in
// default and any profile with its own overrides: Nextest uses the first matching
// override, and a profile's own overrides take precedence over inherited ones.
fn add_wall_allowances(
    document: &mut DocumentMut,
    selected: &[MeasuredCpuAllowance],
    multiplier: f64,
) -> Result<(), String> {
    for allowance in selected {
        let Some(base_seconds) = allowance.wall_seconds else {
            continue;
        };
        let seconds = timeouts::scale_timeout_seconds(base_seconds, multiplier, "wall multiplier")?;
        let mut timeout = InlineTable::new();
        timeout.insert("period", Value::from(format!("{seconds}s")));
        timeout.insert("terminate-after", Value::from(1_i64));
        timeout.insert("grace-period", Value::from("2s"));
        let mut rule = Table::new();
        rule["filter"] = value(exact_filter(&allowance.identity()));
        rule["slow-timeout"] = value(timeout);
        let profiles = document["profile"]
            .as_table_mut()
            .ok_or("profile must be a table")?;
        profiles
            .entry("default")
            .or_insert_with(|| Item::Table(Table::new()));
        for (name, profile) in profiles.iter_mut() {
            let profile = profile.as_table_mut().ok_or("profile must be a table")?;
            if name != "default" && !profile.contains_key("overrides") {
                continue;
            }
            let item = profile
                .entry("overrides")
                .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
            let existing = item
                .as_array_of_tables()
                .ok_or("profile overrides must be an array of tables")?;
            let mut overrides = ArrayOfTables::new();
            overrides.push(rule.clone());
            for entry in existing.iter() {
                overrides.push(entry.clone());
            }
            *item = Item::ArrayOfTables(overrides);
        }
    }
    Ok(())
}

#[cfg(test)]
fn scaled_config(
    source: &str,
    multiplier: f64,
    cpu_wrapper: Option<(&Path, f64)>,
) -> Result<String, String> {
    scaled_config_with_allowances(source, multiplier, cpu_wrapper, &[])
}

#[cfg(test)]
fn scaled_config_with_allowances(
    source: &str,
    multiplier: f64,
    cpu_wrapper: Option<(&Path, f64)>,
    selected_allowances: &[MeasuredCpuAllowance],
) -> Result<String, String> {
    scaled_config_with_allowances_and_fail_fast(
        source,
        multiplier,
        cpu_wrapper,
        selected_allowances,
        true,
    )
}

fn scaled_config_with_allowances_and_fail_fast(
    source: &str,
    multiplier: f64,
    cpu_wrapper: Option<(&Path, f64)>,
    selected_allowances: &[MeasuredCpuAllowance],
    fail_fast: bool,
) -> Result<String, String> {
    timeouts::validate_timeout_multiplier(multiplier, "wall multiplier")?;
    let mut document = source
        .parse::<DocumentMut>()
        .map_err(|error| format!("cannot parse nextest TOML: {error}"))?;
    // The rendered config, not the checked-in source, decides the batch
    // shape: early exit unless this invocation opted in to running
    // everything. Custom profiles inherit `default`, so one key suffices.
    document["profile"]["default"]["fail-fast"] = value(fail_fast);
    let mut wall_deadlines = Vec::new();
    visit_table(document.as_table_mut(), multiplier, &mut wall_deadlines)?;
    if wall_deadlines.is_empty() {
        return Err("nextest config contains no slow-timeout.period values".into());
    }
    if let Some((wrapper_bin, cpu_multiplier)) = cpu_wrapper {
        let cpu_seconds = timeouts::scale_timeout_seconds(
            timeouts::DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
            cpu_multiplier,
            "CPU multiplier",
        )?;
        let cpu_budget_usec = cpu_seconds
            .checked_mul(1_000_000)
            .ok_or("CPU timeout overflows microseconds")?;
        // Original deadlines still bound the ordinary partition and every
        // allowance without an exact wall override. Owned walls are checked
        // against their own CPU budget, not another test's budget.
        let mut maximum_cpu_seconds = cpu_seconds;
        if selected_allowances
            .iter()
            .any(|row| row.wall_seconds.is_some())
        {
            let mut default = document
                .get("profile")
                .and_then(|profiles| profiles.get("default"))
                .and_then(|profile| profile.get("slow-timeout"))
                .cloned()
                .ok_or("owned wall allowances require an original finite default timeout")?;
            if scale_timeout_item(&mut default, 1.0)?.is_none() {
                return Err(
                    "owned wall allowances require an original finite default timeout".into(),
                );
            }
        }
        let measured_budgets = selected_allowances
            .iter()
            .map(|allowance| {
                let seconds = timeouts::scale_timeout_seconds(
                    allowance.cpu_seconds,
                    cpu_multiplier,
                    "CPU multiplier",
                )?;
                if let Some(base_wall) = allowance.wall_seconds {
                    let wall = timeouts::scale_timeout_seconds(base_wall, multiplier, "wall multiplier")?;
                    let cpu_and_cleanup = seconds.checked_add(CPU_TERMINATION_GRACE_SECONDS)
                        .ok_or("CPU timeout plus cleanup grace overflows seconds")?;
                    if wall <= cpu_and_cleanup {
                        return Err(format!(
                            "nextest owned wall ({wall}s) for {} must exceed its CPU timeout ({seconds}s) plus cleanup grace ({CPU_TERMINATION_GRACE_SECONDS}s)",
                            allowance.test,
                        ));
                    }
                } else {
                    maximum_cpu_seconds = maximum_cpu_seconds.max(seconds);
                }
                let budget = seconds
                    .checked_mul(1_000_000)
                    .ok_or("CPU timeout overflows microseconds")?;
                Ok((*allowance, budget))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let cpu_and_cleanup = maximum_cpu_seconds
            .checked_add(CPU_TERMINATION_GRACE_SECONDS)
            .ok_or("CPU timeout plus cleanup grace overflows seconds")?;
        // Every original finite deadline still bounds the unoverridden
        // partition. An exact owned wall deliberately replaces that deadline
        // for its selected test only, with separation checked above.
        if wall_deadlines
            .iter()
            .flatten()
            .any(|wall| *wall <= cpu_and_cleanup)
        {
            return Err(format!(
                "nextest CPU timeout ({maximum_cpu_seconds}s) plus cleanup grace \
                 ({CPU_TERMINATION_GRACE_SECONDS}s) must be below every finite scaled wall termination bound"
            ));
        }
        add_wall_allowances(&mut document, selected_allowances, multiplier)?;
        add_cpu_wrapper(
            &mut document,
            wrapper_bin,
            cpu_budget_usec,
            &measured_budgets,
        )?;
    }
    Ok(document.to_string())
}

fn cpu_wrapper_from_env() -> Option<std::path::PathBuf> {
    env::var_os(CPU_WRAPPER_BIN_ENV).map(Into::into)
}

fn fail_fast_from_env() -> Result<bool, String> {
    match env::var(FAIL_FAST_ENV) {
        Err(env::VarError::NotPresent) => Ok(true),
        Ok(value) if value == "1" => Ok(true),
        Ok(value) if value == "0" => Ok(false),
        Ok(value) => Err(format!("{FAIL_FAST_ENV} must be 0 or 1, got {value:?}")),
        Err(error) => Err(format!("{FAIL_FAST_ENV} must be UTF-8: {error}")),
    }
}

fn exact_filter(identity: &nextest_cpu::AttemptIdentity) -> String {
    // Nextest equality matcher syntax (0.9.100 through the pinned 0.9.154), not a regex or substring match.
    // Unicode escapes also preserve leading/trailing whitespace and delimiters.
    fn escape(value: &str) -> String {
        value
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || "_:-.".contains(character) {
                    character.to_string()
                } else {
                    format!("\\u{{{:x}}}", u32::from(character))
                }
            })
            .collect()
    }
    format!(
        "package(={}) & binary_id(={}) & test(={})",
        escape(&identity.package),
        escape(&identity.binary),
        escape(&identity.test)
    )
}

fn pmu_integration_budget_scope(
    scope: Option<&std::ffi::OsStr>,
    backend: Option<&std::ffi::OsStr>,
) -> bool {
    scope == Some(std::ffi::OsStr::new(PMU_INTEGRATION_BUDGET_SCOPE))
        && backend.is_none_or(|value| value == "ptrace")
}

fn pmu_cli_budget_scope(
    scope: Option<&std::ffi::OsStr>,
    backend: Option<&std::ffi::OsStr>,
) -> bool {
    scope == Some(std::ffi::OsStr::new(PMU_CLI_BUDGET_SCOPE))
        && backend.is_none_or(|value| value == "ptrace")
}

fn prepared_selected_cpu_allowances(
    prepared: bool,
    pmu_integration: bool,
    pmu_cli_cases: bool,
    inventory: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<Vec<MeasuredCpuAllowance>, String> {
    if !prepared {
        // Legacy/null-context callers did not consume this input. In particular,
        // do not make their previously unused malformed/missing inventory fatal.
        return Ok(Vec::new());
    }
    // selected_inventory also performs the existing binary-map validation.
    let selected = nextest_cpu::selected_inventory(&inventory()?)?;
    let mut allowances = MEASURED_CPU_ALLOWANCES
        .iter()
        .copied()
        .filter(|allowance| selected.contains(&allowance.identity()))
        .collect::<Vec<_>>();
    if pmu_integration && selected.contains(&PMU_LONE_REPLAY_ALLOWANCE.identity()) {
        allowances.push(PMU_LONE_REPLAY_ALLOWANCE);
    }
    if pmu_cli_cases && selected.contains(&PMU_SCHEDULE_OFFSET_ALLOWANCE.identity()) {
        allowances.push(PMU_SCHEDULE_OFFSET_ALLOWANCE);
    }
    Ok(allowances)
}

/// The one retry count a regular validate configuration may carry. It must
/// match `.config/nextest.toml` exactly: any other value (including none)
/// leaves budget resolution uncertified rather than budgeting for attempts
/// the runner will not make, or the reverse.
const REGULAR_NEXTEST_RETRIES: i64 = 2;

/// The only overrides a regular configuration may carry, as (filter,
/// test-group) pairs. Each group only lowers how many of its tests run at once.
const REGULAR_GROUP_OVERRIDES: [(&str, &str); 2] = [
    (
        "package(=hermit-run) & binary(=cli) & (test(=record_classifies_a_gdbserver_replay_stage_container_child_failure) | test(=every_record_container_site_classifies_a_child_fault_by_name))",
        "cli-gdbserver-port",
    ),
    (
        "package(=hermit-run) & binary(=cli) & test(=another_processs_io_reads_with_a_full_descriptor_table_on_every_backend)",
        "cli-full-table-io",
    ),
];

fn regular_config_compatible(document: &DocumentMut) -> bool {
    let Some(default_timeout) = document
        .get("profile")
        .and_then(Item::as_table)
        .and_then(|profiles| profiles.get("default"))
        .and_then(Item::as_table)
        .and_then(|profile| profile.get("slow-timeout"))
        .and_then(Item::as_inline_table)
    else {
        return false;
    };
    if default_timeout.get("period").and_then(Value::as_str) != Some("180s")
        || default_timeout
            .get("terminate-after")
            .and_then(Value::as_integer)
            != Some(1)
        || default_timeout.get("grace-period").and_then(Value::as_str) != Some("2s")
    {
        return false;
    }
    for profile in ["default", "ci"] {
        let Some(table) = document
            .get("profile")
            .and_then(Item::as_table)
            .and_then(|table| table.get(profile))
            .and_then(Item::as_table)
        else {
            continue;
        };
        if table
            .get("retries")
            .and_then(Item::as_value)
            .and_then(Value::as_integer)
            != Some(REGULAR_NEXTEST_RETRIES)
            || table.contains_key("threads-required")
            || profile == "ci" && table.contains_key("slow-timeout")
        {
            return false;
        }
        if let Some(overrides) = table.get("overrides") {
            let Some(overrides) = overrides.as_array_of_tables() else {
                return false;
            };
            for entry in overrides {
                let pair = (
                    entry.get("filter").and_then(Item::as_str),
                    entry.get("test-group").and_then(Item::as_str),
                );
                if profile != "default"
                    || entry.len() != 2
                    || !REGULAR_GROUP_OVERRIDES
                        .iter()
                        .any(|&(filter, group)| pair == (Some(filter), Some(group)))
                {
                    return false;
                }
            }
        }
    }
    true
}

/// The retry count the canonical configuration gives the selected profile,
/// for budget resolution when the invocation does not state one itself.
/// `ci` inherits `default` in nextest, as here. None when either table or
/// the key is absent or not an integer.
fn configured_retries(document: &DocumentMut, args: &[String]) -> Option<u64> {
    let mut selected = env::var("NEXTEST_PROFILE").unwrap_or_else(|_| "default".into());
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--profile" {
            selected = args.get(index + 1)?.clone();
            index += 2;
            continue;
        }
        if let Some(value) = args[index].strip_prefix("--profile=") {
            selected = value.into();
        }
        index += 1;
    }
    let retries_of = |name: &str| {
        document
            .get("profile")
            .and_then(Item::as_table)
            .and_then(|profiles| profiles.get(name))
            .and_then(Item::as_table)
            .and_then(|profile| profile.get("retries"))
            .and_then(Item::as_value)
            .and_then(Value::as_integer)
    };
    let value = retries_of(&selected).or_else(|| retries_of("default"))?;
    u64::try_from(value).ok()
}

/// Only certify an emitted finite width and the supported regular profiles.
/// Unknown invocation semantics retain the original configuration unchanged.
/// The retry count is explicit-only here (flag or environment); a caller
/// budgeting a counted run falls back to `configured_retries`, because the
/// counted runner states no `--retries` of its own.
fn runtime_settings(args: &[String]) -> Option<(u64, Option<u64>)> {
    if env::var("NEXTEST_PROFILE")
        .is_ok_and(|profile| !matches!(profile.as_str(), "default" | "ci"))
    {
        return None;
    }
    let mut threads = env::var("NEXTEST_TEST_THREADS").ok();
    let mut retries: Option<String> = env::var("NEXTEST_RETRIES").ok();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-j" | "--jobs" | "--test-threads" => {
                index += 1;
                threads = Some(args.get(index)?.clone());
            }
            "--retries" => {
                index += 1;
                retries = Some(args.get(index)?.clone());
            }
            "--profile" => {
                index += 1;
                if !matches!(args.get(index)?.as_str(), "default" | "ci") {
                    return None;
                }
            }
            "--exclude" => {
                index += 1;
                args.get(index)?;
            }
            "--workspace" | "--no-fail-fast" => {}
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--test-threads=")
                    .or_else(|| arg.strip_prefix("--jobs="))
                    .or_else(|| arg.strip_prefix("-j").filter(|value| !value.is_empty()))
                {
                    threads = Some(value.into());
                } else if let Some(value) = arg.strip_prefix("--retries=") {
                    retries = Some(value.into());
                } else if !matches!(arg.as_str(), "--profile=default" | "--profile=ci") {
                    return None;
                }
            }
        }
        index += 1;
    }
    let threads = threads?.parse::<u64>().ok().filter(|value| *value > 0)?;
    let retries = match retries {
        Some(value) => Some(value.parse::<u64>().ok()?),
        None => None,
    };
    Some((threads, retries))
}

#[derive(Clone, Copy)]
struct BudgetMultipliers {
    cpu: f64,
    wall: f64,
}

fn resolve_budgets(
    inventory: &[u8],
    context: BudgetContext,
    calibration: Option<&[u8]>,
    threads: u64,
    retries: u64,
    multipliers: BudgetMultipliers,
    selected_allowances: &[MeasuredCpuAllowance],
) -> Result<ResolvedBudgets, String> {
    let identities = nextest_cpu::selected_inventory(inventory)?;
    context.validate_execution_cohort()?;
    // This calibration never covers the hermit package: its integration tests
    // run in the serialized group or, for the cli binary, at the DAG's width.
    if identities
        .iter()
        .any(|identity| identity.package == "hermit-run")
    {
        return Err("regular calibration cannot cover the hermit package".into());
    }
    let calibration: Option<BudgetCalibration> = calibration
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|error| format!("invalid regular calibration: {error}"))?;
    let mut rows = std::collections::BTreeMap::new();
    let mut applicability = if selected_allowances.is_empty() {
        "absent: unchanged defaults"
    } else {
        "absent: defaults with selected measured floors"
    }
    .to_string();
    if let Some(table) = &calibration {
        table.context.validate_execution_cohort()?;
        if table.schema != nextest_cpu::BUDGET_SCHEMA
            || table.test_threads == 0
            || table.evidence_sha256.is_empty()
            || table
                .evidence_sha256
                .iter()
                .any(|digest| digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("invalid calibration schema, cohort or evidence digest".into());
        }
        for row in &table.rows {
            row.identity.validate()?;
            if row.identity.attempt != 1
                || row.samples < 3
                || rows.insert(&row.identity, row).is_some()
            {
                return Err(
                    "duplicate/attempt-specific calibration or fewer than three observations"
                        .into(),
                );
            }
        }
        applicability =
            if context.matches_calibration(&table.context) && table.test_threads == threads {
                "applicable".into()
            } else {
                rows.clear();
                if selected_allowances.is_empty() {
                    "stale source/build/resource cohort: unchanged defaults"
                } else {
                    "stale source/build/resource cohort: defaults with selected measured floors"
                }
                .into()
            };
    }
    let mut entries = Vec::with_capacity(identities.len());
    for identity in identities {
        let allowance = selected_allowances
            .iter()
            .find(|allowance| allowance.identity() == identity);
        let cpu_floor = allowance.map_or(0, |allowance| allowance.cpu_seconds);
        let wall_floor = allowance
            .and_then(|allowance| allowance.wall_seconds)
            .unwrap_or(0);
        let mut cpu = timeouts::DEFAULT_TEST_CPU_TIMEOUT_SECONDS.max(cpu_floor);
        let mut wall = timeouts::DEFAULT_TEST_WALL_TIMEOUT_SECONDS.max(wall_floor);
        let mut reason = if allowance.is_some() {
            "unresolved: defaults with selected measured floors"
        } else {
            "unresolved: unchanged defaults"
        };
        if let Some(row) = rows.get(&identity) {
            let candidate_cpu =
                timeouts::cpu_bound_from_p90_usec(row.p90_cpu_usec.max(row.historical_cpu_usec))
                    .max(1)
                    .max(cpu_floor);
            let candidate_wall = timeouts::wall_bound_from_p90_millis(
                row.p90_wall_millis.max(row.historical_wall_millis),
            )
            .max(
                candidate_cpu
                    .checked_add(3)
                    .ok_or("calibrated CPU bound overflows")?,
            )
            .max(wall_floor);
            if candidate_cpu <= cpu && candidate_wall <= wall {
                cpu = candidate_cpu;
                wall = candidate_wall;
                reason = "calibrated: owner formula with historical floor";
            } else {
                reason = if allowance.is_some() {
                    "unresolved: owner formula exceeds defaults with measured floors"
                } else {
                    "unresolved: owner formula exceeds unchanged defaults"
                };
            }
        }
        entries.push(ResolvedBudget {
            identity,
            cpu_seconds: timeouts::scale_timeout_seconds(cpu, multipliers.cpu, "CPU multiplier")?,
            wall_seconds: timeouts::scale_timeout_seconds(
                wall,
                multipliers.wall,
                "wall multiplier",
            )?,
            reason: reason.into(),
        });
    }
    let result = ResolvedBudgets {
        schema: nextest_cpu::BUDGET_SCHEMA,
        context,
        calibration_sha256: None,
        applicability,
        population: Some(nextest_cpu::population_budget(&entries, threads, retries)?),
        entries,
    };
    // Independent multipliers can destroy base CPU+grace separation. Refuse;
    // never repair that collision by silently extending the resolved wall cap.
    result.validate()?;
    Ok(result)
}

fn resolve_config(args: Vec<std::ffi::OsString>) -> Result<(), String> {
    if args == [std::ffi::OsString::from("--help")] || args == [std::ffi::OsString::from("-h")] {
        println!(
            "usage: nextest-timeout-config.rs --resolve SOURCE MULTIPLIER OUTPUT INVENTORY CONTEXT MAP CALIBRATION -- NEXTEST_ARGS...\n\nGenerate Nextest config OUTPUT from canonical TOML SOURCE and the wall MULTIPLIER. INVENTORY is typed Nextest list JSON; CONTEXT is verified budget-context JSON (or null); MAP is a new absolute output path; CALIBRATION is the optional reviewed JSON table. NEXTEST_ARGS are the actual counted-run arguments, including concurrency and retries. HERMIT_NEXTEST_CPU_WRAPPER_BIN must name the prepared wrapper; HERMIT_TEST_CPU_TIMEOUT_MULTIPLIER defaults to 1.\n\nAbsent/stale regular calibration retains defaults with prepared selected measured floors. Prepared post-inventory selection admits only the exact Detcore allocator ({DETCORE_ALLOCATOR_CPU_SECONDS}s), standalone allocator ({STANDALONE_ALLOCATOR_CPU_SECONDS}s), rendered-procfs ({RENDERED_PROCFS_CPU_SECONDS}s), CPU-profile v3 host loader ({CPU_PROFILE_V3_LOADER_CPU_SECONDS}s), rr thread stress ({RR_THREAD_STRESS_CPU_SECONDS}s), the four external-signal poll-deadline tests ({ESI_POLL_DEADLINE_CPU_SECONDS}s), lit chaos verify ({LIT_CHAOS_VERIFY_CPU_SECONDS}s), DBT virtual kernel files ({DBT_VIRTUAL_KERNEL_FILES_CPU_SECONDS}s), CPU-profile v3 guest ({CPU_PROFILE_V3_GUEST_CPU_SECONDS}s), parity post-pass ({PARITY_POST_PASS_NO_GUEST_CPU_SECONDS}s), epoll_pwait2 strict ({EPOLL_PWAIT2_STRICT_CPU_SECONDS}s), epoll_pwait temporary mask ({EPOLL_PWAIT_MASK_CPU_SECONDS}s), lone-slice-end backstop ({LONE_BACKSTOP_CPU_SECONDS}s), ptrace signal permits ({SIGNAL_PERMITS_CPU_SECONDS}s), full descriptor-table IO ({FULL_TABLE_IO_CPU_SECONDS}s), schedule-replay clock ({SCHEDULE_REPLAY_CLOCK_CPU_SECONDS}s), chaos offset split ({CHAOS_OFFSET_SPLIT_CPU_SECONDS}s), chaos offset verify ({CHAOS_OFFSET_VERIFY_CPU_SECONDS}s), schedule-replay long slices ({SCHEDULE_REPLAY_LONG_SLICES_CPU_SECONDS}s), chaos change points ({CHAOS_CHANGE_POINTS_CPU_SECONDS}s), posix timer signal rows ({POSIX_TIMER_SIGNAL_ROWS_CPU_SECONDS}s), trace replay split ({TRACE_REPLAY_SPLIT_CPU_SECONDS}s), chaos replay shell ({CHAOS_REPLAY_SHELL_CPU_SECONDS}s), rr vdso time ({RR_VDSO_TIME_CPU_SECONDS}s), rr vdso gettimeofday ({RR_VDSO_GETTIMEOFDAY_CPU_SECONDS}s), rr vdso clock_gettime ({RR_VDSO_CLOCK_GETTIME_CPU_SECONDS}s), shipped export ({SHIPPED_EXPORT_CPU_SECONDS}s), post-crash recovered lineage ({POST_CRASH_RECOVERED_LINEAGE_CPU_SECONDS}s), KVM temporary-mask wait ({KVM_TMPMASK_CPU_SECONDS}s), KVM cross-process kill ({KVM_XPROC_KILL_CPU_SECONDS}s at the 60-second owner maximum), KVM cross-process pidfd ({KVM_XPROC_PIDFD_CPU_SECONDS}s), KVM cross-process sigqueue ({KVM_XPROC_SIGQUEUE_CPU_SECONDS}s), KVM kernel-sent signal ({KVM_KERNEL_SENT_CPU_SECONDS}s), KVM sibling exit ({KVM_SIBLING_EXIT_CPU_SECONDS}s), and all 15 measured stacks identities (22 to 55 seconds) base CPU allowances, each scaled once; tests outside those exact identities keep the 22-second base. The PMU integration node alone gives replays_take_recorded_lone_slice_ends_the_same_way 40 CPU seconds and 320 wall seconds; The PMU CLI node (scope pmu-cli-cases) gives the schedule-offset case a 13-second base allowance, which that node's CPU multiplier of 4 scales to an actual 52 CPU seconds; other unscoped invocations keep their prior bounds. Every one of those 52 measured allowances gets a separate base wall backstop of eight times its base CPU cap, scaled once by the wall multiplier. This is a host-load policy, not measured wall headroom; other wall bounds and cleanup2 are unchanged. See ci/liteinst-fixture-cpu-budgets.md for the complete fixture decisions and censored-observation limits. Unknown context/profile/concurrency produces no regular map or aggregate certification. Malformed input refuses. No test or preparation command is run."
        );
        return Ok(());
    }
    if args.len() < 8 || args[7] != "--" {
        return Err("usage: --resolve SOURCE MULTIPLIER OUTPUT INVENTORY CONTEXT MAP CALIBRATION -- NEXTEST_ARGS...".into());
    }
    let source = fs::read_to_string(&args[0]).map_err(|e| e.to_string())?;
    let wall_multiplier = args[1]
        .to_str()
        .ok_or("wall multiplier is not UTF-8")?
        .parse::<f64>()
        .map_err(|e| e.to_string())?;
    let cpu_multiplier =
        timeouts::timeout_multiplier_from_env(timeouts::TEST_CPU_TIMEOUT_MULTIPLIER_ENV)?;
    let wrapper = cpu_wrapper_from_env().ok_or("budget resolution requires the CPU wrapper")?;
    let selected_allowances = prepared_selected_cpu_allowances(
        env::var("HERMIT_PREPARED_NEXTEST_REQUIRED").as_deref() == Ok("1"),
        pmu_integration_budget_scope(
            env::var_os(PMU_INTEGRATION_BUDGET_ENV).as_deref(),
            env::var_os("HERMIT_TEST_BACKEND").as_deref(),
        ),
        pmu_cli_budget_scope(
            env::var_os(PMU_INTEGRATION_BUDGET_ENV).as_deref(),
            env::var_os("HERMIT_TEST_BACKEND").as_deref(),
        ),
        || fs::read(&args[3]).map_err(|error| error.to_string()),
    )?;
    let context: Option<BudgetContext> =
        serde_json::from_slice(&fs::read(&args[4]).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let runtime = args[8..]
        .iter()
        .map(|arg| {
            arg.clone()
                .into_string()
                .map_err(|_| "non-UTF-8 Nextest argument".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let settings = runtime_settings(&runtime);
    let regular = context.is_some()
        && settings.is_some()
        && regular_config_compatible(&source.parse::<DocumentMut>().map_err(|e| e.to_string())?);
    // The regular map owns every wrapper and wall limit: earlier exact rules
    // must not bypass or shadow it. Legacy callers retain their reviewed rendering.
    let rendered = scaled_config_with_allowances_and_fail_fast(
        &source,
        wall_multiplier,
        Some((&wrapper, cpu_multiplier)),
        if regular { &[] } else { &selected_allowances },
        fail_fast_from_env()?,
    )?;
    let mut document = rendered.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    if !regular {
        if !selected_allowances.is_empty() {
            for allowance in &selected_allowances {
                let wall = match allowance.wall_seconds {
                    Some(base) => format!(
                        "wall backstop base {base}s effective {}s (wall multiplier {wall_multiplier}); cleanup 2s",
                        timeouts::scale_timeout_seconds(base, wall_multiplier, "wall multiplier")?
                    ),
                    None => format!(
                        "existing wall bounds unchanged except wall multiplier {wall_multiplier}"
                    ),
                };
                eprintln!(
                    "nextest budgets: prepared exact {} test {} CPU base {}s \
                     (CPU multiplier {cpu_multiplier}); ordinary CPU base {}s; \
                     {wall}; regular population/concurrency not certified",
                    allowance.binary,
                    allowance.test,
                    allowance.cpu_seconds,
                    timeouts::DEFAULT_TEST_CPU_TIMEOUT_SECONDS,
                );
            }
        } else {
            eprintln!(
                "nextest budgets: legacy bounds; regular population/concurrency not certified"
            );
        }
        return fs::write(&args[2], rendered).map_err(|e| e.to_string());
    }
    let (threads, explicit_retries) = settings.unwrap();
    // The counted runner states no `--retries` of its own: the attempts it
    // will make come from the canonical configuration, and the population
    // budget must count them. An explicit invocation value (the fixture's
    // `--retries 0` included) always wins.
    let retries = match explicit_retries {
        Some(retries) => retries,
        None => configured_retries(
            &source.parse::<DocumentMut>().map_err(|e| e.to_string())?,
            &runtime,
        )
        .ok_or("configured nextest retries are missing or invalid")?,
    };
    let calibration = match fs::read(&args[6]) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let mut resolved = resolve_budgets(
        &fs::read(&args[3]).map_err(|e| e.to_string())?,
        context.unwrap(),
        calibration.as_deref(),
        threads,
        retries,
        BudgetMultipliers {
            cpu: cpu_multiplier,
            wall: wall_multiplier,
        },
        &selected_allowances,
    )?;
    resolved.calibration_sha256 = calibration
        .as_ref()
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)));
    let bytes = serde_json::to_vec_pretty(&resolved).map_err(|e| e.to_string())?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = Path::new(&args[5]);
    if !path.is_absolute() {
        return Err("resolved budget path must be absolute".into());
    }
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut output, &bytes).map_err(|e| e.to_string())?;
    output.sync_all().map_err(|e| e.to_string())?;
    let argv = document["scripts"]["wrapper"][CPU_WRAPPER_NAME]["command"]
        .as_inline_table_mut()
        .and_then(|command| command.get_mut("command-line"))
        .and_then(Value::as_array_mut)
        .ok_or("generated wrapper command is missing")?;
    let separator = argv.len() - 1;
    for (offset, value) in [
        "--budget-map",
        path.to_str().ok_or("non-UTF-8 budget path")?,
        "--budget-sha256",
        &digest,
    ]
    .iter()
    .enumerate()
    {
        argv.insert(separator + offset, *value);
    }
    let overrides = &mut document["profile"]["default"]["overrides"];
    if overrides.is_none() {
        *overrides = Item::ArrayOfTables(ArrayOfTables::new());
    }
    let overrides = overrides
        .as_array_of_tables_mut()
        .ok_or("invalid default overrides")?;
    for entry in &resolved.entries {
        let mut override_entry = Table::new();
        override_entry["filter"] = value(exact_filter(&entry.identity));
        let mut timeout = InlineTable::new();
        timeout.insert("period", Value::from(format!("{}s", entry.wall_seconds)));
        timeout.insert("terminate-after", Value::from(1_i64));
        timeout.insert("grace-period", Value::from("2s"));
        override_entry["slow-timeout"] = value(timeout);
        overrides.push(override_entry);
    }
    if let Some(population) = &resolved.population {
        eprintln!(
            "nextest budgets: {}; {} selected, {} attempts, J={}, nominal {} CPU-s/{} wall-s; setup/reporting/cleanup failure separate; regular 7200/900 headroom {}",
            resolved.applicability,
            population.selected,
            population.attempts,
            population.test_threads,
            population.cpu_seconds,
            population.nominal_wall_seconds,
            if population.cpu_seconds < 7200 && population.nominal_wall_seconds < 900 {
                "available, overhead not certified"
            } else {
                "NOT certified"
            }
        );
    }
    fs::write(&args[2], document.to_string()).map_err(|e| e.to_string())
}

fn run() -> Result<(), String> {
    let mut args = env::args_os();
    let _program = args.next();
    let source = args.next().ok_or_else(|| usage().to_string())?;
    if source == "--resolve" {
        return resolve_config(args.collect());
    }
    let multiplier = args
        .next()
        .ok_or_else(|| usage().to_string())?
        .into_string()
        .map_err(|_| "MULTIPLIER must be UTF-8".to_string())?
        .parse::<f64>()
        .map_err(|error| format!("invalid wall multiplier: {error}"))?;
    let output = args.next().ok_or_else(|| usage().to_string())?;
    if args.next().is_some() {
        return Err(usage().into());
    }
    let source_text = fs::read_to_string(Path::new(&source))
        .map_err(|error| format!("cannot read {}: {error}", Path::new(&source).display()))?;
    let cpu_wrapper = cpu_wrapper_from_env();
    let cpu_multiplier = if cpu_wrapper.is_some() {
        timeouts::timeout_multiplier_from_env(timeouts::TEST_CPU_TIMEOUT_MULTIPLIER_ENV)?
    } else {
        1.0
    };
    let rendered = scaled_config_with_allowances_and_fail_fast(
        &source_text,
        multiplier,
        cpu_wrapper.as_deref().map(|path| (path, cpu_multiplier)),
        &[],
        fail_fast_from_env()?,
    )?;
    fs::write(Path::new(&output), rendered)
        .map_err(|error| format!("cannot write {}: {error}", Path::new(&output).display()))
}

fn main() -> ExitCode {
    rust_script_prelude::init();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nextest-timeout-config: {error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detcore_allocator_identity() -> nextest_cpu::AttemptIdentity {
        MEASURED_CPU_ALLOWANCES[0].identity()
    }

    fn scaled_config_with_allocator(
        source: &str,
        multiplier: f64,
        cpu_wrapper: Option<(&Path, f64)>,
        selected: bool,
    ) -> Result<String, String> {
        scaled_config_with_allowances(
            source,
            multiplier,
            cpu_wrapper,
            if selected {
                &MEASURED_CPU_ALLOWANCES[..1]
            } else {
                &[]
            },
        )
    }

    #[test]
    fn calibration_requires_the_same_actual_execution_cohort_not_the_same_launch() {
        let (inventory, context, mut table) = budget_fixture();
        let resolve = |current: BudgetContext, table: &BudgetCalibration| {
            resolve_budgets(
                &inventory,
                current,
                Some(&serde_json::to_vec(table).unwrap()),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0,
                },
                &[],
            )
            .unwrap()
        };
        table.context.launch_proof = None;
        assert_eq!(resolve(context.clone(), &table).applicability, "applicable");
        let mut other_launch = context.clone();
        other_launch.launch_proof.as_mut().unwrap().path = "/other-launch/proof.json".into();
        other_launch.launch_proof.as_mut().unwrap().sha256 = "e".repeat(64);
        assert_eq!(resolve(other_launch, &table).applicability, "applicable");

        let mut opponents = Vec::new();
        let mut changed = context.clone();
        changed.execution_cohort.as_mut().unwrap().domain =
            nextest_cpu::ExecutionDomain::PinnedRoot {
                image: format!("localhost/image@sha256:{}", "a".repeat(64)),
                image_id: "b".repeat(64),
            };
        opponents.push(changed.clone());
        let mut pinned_table = table.clone();
        pinned_table.context = changed.clone();
        if let nextest_cpu::ExecutionDomain::PinnedRoot { image, .. } =
            &mut changed.execution_cohort.as_mut().unwrap().domain
        {
            *image = format!("localhost/image@sha256:{}", "c".repeat(64));
        }
        assert_ne!(resolve(changed, &pinned_table).applicability, "applicable");
        assert_ne!(
            resolve(context.clone(), &pinned_table).applicability,
            "applicable"
        );
        let mut changed_config = pinned_table.context.clone();
        if let nextest_cpu::ExecutionDomain::PinnedRoot { image_id, .. } =
            &mut changed_config.execution_cohort.as_mut().unwrap().domain
        {
            *image_id = "d".repeat(64);
        }
        assert_ne!(
            resolve(changed_config, &pinned_table).applicability,
            "applicable"
        );
        let mut same_ratio = context.clone();
        let quota = &mut same_ratio
            .execution_cohort
            .as_mut()
            .unwrap()
            .resources
            .cpu_limits[0];
        quota.quota_usec *= 2;
        quota.period_usec *= 2;
        opponents.push(same_ratio);
        for field in 0..6 {
            let mut changed = context.clone();
            let resources = &mut changed.execution_cohort.as_mut().unwrap().resources;
            match field {
                0 => resources.cpu_limits[0].quota_usec -= 1,
                1 => resources.cpu_limits[0].period_usec += 1,
                2 => {
                    resources.affinity.pop();
                }
                3 => {
                    resources.cpuset.pop();
                }
                4 => resources.memory_bytes = nextest_cpu::ResourceLimit::Max(4 << 30),
                _ => resources.swap_bytes = nextest_cpu::ResourceLimit::Unlimited,
            }
            opponents.push(changed);
        }
        for changed in opponents {
            let result = resolve(changed, &table);
            assert_ne!(result.applicability, "applicable");
            assert!(
                result
                    .entries
                    .iter()
                    .all(|row| row.cpu_seconds == 22 && row.wall_seconds == 180)
            );
        }
        let mut legacy = context.clone();
        legacy.execution_cohort = None;
        legacy.launch_proof = None;
        let mut legacy_table = table.clone();
        legacy_table.context = legacy.clone();
        assert_ne!(resolve(legacy, &legacy_table).applicability, "applicable");
        let mut malformed = context;
        malformed.execution_cohort.as_mut().unwrap().schema = 99;
        assert!(
            resolve_budgets(
                &inventory,
                malformed,
                Some(&serde_json::to_vec(&table).unwrap()),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0
                },
                &[],
            )
            .is_err()
        );
    }

    fn budget_fixture() -> (Vec<u8>, BudgetContext, BudgetCalibration) {
        let inventory = serde_json::json!({"rust-suites": {
            "fixture": {"package-name":"fixture", "binary-id":"fixture", "binary-name":"fixture", "kind":"lib", "binary-path":"/fixture/lib", "testcases": {
                "same name,(special)": {"ignored":false,"filter-match":{"status":"matches"}},
                "unresolved": {"ignored":false,"filter-match":{"status":"matches"}},
                "ignored": {"ignored":true,"filter-match":{"status":"matches"}},
                "filtered": {"ignored":false,"filter-match":{"status":"mismatch"}}
            }},
            "fixture::bin/other": {"package-name":"fixture", "binary-id":"fixture::bin/other", "binary-name":"other", "kind":"bin", "binary-path":"/fixture/bin", "testcases": {
                "same name,(special)": {"ignored":false,"filter-match":{"status":"matches"}}
            }}
        }});
        let context = BudgetContext {
            source_sha256: "a".repeat(64),
            source_clean: true,
            build_sha256: "b".repeat(64),
            machine: "fixture CPU".into(),
            available_cpus: 8,
            execution_cohort: Some(nextest_cpu::ExecutionCohort {
                schema: 1,
                domain: nextest_cpu::ExecutionDomain::Host,
                resources: nextest_cpu::ResourceEnvelope {
                    cpu_limits: vec![nextest_cpu::CpuQuota {
                        quota_usec: 800_000,
                        period_usec: 100_000,
                    }],
                    affinity: (0..8).collect(),
                    cpuset: (0..8).collect(),
                    memory_bytes: nextest_cpu::ResourceLimit::Max(8 << 30),
                    swap_bytes: nextest_cpu::ResourceLimit::Max(0),
                },
            }),
            launch_proof: Some(nextest_cpu::LaunchProofRef {
                path: "/fixture/launch.json".into(),
                bytes: 100,
                sha256: "d".repeat(64),
            }),
        };
        let calibration = BudgetCalibration {
            schema: 1,
            context: context.clone(),
            test_threads: 8,
            evidence_sha256: vec!["c".repeat(64)],
            rows: vec![nextest_cpu::CalibrationRow {
                identity: nextest_cpu::AttemptIdentity {
                    package: "fixture".into(),
                    binary: "fixture".into(),
                    test: "same name,(special)".into(),
                    attempt: 1,
                },
                samples: 3,
                p90_cpu_usec: 500_000,
                p90_wall_millis: 200,
                historical_cpu_usec: 600_000,
                historical_wall_millis: 300,
            }],
        };
        (
            serde_json::to_vec(&inventory).unwrap(),
            context,
            calibration,
        )
    }

    fn trace_split_allowance() -> MeasuredCpuAllowance {
        *MEASURED_CPU_ALLOWANCES
            .iter()
            .find(|allowance| allowance.test == "trace_replay_split_just_spin")
            .expect("the reviewed trace-replay allowance")
    }

    /// Exercise the real resolver without changing this test process's environment.
    /// The exact-test child receives all inputs through a private fixture directory.
    fn regular_resolution_fixture(
        test_name: &str,
        calibration_mode: &str,
    ) -> (ResolvedBudgets, DocumentMut) {
        const FIXTURE_ENV: &str = "HERMIT_TEST_REGULAR_BUDGET_FIXTURE";
        let read_outputs = |root: &Path| {
            let map = fs::read(root.join("map.json")).unwrap();
            let digest = format!("{:x}", Sha256::digest(&map));
            (
                ResolvedBudgets::read_bound(&root.join("map.json"), &digest).unwrap(),
                fs::read_to_string(root.join("output.toml"))
                    .unwrap()
                    .parse::<DocumentMut>()
                    .unwrap(),
            )
        };
        if let Some(root) = env::var_os(FIXTURE_ENV) {
            let root = std::path::PathBuf::from(root);
            resolve_config(vec![
                root.join("source.toml").into_os_string(),
                "1".into(),
                root.join("output.toml").into_os_string(),
                root.join("inventory.json").into_os_string(),
                root.join("context.json").into_os_string(),
                root.join("map.json").into_os_string(),
                root.join("calibration.json").into_os_string(),
                "--".into(),
                "-j8".into(),
                "--retries=0".into(),
            ])
            .unwrap();
            return read_outputs(&root);
        }
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Fixture(env::temp_dir().join(format!(
            "hermit-regular-budgets-{}-{test_name}",
            std::process::id()
        )));
        fs::create_dir(&root.0).unwrap();
        let measured = trace_split_allowance().identity();
        let mut ordinary = measured.clone();
        ordinary.test = "ordinary_unmeasured_test".into();
        let mut other_binary = measured.clone();
        other_binary.binary = "hermit-verify::other_binary".into();
        let inventory = measured_inventory(&[measured.clone(), ordinary, other_binary]);
        let (_, context, mut calibration) = budget_fixture();
        calibration.rows[0].identity = measured;
        match calibration_mode {
            "absent" => {}
            "stale" => {
                calibration.context.source_sha256 = "f".repeat(64);
                fs::write(
                    root.0.join("calibration.json"),
                    serde_json::to_vec(&calibration).unwrap(),
                )
                .unwrap();
            }
            "low" => fs::write(
                root.0.join("calibration.json"),
                serde_json::to_vec(&calibration).unwrap(),
            )
            .unwrap(),
            _ => panic!("unknown calibration fixture {calibration_mode}"),
        }
        fs::write(
            root.0.join("source.toml"),
            include_str!("../.config/nextest.toml"),
        )
        .unwrap();
        fs::write(
            root.0.join("inventory.json"),
            serde_json::to_vec(&inventory).unwrap(),
        )
        .unwrap();
        fs::write(
            root.0.join("context.json"),
            serde_json::to_vec(&context).unwrap(),
        )
        .unwrap();
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("tests::{test_name}"), "--nocapture"])
            .env(FIXTURE_ENV, &root.0)
            .env(CPU_WRAPPER_BIN_ENV, "/fixture/cpu-wrapper")
            .env("HERMIT_PREPARED_NEXTEST_REQUIRED", "1")
            .env(timeouts::TEST_CPU_TIMEOUT_MULTIPLIER_ENV, "1")
            .env(FAIL_FAST_ENV, "1")
            .env_remove("NEXTEST_PROFILE")
            .env_remove("NEXTEST_TEST_THREADS")
            .env_remove("NEXTEST_RETRIES")
            .env_remove(PMU_INTEGRATION_BUDGET_ENV)
            .env_remove("HERMIT_TEST_BACKEND")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "resolver child failed: {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        read_outputs(&root.0)
    }

    fn assert_regular_measured_budget(map: &ResolvedBudgets, document: &DocumentMut) {
        let allowance = trace_split_allowance();
        assert_eq!(
            (allowance.cpu_seconds, allowance.wall_seconds),
            (28, Some(224))
        );
        let identity = allowance.identity();
        let entry = map
            .entries
            .iter()
            .find(|row| row.identity == identity)
            .unwrap();
        assert_eq!((entry.cpu_seconds, entry.wall_seconds), (28, 224));
        assert_eq!(map.cpu_budget_usec(&identity).unwrap(), 28_000_000);
        // Every regular attempt must use the authenticated map, not an earlier
        // exact wrapper which bypasses it or a later duplicate wall override.
        let scripts = document["profile"]["default"]["scripts"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts.get(0).unwrap()["filter"].as_str(), Some("all()"));
        assert_eq!(
            scripts.get(0).unwrap()["run-wrapper"].as_str(),
            Some(CPU_WRAPPER_NAME)
        );
        let argv = wrapper_argv(document, CPU_WRAPPER_NAME);
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--budget-map" && pair[1].ends_with("/map.json"))
        );
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec_pretty(map).unwrap())
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--budget-sha256" && pair[1] == digest)
        );
        let filter = exact_filter(&identity);
        let walls = document["profile"]["default"]["overrides"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .filter(|row| {
                row.contains_key("slow-timeout") && row["filter"].as_str() == Some(&filter)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            walls.len(),
            1,
            "Nextest must not choose an earlier competing wall bound"
        );
        assert_eq!(walls[0]["slow-timeout"]["period"].as_str(), Some("224s"));
    }

    #[test]
    fn regular_map_preserves_selected_measured_budgets() {
        let (map, document) =
            regular_resolution_fixture("regular_map_preserves_selected_measured_budgets", "absent");
        assert_regular_measured_budget(&map, &document);
    }

    #[test]
    fn stale_regular_calibration_preserves_selected_measured_budgets() {
        let (map, document) = regular_resolution_fixture(
            "stale_regular_calibration_preserves_selected_measured_budgets",
            "stale",
        );
        assert!(map.applicability.starts_with("stale"));
        assert_regular_measured_budget(&map, &document);
    }

    #[test]
    fn regular_calibration_cannot_lower_measured_budgets() {
        let (map, document) =
            regular_resolution_fixture("regular_calibration_cannot_lower_measured_budgets", "low");
        assert_eq!(map.applicability, "applicable");
        assert_regular_measured_budget(&map, &document);
    }

    #[test]
    fn regular_map_keeps_unmeasured_defaults() {
        let (map, _) =
            regular_resolution_fixture("regular_map_keeps_unmeasured_defaults", "absent");
        let measured = trace_split_allowance().identity();
        let ordinary = map
            .entries
            .iter()
            .filter(|row| row.identity != measured)
            .collect::<Vec<_>>();
        assert_eq!(ordinary.len(), 2);
        assert!(
            ordinary
                .iter()
                .all(|row| (row.cpu_seconds, row.wall_seconds) == (22, 180))
        );
    }

    #[test]
    fn regular_calibration_respects_a_measured_wall_below_the_default() {
        let (inventory, context, calibration) = budget_fixture();
        let allowance = MeasuredCpuAllowance {
            wrapper_name: "fixture-measured",
            package: "fixture",
            binary: "fixture",
            test: "same name,(special)",
            cpu_seconds: 22,
            wall_seconds: Some(176),
        };
        assert_eq!(allowance.identity(), calibration.rows[0].identity);
        let initial = resolve_budgets(
            &inventory,
            context.clone(),
            None,
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[allowance],
        )
        .unwrap();
        let entry = initial
            .entries
            .iter()
            .find(|row| row.identity == allowance.identity())
            .unwrap();
        assert_eq!((entry.cpu_seconds, entry.wall_seconds), (22, 180));
        let calibrated = resolve_budgets(
            &inventory,
            context,
            Some(&serde_json::to_vec(&calibration).unwrap()),
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[allowance],
        )
        .unwrap();
        let entry = calibrated
            .entries
            .iter()
            .find(|row| row.identity == allowance.identity())
            .unwrap();
        assert_eq!((entry.cpu_seconds, entry.wall_seconds), (22, 176));
    }

    #[test]
    fn exact_identity_calibration_retains_unknowns_and_historical_floor() {
        let (inventory, context, mut calibration) = budget_fixture();
        let resolved = resolve_budgets(
            &inventory,
            context.clone(),
            Some(&serde_json::to_vec(&calibration).unwrap()),
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[],
        )
        .unwrap();
        assert_eq!(resolved.entries.len(), 3);
        let row = resolved
            .entries
            .iter()
            .find(|row| row.identity == calibration.rows[0].identity)
            .unwrap();
        assert_eq!((row.cpu_seconds, row.wall_seconds), (1, 4));
        assert_eq!(
            resolved
                .entries
                .iter()
                .filter(|row| row.cpu_seconds == 22 && row.wall_seconds == 180)
                .count(),
            2
        );
        // 69.084 s historical wall: the formula's 3x branch gives 208 s,
        // above the 180 s default, so it stays unresolved (formula exceeds).
        calibration.rows[0].historical_wall_millis = 69_084;
        let unresolved = resolve_budgets(
            &inventory,
            context,
            Some(&serde_json::to_vec(&calibration).unwrap()),
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[],
        )
        .unwrap();
        assert!(
            unresolved
                .entries
                .iter()
                .all(|row| row.cpu_seconds == 22 && row.wall_seconds == 180)
        );
        assert!(
            unresolved
                .entries
                .iter()
                .any(|row| row.reason.contains("formula exceeds"))
        );
    }

    #[test]
    fn stale_or_absent_calibration_bootstraps_all_selected_defaults() {
        let (inventory, context, calibration) = budget_fixture();
        let bytes = serde_json::to_vec(&calibration).unwrap();
        let mut stale = context.clone();
        stale.source_sha256 = "d".repeat(64);
        let mut dirty = context.clone();
        dirty.source_clean = false;
        let mut other_build = context.clone();
        other_build.build_sha256 = "e".repeat(64);
        let mut other_cpu = context.clone();
        other_cpu.available_cpus = 2;
        for changed in [stale, dirty, other_build, other_cpu] {
            let result = resolve_budgets(
                &inventory,
                changed,
                Some(&bytes),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0,
                },
                &[],
            )
            .unwrap();
            assert_eq!(result.entries.len(), 3);
            assert!(
                result
                    .entries
                    .iter()
                    .all(|row| row.cpu_seconds == 22 && row.wall_seconds == 180)
            );
            assert!(result.applicability.starts_with("stale"));
        }
        let absent = resolve_budgets(
            &inventory,
            context,
            None,
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[],
        )
        .unwrap();
        assert_eq!(absent.entries.len(), 3);
        assert!(absent.applicability.starts_with("absent"));
    }

    #[test]
    fn refuses_ambiguous_inputs_and_post_scaling_collision() {
        let (inventory, context, mut calibration) = budget_fixture();
        let bytes = serde_json::to_vec(&calibration).unwrap();
        assert!(
            resolve_budgets(
                &inventory,
                context.clone(),
                Some(&bytes),
                8,
                0,
                BudgetMultipliers {
                    cpu: 2.0,
                    wall: 1.0
                },
                &[],
            )
            .unwrap_err()
            .contains("cleanup")
        );
        let scaled = resolve_budgets(
            &inventory,
            context.clone(),
            Some(&bytes),
            8,
            0,
            BudgetMultipliers {
                cpu: 2.0,
                wall: 2.0,
            },
            &[],
        )
        .unwrap();
        assert!(
            scaled
                .entries
                .iter()
                .any(|row| row.cpu_seconds == 2 && row.wall_seconds == 8)
        );
        calibration.rows.push(calibration.rows[0].clone());
        assert!(
            resolve_budgets(
                &inventory,
                context.clone(),
                Some(&serde_json::to_vec(&calibration).unwrap()),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0
                },
                &[],
            )
            .is_err()
        );
        calibration.rows.pop();
        calibration.rows[0].samples = 1;
        assert!(
            resolve_budgets(
                &inventory,
                context.clone(),
                Some(&serde_json::to_vec(&calibration).unwrap()),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0
                },
                &[],
            )
            .is_err()
        );
        assert!(
            resolve_budgets(
                &inventory,
                context,
                Some(b"{}"),
                8,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0
                },
                &[],
            )
            .is_err()
        );
    }

    #[test]
    fn population_accounts_for_all_cases_width_retries_and_overflow() {
        let (inventory, context, _) = budget_fixture();
        let result = resolve_budgets(
            &inventory,
            context,
            None,
            8,
            0,
            BudgetMultipliers {
                cpu: 1.0,
                wall: 1.0,
            },
            &[],
        )
        .unwrap();
        let eight = nextest_cpu::population_budget(&result.entries, 8, 0).unwrap();
        let one = nextest_cpu::population_budget(&result.entries, 1, 0).unwrap();
        assert_eq!(
            (
                one.selected,
                one.attempts,
                one.cpu_seconds,
                one.nominal_wall_seconds
            ),
            (3, 3, 66, 546)
        );
        assert!(eight.nominal_wall_seconds < one.nominal_wall_seconds);
        let retried = nextest_cpu::population_budget(&result.entries[..1], 8, 1).unwrap();
        assert_eq!(
            (
                retried.attempts,
                retried.cpu_seconds,
                retried.nominal_wall_seconds
            ),
            (2, 44, 364)
        );
        assert!(nextest_cpu::population_budget(&result.entries, 0, 0).is_err());
        assert!(nextest_cpu::population_budget(&result.entries, 8, u64::MAX).is_err());
        let population = vec![result.entries[0].clone(); 601];
        let full = nextest_cpu::population_budget(&population, 8, 0).unwrap();
        assert_eq!((full.selected, full.cpu_seconds), (601, 13_222));
        assert!(full.nominal_wall_seconds > 900);
    }

    #[test]
    fn exact_filters_escape_delimiters_without_widening_matches() {
        let (_, _, calibration) = budget_fixture();
        assert_eq!(
            exact_filter(&calibration.rows[0].identity),
            "package(=fixture) & binary_id(=fixture) & test(=same\\u{20}name\\u{2c}\\u{28}special\\u{29})"
        );
        let canonical = include_str!("../.config/nextest.toml")
            .parse::<DocumentMut>()
            .unwrap();
        assert!(regular_config_compatible(&canonical));
        let mut changed = canonical.clone();
        let mut rule = Table::new();
        rule["filter"] = value("all()");
        rule["test-group"] = value("serial");
        changed["profile"]["default"]["overrides"]
            .as_array_of_tables_mut()
            .unwrap()
            .push(rule);
        assert!(!regular_config_compatible(&changed));
        let changed_default = include_str!("../.config/nextest.toml")
            .replace("period = \"180s\"", "period = \"181s\"");
        assert!(!regular_config_compatible(
            &changed_default.parse::<DocumentMut>().unwrap()
        ));
        let widened_gdb_group = include_str!("../.config/nextest.toml").replace(
            "binary(=cli) & (test(=record_classifies",
            "binary(=cli) | (test(=record_classifies",
        );
        assert_ne!(widened_gdb_group, include_str!("../.config/nextest.toml"));
        assert!(!regular_config_compatible(
            &widened_gdb_group.parse::<DocumentMut>().unwrap()
        ));
        let swapped_groups = include_str!("../.config/nextest.toml").replace(
            "test-group = \"cli-gdbserver-port\"",
            "test-group = \"serial\"",
        );
        assert_ne!(swapped_groups, include_str!("../.config/nextest.toml"));
        assert!(!regular_config_compatible(
            &swapped_groups.parse::<DocumentMut>().unwrap()
        ));
        assert_eq!(
            runtime_settings(&["-j8".into(), "--retries=2".into()]),
            Some((8, Some(2)))
        );
        assert_eq!(runtime_settings(&["-j8".into()]), Some((8, None)));
        assert!(runtime_settings(&["-j0".into()]).is_none());
        assert!(runtime_settings(&["-j8".into(), "--profile=other".into()]).is_none());
        // The canonical configuration carries exactly the certified retry
        // count for both validate profiles; any other value (or none) is
        // not certified, and budget resolution reads the configured count.
        assert_eq!(configured_retries(&canonical, &["-j8".into()]), Some(2));
        assert_eq!(
            configured_retries(&canonical, &["--profile=ci".into(), "-j8".into()]),
            Some(2)
        );
        let wrong_retries =
            include_str!("../.config/nextest.toml").replace("retries = 2", "retries = 1");
        assert_ne!(wrong_retries, include_str!("../.config/nextest.toml"));
        assert!(!regular_config_compatible(
            &wrong_retries.parse::<DocumentMut>().unwrap()
        ));
        let no_retries = include_str!("../.config/nextest.toml").replace("retries = 2\n", "");
        assert_ne!(no_retries, include_str!("../.config/nextest.toml"));
        assert!(!regular_config_compatible(
            &no_retries.parse::<DocumentMut>().unwrap()
        ));
    }

    #[test]
    fn scales_every_profile_and_override_with_ceil_rounding() {
        let source = concat!(
            "# retained comment\n",
            "[profile.default]\n",
            "slow-timeout = { period = \"57s\", terminate-after = 1, grace-period = \"2s\" }\n",
            "unrelated = \"kept\"\n",
            "[profile.ci]\n",
            "slow-timeout = { period = \"10s\", terminate-after = 2 }\n",
            "[[profile.ci.overrides]]\n",
            "filter = \"test(example)\"\n",
            "slow-timeout = { period = \"3s\", terminate-after = 1 }\n",
        );
        let rendered = scaled_config(source, 1.25, None).unwrap();
        assert!(rendered.contains("# retained comment"));
        assert!(rendered.contains("unrelated = \"kept\""));
        assert!(rendered.contains("filter = \"test(example)\""));
        assert!(rendered.contains("period = \"72s\""));
        assert!(rendered.contains("period = \"13s\""));
        assert!(rendered.contains("period = \"4s\""));
        assert_eq!(rendered.matches("slow-timeout").count(), 3);
    }

    #[test]
    fn refuses_malformed_or_missing_periods() {
        for period in ["0s", "1.5s", "5m", "-1s", "s"] {
            let source = format!(
                "[profile.default]\nslow-timeout = {{ period = {period:?}, terminate-after = 1 }}\n"
            );
            assert!(
                scaled_config(&source, 1.0, None).is_err(),
                "accepted {period}"
            );
        }
        assert!(
            scaled_config(
                "[profile.default]\nslow-timeout = { terminate-after = 1 }\n",
                1.0,
                None,
            )
            .unwrap_err()
            .contains("missing period")
        );
        assert!(
            scaled_config("[profile.default]\nfail-fast = false\n", 1.0, None)
                .unwrap_err()
                .contains("no slow-timeout.period")
        );
    }

    /// Early exit is the executor default (owner directive 2026-11-04):
    /// the rendered config stops the batch at the first failing test
    /// unless the run opted in to running everything.
    #[test]
    fn rendered_fail_fast_follows_the_requested_mode() {
        let source = concat!(
            "[profile.default]\n",
            "fail-fast = false\n",
            "slow-timeout = { period = \"57s\", terminate-after = 1 }\n",
        );
        for (fail_fast, expected) in [(true, true), (false, false)] {
            let rendered =
                scaled_config_with_allowances_and_fail_fast(source, 1.0, None, &[], fail_fast)
                    .unwrap();
            let document = rendered.parse::<DocumentMut>().unwrap();
            assert_eq!(
                document["profile"]["default"]["fail-fast"].as_bool(),
                Some(expected),
                "fail_fast={fail_fast} must render fail-fast = {expected}"
            );
        }
        // The plain entry point defaults to early exit.
        let rendered = scaled_config(source, 1.0, None).unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        assert_eq!(
            document["profile"]["default"]["fail-fast"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn refuses_nonpositive_or_nonfinite_multiplier() {
        let source =
            "[profile.default]\nslow-timeout = { period = \"57s\", terminate-after = 1 }\n";
        for multiplier in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(scaled_config(source, multiplier, None).is_err());
        }
    }

    #[test]
    fn adds_one_default_wrapper_inherited_by_ci_without_changing_wall_scaling() {
        let source = concat!(
            "nextest-version = \"0.9.151\"\n",
            "[profile.default]\n",
            "slow-timeout = { period = \"57s\", terminate-after = 1, grace-period = \"2s\" }\n",
            "[profile.ci]\n",
            "status-level = \"slow\"\n",
        );
        let rendered = scaled_config(source, 1.5, Some((Path::new("/tmp/wrapper"), 1.0))).unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        assert_eq!(run_wrapper_count(&document, "default").unwrap(), 1);
        assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
        assert_eq!(rendered.matches("run-wrapper").count(), 1);
        assert!(rendered.contains("period = \"86s\""));
        assert!(rendered.contains("wrapper-scripts"));
        assert!(rendered.contains("target-runner = \"within-wrapper\""));
    }

    #[test]
    fn refuses_a_second_default_or_ci_run_wrapper() {
        for profile in ["default", "ci"] {
            let source = format!(
                "[profile.default]\nslow-timeout = {{ period = \"57s\" }}\n[[profile.{profile}.scripts]]\nfilter = \"all()\"\nrun-wrapper = \"other\"\n"
            );
            let error =
                scaled_config(&source, 1.0, Some((Path::new("/tmp/wrapper"), 1.0))).unwrap_err();
            assert!(error.contains(&format!("profile.{profile} already defines")));
        }
    }

    #[test]
    fn wrapper_path_is_one_literal_argument() {
        let path = "/tmp/a path/it's-$(literal)-wrapper";
        let rendered = scaled_config(
            "[profile.default]\nslow-timeout = { period = \"57s\" }\n",
            1.0,
            Some((Path::new(path), 1.0)),
        )
        .unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        let argv = document["scripts"]["wrapper"][CPU_WRAPPER_NAME]["command"]["command-line"]
            .as_array()
            .unwrap();
        assert_eq!(argv.len(), 6);
        assert_eq!(argv.get(0).unwrap().as_str(), Some(path));
    }

    #[test]
    fn cpu_budget_is_scaled_independently_and_rounded_up() {
        let source = "[profile.default]\nslow-timeout = { period = \"57s\" }\n";
        for (cpu_multiplier, expected) in [(1.0, "22000000"), (1.25, "28000000"), (0.01, "1000000")]
        {
            let rendered = scaled_config(
                source,
                1.5,
                Some((Path::new("/tmp/wrapper"), cpu_multiplier)),
            )
            .unwrap();
            let document = rendered.parse::<DocumentMut>().unwrap();
            let argv = document["scripts"]["wrapper"][CPU_WRAPPER_NAME]["command"]["command-line"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                argv,
                [
                    "/tmp/wrapper",
                    "--cpu-timeout-usec",
                    expected,
                    "--termination-grace-ms",
                    "2000",
                    "--"
                ]
            );
            assert!(rendered.contains("period = \"86s\""));
        }
    }

    #[test]
    fn cpu_budget_refuses_invalid_overflow_and_wall_collision() {
        let source =
            "[profile.default]\nslow-timeout = { period = \"57s\", terminate-after = 1 }\n";
        for multiplier in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX, 1e12, 2.5] {
            assert!(
                scaled_config(source, 1.0, Some((Path::new("/tmp/wrapper"), multiplier))).is_err(),
                "accepted {multiplier}"
            );
        }
        let source = format!(
            "{source}[[profile.ci.overrides]]\nfilter = \"test(short)\"\nslow-timeout = {{ period = \"12s\", terminate-after = 2 }}\n"
        );
        assert!(
            scaled_config(&source, 1.0, Some((Path::new("/tmp/wrapper"), 1.0)))
                .unwrap_err()
                .contains("cleanup grace")
        );
        for raw in ["", "wat", "NaN", "inf", "0", "-1"] {
            assert!(timeouts::parse_timeout_multiplier(Some(raw), "CPU multiplier").is_err());
        }
    }

    #[test]
    fn respects_warning_counts_and_whole_timeout_inheritance() {
        let source = concat!(
            "[profile.default]\nslow-timeout = { period = \"12s\", terminate-after = 3 }\n",
            "[profile.ci]\nstatus-level = \"slow\"\n",
            "[[profile.ci.overrides]]\nfilter = \"test(short)\"\n",
            "slow-timeout = { period = \"1s\" }\n",
        );
        let rendered = scaled_config(source, 1.0, Some((Path::new("/tmp/wrapper"), 1.0))).unwrap();
        assert!(rendered.contains("period = \"12s\", terminate-after = 3"));
        assert!(rendered.contains("period = \"1s\""));
        for invalid in ["0", "-1", "1.5", "\"2\""] {
            let source = format!(
                "[profile.default]\nslow-timeout = {{ period = \"57s\", terminate-after = {invalid} }}\n"
            );
            assert!(scaled_config(&source, 1.0, Some((Path::new("/tmp/wrapper"), 1.0))).is_err());
        }
    }

    fn allocator_inventory(identity: &nextest_cpu::AttemptIdentity) -> serde_json::Value {
        serde_json::json!({"rust-suites": {
            (identity.binary.clone()): {
                "package-name": identity.package,
                "binary-id": identity.binary,
                "binary-name": "liteinst_allocator",
                "kind": "test",
                "binary-path": "/fixture/allocator-tests",
                "testcases": {
                    (identity.test.clone()): {"ignored":false,"filter-match":{"status":"matches"}}
                }
            }
        }})
    }

    fn wrapper_argv(document: &DocumentMut, name: &str) -> Vec<String> {
        document["scripts"]["wrapper"][name]["command"]["command-line"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect()
    }

    fn measured_inventory(identities: &[nextest_cpu::AttemptIdentity]) -> serde_json::Value {
        let mut inventory = serde_json::json!({"rust-suites": {}});
        for identity in identities {
            let suites = inventory["rust-suites"].as_object_mut().unwrap();
            let suite = suites.entry(identity.binary.clone()).or_insert_with(|| {
                let mut suite =
                    allocator_inventory(identity)["rust-suites"][&identity.binary].clone();
                suite["binary-name"] = identity.binary.rsplit("::").next().unwrap().into();
                suite["binary-path"] = format!("/fixture/{}-tests", identity.binary).into();
                suite["testcases"] = serde_json::json!({});
                suite
            });
            suite["testcases"][&identity.test] =
                serde_json::json!({"ignored":false,"filter-match":{"status":"matches"}});
        }
        inventory
    }

    fn assert_pmu_lone_replay_scope() {
        let target = PMU_LONE_REPLAY_ALLOWANCE.identity();
        let mut identities = MEASURED_CPU_ALLOWANCES
            .iter()
            .map(|allowance| allowance.identity())
            .collect::<Vec<_>>();
        identities.push(target.clone());
        let bytes = serde_json::to_vec(&measured_inventory(&identities)).unwrap();
        let ordinary =
            prepared_selected_cpu_allowances(true, false, false, || Ok(bytes.clone())).unwrap();
        assert_eq!(ordinary, MEASURED_CPU_ALLOWANCES);
        let source = include_str!("../.config/nextest.toml");
        let render = |selected: &[MeasuredCpuAllowance]| {
            scaled_config_with_allowances(
                source,
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                selected,
            )
            .unwrap()
        };
        for (scope, backend, enabled) in [
            (None, None, false),
            (None, Some("ptrace"), false),
            (None, Some("kvm"), false),
            (Some(""), None, false),
            (Some("other-node"), None, false),
            (Some("pmu-integration-extra"), None, false),
            (Some("pmu-integration"), None, true),
            (Some("pmu-integration"), Some("ptrace"), true),
            (Some("pmu-integration"), Some("kvm"), false),
            (Some("pmu-integration"), Some(""), false),
            (Some("pmu-integration"), Some("other"), false),
        ] {
            let admitted = pmu_integration_budget_scope(
                scope.map(std::ffi::OsStr::new),
                backend.map(std::ffi::OsStr::new),
            );
            assert_eq!(admitted, enabled, "scope={scope:?} backend={backend:?}");
            let selected =
                prepared_selected_cpu_allowances(true, admitted, false, || Ok(bytes.clone()))
                    .unwrap();
            assert_eq!(&selected[..ordinary.len()], ordinary.as_slice());
            assert_eq!(selected.len(), ordinary.len() + usize::from(enabled));
            if enabled {
                assert_eq!(selected.last(), Some(&PMU_LONE_REPLAY_ALLOWANCE));
            } else {
                assert_eq!(render(&selected), render(&ordinary));
            }
        }

        let inventory = measured_inventory(std::slice::from_ref(&target));
        for defect in 0..6 {
            let mut changed = inventory.clone();
            let suite = &mut changed["rust-suites"][&target.binary];
            match defect {
                0 => suite["package-name"] = "other".into(),
                1 => {
                    let mut other = suite.clone();
                    other["binary-id"] = "hermit-run::deadline_slice_cap_extra".into();
                    changed["rust-suites"] = serde_json::json!({
                        "hermit-run::deadline_slice_cap_extra": other
                    });
                }
                2 => {
                    let case = suite["testcases"][&target.test].clone();
                    suite["testcases"] = serde_json::json!({
                        (format!("{}_extra", target.test)): case
                    });
                }
                3 => suite["testcases"][&target.test]["ignored"] = true.into(),
                4 => {
                    suite["testcases"][&target.test]["filter-match"]["status"] = "mismatch".into();
                }
                _ => suite["testcases"] = serde_json::json!({}),
            }
            assert!(
                prepared_selected_cpu_allowances(true, true, false, || {
                    Ok(serde_json::to_vec(&changed).unwrap())
                })
                .unwrap()
                .is_empty(),
                "nonselected identity defect {defect}"
            );
        }
        assert!(
            prepared_selected_cpu_allowances(false, true, false, || panic!(
                "legacy inventory read"
            ))
            .unwrap()
            .is_empty()
        );
        assert!(
            prepared_selected_cpu_allowances(true, true, false, || Ok(b"malformed".to_vec()))
                .is_err()
        );

        let selected = prepared_selected_cpu_allowances(true, true, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected, [PMU_LONE_REPLAY_ALLOWANCE]);
        for (cpu_multiplier, wall_multiplier, cpu, wall) in [
            (1.0, 1.0, "40000000", "320s"),
            (1.25, 1.5, "50000000", "480s"),
        ] {
            let rendered = scaled_config_with_allowances(
                source,
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let document = rendered.parse::<DocumentMut>().unwrap();
            let filter = exact_filter(&target);
            let rules = document["profile"]["default"]["scripts"]
                .as_array_of_tables()
                .unwrap();
            assert_eq!(rules.len(), 2);
            assert_eq!(
                rules.get(0).unwrap()["filter"].as_str(),
                Some(format!("!({filter})").as_str())
            );
            assert_eq!(
                rules.get(1).unwrap()["filter"].as_str(),
                Some(filter.as_str())
            );
            assert_eq!(
                wrapper_argv(&document, PMU_LONE_REPLAY_ALLOWANCE.wrapper_name)[2],
                cpu
            );
            assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
            let walls = document["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|entry| entry.contains_key("slow-timeout"))
                .collect::<Vec<_>>();
            assert_eq!(walls.len(), 1);
            assert_eq!(walls[0]["filter"].as_str(), Some(filter.as_str()));
            assert_eq!(walls[0]["slow-timeout"]["period"].as_str(), Some(wall));
        }
        let collision = format!(
            "{source}\n[scripts.wrapper.{}]\ncommand = 'existing'\n",
            PMU_LONE_REPLAY_ALLOWANCE.wrapper_name
        );
        assert!(
            scaled_config_with_allowances(
                &collision,
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                &selected
            )
            .is_err()
        );
    }

    #[test]
    fn pmu_schedule_offset_scope_is_exact_and_scoped() {
        let target = PMU_SCHEDULE_OFFSET_ALLOWANCE.identity();
        let inventory = measured_inventory(std::slice::from_ref(&target));
        let bytes = serde_json::to_vec(&inventory).unwrap();
        assert!(
            prepared_selected_cpu_allowances(true, false, false, || Ok(bytes.clone()))
                .unwrap()
                .is_empty()
        );
        assert!(
            prepared_selected_cpu_allowances(true, true, false, || Ok(bytes.clone()))
                .unwrap()
                .is_empty()
        );
        let selected = prepared_selected_cpu_allowances(true, false, true, || Ok(bytes)).unwrap();
        assert_eq!(selected, [PMU_SCHEDULE_OFFSET_ALLOWANCE]);

        let source = include_str!("../.config/nextest.toml");
        let rendered = scaled_config_with_allowances(
            source,
            3.0,
            Some((Path::new("/fixture/wrapper"), 4.0)),
            &selected,
        )
        .unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        assert_eq!(
            wrapper_argv(&document, PMU_SCHEDULE_OFFSET_WRAPPER_NAME)[2],
            "52000000"
        );
    }

    #[test]
    fn new_measured_cells_require_exact_prepared_selected_identities() {
        assert_pmu_lone_replay_scope();
        for (binary, test, name, budget) in [
            (
                "hermit-run::liteinst_stacks",
                "cold_constructor::genuine_detcore_constructor_uses_retained_disjoint_bootstrap_stack",
                DETCORE_CONSTRUCTOR_WRAPPER_NAME,
                "55000000",
            ),
            (
                "hermit-run::liteinst_allocator",
                "genuine_standalone_leaf_keeps_scope_free_work_private",
                STANDALONE_ALLOCATOR_WRAPPER_NAME,
                "33000000",
            ),
            (
                "hermit-run::liteinst_stacks",
                "genuine_detcore_reaches_fixed_guarded_callback_and_altstack",
                DETCORE_STACK_WRAPPER_NAME,
                "51000000",
            ),
        ] {
            let target = nextest_cpu::AttemptIdentity {
                package: "hermit-run".into(),
                binary: binary.into(),
                test: test.into(),
                attempt: 1,
            };
            let mut identities = vec![target.clone()];
            for (field, replacement) in [
                (0, "other".to_string()),
                (0, "hermit_extra".to_string()),
                (1, format!("{binary}_extra")),
                (1, format!("prefix{binary}")),
                (1, "other::same_test".to_string()),
                (2, format!("{test}_extra")),
                (2, format!("prefix_{test}")),
                (
                    2,
                    "genuine_detcore_leaf_keeps_scope_free_work_private".into(),
                ),
                (
                    2,
                    "genuine_detcore_reaches_fixed_guarded_callback_and_altstack".into(),
                ),
                (
                    2,
                    "genuine_standalone_registers_fixed_guarded_altstack_without_continuation".into(),
                ),
                (
                    2,
                    "standalone_altstack_disabled_receives_no_owned_stack_credit".into(),
                ),
                (
                    2,
                    "inert_preload_does_not_reserve_or_register_runtime_stacks".into(),
                ),
                (
                    2,
                    "cold_constructor::caller_stack_samples_never_receive_constructor_placement_credit".into(),
                ),
                (2, "source_copy::gitless_standalone_compiler_sources".into()),
            ] {
                let mut identity = target.clone();
                match field {
                    0 => identity.package = replacement,
                    1 => identity.binary = replacement,
                    _ => identity.test = replacement,
                }
                identities.push(identity);
            }
            for identity in identities {
                let bytes =
                    serde_json::to_vec(&measured_inventory(std::slice::from_ref(&identity)))
                        .unwrap();
                let selected =
                    prepared_selected_cpu_allowances(true, false, false, || Ok(bytes)).unwrap();
                let expected = if identity == target {
                    Some((name, budget))
                } else if identity == detcore_allocator_identity() {
                    Some((DETCORE_ALLOCATOR_WRAPPER_NAME, "48000000"))
                } else if identity.package == "hermit-run"
                    && identity.binary == "hermit-run::liteinst_stacks"
                {
                    match identity.test.as_str() {
                        "genuine_detcore_reaches_fixed_guarded_callback_and_altstack" => {
                            Some((DETCORE_STACK_WRAPPER_NAME, "51000000"))
                        }
                        "genuine_standalone_registers_fixed_guarded_altstack_without_continuation" => {
                            Some(("hermit-stack-standalone-altstack-cpu", "47000000"))
                        }
                        "standalone_altstack_disabled_receives_no_owned_stack_credit" => {
                            Some(("hermit-stack-disabled-altstack-cpu", "46000000"))
                        }
                        "inert_preload_does_not_reserve_or_register_runtime_stacks" => {
                            Some(("hermit-stack-inert-preload-cpu", "49000000"))
                        }
                        "cold_constructor::caller_stack_samples_never_receive_constructor_placement_credit" => {
                            Some(("hermit-stack-caller-stack-cpu", "22000000"))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                assert_eq!(
                    selected.len(),
                    usize::from(expected.is_some()),
                    "{identity:?}"
                );
                let rendered = scaled_config_with_allowances(
                    include_str!("../.config/nextest.toml"),
                    1.0,
                    Some((Path::new("/fixture/wrapper"), 1.0)),
                    &selected,
                )
                .unwrap();
                let document = rendered.parse::<DocumentMut>().unwrap();
                assert_eq!(wrapper_argv(&document, CPU_WRAPPER_NAME)[2], "22000000");
                assert_eq!(
                    run_wrapper_count(&document, "default").unwrap(),
                    1 + selected.len()
                );
                assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
                assert_eq!(
                    document["profile"]["default"]["slow-timeout"]["period"].as_str(),
                    Some("180s")
                );
                let wall_overrides = document["profile"]["default"]["overrides"]
                    .as_array_of_tables()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.contains_key("slow-timeout"))
                    .collect::<Vec<_>>();
                // Every measured allowance now carries an 8x wall (owner
                // policy 2026-11-01), so every selected identity renders one.
                let expected_wall = expected
                    .map(|(_, cpu)| format!("{}s", cpu.parse::<u64>().unwrap() / 1_000_000 * 8));
                assert_eq!(wall_overrides.len(), usize::from(expected_wall.is_some()));
                if let Some(entry) = wall_overrides.first() {
                    assert_eq!(
                        entry["filter"].as_str(),
                        Some(exact_filter(&identity).as_str())
                    );
                    assert_eq!(
                        entry["slow-timeout"]["period"].as_str(),
                        expected_wall.as_deref()
                    );
                    assert_eq!(
                        entry["slow-timeout"]["terminate-after"].as_integer(),
                        Some(1)
                    );
                    assert_eq!(entry["slow-timeout"]["grace-period"].as_str(), Some("2s"));
                }
                for allowance in MEASURED_CPU_ALLOWANCES {
                    if let Some((expected_name, expected_budget)) = expected
                        .filter(|(expected_name, _)| *expected_name == allowance.wrapper_name)
                    {
                        assert_eq!(wrapper_argv(&document, expected_name)[2], expected_budget);
                    } else {
                        assert!(
                            document["scripts"]["wrapper"]
                                .get(allowance.wrapper_name)
                                .is_none(),
                            "{identity:?}"
                        );
                    }
                }
            }
            for state in 0..3 {
                let mut inventory = measured_inventory(std::slice::from_ref(&target));
                let cases = &mut inventory["rust-suites"][binary]["testcases"];
                match state {
                    0 => cases[test]["ignored"] = true.into(),
                    1 => cases[test]["filter-match"]["status"] = "mismatch".into(),
                    _ => cases.as_object_mut().unwrap().clear(),
                }
                let bytes = serde_json::to_vec(&inventory).unwrap();
                assert!(
                    prepared_selected_cpu_allowances(true, false, false, || Ok(bytes))
                        .unwrap()
                        .is_empty()
                );
            }
            let bytes = serde_json::to_vec(&measured_inventory(&[target])).unwrap();
            assert!(
                prepared_selected_cpu_allowances(false, false, false, || Ok(bytes))
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn cpu_profile_v3_loader_has_its_measured_cap_and_wall_backstop() {
        let identity = nextest_cpu::AttemptIdentity {
            package: "hermit-run".into(),
            binary: "hermit-run::cli".into(),
            test: "cpu_profile_v3_host_loader_sees_exactly_x86_64_v3".into(),
            attempt: 1,
        };
        let inventory = measured_inventory(std::slice::from_ref(&identity));
        let selected = prepared_selected_cpu_allowances(true, false, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(
            (selected[0].cpu_seconds, selected[0].wall_seconds),
            (36, Some(288))
        );
        for (cpu_multiplier, wall_multiplier) in [(1.0, 1.0), (1.25, 1.5)] {
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let doc = rendered.parse::<DocumentMut>().unwrap();
            let cpu_seconds =
                timeouts::scale_timeout_seconds(36, cpu_multiplier, "CPU multiplier").unwrap();
            assert_eq!(
                wrapper_argv(&doc, CPU_PROFILE_V3_LOADER_WRAPPER_NAME)[2],
                (cpu_seconds * 1_000_000).to_string()
            );
            let filter = exact_filter(&identity);
            let walls = doc["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|r| r.contains_key("slow-timeout") && r["filter"].as_str() == Some(&filter))
                .collect::<Vec<_>>();
            assert_eq!(walls.len(), 1);
            let wall_seconds =
                timeouts::scale_timeout_seconds(288, wall_multiplier, "wall multiplier").unwrap();
            assert_eq!(
                walls[0]["slow-timeout"]["period"].as_str(),
                Some(format!("{wall_seconds}s").as_str())
            );
            assert!(wall_seconds > cpu_seconds + CPU_TERMINATION_GRACE_SECONDS);
        }
        // Without prepared admission the test keeps the ordinary 22-second cap.
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Ok(serde_json::to_vec(
                &inventory
            )
            .unwrap()))
            .unwrap()
            .is_empty()
        );
    }

    /// The 2026-10-22 allowances (contended-host CPU-cap stops): each exact
    /// identity, the test-harness one under its own package, gets its own
    /// wrapper and budget, keeps the profile's wall, and nothing without
    /// prepared admission.
    #[test]
    fn contended_host_allowances_have_their_measured_caps_and_wall_backstops() {
        let mut expected = ESI_POLL_DEADLINE_TESTS
            .iter()
            .map(|(name, test)| {
                (
                    "hermit-run",
                    "hermit-run::external_signal_interrupt",
                    *test,
                    *name,
                    51,
                )
            })
            .collect::<Vec<_>>();
        expected.extend([
            (
                "hermit-run",
                "hermit-run::lit",
                "lit_scheduler_strategies_chaos_verify",
                LIT_CHAOS_VERIFY_WRAPPER_NAME,
                35,
            ),
            (
                "hermit-run",
                "hermit-run::cli",
                "detcore_fixes_the_virtual_kernel_files_on_dbt",
                DBT_VIRTUAL_KERNEL_FILES_WRAPPER_NAME,
                35,
            ),
            (
                "hermit-run",
                "hermit-run::cli",
                "cpu_profile_v3_guest_sees_the_v3_cpu_at_bitwise_parity",
                CPU_PROFILE_V3_GUEST_WRAPPER_NAME,
                36,
            ),
            (
                "hermit-manifest-plan",
                "hermit-manifest-plan::bin/test-harness",
                "tests::the_parity_post_pass_changes_no_determinism_output_and_runs_no_guest",
                PARITY_POST_PASS_NO_GUEST_WRAPPER_NAME,
                34,
            ),
            (
                "hermit-run",
                "hermit-run::epoll_determinism",
                "epoll_pwait2_polls_under_run_strict",
                EPOLL_PWAIT2_STRICT_WRAPPER_NAME,
                35,
            ),
            (
                "hermit-run",
                "hermit-run::epoll_determinism",
                "epoll_pwait_sleeps_under_its_temporary_mask",
                EPOLL_PWAIT_MASK_WRAPPER_NAME,
                34,
            ),
            (
                "hermit-run",
                "hermit-run::deadline_slice_cap",
                "skipped_slice_ends_survive_the_backstop",
                LONE_BACKSTOP_WRAPPER_NAME,
                34,
            ),
        ]);
        let identities = expected
            .iter()
            .map(
                |(package, binary, test, _, _)| nextest_cpu::AttemptIdentity {
                    package: (*package).into(),
                    binary: (*binary).into(),
                    test: (*test).into(),
                    attempt: 1,
                },
            )
            .collect::<Vec<_>>();
        let inventory = measured_inventory(&identities);
        let selected = prepared_selected_cpu_allowances(true, false, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected.len(), expected.len());
        let names = MEASURED_CPU_ALLOWANCES
            .iter()
            .map(|allowance| allowance.wrapper_name)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            names.len(),
            MEASURED_CPU_ALLOWANCES.len(),
            "wrapper names are unique"
        );
        for (cpu_multiplier, wall_multiplier) in [(1.0, 1.0), (1.25, 1.5)] {
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let doc = rendered.parse::<DocumentMut>().unwrap();
            for ((_, _, _, name, base), identity) in expected.iter().zip(&identities) {
                let cpu_seconds =
                    timeouts::scale_timeout_seconds(*base, cpu_multiplier, "CPU multiplier")
                        .unwrap();
                assert_eq!(
                    wrapper_argv(&doc, name)[2],
                    (cpu_seconds * 1_000_000).to_string(),
                    "{name}"
                );
                let filter = exact_filter(identity);
                let overrides = doc["profile"]["default"]["overrides"]
                    .as_array_of_tables()
                    .unwrap();
                // 8x policy: each contended allowance now carries its own
                // wall backstop instead of keeping the profile wall.
                let matching = overrides
                    .iter()
                    .filter(|r| {
                        r.contains_key("slow-timeout") && r["filter"].as_str() == Some(&filter)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(matching.len(), 1, "{filter}");
                let wall_seconds =
                    timeouts::scale_timeout_seconds(8 * *base, wall_multiplier, "wall multiplier")
                        .unwrap();
                assert_eq!(
                    matching[0]["slow-timeout"]["period"].as_str(),
                    Some(format!("{wall_seconds}s").as_str())
                );
            }
        }
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Ok(serde_json::to_vec(
                &inventory
            )
            .unwrap()))
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn rr_thread_stress_has_its_measured_cap_and_wall_backstop() {
        let identity = nextest_cpu::AttemptIdentity {
            package: "hermit-run".into(),
            binary: "hermit-run::rr_suite".into(),
            test: "rr_thread_stress".into(),
            attempt: 1,
        };
        let inventory = measured_inventory(std::slice::from_ref(&identity));
        let selected = prepared_selected_cpu_allowances(true, false, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(
            (selected[0].cpu_seconds, selected[0].wall_seconds),
            (34, Some(272))
        );
        for (cpu_multiplier, wall_multiplier) in [(1.0, 1.0), (1.25, 1.5)] {
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let doc = rendered.parse::<DocumentMut>().unwrap();
            let cpu_seconds =
                timeouts::scale_timeout_seconds(34, cpu_multiplier, "CPU multiplier").unwrap();
            assert_eq!(
                wrapper_argv(&doc, RR_THREAD_STRESS_WRAPPER_NAME)[2],
                (cpu_seconds * 1_000_000).to_string()
            );
            // 8x policy: the test carries its own wall backstop.
            let filter = exact_filter(&identity);
            let matching = doc["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|r| r.contains_key("slow-timeout") && r["filter"].as_str() == Some(&filter))
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            let wall_seconds =
                timeouts::scale_timeout_seconds(272, wall_multiplier, "wall multiplier").unwrap();
            assert_eq!(
                matching[0]["slow-timeout"]["period"].as_str(),
                Some(format!("{wall_seconds}s").as_str())
            );
        }
        // Without prepared admission the test keeps the ordinary 22-second cap.
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Ok(serde_json::to_vec(
                &inventory
            )
            .unwrap()))
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn post_crash_recovered_lineage_has_its_measured_cap_and_wall_backstop() {
        let identity = nextest_cpu::AttemptIdentity {
            package: "hermit-detcore-tests".into(),
            binary: "hermit-detcore-tests::tests_misc".into(),
            test: "post_crash::a_recovered_lineage_does_not_take_another_crashs_switch".into(),
            attempt: 1,
        };
        let inventory = measured_inventory(std::slice::from_ref(&identity));
        let selected = prepared_selected_cpu_allowances(true, false, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].wrapper_name,
            POST_CRASH_RECOVERED_LINEAGE_WRAPPER_NAME
        );
        assert_eq!(
            (selected[0].cpu_seconds, selected[0].wall_seconds),
            (41, Some(328))
        );
        for (cpu_multiplier, wall_multiplier) in [(1.0, 1.0), (1.25, 1.5)] {
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let doc = rendered.parse::<DocumentMut>().unwrap();
            let cpu_seconds =
                timeouts::scale_timeout_seconds(41, cpu_multiplier, "CPU multiplier").unwrap();
            assert_eq!(
                wrapper_argv(&doc, POST_CRASH_RECOVERED_LINEAGE_WRAPPER_NAME)[2],
                (cpu_seconds * 1_000_000).to_string()
            );
            // 8x policy: the test carries its own wall backstop.
            let filter = exact_filter(&identity);
            let matching = doc["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|r| r.contains_key("slow-timeout") && r["filter"].as_str() == Some(&filter))
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            let wall_seconds =
                timeouts::scale_timeout_seconds(328, wall_multiplier, "wall multiplier").unwrap();
            assert_eq!(
                matching[0]["slow-timeout"]["period"].as_str(),
                Some(format!("{wall_seconds}s").as_str())
            );
            assert!(wall_seconds > cpu_seconds + CPU_TERMINATION_GRACE_SECONDS);
        }
        // Without prepared admission the test keeps the ordinary 22-second cap.
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Ok(serde_json::to_vec(
                &inventory
            )
            .unwrap()))
            .unwrap()
            .is_empty()
        );
    }

    /// Crate roots of the `hermit-detcore-tests` test targets an allowance
    /// names, as (target, its `path` in detcore/tests/Cargo.toml, source).
    const DETCORE_TEST_ROOT_SOURCES: [(&str, &str, &str); 1] = [(
        "tests_misc",
        "misc/mod.rs",
        include_str!("../detcore/tests/misc/mod.rs"),
    )];

    /// Modules of those targets an allowance names, as (target, module, source).
    const DETCORE_TEST_MODULE_SOURCES: [(&str, &str, &str); 1] = [(
        "tests_misc",
        "post_crash",
        include_str!("../detcore/tests/misc/post_crash.rs"),
    )];

    /// Nextest matches an allowance by exact spelling only, so an identity
    /// naming no real test bounds nothing and fails nothing. Every allowance
    /// for package hermit-detcore-tests must name a `[[test]]` target of
    /// detcore/tests/Cargo.toml, a module its crate root declares, and a
    /// top-level `#[test]` function of that module, spelled exactly; one whose
    /// target or module is missing from the tables above fails until added.
    #[test]
    fn detcore_test_allowances_name_real_tests() {
        let manifest = include_str!("../detcore/tests/Cargo.toml");
        assert!(manifest.contains("[package]\nname = \"hermit-detcore-tests\"\n"));
        let mut checked = Vec::new();
        for allowance in MEASURED_CPU_ALLOWANCES
            .iter()
            .filter(|allowance| allowance.package == "hermit-detcore-tests")
        {
            let target = allowance
                .binary
                .strip_prefix("hermit-detcore-tests::")
                .unwrap_or_else(|| panic!("{:?} is not a test target id", allowance.binary));
            let (_, root_path, root) = DETCORE_TEST_ROOT_SOURCES
                .iter()
                .find(|(name, _, _)| *name == target)
                .unwrap_or_else(|| panic!("add {target}'s crate root to the table"));
            assert!(
                manifest.contains(&format!(
                    "[[test]]\nname = \"{target}\"\npath = \"{root_path}\"\n"
                )),
                "{target} is not a [[test]] target at {root_path}"
            );
            let (module, function) = allowance
                .test
                .split_once("::")
                .unwrap_or_else(|| panic!("{:?} names no module", allowance.test));
            assert!(
                !function.contains("::"),
                "{:?}: extend this check to nested modules",
                allowance.test
            );
            assert_eq!(
                root.matches(&format!("\nmod {module};\n")).count(),
                1,
                "{target} does not declare mod {module}"
            );
            let (_, _, source) = DETCORE_TEST_MODULE_SOURCES
                .iter()
                .find(|(name, declared, _)| *name == target && *declared == module)
                .unwrap_or_else(|| panic!("add {target}'s module {module} to the table"));
            assert_eq!(
                source
                    .matches(&format!("\n#[test]\nfn {function}() {{\n"))
                    .count(),
                1,
                "{module} has no top-level #[test] fn {function}"
            );
            checked.push(allowance.test);
        }
        assert!(
            checked
                .contains(&"post_crash::a_recovered_lineage_does_not_take_another_crashs_switch"),
            "{checked:?}"
        );
    }

    #[test]
    fn original_five_allowance_subsets_partition_once_and_scale_independently() {
        let names = [
            DETCORE_ALLOCATOR_WRAPPER_NAME,
            DETCORE_CONSTRUCTOR_WRAPPER_NAME,
            STANDALONE_ALLOCATOR_WRAPPER_NAME,
            RENDERED_PROCFS_WRAPPER_NAME,
            DETCORE_STACK_WRAPPER_NAME,
        ];
        let filters = [
            "package(=hermit-run) & binary_id(=hermit-run::liteinst_allocator) & test(=genuine_detcore_leaf_keeps_scope_free_work_private)",
            "package(=hermit-run) & binary_id(=hermit-run::liteinst_stacks) & test(=cold_constructor::genuine_detcore_constructor_uses_retained_disjoint_bootstrap_stack)",
            "package(=hermit-run) & binary_id(=hermit-run::liteinst_allocator) & test(=genuine_standalone_leaf_keeps_scope_free_work_private)",
            "package(=hermit-run) & binary_id(=hermit-run::cli) & test(=detcore_renders_its_procfs_files_on_dbt_as_on_ptrace)",
            "package(=hermit-run) & binary_id(=hermit-run::liteinst_stacks) & test(=genuine_detcore_reaches_fixed_guarded_callback_and_altstack)",
        ];
        for mask in 0..(1u64 << names.len()) {
            let identities = MEASURED_CPU_ALLOWANCES
                .iter()
                .enumerate()
                .rev()
                .filter(|(index, _)| mask & (1u64 << index) != 0)
                .map(|(_, allowance)| allowance.identity())
                .collect::<Vec<_>>();
            let bytes = serde_json::to_vec(&measured_inventory(&identities)).unwrap();
            let selected =
                prepared_selected_cpu_allowances(true, false, false, || Ok(bytes)).unwrap();
            assert_eq!(selected.len(), identities.len());
            for (
                cpu,
                wall,
                ordinary,
                measured,
                period,
                constructor_period,
                callback_period,
                allocator_period,
                standalone_period,
                procfs_period,
            ) in [
                (
                    1.0,
                    1.0,
                    "22000000",
                    ["48000000", "55000000", "33000000", "36000000", "51000000"],
                    "180s",
                    "440s",
                    "408s",
                    "384s",
                    "264s",
                    "288s",
                ),
                (
                    1.25,
                    1.5,
                    "28000000",
                    ["60000000", "69000000", "42000000", "45000000", "64000000"],
                    "270s",
                    "660s",
                    "612s",
                    "576s",
                    "396s",
                    "432s",
                ),
                (
                    0.01,
                    0.1,
                    "1000000",
                    ["1000000", "1000000", "1000000", "1000000", "1000000"],
                    "18s",
                    "44s",
                    "41s",
                    "39s",
                    "27s",
                    "29s",
                ),
                (
                    1.0,
                    1.01,
                    "22000000",
                    ["48000000", "55000000", "33000000", "36000000", "51000000"],
                    "182s",
                    "445s",
                    "413s",
                    "388s",
                    "267s",
                    "291s",
                ),
            ] {
                let rendered = scaled_config_with_allowances(
                    include_str!("../.config/nextest.toml"),
                    wall,
                    Some((Path::new("/fixture/wrapper"), cpu)),
                    &selected,
                )
                .unwrap();
                let document = rendered.parse::<DocumentMut>().unwrap();
                assert_eq!(wrapper_argv(&document, CPU_WRAPPER_NAME)[2], ordinary);
                assert_eq!(
                    document["profile"]["default"]["slow-timeout"]["period"].as_str(),
                    Some(period)
                );
                let wall_overrides = document["profile"]["default"]["overrides"]
                    .as_array_of_tables()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.contains_key("slow-timeout"))
                    .collect::<Vec<_>>();
                // Every measured allowance carries a wall now (8x policy),
                // so every selected identity renders an override.
                assert_eq!(wall_overrides.len(), (mask & 31).count_ones() as usize);
                for (index, expected_period) in [
                    (0, allocator_period),
                    (1, constructor_period),
                    (2, standalone_period),
                    (3, procfs_period),
                    (4, callback_period),
                ] {
                    let matches = wall_overrides
                        .iter()
                        .filter(|row| row["filter"].as_str() == Some(filters[index]))
                        .collect::<Vec<_>>();
                    assert_eq!(matches.len(), usize::from(mask & (1 << index) != 0));
                    if let Some(entry) = matches.first() {
                        assert_eq!(
                            entry["slow-timeout"]["period"].as_str(),
                            Some(expected_period)
                        );
                        assert_eq!(
                            entry["slow-timeout"]["terminate-after"].as_integer(),
                            Some(1)
                        );
                        assert_eq!(entry["slow-timeout"]["grace-period"].as_str(), Some("2s"));
                    }
                }
                // ci inherits the default exact rule; no extra profile rule is needed.
                assert!(document["profile"]["ci"].get("overrides").is_none());
                let active_filters = filters
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, filter)| *filter)
                    .collect::<Vec<_>>();
                let ordinary_filter = if active_filters.is_empty() {
                    "all()".to_string()
                } else {
                    format!("!({})", active_filters.join(" | "))
                };
                let bindings = document["profile"]["default"]["scripts"]
                    .as_array_of_tables()
                    .unwrap();
                let actual = bindings
                    .iter()
                    .map(|binding| {
                        (
                            binding["run-wrapper"].as_str().unwrap(),
                            binding["filter"].as_str().unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                let mut expected = vec![(CPU_WRAPPER_NAME, ordinary_filter.as_str())];
                for index in 0..names.len() {
                    if mask & (1 << index) != 0 {
                        expected.push((names[index], filters[index]));
                        assert_eq!(wrapper_argv(&document, names[index])[2], measured[index]);
                    } else {
                        assert!(document["scripts"]["wrapper"].get(names[index]).is_none());
                    }
                }
                assert_eq!(actual, expected);
                assert_eq!(
                    document["scripts"]["wrapper"].as_table().unwrap().len(),
                    expected.len()
                );
                assert_eq!(
                    run_wrapper_count(&document, "default").unwrap(),
                    expected.len()
                );
                assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
            }
        }
    }

    #[test]
    fn whole_stacks_inventory_has_exact_cpu_and_wall_rules_without_neighbor_credit() {
        let expected: [(&str, u64, u64); 15] = [
            (
                "artifact::tests::credits_exact_local_relative_got_route_and_direct_tailcall",
                22,
                176,
            ),
            (
                "artifact::tests::inline_endpoints_require_owned_allocator_allocation_methods",
                22,
                176,
            ),
            (
                "artifact::tests::missing_build_finished_is_a_failed_current_artifact_selection",
                22,
                176,
            ),
            (
                "artifact::tests::observed_integrated_detcore_e8_tls_whole_recipes",
                22,
                176,
            ),
            (
                "artifact::tests::refuses_new_or_unrecognized_guest_symbol_versions",
                22,
                176,
            ),
            (
                "artifact::tests::unresolved_or_preemptible_indirect_calls_do_not_earn_a_path",
                22,
                176,
            ),
            (
                "cold_constructor::caller_stack_samples_never_receive_constructor_placement_credit",
                22,
                176,
            ),
            (
                "cold_constructor::genuine_detcore_constructor_uses_retained_disjoint_bootstrap_stack",
                55,
                440,
            ),
            (
                "cold_constructor::later_guard_cannot_alias_the_retained_bootstrap_extent",
                22,
                176,
            ),
            (
                "genuine_detcore_reaches_fixed_guarded_callback_and_altstack",
                51,
                408,
            ),
            (
                "genuine_standalone_registers_fixed_guarded_altstack_without_continuation",
                47,
                376,
            ),
            (
                "inert_preload_does_not_reserve_or_register_runtime_stacks",
                49,
                392,
            ),
            (
                "stack_observation::tests::rejects_foreign_and_unreached_callback_records",
                22,
                176,
            ),
            (
                "stack_observation::tests::rejects_unprobed_and_readable_guards",
                22,
                176,
            ),
            (
                "standalone_altstack_disabled_receives_no_owned_stack_credit",
                46,
                368,
            ),
        ];
        let identities = expected
            .iter()
            .map(|(test, _, _)| nextest_cpu::AttemptIdentity {
                package: "hermit-run".into(),
                binary: "hermit-run::liteinst_stacks".into(),
                test: (*test).into(),
                attempt: 1,
            })
            .collect::<Vec<_>>();
        let inventory = measured_inventory(&identities);
        let selected = prepared_selected_cpu_allowances(true, false, false, || {
            Ok(serde_json::to_vec(&inventory).unwrap())
        })
        .unwrap();
        assert_eq!(selected.len(), 15);
        assert_eq!(MEASURED_CPU_ALLOWANCES.len(), 52);
        for (cpu_multiplier, wall_multiplier) in [(1.0, 1.0), (1.25, 1.5), (0.01, 0.1)] {
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                wall_multiplier,
                Some((Path::new("/fixture/wrapper"), cpu_multiplier)),
                &selected,
            )
            .unwrap();
            let doc = rendered.parse::<DocumentMut>().unwrap();
            let walls = doc["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|r| r.contains_key("slow-timeout"))
                .collect::<Vec<_>>();
            assert_eq!(walls.len(), 15);
            assert_eq!(run_wrapper_count(&doc, "default").unwrap(), 16);
            assert_eq!(run_wrapper_count(&doc, "ci").unwrap(), 0);
            assert!(doc["profile"]["ci"].get("overrides").is_none());
            for ((test, cpu, wall), identity) in expected.iter().zip(&identities) {
                let allowance = selected.iter().find(|a| a.test == *test).unwrap();
                assert_eq!(
                    (allowance.cpu_seconds, allowance.wall_seconds),
                    (*cpu, Some(*wall))
                );
                let cpu_usec =
                    timeouts::scale_timeout_seconds(*cpu, cpu_multiplier, "CPU multiplier")
                        .unwrap()
                        * 1_000_000;
                assert_eq!(
                    wrapper_argv(&doc, allowance.wrapper_name)[2],
                    cpu_usec.to_string()
                );
                let filter = exact_filter(identity);
                let matching = walls
                    .iter()
                    .filter(|r| r["filter"].as_str() == Some(&filter))
                    .collect::<Vec<_>>();
                assert_eq!(matching.len(), 1);
                let wall_seconds =
                    timeouts::scale_timeout_seconds(*wall, wall_multiplier, "wall multiplier")
                        .unwrap();
                assert_eq!(
                    matching[0]["slow-timeout"]["period"].as_str(),
                    Some(format!("{wall_seconds}s").as_str())
                );
                assert_eq!(
                    matching[0]["slow-timeout"]["terminate-after"].as_integer(),
                    Some(1)
                );
                assert_eq!(
                    matching[0]["slow-timeout"]["grace-period"].as_str(),
                    Some("2s")
                );
                assert!(wall_seconds > cpu_usec / 1_000_000 + 2);
            }
        }
        // Every identity retains prepared admission and literal spelling.
        for identity in &identities {
            for field in 0..3 {
                for prefix in [true, false] {
                    let mut neighbor = identity.clone();
                    let target = match field {
                        0 => &mut neighbor.package,
                        1 => &mut neighbor.binary,
                        _ => &mut neighbor.test,
                    };
                    *target = if prefix {
                        format!("prefix_{target}")
                    } else {
                        format!("{target}_extra")
                    };
                    assert!(
                        prepared_selected_cpu_allowances(true, false, false, || Ok(
                            serde_json::to_vec(&measured_inventory(&[neighbor])).unwrap()
                        ))
                        .unwrap()
                        .is_empty()
                    );
                }
            }
            for state in 0..3 {
                let mut inventory = measured_inventory(std::slice::from_ref(identity));
                let case =
                    &mut inventory["rust-suites"][&identity.binary]["testcases"][&identity.test];
                match state {
                    0 => case["ignored"] = true.into(),
                    1 => case["filter-match"]["status"] = "mismatch".into(),
                    _ => {}
                }
                assert!(
                    prepared_selected_cpu_allowances(state != 2, false, false, || Ok(
                        serde_json::to_vec(&inventory).unwrap()
                    ))
                    .unwrap()
                    .is_empty()
                );
            }
        }
    }

    #[test]
    fn constructor_wall_rule_precedes_matching_overrides_and_keeps_unrelated_rules() {
        let canonical = include_str!("../.config/nextest.toml");
        assert!(regular_config_compatible(
            &canonical.parse::<DocumentMut>().unwrap()
        ));
        let source = format!(
            "{canonical}\n[[profile.default.overrides]]\nfilter = \"all()\"\n\
             slow-timeout = {{ period = \"60s\", terminate-after = 1 }}\n\
             [[profile.ci.overrides]]\nfilter = \"all()\"\n\
             slow-timeout = {{ period = \"90s\", terminate-after = 1 }}\n"
        );
        let rendered = scaled_config_with_allowances(
            &source,
            1.25,
            Some((Path::new("/fixture/wrapper"), 1.0)),
            &[MEASURED_CPU_ALLOWANCES[1]],
        )
        .unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        for (profile, old_period, old_index) in [("default", "75s", 3), ("ci", "113s", 1)] {
            let entries = document["profile"][profile]["overrides"]
                .as_array_of_tables()
                .unwrap();
            assert_eq!(entries.len(), old_index + 1);
            assert_eq!(
                entries.get(0).unwrap()["filter"].as_str(),
                Some(
                    "package(=hermit-run) & binary_id(=hermit-run::liteinst_stacks) & test(=cold_constructor::genuine_detcore_constructor_uses_retained_disjoint_bootstrap_stack)"
                )
            );
            assert_eq!(
                entries.get(0).unwrap()["slow-timeout"]["period"].as_str(),
                Some("550s")
            );
            let previous = entries.get(old_index).unwrap();
            assert_eq!(previous["filter"].as_str(), Some("all()"));
            assert_eq!(
                previous["slow-timeout"]["period"].as_str(),
                Some(old_period)
            );
        }
        let group = document["profile"]["default"]["overrides"]
            .as_array_of_tables()
            .unwrap()
            .get(1)
            .unwrap();
        assert_eq!(group["filter"].as_str(), Some(REGULAR_GROUP_OVERRIDES[0].0));
        assert_eq!(group["test-group"].as_str(), Some("cli-gdbserver-port"));
        assert_eq!(
            wrapper_argv(&document, DETCORE_CONSTRUCTOR_WRAPPER_NAME)[2],
            "55000000"
        );
    }

    #[test]
    fn owned_wall_rules_require_finite_defaults_and_separate_actual_cpu_bounds() {
        let selected = [MEASURED_CPU_ALLOWANCES[1]];
        let wrapper = Some((Path::new("/fixture/wrapper"), 1.0));
        for source in [
            "[profile.default]\n",
            "[profile.default]\nslow-timeout = { period = \"57s\" }\n",
            "[[profile.ci.overrides]]\nfilter = \"all()\"\nslow-timeout = { period = \"200s\", terminate-after = 1 }\n",
        ] {
            assert!(scaled_config_with_allowances(source, 1.0, wrapper, &selected).is_err());
        }
        let source =
            "[profile.default]\nslow-timeout = { period = \"200s\", terminate-after = 1 }\n";
        // The actual constructor wall is 440*.12 -> 53, below CPU55+2:
        // it refuses, even though the original default200*.12 is ample.
        assert!(
            scaled_config_with_allowances(source, 0.12, wrapper, &selected)
                .unwrap_err()
                .contains("(55s)")
        );
        let rendered = scaled_config_with_allowances(source, 0.13, wrapper, &selected).unwrap();
        let document = rendered.parse::<DocumentMut>().unwrap();
        assert_eq!(
            document["profile"]["default"]["overrides"]
                .as_array_of_tables()
                .unwrap()
                .get(0)
                .unwrap()["slow-timeout"]["period"]
                .as_str(),
            Some("58s")
        );
        // An owned wall never hides an ordinary/default collision.
        assert!(
            scaled_config_with_allowances(&source.replace("200s", "24s"), 1.0, wrapper, &selected)
                .is_err()
        );
        assert!(
            scaled_config_with_allowances(&source.replace("200s", "25s"), 1.0, wrapper, &selected)
                .is_ok()
        );
        // Two owned tests do not inherit each other's CPU maxima: a 66s
        // ordinary stack backstop may coexist with constructor CPU55/wall440.
        assert!(
            scaled_config_with_allowances(
                source,
                1.0,
                wrapper,
                &[MEASURED_CPU_ALLOWANCES[1], MEASURED_CPU_ALLOWANCES[5]]
            )
            .is_ok()
        );
        assert_eq!(
            (
                DETCORE_CONSTRUCTOR_CPU_SECONDS,
                DETCORE_CONSTRUCTOR_WALL_SECONDS
            ),
            (55, 440)
        );
    }

    #[test]
    fn unoverridden_allowances_keep_strict_cpu_cleanup_separation_from_every_finite_wall() {
        let source =
            "[profile.default]\nslow-timeout = { period = \"57s\", terminate-after = 1 }\n";
        // No shipped allowance is wall-less any more (8x policy), so the
        // wall-less separation rule is exercised on synthetic copies of the
        // standalone-allocator/procfs allowances with the wall removed.
        for (allowance, seconds, cutoff, first_pass, collision, separated, period) in [
            (MEASURED_CPU_ALLOWANCES[2], 33, 35, 36, 0.75, 0.8, "46s"),
            (MEASURED_CPU_ALLOWANCES[3], 36, 38, 39, 0.8, 0.85, "49s"),
        ] {
            let mut allowance = allowance;
            allowance.wall_seconds = None;
            assert_eq!(allowance.cpu_seconds, seconds);
            assert!(allowance.wall_seconds.is_none());
            for source in [
                source.replace("57s", &format!("{cutoff}s")),
                format!(
                    "{source}[[profile.ci.overrides]]\nfilter = \"test(short)\"\nslow-timeout = {{ period = \"{cutoff}s\", terminate-after = 1 }}\n"
                ),
            ] {
                assert!(
                    scaled_config_with_allowances(
                        &source,
                        1.0,
                        Some((Path::new("/fixture/wrapper"), 1.0)),
                        &[allowance]
                    )
                    .unwrap_err()
                    .contains(&format!("({seconds}s)"))
                );
            }
            assert!(
                scaled_config_with_allowances(
                    &source.replace("57s", &format!("{first_pass}s")),
                    1.0,
                    Some((Path::new("/fixture/wrapper"), 1.0)),
                    &[allowance]
                )
                .is_ok()
            );
            assert!(
                scaled_config_with_allowances(
                    source,
                    collision,
                    Some((Path::new("/fixture/wrapper"), 1.25)),
                    &[allowance]
                )
                .is_err()
            );
            assert!(
                scaled_config_with_allowances(
                    source,
                    separated,
                    Some((Path::new("/fixture/wrapper"), 1.25)),
                    &[allowance]
                )
                .unwrap()
                .contains(&format!("period = \"{period}\""))
            );
            for cpu in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX, 1e12, 2.0] {
                assert!(
                    scaled_config_with_allowances(
                        source,
                        1.0,
                        Some((Path::new("/fixture/wrapper"), cpu)),
                        &[allowance]
                    )
                    .is_err()
                );
            }
        }
        // No shipped allowance is wall-less now (the largest cap is the
        // 60-second KVM cross-process kill allowance), so exercise the
        // wall-less separation on a synthetic wall-less copy of the first
        // 51-second row (the Detcore stack callback; the poll-deadline rows
        // share its 51, see ESI_POLL_DEADLINE_CPU_SECONDS).
        let mut wall_less = *MEASURED_CPU_ALLOWANCES
            .iter()
            .find(|a| a.cpu_seconds == ESI_POLL_DEADLINE_CPU_SECONDS)
            .unwrap();
        wall_less.wall_seconds = None;
        for selected in [&[wall_less][..]] {
            assert!(
                scaled_config_with_allowances(
                    &source.replace("57s", "53s"),
                    1.0,
                    Some((Path::new("/fixture/wrapper"), 1.0)),
                    selected
                )
                .unwrap_err()
                .contains("(51s)")
            );
            assert!(
                scaled_config_with_allowances(
                    &source.replace("57s", "54s"),
                    1.0,
                    Some((Path::new("/fixture/wrapper"), 1.0)),
                    selected
                )
                .is_ok()
            );
        }
        assert_eq!(
            DETCORE_CONSTRUCTOR_CPU_SECONDS,
            timeouts::cpu_bound_from_p90_usec(36_113_714)
        );
        assert_eq!(
            DETCORE_STACK_CPU_SECONDS,
            timeouts::cpu_bound_from_p90_usec(33_721_186)
        );
    }

    #[test]
    fn only_the_prepared_exact_selected_allocator_identity_gets_the_measured_budget() {
        let target = detcore_allocator_identity();
        let mut identities = vec![target.clone()];
        for (field, replacement) in [
            (0, "other"),
            (1, "other::liteinst_allocator"),
            (1, "hermit-run::liteinst_allocator_extra"),
            (1, "prefixhermit-run::liteinst_allocator"),
            (2, "genuine_standalone_leaf_keeps_scope_free_work_private"),
            (
                2,
                "genuine_detcore_leaf_keeps_scope_free_work_private_extra",
            ),
            (
                2,
                "prefix_genuine_detcore_leaf_keeps_scope_free_work_private",
            ),
        ] {
            let mut identity = target.clone();
            match field {
                0 => identity.package = replacement.into(),
                1 => identity.binary = replacement.into(),
                _ => identity.test = replacement.into(),
            }
            identities.push(identity);
        }
        for identity in identities {
            let bytes = serde_json::to_vec(&allocator_inventory(&identity)).unwrap();
            let selected =
                prepared_selected_cpu_allowances(true, false, false, || Ok(bytes)).unwrap();
            assert_eq!(
                selected
                    .iter()
                    .any(|allowance| allowance.wrapper_name == DETCORE_ALLOCATOR_WRAPPER_NAME),
                identity == target,
                "{identity:?}"
            );
            let standalone = identity == MEASURED_CPU_ALLOWANCES[2].identity();
            assert_eq!(
                selected.len(),
                usize::from(identity == target || standalone)
            );
            let rendered = scaled_config_with_allowances(
                include_str!("../.config/nextest.toml"),
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                &selected,
            )
            .unwrap();
            let document = rendered.parse::<DocumentMut>().unwrap();
            assert_eq!(
                run_wrapper_count(&document, "default").unwrap(),
                1 + selected.len()
            );
            assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
            assert_eq!(wrapper_argv(&document, CPU_WRAPPER_NAME)[2], "22000000");
            if standalone {
                assert_eq!(
                    wrapper_argv(&document, STANDALONE_ALLOCATOR_WRAPPER_NAME)[2],
                    "33000000"
                );
                assert!(
                    document["scripts"]["wrapper"]
                        .get(DETCORE_ALLOCATOR_WRAPPER_NAME)
                        .is_none()
                );
            }
            if selected.is_empty() {
                assert_eq!(
                    document["profile"]["default"]["scripts"]
                        .as_array_of_tables()
                        .unwrap()
                        .iter()
                        .next()
                        .unwrap()["filter"]
                        .as_str(),
                    Some("all()")
                );
                assert!(
                    document["scripts"]["wrapper"]
                        .get(DETCORE_ALLOCATOR_WRAPPER_NAME)
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn ignored_filtered_absent_and_legacy_inventory_keep_the_ordinary_wrapper() {
        let target = detcore_allocator_identity();
        for state in 0..3 {
            let mut inventory = allocator_inventory(&target);
            let cases = &mut inventory["rust-suites"][&target.binary]["testcases"];
            match state {
                0 => cases[&target.test]["ignored"] = true.into(),
                1 => cases[&target.test]["filter-match"]["status"] = "mismatch".into(),
                _ => {
                    cases.as_object_mut().unwrap().clear();
                }
            }
            let bytes = serde_json::to_vec(&inventory).unwrap();
            assert!(
                prepared_selected_cpu_allowances(true, false, false, || Ok(bytes))
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(
            prepared_selected_cpu_allowances(true, false, false, || Ok(
                br#"{"rust-suites":{}}"#.to_vec()
            ))
            .unwrap()
            .is_empty()
        );
        // The old null-context caller never consumed its unused inventory. Its
        // malformed or missing input must stay unused when not prepared.
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || panic!(
                "legacy inventory read"
            ))
            .unwrap()
            .is_empty()
        );
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Err(
                "missing inventory".into()
            ))
            .unwrap()
            .is_empty()
        );
        assert!(
            prepared_selected_cpu_allowances(false, false, false, || Ok(b"malformed".to_vec()))
                .unwrap()
                .is_empty()
        );
        let initial = scaled_config(
            include_str!("../.config/nextest.toml"),
            1.0,
            Some((Path::new("/fixture/wrapper"), 1.0)),
        )
        .unwrap();
        assert_eq!(initial.matches("run-wrapper").count(), 1);
        assert!(!initial.contains(DETCORE_ALLOCATOR_WRAPPER_NAME));
    }

    #[test]
    fn prepared_inventory_refuses_missing_malformed_and_ambiguous_binary_evidence() {
        assert!(
            prepared_selected_cpu_allowances(
                true,
                false,
                false,
                || Err("missing inventory".into())
            )
            .is_err()
        );
        for bytes in [b"malformed".as_slice(), b"{}".as_slice()] {
            assert!(
                prepared_selected_cpu_allowances(true, false, false, || Ok(bytes.to_vec()))
                    .is_err()
            );
        }
        let target = detcore_allocator_identity();
        let original = allocator_inventory(&target);
        for defect in 0..4 {
            let mut inventory = original.clone();
            match defect {
                0 => inventory["rust-suites"][&target.binary]["binary-id"] = "different".into(),
                1 => inventory["rust-suites"][&target.binary]["binary-path"] = "relative".into(),
                2 => {
                    inventory["rust-suites"][&target.binary]["testcases"][&target.test]["filter-match"]
                        ["status"] = "unknown".into()
                }
                _ => {
                    // A second valid key/id with the same actual executable is
                    // ambiguous even though only one identity is the target.
                    let mut duplicate = inventory["rust-suites"][&target.binary].clone();
                    duplicate["binary-id"] = "other::test".into();
                    duplicate["binary-name"] = "other".into();
                    inventory["rust-suites"]["other::test"] = duplicate;
                }
            }
            let bytes = serde_json::to_vec(&inventory).unwrap();
            assert!(
                prepared_selected_cpu_allowances(true, false, false, || Ok(bytes)).is_err(),
                "defect {defect}"
            );
        }
    }

    #[test]
    fn admitted_wrappers_are_an_exact_complement_with_one_executable_and_independent_scaling() {
        let source = include_str!("../.config/nextest.toml");
        let exact = "package(=hermit-run) & binary_id(=hermit-run::liteinst_allocator) & test(=genuine_detcore_leaf_keeps_scope_free_work_private)";
        let path = "/tmp/a path/it's-$(literal)-wrapper";
        for (multiplier, ordinary, detcore) in [
            (1.0, "22000000", "48000000"),
            (1.25, "28000000", "60000000"),
            (0.01, "1000000", "1000000"),
        ] {
            let rendered = scaled_config_with_allocator(
                source,
                1.0,
                Some((Path::new(path), multiplier)),
                true,
            )
            .unwrap();
            let document = rendered.parse::<DocumentMut>().unwrap();
            assert_eq!(run_wrapper_count(&document, "default").unwrap(), 2);
            assert_eq!(run_wrapper_count(&document, "ci").unwrap(), 0);
            assert_eq!(document["scripts"]["wrapper"].as_table().unwrap().len(), 2);
            let bindings = document["profile"]["default"]["scripts"]
                .as_array_of_tables()
                .unwrap();
            let actual = bindings
                .iter()
                .filter(|rule| rule.contains_key("run-wrapper"))
                .map(|rule| {
                    (
                        rule["filter"].as_str().unwrap(),
                        rule["run-wrapper"].as_str().unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                actual,
                [
                    (format!("!({exact})").as_str(), CPU_WRAPPER_NAME),
                    (exact, DETCORE_ALLOCATOR_WRAPPER_NAME)
                ]
            );
            for (name, budget) in [
                (CPU_WRAPPER_NAME, ordinary),
                (DETCORE_ALLOCATOR_WRAPPER_NAME, detcore),
            ] {
                assert_eq!(
                    wrapper_argv(&document, name),
                    [
                        path,
                        "--cpu-timeout-usec",
                        budget,
                        "--termination-grace-ms",
                        "2000",
                        "--"
                    ]
                );
                assert_eq!(
                    document["scripts"]["wrapper"][name]["command"]["relative-to"].as_str(),
                    Some("none")
                );
                assert_eq!(
                    document["scripts"]["wrapper"][name]["target-runner"].as_str(),
                    Some("within-wrapper")
                );
            }
            assert_eq!(
                document["experimental"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|value| value.as_str() == Some("wrapper-scripts"))
                    .count(),
                1
            );
            assert!(rendered.contains("period = \"180s\""));
        }
    }

    #[test]
    fn larger_allocator_cpu_and_grace_must_fit_every_scaled_finite_wall_bound() {
        let source =
            "[profile.default]\nslow-timeout = { period = \"57s\", terminate-after = 1 }\n";
        // The ordinary 22+2 fits 34. The admitted allocator carries its own
        // 384s wall backstop (8x its 48s CPU cap), checked against its own CPU
        // plus grace, so a short default wall no longer refuses it.
        let short = source.replace("57s", "34s");
        assert!(scaled_config(&short, 1.0, Some((Path::new("/fixture/wrapper"), 1.0))).is_ok());
        assert!(
            scaled_config_with_allocator(
                &short,
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                true
            )
            .is_ok()
        );
        let shorter_override = format!(
            "{source}[[profile.ci.overrides]]\nfilter = \"test(short)\"\nslow-timeout = {{ period = \"34s\", terminate-after = 1 }}\n"
        );
        // The allocator's owned wall rides in the ci overrides too, so the
        // short foreign override no longer bounds it.
        assert!(
            scaled_config_with_allocator(
                &shorter_override,
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                true
            )
            .is_ok()
        );
        for multiplier in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX, 1e12] {
            assert!(
                scaled_config_with_allocator(
                    source,
                    1.0,
                    Some((Path::new("/fixture/wrapper"), multiplier)),
                    true
                )
                .is_err()
            );
        }
        // At CPU multiplier 2.0 the scaled CPU is 64s; the owned 96s wall
        // still exceeds it plus grace, so the config is admitted.
        assert!(
            scaled_config_with_allocator(
                source,
                1.0,
                Some((Path::new("/fixture/wrapper"), 2.0)),
                true
            )
            .is_ok()
        );
        // CPU scaling: 32*1.25 -> 40; the owned wall scales 96*.7 -> 68,
        // above 40+2, so the scaled config is admitted.
        assert!(
            scaled_config_with_allocator(
                source,
                0.7,
                Some((Path::new("/fixture/wrapper"), 1.25)),
                true
            )
            .is_ok()
        );
        assert!(
            scaled_config_with_allocator(
                source,
                1.25,
                Some((Path::new("/fixture/wrapper"), 1.25)),
                true
            )
            .unwrap()
            .contains("period = \"72s\"")
        );
        // A warning-only default (no terminate-after) is not a finite wall
        // bound; with an owned wall selected it now refuses instead of
        // silently dropping the backstop.
        let warning = "[profile.default]\nslow-timeout = { period = \"1s\" }\n";
        assert!(
            scaled_config_with_allocator(
                warning,
                1.0,
                Some((Path::new("/fixture/wrapper"), 1.0)),
                true
            )
            .unwrap_err()
            .contains("finite default timeout")
        );
    }

    #[test]
    fn both_branches_refuse_existing_bindings_and_either_owned_command_collision() {
        for admitted in [false, true] {
            for profile in ["default", "ci"] {
                let source = format!(
                    "[profile.default]\nslow-timeout = {{ period = \"57s\", terminate-after = 1 }}\n[[profile.{profile}.scripts]]\nfilter = \"all()\"\nrun-wrapper = \"other\"\n"
                );
                assert!(
                    scaled_config_with_allocator(
                        &source,
                        1.0,
                        Some((Path::new("/fixture/wrapper"), 1.0)),
                        admitted
                    )
                    .unwrap_err()
                    .contains("already defines")
                );
            }
            for name in [
                CPU_WRAPPER_NAME,
                DETCORE_ALLOCATOR_WRAPPER_NAME,
                DETCORE_CONSTRUCTOR_WRAPPER_NAME,
                STANDALONE_ALLOCATOR_WRAPPER_NAME,
                RENDERED_PROCFS_WRAPPER_NAME,
                DETCORE_STACK_WRAPPER_NAME,
            ] {
                let source = format!(
                    "[profile.default]\nslow-timeout = {{ period = \"57s\", terminate-after = 1 }}\n[scripts.wrapper.{name}]\ntarget-runner = \"within-wrapper\"\ncommand = {{ command-line = [\"/other\"], relative-to = \"none\" }}\n"
                );
                assert!(
                    scaled_config_with_allocator(
                        &source,
                        1.0,
                        Some((Path::new("/fixture/wrapper"), 1.0)),
                        admitted
                    )
                    .unwrap_err()
                    .contains("already defined")
                );
            }
            let duplicate_feature = "experimental = [\"wrapper-scripts\", \"wrapper-scripts\"]\n[profile.default]\nslow-timeout = { period = \"57s\" }\n";
            assert!(
                scaled_config_with_allocator(
                    duplicate_feature,
                    1.0,
                    Some((Path::new("/fixture/wrapper"), 1.0)),
                    admitted
                )
                .is_err()
            );
        }
    }

    #[test]
    fn exact_allocator_admission_does_not_enroll_hermit_in_regular_calibration() {
        let inventory =
            serde_json::to_vec(&allocator_inventory(&detcore_allocator_identity())).unwrap();
        assert_eq!(
            prepared_selected_cpu_allowances(true, false, false, || Ok(inventory.clone()))
                .unwrap()
                .len(),
            1
        );
        let (_, context, _) = budget_fixture();
        assert!(
            resolve_budgets(
                &inventory,
                context,
                None,
                1,
                0,
                BudgetMultipliers {
                    cpu: 1.0,
                    wall: 1.0
                },
                &[],
            )
            .unwrap_err()
            .contains("regular calibration cannot cover the hermit package")
        );
        // The 32s formula bound over the quiet-host maximum (20_754_169us)
        // was censored repeatedly inside full validates, so the cap is the
        // conservative ceil(1.5 * 32) over that censored observation, not
        // a formula bound over a completed maximum.
        assert_eq!(DETCORE_ALLOCATOR_CPU_SECONDS, 48);
        assert_eq!(
            DETCORE_ALLOCATOR_WALL_SECONDS,
            8 * DETCORE_ALLOCATOR_CPU_SECONDS
        );
    }
}
