/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Regression coverage for signals interrupting a blocked futex wait
//! (https://github.com/rrnewton/hermit/issues/3146).
//!
//! Linux interrupts a blocking `FUTEX_WAIT` when a signal with a handler is
//! delivered. An untimed wait restarts under `SA_RESTART`; a timed wait
//! returns `EINTR` even under `SA_RESTART`. Each case below runs the guest in
//! `tests/c/external_signal_interrupt.c` under the ptrace backend and asserts
//! the guest's single deterministic `RESULT` line.
//!
//! A signal that is ignored, blocked, or ignored by default must not end a
//! wait: `poll`, `epoll_wait`, `select`, and a timed futex wait then run to
//! their 300 ms deadline.
//!
//! Nor does a SIGTSTP, SIGTTIN, or SIGTTOU left at its default action end a
//! `poll` with a timeout or a timed `FUTEX_WAIT`, because Detcore restarts those
//! two calls with their relative timeout re-armed. In an orphaned process group
//! Linux discards such a signal and restarts the call with its original
//! deadline, so these calls still return at 300 ms, and the other waits restart
//! with their deadline kept or, for `epoll_wait`, return EINTR.
//!
//! Signal dispositions belong to the whole process, so a sibling can change
//! one while a waiter is parked. The disposition that counts is the one in
//! force when the signal arrives, not the one when the wait began: a signal
//! caught after the wait parked ends it near the 100 ms send, and one ignored
//! after the wait parked leaves it running to its original deadline.
//!
//! A gated wait (a futex wait, `poll` or `epoll_wait`) holds a caught SIGCHLD
//! until the call returns, and the handler runs then, unless the scheduler
//! sent that SIGCHLD to the waiting thread at a commit point: the SIGCHLD of a
//! child that calls `exit_group`, is SIGKILLed, or whose last thread calls
//! `exit`, which its child-exit timer sends, ends the wait with EINTR, as on
//! Linux (https://github.com/rrnewton/hermit/issues/4005,
//! https://github.com/rrnewton/hermit/issues/3994,
//! https://github.com/rrnewton/hermit/issues/3895). The kernel also posts
//! SIGCHLD at host-timed moments, so any other SIGCHLD is held; this gives up
//! that part of https://github.com/rrnewton/hermit/issues/3146 until Reverie
//! reports every delivery it holds. The `held` cells assert both: in precise
//! mode the exit of the child ends the wait near 100 ms, while in polling
//! mode, where the waiter is not the thread the scheduler sends the signal
//! to, the wait runs to its 300 ms deadline or its wakeup, with the handler
//! run by the `RESULT` line. `select` and the `select`
//! system call are not gated, so a caught SIGCHLD still ends them with EINTR,
//! as on Linux.
//!
//! A child's SIGCHLD is queued on its parent process and taken by one thread
//! that does not block it; Linux offers it first to the thread that forked the
//! child. The role cells give the waiter a sibling that does not block SIGCHLD
//! and check both the waiter's result and which thread's handler ran. A
//! runnable sibling that forks the child takes the signal, and the waiter keeps
//! waiting to its original deadline or its wakeup. A sibling that forks the
//! child and then parks in a wait of its own takes it, and its wait ends with
//! EINTR (https://github.com/rrnewton/hermit/issues/4005).
//! A waiting main thread that forks the child while a sibling spins takes it,
//! and its wait ends with EINTR, as on Linux
//! (https://github.com/rrnewton/hermit/issues/4304).
//!
//! Every cell with only Hermit-internal senders runs under strict verification
//! (`--verify --verify-strict`) and requires a matched strict report.
//!
//! The watchdog lives in this host process, as in
//! `waitid_signal_interrupt.rs`: a dedicated thread drains Hermit's stderr
//! while this thread polls the process, the guest's stdout file, and an
//! independent wall-clock deadline. A lost interruption is a hang, so each
//! run must print `RESULT` within `RESULT_BOUND` of `READY`.
//!
//! Each guest run's CPU is bounded in phases (`PhaseClock`): a startup,
//! `STARTUP_CPU_BOUND`, and the rest of the run, `RESULT_CPU_BOUND`. Where the
//! guest's stdout streams, the startup ends at its `READY` line, or, for a
//! guest mode that prints none (`ReadyLine::Never`), at the first sight of its
//! process, and the rest ends at `RESULT`; such a guest's teardown after
//! `RESULT`, until Hermit exits, has a phase of its own, `POST_RESULT_CPU_BOUND`,
//! and a guest so declared that prints `READY` fails the cell by name. Such a
//! guest can live less than one reading of the tree, so the kernel's own record
//! of its exec, which no reading can miss, is a sight of it too (`ExecWitness`);
//! a cell whose guest neither shows fails as never seen. Under
//! `--verify`, Hermit writes the guest's stdout only after both runs and their
//! comparison, so readings of the cell's process tree mark the phases instead:
//! each run's startup ends at the first sight of its guest process (by
//! argv[0]), its rest when none of its processes is alive, and a compare
//! phase, `COMPARE_CPU_BOUND`, runs from then until Hermit exits. Hermit's run
//! lines are checked for order and count; a missing or misplaced one, or a run
//! whose guest process was never seen, fails the cell by name. A guest can live
//! less than one reading, so a reading is not the only sight of it: Hermit
//! writes each run's INFO log to a file (`--keep-logs`), and a run whose log
//! holds a syscall that a guest thread completed was seen (`VerifyLogs`). After
//! a match Hermit deletes run 2's log and keeps run 1's, so the verdict on a
//! run 2 that no reading saw waits for Hermit's verdict on the comparison
//! (`HeldRunTwo`), while its line reaches the clock on time: a match, which
//! compares every INFO record, with run 1's kept log showing a guest syscall,
//! is the sight of it. Only a run that no reading saw and that neither its log
//! nor that match shows fails as never seen.
//!
//! External cells send `SIGUSR1` from this host process, which is outside
//! Hermit's deterministic schedule; the `usr2` cells add `SIGUSR2`, and the
//! external-SIGCHLD cells send a caught `SIGCHLD` instead, to a guest that never
//! had a child, reaped one, or has a live one. Linux ends `select` with EINTR
//! for it in all three. Every such trial runs the guest through a symlink in a
//! fresh directory, so the guest is found by its exact `argv[0]`.
//!
//! Not covered here:
//! - An external signal to a precise-mode futex waiter: with no in-guest waker
//!   Hermit's deadlock detector ends the run before the signal can arrive.
//! - External signals to blocked `wait4`/`waitid`. Those still do not observe
//!   a host-queued signal; that is a separate defect in the same issue.
//! - A caught SIGCHLD sent from outside Hermit to a gated wait. It is held until
//!   the call returns, like every SIGCHLD (above), where Linux returns EINTR at
//!   once; Hermit main did not end `poll` or `epoll_wait` for it either. Only
//!   the select waits, which are not gated, are asserted above.
//! - The `spin` role in polling mode. Between probes a polling waiter blocks
//!   every signal, so the running sibling takes the SIGCHLD that Linux gives the
//!   waiting thread that forked the child.
//! - LiteInst. LiteInst now runs only in-guest, and the in-guest run refuses
//!   `--verify` and a guest signal handler other than `SIG_DFL` or `SIG_IGN`
//!   (https://github.com/rrnewton/reverie/issues/243). Every cell here needs one
//!   or the other: each cell with only Hermit-internal senders runs under
//!   `--verify`, and each external cell catches the signal it is sent. The
//!   LiteInst cells are restoration targets
//!   (https://github.com/rrnewton/hermit/issues/3745).
//! - A default SIGTSTP, SIGTTIN, or SIGTTOU in a process group that is not
//!   orphaned. Linux stops the process when the signal arrives; Detcore lets a
//!   `poll` with a timeout or a timed `FUTEX_WAIT` run to its end first, and the
//!   process stops when the call returns, as on hermit main.
//! - The terminal's signals other than SIGHUP and SIGWINCH. Once the guest may
//!   have a terminal, Hermit holds every signal a terminal sends until a gated
//!   wait returns: SIGINT, SIGQUIT, and SIGTSTP for the interrupt, quit, and
//!   suspend characters, and SIGTTIN and SIGTTOU for a background read or
//!   write, as well as the SIGHUP and SIGWINCH cells assert. Only the Detcore
//!   unit tests assert those five. Typing an interrupt or quit character also
//!   signals Hermit, which is in the same foreground process group.

#[path = "common/hermit_binary.rs"]
mod hermit_binary;

#[path = "common/process_tree.rs"]
mod process_tree;

use std::cell::Cell;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Seek;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// Limits are CPU-primary (owner rule, 2026-11-01): wall bounds below are
/// hang backstops only, at 8x the former wall-primary bounds (watchdog
/// capped at 600 s). Donor job eb64ff5f (2026-11-05, load ~980) failed a
/// cell whose Hermit startup passed the old 52 s test wall budget while
/// descheduled. CPU basis, measured 2026-11-05 locally: the failing
/// eight-cell test takes 10.2 s CPU in total (~1.3 s per cell, guest compile
/// 0.44 s included in the first cell's process), and every cell measured on
/// 2026-10-05, startup, both strict-verification runs and exit included,
/// took under 3 s wall on an unloaded host.
/// Wall backstop on one whole cell, from starting Hermit to its exit.
const WATCHDOG_BACKSTOP: Duration = Duration::from_secs(600);
/// CPU bound on one whole cell (Hermit's whole process group): the startup
/// and result phases' bounds together (see `PHASE_CPU_BACKSTOP`).
const CELL_CPU_BOUND: Duration = Duration::from_secs(40);
/// The host-CPU bound on each guest-run phase below (`PhaseClock`) is a
/// LIVELOCK BACKSTOP, not a measure of the work: a completed deterministic
/// cell's work is bounded, load-invariantly, by Hermit's counted work
/// (`CellCounts`, `SCHED_TURNS_BOUND`, `SYSCALLS_BOUND`), which Hermit writes
/// when it exits. A run that never finishes is caught only by these
/// backstops, as is every cell with no counted bound (see
/// `SCHED_TURNS_BOUND`). Host CPU time is not load-invariant
/// for these ptrace-heavy cells. Measured 2026-12-08 in the validation pinned
/// root, with the two inherited-terminal tests
/// (`ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_*_in_a_namespace`),
/// per cell, as the CPU its process tree used:
/// - alone: median 1.3 s, max 2.15 s, every run passing;
/// - 16 concurrent copies of each (32 processes, host load 35-39): median 1.58
///   s, max 2.60 s, every run passing;
/// - 48 concurrent copies of each (96 processes, load 40-43, most of it system
///   time): median 2.9 s, max 4.31 s among passing cells, and 22 of the 96
///   copies stopped by the former 4 s result bound at 4.00-4.05 s, so the worst
///   under that load is above 4 s and was cut off there, not measured.
///
/// A full validation runs at a higher load than that (about 110), where the
/// inflation is larger still. 20 s is about 4.6x the truncated worst and
/// leaves room for that load; it stays a livelock backstop because a
/// livelocked cell exceeds 20 s as surely as 4 s, and the phases still nest in
/// `CELL_CPU_BOUND` and `TEST_CPU_BUDGET`.
const PHASE_CPU_BACKSTOP: Duration = Duration::from_secs(20);
/// Livelock backstop (`PHASE_CPU_BACKSTOP`) on a guest run's startup
/// (`PhaseClock`): from starting Hermit to the guest's `READY` line, or to the
/// first sight of its process for a guest that prints none; under `--verify`,
/// from the start of each run to the first sight of its guest process.
const STARTUP_CPU_BOUND: Duration = PHASE_CPU_BACKSTOP;
/// Livelock backstop (`PHASE_CPU_BACKSTOP`) on the rest of a guest run
/// (`PhaseClock`): from the end of its startup to the guest's `RESULT` line;
/// under `--verify`, until none of the run's guest processes is alive.
const RESULT_CPU_BOUND: Duration = PHASE_CPU_BACKSTOP;
/// Under `--verify`, livelock backstop (`PHASE_CPU_BACKSTOP`) from the exit of
/// run 2's guest processes until Hermit exits: the comparison of the two runs
/// and the output it then writes (`PhaseClock`).
const COMPARE_CPU_BOUND: Duration = PHASE_CPU_BACKSTOP;
/// For a streaming guest that prints no `READY` (`ReadyLine::Never`), livelock
/// backstop (`PHASE_CPU_BACKSTOP`) from its `RESULT` line until Hermit exits:
/// the guest's teardown and Hermit's exit (`PhaseClock`).
const POST_RESULT_CPU_BOUND: Duration = PHASE_CPU_BACKSTOP;
/// The load-invariant bound on one deterministic run's work, from Hermit's own
/// `--summary-json` (`CellCounts`): about 1.5x the largest count over every
/// cell with no external signal, measured 2026-12-08 in the validation pinned
/// root (224 such cells; sched_turns 12 to 3690, median 410; syscalls 52 to
/// 196, median 78). The counts are fixed for a given guest build, environment
/// and Hermit, not across environments: two full runs there gave the same
/// counts for every cell label (compared as a multiset per label, 186 labels),
/// while the same cells built and run directly on a host gave at most 3688
/// turns and 173 syscalls, and at least 10 and 46. One ceiling for every cell
/// is a coarse runaway detector: a median cell can grow about 13x before it
/// trips. A deterministic cell that succeeds without writing its counts fails
/// by name (`counted_work_failure`). A cell with an external signal is timed
/// by this host process, so its counts differ from run to run; it is bounded
/// by the phase backstops alone, as are the two inherited-terminal tests,
/// whose own launcher reads no run summary.
const SCHED_TURNS_BOUND: u64 = 5_535;
/// See `SCHED_TURNS_BOUND`.
const SYSCALLS_BOUND: u64 = 294;
/// One test's total CPU budget across all of its cells (children's CPU).
/// At the owner rule's 60 s cap, because one budget serves every test in
/// this file and the largest cell matrices run far more cells than the
/// eight-cell test measured above.
const TEST_CPU_BUDGET: Duration = Duration::from_secs(60);
/// CPU budget for compiling the guest (measured 0.44 s, above).
const GUEST_COMPILE_CPU: Duration = Duration::from_secs(2);
/// Wall backstop on the span `STARTUP_CPU_BOUND` bounds: 8x the former 20 s
/// wall-primary bound.
const STARTUP_BOUND: Duration = Duration::from_secs(160);
/// The per-test wall kill in `.config/nextest.toml` (57 s), before the runner
/// scales it by `HERMIT_TEST_WALL_TIMEOUT_MULTIPLIER`.
const NEXTEST_WALL_KILL: Duration = Duration::from_secs(57);
/// Wall time kept free below that kill for this harness to stop Hermit, reap
/// it, and report which cell and phase ran out of time.
const REPORT_MARGIN: Duration = Duration::from_secs(5);
/// Wall backstop on the span `RESULT_CPU_BOUND` bounds: 8x the former 20 s
/// wall-primary bound. A lost interruption that spins is caught by that CPU
/// backstop and one that hangs idle by this wall backstop; a completed
/// deterministic cell's work is bounded by its counts (`SCHED_TURNS_BOUND`).
/// None of them is a timing assertion, which the `ELAPSED` windows below make
/// on Hermit's virtual clock. Every passing run measured on 2026-09-28
/// finished in under 3 s.
const RESULT_BOUND: Duration = Duration::from_secs(160);
/// Wall backstop on the span `COMPARE_CPU_BOUND` bounds: the 160 s of
/// `STARTUP_BOUND`, under which this span fell before.
const COMPARE_BOUND: Duration = Duration::from_secs(160);
/// Wall backstop on the span `POST_RESULT_CPU_BOUND` bounds: the 160 s of
/// `STARTUP_BOUND`, under which this span fell before.
const POST_RESULT_BOUND: Duration = Duration::from_secs(160);
/// Wall-clock delay between `READY` and the external signal, so the guest has
/// entered the blocking call. An early signal cannot make a broken Hermit pass:
/// the handler would run first and the wait would then block with no waker.
const EXTERNAL_SIGNAL_DELAY: Duration = Duration::from_millis(500);
const EXTERNAL_TRIALS: usize = 10;
const MAX_DIAGNOSTIC_LINES: usize = 2_000;

const EINTR_FUTEX: &str = "RESULT call=futex ret=-1 errno=EINTR handler=1";
/// Guest calls that wait for fd readiness.
const READINESS_CALLS: [&str; 4] = ["poll", "epoll", "select", "rawselect"];
/// The guest's timeout for a wait that a signal must not end.
const QUIET_TIMEOUT_MS: u64 = 300;
/// Virtual-time slack allowed past that deadline before the wait returns.
/// Every must-not-wake cell measured on 2026-09-29 returned at 300-302 ms. A
/// wait that a signal at 100 ms restarts with a fresh 300 ms timeout returns
/// near 400 ms, so the slack must stay well below 100 ms to catch it.
const QUIET_OVERSHOOT_MS: u64 = 50;
/// When the guest's in-Hermit senders send their signal, after the wait began.
const SIGNAL_DELAY_MS: u64 = 100;
/// Slack past `SIGNAL_DELAY_MS` for a wait the signal must end. Natively these
/// waits return at 100-101 ms (measured 2026-09-29). A wait the signal did not
/// end returns at its 300 ms timeout or later, far outside this window.
const WAKE_SLACK_MS: u64 = 100;
/// Lower bound on a wake by a child's exit (`exit`), by the `tstp` cells'
/// sender, and by the `thread` and `process` senders of the restart cells. The
/// guest takes its start stamp before it starts any sender, so each sender's
/// 100 ms sleep begins after the stamp. Until round 7 of
/// https://github.com/rrnewton/hermit/pull/3361 the stamp came after the forks,
/// the thread creation, `READY` and the epoll setup, these wakes read about
/// 1 ms short of 100 ms (99 ms measured on 2026-09-29 and 2026-10-03), and this
/// floor was 90 ms.
const EXIT_WAKE_FLOOR_MS: u64 = 100;
/// Strict-verified repetitions of each child-exit SIGCHLD cell. The kernel also
/// posts its own SIGCHLD for the exit at a host-timed moment, so a single
/// matched pair of runs is weak evidence that the result ignores it.
const SIGCHLD_TRIALS: usize = 3;
/// A role cell's SIGCHLD handler ran once, on the sibling.
const HANDLED_BY_SIBLING: &str = "HANDLER main=0 sibling=1";
/// A role cell's SIGCHLD handler ran once, on the main thread.
const HANDLED_BY_MAIN: &str = "HANDLER main=1 sibling=0";
/// When the steal role's untimed wait ends: the sibling forks at 100 ms and
/// wakes the futex 100 ms after the handler ran. Measured at 202-205 ms on
/// 2026-09-29, on both backends and in both futex modes.
const STEAL_WAKE_MS: u64 = 2 * SIGNAL_DELAY_MS;
/// Upper bound on the spin role's wake. Natively the wait ends with EINTR at
/// the child's death, about 100 ms in. Under Hermit it ends with EINTR too, at
/// 454-455 ms for all six spin cells (2026-10-14), because the spinning
/// sibling runs in timeslices of virtual time that the child's wake and exit
/// wait for. Before round 9 of
/// https://github.com/rrnewton/hermit/pull/3361 it ended so at 450-652 ms on
/// 2026-09-29 and at 454-656 ms on 2026-10-05.
const SPIN_WAKE_BOUND_MS: u64 = 1_000;
/// The guest's timeout for a `timed` futex wait outside the must-not-wake
/// options: 10 s, far beyond every signal and wake in the cell.
const LONG_TIMEOUT_MS: u64 = 10_000;
// A timed spin cell that ends within its wake bound cannot have reached its
// timeout, so its EINTR is the SIGCHLD's.
const _: () = assert!(SPIN_WAKE_BOUND_MS < LONG_TIMEOUT_MS);
/// When a wait that the signal interrupted near 100 ms and that Linux then
/// restarted ends: 100 ms after the signal, when the `thread` sender wakes the
/// futex or the `process` sender's child exits. A wait that returned at the
/// signal instead reads near 100 ms, below this window.
const RESTARTED_WAKE_MS: std::ops::Range<u64> =
    SIGNAL_DELAY_MS + EXIT_WAKE_FLOOR_MS..2 * SIGNAL_DELAY_MS + WAKE_SLACK_MS;
/// Upper bound on when the handler of a signal that interrupted a child wait
/// first ran: midway between the child's signal near 100 ms and its exit near
/// 200 ms. A handler that ran only after the wait returned reads near 200 ms.
const HANDLED_BEFORE_EXIT_MS: u64 = SIGNAL_DELAY_MS + SIGNAL_DELAY_MS / 2;
/// Trials in the guest's `sigsuspend creator` mode (`CREATOR_TRIALS` in the
/// guest).
const CREATOR_TRIALS: usize = 6;
/// Trials in the guest's `poll pdeathchld`, `poll pdeathusr1`, `poll exitusr1`, `poll stophup`,
/// `poll hupopen` and `poll hupctty` modes (`PDEATH_TRIALS` in the guest).
const PDEATH_TRIALS: usize = 3;
/// Unverified strict runs of a parent-death cell; each must match.
const PDEATH_RUNS: usize = 3;
/// Trials in the guest's `racing` mode (`RACING_TRIALS` in the guest).
const RACING_TRIALS: usize = 6;
/// Part of the INFO line Hermit's scheduler logs when a signal is delivered to a
/// thread that sleeps outside its run queue, here the creator in
/// `rt_sigsuspend` (`[dtid N] signal S armed signaled background thread`, in
/// detcore/src/scheduler.rs).
const SIGNALED_BACKGROUND_ARMED: &str = "armed signaled background thread";
/// Part of the INFO line it logs when it later orders that thread's
/// continuation at a fixed point of the schedule (`[step2] Reschedule signaled
/// background dtid`).
const SIGNALED_BACKGROUND_RELEASED: &str = "Reschedule signaled background dtid";

static GUEST: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Copy, Debug)]
enum FutexMode {
    Precise,
    Polling,
}

struct GuestRun {
    status: ExitStatus,
    stdout: String,
    stderr: String,
    /// The strict verification report, for a cell run under `--verify`.
    verify_report: Option<serde_json::Value>,
    /// Hermit's INFO log, for a cell run with `Observe::InfoLog`.
    info_log: Option<String>,
    /// Hermit's counted work, when the run wrote its summary.
    counts: Option<CellCounts>,
}

/// How a cell is observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observe {
    /// Strict verification for a cell with no external signal; for a cell with
    /// an external signal, one plain run.
    Default,
    /// One run, not verified, that writes Hermit's INFO log to a file and keeps
    /// it in `GuestRun::info_log`. A run under `--verify` does not print its INFO
    /// messages, so a test that counts a scheduler INFO line needs this run as
    /// well as the strict-verified one.
    InfoLog,
}

impl GuestRun {
    fn result_line(&self) -> Option<&str> {
        self.stdout.lines().find(|line| line.starts_with("RESULT "))
    }

    fn describe(&self) -> String {
        format!(
            "status={:?}\nverify report: {:?}\nguest stdout:\n{}\nhermit stderr:\n{}",
            self.status, self.verify_report, self.stdout, self.stderr
        )
    }

    /// The `ELAPSED ms=` value a must-not-wake, disposition-change, or
    /// child-exit cell prints.
    fn elapsed_ms(&self) -> Option<u64> {
        self.stdout
            .lines()
            .find_map(|line| line.strip_prefix("ELAPSED ms="))
            .and_then(|value| value.parse().ok())
    }

    /// The first guest stdout line that starts with `prefix`.
    fn line(&self, prefix: &str) -> Option<&str> {
        self.stdout.lines().find(|line| line.starts_with(prefix))
    }

    /// The `ms=` value of the fork role's `SIBLING` line.
    fn sibling_ms(&self) -> Option<u64> {
        self.line("SIBLING ")
            .and_then(|line| line.rsplit_once(" ms="))
            .and_then(|(_, value)| value.parse().ok())
    }

    /// The `HANDLED_AT ms=` value a `restart` child-wait cell prints: when the
    /// handler first ran, after the wait began, or -1 if it never ran.
    fn handled_at_ms(&self) -> Option<i64> {
        self.stdout
            .lines()
            .find_map(|line| line.strip_prefix("HANDLED_AT ms="))
            .and_then(|value| value.parse().ok())
    }
}

fn build_root() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("external-signal-interrupt-{}", std::process::id()))
}

/// The guest binary, compiled on first use within the test's budgets, which
/// start here if no cell has started them (`test_wall_deadline`): a stalled
/// compiler fails with this harness's report instead of reaching the runner's
/// kill. The compiler is a supervised child that is killed and reaped when
/// its CPU budget (primary) or the test's wall backstop runs out. Under
/// Cargo's harness, where tests share the process, a test that finds
/// another test compiling waits for that compilation, which its own test's
/// budgets bound.
fn guest() -> &'static Path {
    let deadline = test_wall_deadline();
    GUEST.get_or_init(|| {
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli should be inside the repository");
        let root = build_root();
        fs::create_dir_all(&root).expect("failed to create guest build directory");
        // The guest must not live under /tmp: Hermit replaces guest /tmp with
        // an isolated directory, making a host /tmp fixture invisible.
        let guest = root.join("external_signal_interrupt");
        let source = repository.join("tests/c/external_signal_interrupt.c");
        // Nextest runs every test in a process of its own, so each test
        // compiles the guest. Each compiles into a file of its own and renames
        // it into place: rename(2) replaces the name atomically, so no test
        // executes a binary that another test's compiler is still writing, and
        // a guest that is already running keeps the copy it started from.
        let partial = root.join(format!(
            "external_signal_interrupt.{}.partial",
            std::process::id()
        ));
        // The compiler's diagnostics go to a file, not a pipe, so a compiler
        // that writes more than a pipe holds never blocks while it is polled.
        let diagnostics_path = root.join(format!(
            "external_signal_interrupt.{}.stderr",
            std::process::id()
        ));
        let diagnostics =
            fs::File::create(&diagnostics_path).expect("failed to create the compiler's stderr");
        let mut command = Command::new("cc");
        command
            .args(["-O2", "-std=c11", "-Wall", "-Wextra", "-Werror", "-pthread"])
            .arg(&source)
            .arg("-o")
            .arg(&partial)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(diagnostics))
            .process_group(0);
        let (mut compiler, compiler_tree) = CellTree::spawn(&mut command)
            .unwrap_or_else(|error| panic!("failed to start the guest's compiler: {error}"));
        let status = loop {
            match compiler.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let cpu = compiler_tree.cpu();
                    if Instant::now() < deadline
                        && cpu.as_ref().is_ok_and(|cpu| *cpu < GUEST_COMPILE_CPU)
                    {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    // Over budget, past the backstop, or its CPU unreadable:
                    // stop the compiler's whole tree first, then report.
                    compiler_tree.kill(&mut compiler);
                    let reaped = compiler.wait();
                    let used = match &cpu {
                        Ok(cpu) => format!("{:.2}s CPU used", cpu.as_secs_f64()),
                        Err(why) => format!("its CPU could not be read: {why}"),
                    };
                    panic!(
                        "compiling {} did not finish within its {:.1}s CPU budget \
                         ({used}, its tree found by {}) or the test's wall backstop; \
                         the compiler was killed and reaped ({reaped:?})",
                        source.display(),
                        GUEST_COMPILE_CPU.as_secs_f64(),
                        compiler_tree.describe(),
                    );
                }
                Err(error) => panic!("failed to wait for the guest's compiler: {error}"),
            }
        };
        assert!(
            status.success(),
            "failed to compile {} ({status}; its tree found by {})\nstderr:\n{}",
            source.display(),
            compiler_tree.describe(),
            fs::read_to_string(&diagnostics_path).unwrap_or_default(),
        );
        let _ = fs::remove_file(&diagnostics_path);
        fs::rename(&partial, &guest).unwrap_or_else(|error| {
            panic!(
                "failed to move the guest from {} to {}: {error}",
                partial.display(),
                guest.display()
            )
        });
        guest
    })
}

enum StderrEvent {
    Line(String),
    Error(String),
    Eof,
}

/// The runner's wall-clock timeout multiplier, which also scales its per-test
/// wall kill, read the way `ci/manifest-plan/src/timeouts.rs` reads it: unset is
/// 1, and anything else must be a finite number greater than zero.
fn wall_timeout_multiplier() -> f64 {
    const NAME: &str = "HERMIT_TEST_WALL_TIMEOUT_MULTIPLIER";
    match std::env::var(NAME) {
        Err(std::env::VarError::NotPresent) => 1.0,
        Ok(text) => match text.parse::<f64>() {
            Ok(value) if value.is_finite() && value > 0.0 => value,
            _ => panic!("{NAME} must be a finite number greater than zero, got {text:?}"),
        },
        Err(std::env::VarError::NotUnicode(_)) => panic!("{NAME} must be valid UTF-8"),
    }
}

/// One test's former wall budget for all of its cells: the runner's scaled
/// per-test wall kill, less `REPORT_MARGIN`. It now only sizes the wall
/// backstop (8x it); `TEST_CPU_BUDGET` is the primary test limit.
fn test_wall_budget() -> Duration {
    NEXTEST_WALL_KILL
        .mul_f64(wall_timeout_multiplier())
        .saturating_sub(REPORT_MARGIN)
}

/// CPU time of this process's waited-for children (Hermit cells and the
/// guest compiler are reaped before this is read at a cell boundary).
fn children_cpu() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_CHILDREN) failed");
    let tv = |tv: libc::timeval| Duration::new(tv.tv_sec as u64, (tv.tv_usec as u32) * 1_000);
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

/// The CPU this thread has used, user and system (`RUSAGE_THREAD`): what the
/// harness itself spends, for example on a reading of a cell's tree.
fn thread_cpu() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_THREAD) failed");
    let tv = |tv: libc::timeval| Duration::new(tv.tv_sec as u64, (tv.tv_usec as u32) * 1_000);
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

/// Clock ticks per second (`_SC_CLK_TCK`), the unit of `/proc/<pid>/stat`'s
/// times.
fn clock_ticks_per_second() -> u64 {
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if tck > 0 { tck as u64 } else { 100 }
}

/// The fields of `/proc/<pid>/stat` this file reads.
struct ProcStat {
    comm: String,
    ppid: u32,
    /// utime + stime, in clock ticks.
    own_ticks: u64,
    /// cutime + cstime, the CPU of its waited-for descendants, in clock ticks.
    reaped_ticks: u64,
    /// When it started, in clock ticks after boot.
    start: u64,
    /// Its state: `Z` for a zombie (exited, not yet reaped), `X` for dead.
    state: char,
}

/// Whether the process `pid` that started at `start` (clock ticks after boot)
/// is still alive: its `/proc/<pid>/stat` shows the same start time, so the
/// pid was not reused, in a state other than Z (a zombie, exited but not yet
/// reaped: its parent, a child subreaper or the pid namespace's init, may
/// reap it only later) or X (dead). Z means the whole process exited only
/// for a single-threaded process, such as the `sleep` probe: a
/// multi-threaded leader can show Z while its other threads still run.
fn process_alive(pid: u32, start: u64) -> bool {
    proc_stat(pid).is_some_and(|stat| stat.start == start && !matches!(stat.state, 'Z' | 'X'))
}

/// `pid`'s `/proc/<pid>/stat`, or `None` once it has gone. A field that does
/// not parse reads as 0, as it always has here.
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    if fields.len() < 15 {
        return None;
    }
    let field = |i: usize| -> u64 { fields.get(i).and_then(|f| f.parse().ok()).unwrap_or(0) };
    let comm = match stat.find('(') {
        Some(open) if open < close => stat[open + 1..close].to_string(),
        _ => String::new(),
    };
    Some(ProcStat {
        comm,
        ppid: u32::try_from(field(1)).unwrap_or(0),
        own_ticks: field(11).saturating_add(field(12)),
        reaped_ticks: field(13).saturating_add(field(14)),
        start: field(19),
        state: fields[0].chars().next().unwrap_or('?'),
    })
}

/// Every live process's pid and parent pid, from one scan of `/proc`.
fn parent_table() -> Result<Vec<(u32, u32)>, String> {
    parent_table_in(Path::new("/proc"))
}

/// `parent_table` from the directory `proc_dir`. A scan that cannot read it,
/// or whose table does not list this process, fails by name: an empty table
/// would make a walk see its root alone.
fn parent_table_in(proc_dir: &Path) -> Result<Vec<(u32, u32)>, String> {
    let entries = match fs::read_dir(proc_dir) {
        Ok(entries) => entries,
        Err(error) => {
            return Err(format!(
                "cannot scan {} for the cell's processes: {error}",
                proc_dir.display()
            ));
        }
    };
    let table: Vec<(u32, u32)> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, proc_stat(pid)?.ppid)))
        .collect();
    if !table.iter().any(|&(pid, _)| pid == std::process::id()) {
        return Err(format!(
            "the scan of {} for the cell's processes does not list this process",
            proc_dir.display()
        ));
    }
    Ok(table)
}

/// How a walk of a process tree finds each process's children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildDiscovery {
    /// `/proc/<pid>/task/*/children` (`CONFIG_PROC_CHILDREN`).
    ChildrenFiles,
    /// Each process's parent, from a scan of all of `/proc`: for a kernel
    /// without `children` files, where a walk of them would see the root alone.
    /// Each reading costs a stat read of every process on the host.
    ParentScan,
}

impl ChildDiscovery {
    /// `ChildrenFiles` if this kernel gives `root`, which must be alive, a
    /// `children` file; otherwise `ParentScan`. A missing file never reads as
    /// a process without children.
    fn for_kernel(root: u32) -> Self {
        if Path::new(&format!("/proc/{root}/task/{root}/children")).exists() {
            Self::ChildrenFiles
        } else {
            Self::ParentScan
        }
    }

    /// The path's name, as a cell's report gives it.
    fn name(self) -> &'static str {
        match self {
            Self::ChildrenFiles => "ChildrenFiles",
            Self::ParentScan => "ParentScan",
        }
    }
}

/// Where a reading of a cell's tree finds the tree's processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreeSource<'a> {
    /// The cell's own cgroup v2 leaf (`CellCgroup`): its `cgroup.procs` lists
    /// exactly the cell's live processes, and its `cpu.stat` is the CPU of
    /// every process the cell has had. Neither read grows with the number of
    /// processes on the host.
    Leaf(&'a CellCgroup),
    /// A walk from the root, finding children as the `ChildDiscovery` says.
    Walk(ChildDiscovery),
}

impl TreeSource<'_> {
    /// The path's name, as a cell's report gives it.
    fn name(&self) -> &'static str {
        match self {
            Self::Leaf(_) => "Cgroup",
            Self::Walk(discovery) => discovery.name(),
        }
    }
}

/// The magic number of a cgroup v2 filesystem (`CGROUP2_SUPER_MAGIC`).
const CGROUP2_SUPER_MAGIC: i64 = 0x6367_7270;

/// A cell's own cgroup v2 leaf, made in this test process's cgroup just before
/// the cell's root process starts. The root joins it before it execs
/// (`CellTree::spawn`) and every process the cell starts inherits it, so the
/// leaf holds exactly the cell's processes: one read of its `cpu.stat` is the
/// CPU of every process the cell has had, exited or alive, and its
/// `cgroup.procs` lists the cell's live processes, at a cost that does not
/// grow with the host's process count. Dropping it kills whatever is still in
/// it (`kill`) and removes it.
#[derive(Debug, PartialEq, Eq)]
struct CellCgroup {
    /// The leaf's directory in the mounted hierarchy.
    dir: PathBuf,
}

impl CellCgroup {
    /// A new, empty leaf in this process's own cgroup v2, or why this host
    /// gives the test none:
    /// - no cgroup v2 hierarchy is mounted at `/sys/fs/cgroup`;
    /// - the mount's view is not this process's (as in a private cgroup
    ///   namespace, where `/proc/self/cgroup` names a path relative to another
    ///   root): the cgroup it names must list this process;
    /// - this process may not create a child cgroup there;
    /// - the kernel has no `cgroup.kill`, the leaf's only way to end the whole
    ///   cell at once.
    fn create() -> Result<Self, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mount = Path::new("/sys/fs/cgroup");
        let mut fs_info: libc::statfs = unsafe { std::mem::zeroed() };
        let mount_c = std::ffi::CString::new("/sys/fs/cgroup").expect("no NUL in a literal");
        // SAFETY: statfs(2) on a NUL-terminated path, into a zeroed struct.
        if unsafe { libc::statfs(mount_c.as_ptr(), &mut fs_info) } != 0 {
            return Err(format!(
                "cannot statfs {}: {}",
                mount.display(),
                std::io::Error::last_os_error()
            ));
        }
        if fs_info.f_type as i64 != CGROUP2_SUPER_MAGIC {
            return Err(format!("{} is not a cgroup v2 hierarchy", mount.display()));
        }
        let own = fs::read_to_string("/proc/self/cgroup")
            .map_err(|error| format!("cannot read /proc/self/cgroup: {error}"))?;
        let parent = own
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or("this process is in no cgroup v2 hierarchy")?;
        let own_dir = mount.join(parent.trim_start_matches('/'));
        let me = std::process::id();
        let procs = own_dir.join("cgroup.procs");
        let listed = fs::read_to_string(&procs)
            .map_err(|error| format!("cannot read {}: {error}", procs.display()))?;
        if !listed
            .split_whitespace()
            .any(|pid| pid.parse::<u32>() == Ok(me))
        {
            return Err(format!(
                "{} does not list this process ({me}): the cgroup v2 hierarchy mounted at {} \
                 is not this process's view",
                procs.display(),
                mount.display()
            ));
        }
        let dir = own_dir.join(format!(
            "esi-cell-{me}-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        let leaf = Self { dir };
        if !leaf.dir.join("cgroup.kill").exists() {
            return Err(format!(
                "{} has no cgroup.kill (Linux 5.14 or later)",
                leaf.dir.display()
            ));
        }
        Ok(leaf)
    }

    /// A `pre_exec` hook by which the child moves itself into the leaf:
    /// writing 0 to `cgroup.procs` moves the writing process. It makes only
    /// async-signal-safe calls (open, write, close), and a join that fails is
    /// not an error here: `CellTree::spawn_with` asks the leaf whether the
    /// root landed (`landed`).
    fn join_hook(&self) -> impl FnMut() -> std::io::Result<()> + Send + Sync + 'static {
        use std::os::unix::ffi::OsStrExt;
        let procs = std::ffi::CString::new(self.dir.join("cgroup.procs").as_os_str().as_bytes())
            .expect("a cgroup path holds no NUL");
        move || {
            // SAFETY: open(2), write(2) and close(2) on a NUL-terminated path
            // and a static byte, all async-signal-safe.
            unsafe {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    libc::write(fd, b"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
            }
            Ok(())
        }
    }

    /// Whether `root`, the process this leaf was made for, is in it: listed in
    /// the leaf's own `cgroup.procs`, or, if it has already gone, shown by the
    /// leaf's CPU, since a leaf no process has entered has used none. Otherwise
    /// why not, by name: the root did not join (the leaf is then empty), or the
    /// leaf could not be read, so whether it joined is unknown.
    fn landed(&self, root: u32) -> Result<(), String> {
        let joined = self
            .procs()
            .and_then(|procs| Ok(procs.contains(&root) || self.cpu()? > Duration::ZERO))
            .map_err(|why| {
                format!(
                    "cannot tell whether the root joined {}: {why}",
                    self.dir.display()
                )
            })?;
        if joined {
            Ok(())
        } else {
            Err(format!("the root did not join {}", self.dir.display()))
        }
    }

    /// The CPU of every process the leaf has held, exited or alive.
    fn cpu(&self) -> Result<Duration, String> {
        let path = self.dir.join("cpu.stat");
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        text.lines()
            .find_map(|line| line.strip_prefix("usage_usec "))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_micros)
            .ok_or_else(|| format!("{} has no usage_usec", path.display()))
    }

    /// The leaf's live processes, each once: `cgroup.procs` may list a pid
    /// twice (a process moved out and back, or a pid recycled while the file
    /// is read).
    fn procs(&self) -> Result<Vec<u32>, String> {
        let path = self.dir.join("cgroup.procs");
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let mut pids = text
            .split_whitespace()
            .map(|pid| {
                pid.parse::<u32>()
                    .map_err(|_| format!("{} lists {pid:?}, not a pid", path.display()))
            })
            .collect::<Result<Vec<u32>, String>>()?;
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }

    /// Whether any process is in the leaf, by the kernel's `cgroup.events`.
    fn populated(&self) -> bool {
        fs::read_to_string(self.dir.join("cgroup.events"))
            .map(|events| events.lines().any(|line| line == "populated 1"))
            .unwrap_or(false)
    }

    /// Kill every process in the leaf at once (`cgroup.kill`).
    fn kill(&self) -> Result<(), String> {
        use std::io::Write;
        let path = self.dir.join("cgroup.kill");
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut file| file.write_all(b"1"))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }
}

impl Drop for CellCgroup {
    /// Remove the leaf. It never kills: a leaf a cell landed in is emptied by
    /// that cell's `CellTree` first, and one it did not land in holds nothing
    /// that is known to be the cell's. A leaf that still holds a process stays,
    /// by name; one that is already gone is removed.
    fn drop(&mut self) {
        match fs::remove_dir(&self.dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "[esi] the cell's cgroup leaf {} was not removed: {error}",
                self.dir.display()
            ),
        }
    }
}

/// A cell's root process, and where a reading finds the rest of its tree.
enum CellTree {
    /// In the cell's own leaf.
    Leaf { root: u32, leaf: CellCgroup },
    /// Found by a walk from the root, with why the cell has no leaf.
    Walk {
        root: u32,
        discovery: ChildDiscovery,
        why: String,
    },
}

impl CellTree {
    /// Spawn `command` as a cell's root, in a cgroup v2 leaf of its own when
    /// this host lets the test make one (`CellCgroup::create`).
    fn spawn(command: &mut Command) -> std::io::Result<(std::process::Child, Self)> {
        Self::spawn_with(command, CellCgroup::create())
    }

    /// `spawn` with the leaf, or the reason there is none, given. The cell
    /// uses the leaf only if the leaf says the root landed in it (`landed`);
    /// otherwise the leaf is removed without a kill (`CellCgroup`'s drop never
    /// kills), and the tree is found as the kernel allows
    /// (`ChildDiscovery::for_kernel`), with the reason kept for the cell's
    /// report.
    fn spawn_with(
        command: &mut Command,
        leaf: Result<CellCgroup, String>,
    ) -> std::io::Result<(std::process::Child, Self)> {
        if let Ok(leaf) = &leaf {
            // SAFETY: the hook makes only async-signal-safe calls.
            unsafe {
                command.pre_exec(leaf.join_hook());
            }
        }
        let child = command.spawn()?;
        let root = child.id();
        let walk = |why: String| Self::Walk {
            root,
            discovery: ChildDiscovery::for_kernel(root),
            why,
        };
        let tree = match leaf {
            Ok(leaf) => match leaf.landed(root) {
                Ok(()) => Self::Leaf { root, leaf },
                Err(why) => walk(why),
            },
            Err(why) => walk(why),
        };
        Ok((child, tree))
    }

    /// The cell's root.
    fn root(&self) -> u32 {
        match self {
            Self::Leaf { root, .. } | Self::Walk { root, .. } => *root,
        }
    }

    /// Where a reading finds the tree's processes.
    fn source(&self) -> TreeSource<'_> {
        match self {
            Self::Leaf { leaf, .. } => TreeSource::Leaf(leaf),
            Self::Walk { discovery, .. } => TreeSource::Walk(*discovery),
        }
    }

    /// The path a reading takes, and why the cell has no leaf if it has none.
    fn describe(&self) -> String {
        match self {
            Self::Leaf { .. } => self.source().name().to_string(),
            Self::Walk { discovery, why, .. } => {
                format!("{} (no cell cgroup: {why})", discovery.name())
            }
        }
    }

    /// The tree's CPU now (`cell_tree_by`).
    fn cpu(&self) -> Result<Duration, String> {
        cell_tree_by(self.root(), None, self.source()).map(|sample| sample.cpu)
    }

    /// The tree's live processes whose argv[0] is exactly `argv0`.
    fn pids_with_argv0(&self, argv0: &Path) -> Result<Vec<libc::pid_t>, String> {
        let sample = cell_tree_by(self.root(), Some(argv0), self.source())?;
        Ok(sample
            .guests
            .iter()
            .map(|&(pid, _)| pid as libc::pid_t)
            .collect())
    }

    /// Kill the whole cell: its leaf at once, or else the root's process
    /// group, which holds the root and every process it started.
    fn kill(&self, child: &mut std::process::Child) {
        match self {
            Self::Leaf { root, leaf } => Self::kill_leaf(*root, leaf),
            Self::Walk { root, .. } => Self::kill_group(*root),
        }
        let _ = child.kill();
    }

    /// Kill everything in `leaf` at once; where `cgroup.kill` cannot be
    /// written, say so and kill `root`'s process group instead.
    fn kill_leaf(root: u32, leaf: &CellCgroup) {
        if let Err(why) = leaf.kill() {
            eprintln!("[esi] {why}; killing the root's process group instead");
            Self::kill_group(root);
        }
    }

    /// Kill `root`'s process group.
    fn kill_group(root: u32) {
        // SAFETY: plain kill(2) on the root's process group.
        unsafe {
            libc::kill(-(root as libc::pid_t), libc::SIGKILL);
        }
    }
}

impl Drop for CellTree {
    /// For a cell in its own leaf, kill whatever is still in the leaf
    /// (`kill_leaf`) and wait (a wall backstop of 10 s) for the kernel to empty
    /// it, so that the leaf's own drop can remove it.
    fn drop(&mut self) {
        if let Self::Leaf { root, leaf } = self {
            if leaf.populated() {
                Self::kill_leaf(*root, leaf);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while leaf.populated() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Visit each process of the tree rooted at `root` once (at most 4096), with
/// its stat, finding children as `discovery` says; or say why the tree could
/// not be found.
fn walk_tree(
    root: u32,
    discovery: ChildDiscovery,
    mut visit: impl FnMut(u32, &ProcStat),
) -> Result<(), String> {
    let parents = match discovery {
        ChildDiscovery::ChildrenFiles => Vec::new(),
        ChildDiscovery::ParentScan => parent_table()?,
    };
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) || seen.len() > 4096 {
            continue;
        }
        let Some(stat) = proc_stat(pid) else {
            continue;
        };
        visit(pid, &stat);
        match discovery {
            ChildDiscovery::ChildrenFiles => {
                let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
                    continue;
                };
                for task in tasks.flatten() {
                    if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                        stack.extend(
                            children
                                .split_whitespace()
                                .filter_map(|text| text.parse::<u32>().ok()),
                        );
                    }
                }
            }
            ChildDiscovery::ParentScan => stack.extend(
                parents
                    .iter()
                    .filter(|&&(_, parent)| parent == pid)
                    .map(|&(child, _)| child),
            ),
        }
    }
    Ok(())
}

/// Visit each process of the tree that `source` finds, once, with its stat;
/// or say why the tree could not be found.
fn visit_tree(
    root: u32,
    source: TreeSource,
    mut visit: impl FnMut(u32, &ProcStat),
) -> Result<(), String> {
    match source {
        // The leaf lists the cell's processes itself: there is nothing to walk.
        TreeSource::Leaf(leaf) => {
            for pid in leaf.procs()? {
                if let Some(stat) = proc_stat(pid) {
                    visit(pid, &stat);
                }
            }
            Ok(())
        }
        TreeSource::Walk(discovery) => walk_tree(root, discovery, visit),
    }
}

/// One reading of a cell's process tree.
struct Sample {
    /// When the walk began, on this process's clock.
    at: Instant,
    /// When the walk began, in clock ticks after boot (the clock of a
    /// `Guest`'s start time).
    tick: u64,
    /// The tree's CPU, as `cell_tree_by` reads it.
    cpu: Duration,
    /// The processes in the tree whose argv[0] is exactly the guest's path.
    guests: Vec<Guest>,
}

/// Read the tree rooted at `root`, finding children as this kernel allows.
fn cell_tree(root: u32, guest_argv0: Option<&Path>) -> Result<Sample, String> {
    cell_tree_by(
        root,
        guest_argv0,
        TreeSource::Walk(ChildDiscovery::for_kernel(root)),
    )
}

/// Read the tree rooted at `root`, finding its processes as `source` says.
///
/// The tree's CPU: for a cell's own leaf, its `cpu.stat`, which counts every
/// process the cell has had, however it ended. For a walk, each live
/// process's own utime+stime, with waited-for descendant CPU (cutime+cstime)
/// taken at the root alone, whose cutime accumulates the whole tree's reaped
/// CPU as exits propagate. Summing cutime at every ancestor instead counts a
/// reaped descendant once per ancestor the walk reads after each reap — the
/// walk is not atomic, and cell teardown cascades exits through it — which
/// inflated the reading and tripped the CPU budget on healthy cells.
///
/// A tree that cannot be found is an error, which the caller reports by name
/// after it has stopped its child.
fn cell_tree_by(
    root: u32,
    guest_argv0: Option<&Path>,
    source: TreeSource,
) -> Result<Sample, String> {
    let at = Instant::now();
    let tick = boot_ticks();
    let want = guest_argv0.map(|path| path.as_os_str().as_encoded_bytes());
    let mut ticks: u64 = 0;
    let mut guests = Vec::new();
    visit_tree(root, source, |pid, stat| {
        // utime, stime for every process; cutime, cstime at the root only.
        ticks = ticks.saturating_add(stat.own_ticks);
        if pid == root {
            ticks = ticks.saturating_add(stat.reaped_ticks);
        }
        if let Some(want) = want
            && let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline"))
            && cmdline.split(|byte| *byte == 0).next() == Some(want)
        {
            guests.push((pid, stat.start));
        }
    })?;
    let cpu = match source {
        TreeSource::Leaf(leaf) => leaf.cpu()?,
        TreeSource::Walk(_) => {
            Duration::from_secs_f64(ticks as f64 / clock_ticks_per_second() as f64)
        }
    };
    Ok(Sample {
        at,
        tick,
        cpu,
        guests,
    })
}

/// The harness's own CPU spent reading a cell's tree (`thread_cpu`), and how
/// many readings it took: the per-reading cost each source has.
#[derive(Clone, Copy, Debug, Default)]
struct ReadingCost {
    readings: u32,
    cpu: Duration,
}

impl ReadingCost {
    /// Take one reading with `read`, adding its own CPU to the cost.
    fn measure<T>(&mut self, read: impl FnOnce() -> T) -> T {
        let before = thread_cpu();
        let reading = read();
        self.readings += 1;
        self.cpu += thread_cpu().saturating_sub(before);
        reading
    }
}

impl std::fmt::Display for ReadingCost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let each = if self.readings == 0 {
            Duration::ZERO
        } else {
            self.cpu / self.readings
        };
        write!(
            f,
            "{} readings, {:.3} ms harness CPU each",
            self.readings,
            each.as_secs_f64() * 1e3
        )
    }
}

/// Take one reading of the cell's tree and give it to `phases`: the tree's
/// CPU, or why the tree could not be read. The reading's own CPU goes to
/// `cost`.
fn take_reading(
    phases: &mut PhaseClock,
    root: u32,
    guest_argv0: Option<&Path>,
    source: TreeSource,
    cost: &mut ReadingCost,
) -> Result<Duration, String> {
    let sample = cost.measure(|| cell_tree_by(root, guest_argv0, source))?;
    phases.observe_tree(sample.at, sample.tick, sample.cpu, &sample.guests);
    Ok(sample.cpu)
}

/// Data pages in each CPU's ring of the exec witness (`ExecWitness`): 16 KiB,
/// room for 512 records of the largest kind it holds (`WITNESS_MAX_RECORD`).
const WITNESS_DATA_PAGES: usize = 4;

/// The largest record the exec witness's event can write, in bytes: a FORK or
/// EXIT record (an 8-byte header, pid, ppid, tid, ptid and an 8-byte time), or
/// a COMM record with a 16-byte name (the header, pid, tid and the name with
/// its NUL, padded to 8 bytes). The event samples nothing and asks for no
/// sample fields on its side-band records (`sample_id_all` is off).
const WITNESS_MAX_RECORD: u64 = 32;

/// The longest name the kernel keeps for a program (`TASK_COMM_LEN`, 16, less
/// its NUL): the name of the file an exec ran, cut to this length.
const TASK_COMM_MAX: usize = 15;

/// `struct perf_event_attr` up to `PERF_ATTR_SIZE_VER0`, the first 64 bytes,
/// which hold every field the exec witness sets. The kernel reads a shorter
/// structure as if the rest were zero.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

/// perf_event_attr's flag bits (include/uapi/linux/perf_event.h).
const PERF_ATTR_INHERIT: u64 = 1 << 1;
const PERF_ATTR_EXCLUDE_KERNEL: u64 = 1 << 5;
const PERF_ATTR_EXCLUDE_HV: u64 = 1 << 6;
const PERF_ATTR_COMM: u64 = 1 << 9;
const PERF_ATTR_TASK: u64 = 1 << 13;
const PERF_ATTR_COMM_EXEC: u64 = 1 << 24;
const PERF_TYPE_SOFTWARE: u32 = 1;
const PERF_COUNT_SW_DUMMY: u64 = 9;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
const PERF_RECORD_LOST: u32 = 2;
const PERF_RECORD_COMM: u32 = 3;
const PERF_RECORD_EXIT: u32 = 4;
const PERF_RECORD_FORK: u32 = 7;
const PERF_RECORD_MISC_COMM_EXEC: u16 = 1 << 13;

/// `struct perf_event_mmap_page`'s ring fields: their byte offsets in the
/// ring's first page.
const MMAP_DATA_HEAD: usize = 1024;
const MMAP_DATA_TAIL: usize = 1032;
const MMAP_DATA_OFFSET: usize = 1040;
const MMAP_DATA_SIZE: usize = 1048;

/// The kernel's own record of every program that Hermit or one of its
/// descendants executes: the sight of a guest that no reading of the tree can
/// miss, however briefly it lives.
///
/// A perf side-band event on the thread that starts Hermit, one per online
/// CPU, opened before Hermit starts and inherited by every task that thread
/// creates afterwards: Hermit, and through Hermit every guest process. It
/// counts nothing. The kernel writes, into the ring of the CPU it runs on, a
/// FORK record for each task created and a COMM record flagged as an exec
/// from inside each exec (`begin_new_exec`, fs/exec.c), before the new
/// program runs one instruction. So a guest process that executes the guest
/// program is recorded before it can exit.
///
/// A record is never silently missing. The rings are drained at every
/// reading of the tree and once more after Hermit is reaped. The kernel
/// writes a record only into free space it leaves one byte short of the tail
/// (`ring_may_have_dropped`), and only this harness frees ring space, so a
/// ring whose free space at a drain still holds the largest record dropped
/// none since the last drain: a ring with less, a LOST record (the kernel's
/// count of records it dropped), or a record of a kind the event does not
/// write fails the cell by name. So does a change in the online CPUs, whose
/// rings the witness would not have, and any error opening or mapping a ring.
///
/// The record names the program as the kernel does: the last component of
/// the path that the exec ran, cut to `TASK_COMM_MAX` bytes. Hermit executes
/// the guest by the path it is given, which is also the guest's argv[0], so a
/// guest's record names the trial's link, `esi`; a FORK chain from the
/// cell's Hermit puts it in this cell's tree (`ExecWitness::guest`).
struct ExecWitness {
    rings: Vec<WitnessRing>,
    /// The online CPUs when the witness opened, as the kernel lists them.
    online: String,
    /// Each process a FORK record shows created, and its parent.
    parents: std::collections::HashMap<u32, u32>,
    /// Each exec a COMM record shows: the process and the program's name.
    execs: Vec<(u32, Vec<u8>)>,
}

/// One CPU's ring of the exec witness.
struct WitnessRing {
    cpu: u32,
    /// The event, held open while its ring is mapped.
    _event: std::os::fd::OwnedFd,
    base: *mut u8,
    len: usize,
}

impl Drop for WitnessRing {
    fn drop(&mut self) {
        // SAFETY: the mapping this ring made, unmapped once.
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

impl WitnessRing {
    /// A field of the ring's first page, at `offset`, read as the kernel last
    /// wrote it.
    fn field(&self, offset: usize) -> &std::sync::atomic::AtomicU64 {
        // SAFETY: the first page is mapped and 8-byte aligned, and these
        // offsets are u64 fields of `struct perf_event_mmap_page`.
        unsafe { &*self.base.add(offset).cast::<std::sync::atomic::AtomicU64>() }
    }
}

/// The online CPUs as the kernel lists them (`0-3,8`), and each CPU listed.
fn online_cpus() -> Result<(String, Vec<u32>), String> {
    let path = "/sys/devices/system/cpu/online";
    let listed = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let listed = listed.trim().to_string();
    let mut cpus = Vec::new();
    for part in listed.split(',') {
        let bad = || format!("{path} lists {listed:?}, not CPU ranges");
        let (low, high) = part.split_once('-').unwrap_or((part, part));
        let low: u32 = low.parse().map_err(|_| bad())?;
        let high: u32 = high.parse().map_err(|_| bad())?;
        if high < low {
            return Err(bad());
        }
        cpus.extend(low..=high);
    }
    Ok((listed, cpus))
}

/// Whether a ring that holds `held` of its `size` data bytes at a drain may
/// have dropped a record since the last drain. The kernel writes a record of
/// s bytes only when its free space, CIRC_SPACE = size - 1 - held, is at least
/// s: it keeps one byte free (kernel/events/ring_buffer.c, perf_output_begin;
/// include/linux/circ_buf.h). Only this harness frees space, so free space
/// only shrank since the last drain, and a ring whose free space still holds
/// the largest record (`WITNESS_MAX_RECORD`) dropped none.
fn ring_may_have_dropped(held: u64, size: u64) -> bool {
    size == 0 || held >= size || size - held - 1 < WITNESS_MAX_RECORD
}

/// The name the kernel gives a program that an exec of `path` runs: its last
/// component, cut to `TASK_COMM_MAX` bytes.
fn exec_name(path: &Path) -> Vec<u8> {
    let name = path
        .file_name()
        .map_or(&[][..], |name| name.as_encoded_bytes());
    name[..name.len().min(TASK_COMM_MAX)].to_vec()
}

impl ExecWitness {
    /// Start the witness on this thread, with `data_pages` (a power of two)
    /// in each CPU's ring. Every task this thread creates from now on is
    /// recorded.
    fn open(data_pages: usize) -> Result<Self, String> {
        assert_eq!(std::mem::size_of::<PerfEventAttr>(), 64);
        assert!(data_pages.is_power_of_two());
        let (online, cpus) = online_cpus()?;
        // SAFETY: sysconf has no preconditions.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(|_| "sysconf(_SC_PAGESIZE) failed".to_string())?;
        let len = page * (1 + data_pages);
        let attr = PerfEventAttr {
            kind: PERF_TYPE_SOFTWARE,
            size: std::mem::size_of::<PerfEventAttr>() as u32,
            config: PERF_COUNT_SW_DUMMY,
            flags: PERF_ATTR_INHERIT
                | PERF_ATTR_EXCLUDE_KERNEL
                | PERF_ATTR_EXCLUDE_HV
                | PERF_ATTR_COMM
                | PERF_ATTR_TASK
                | PERF_ATTR_COMM_EXEC,
            ..Default::default()
        };
        let mut rings = Vec::with_capacity(cpus.len());
        for cpu in cpus {
            // SAFETY: perf_event_open(2) on this thread (pid 0) and one CPU,
            // with a valid attribute structure of the size it declares.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_perf_event_open,
                    &attr as *const PerfEventAttr,
                    0 as libc::pid_t,
                    cpu as libc::c_int,
                    -1 as libc::c_int,
                    PERF_FLAG_FD_CLOEXEC,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                return Err(format!("perf_event_open on CPU {cpu}: {error}"));
            }
            // SAFETY: a new descriptor that nothing else owns.
            let fd = unsafe {
                <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd as libc::c_int)
            };
            // SAFETY: mapping the event's ring, writable so that this harness
            // owns its tail, as perf_event_open(2) describes.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    std::os::fd::AsRawFd::as_raw_fd(&fd),
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                let error = std::io::Error::last_os_error();
                return Err(format!("mmap of CPU {cpu}'s ring ({len} bytes): {error}"));
            }
            rings.push(WitnessRing {
                cpu,
                _event: fd,
                base: base.cast(),
                len,
            });
        }
        Ok(Self {
            rings,
            online,
            parents: std::collections::HashMap::new(),
            execs: Vec::new(),
        })
    }

    /// Take every record the rings hold.
    fn drain(&mut self) -> Result<(), String> {
        for ring in &self.rings {
            let head = ring
                .field(MMAP_DATA_HEAD)
                .load(std::sync::atomic::Ordering::Acquire);
            let tail = ring
                .field(MMAP_DATA_TAIL)
                .load(std::sync::atomic::Ordering::Relaxed);
            let offset = ring
                .field(MMAP_DATA_OFFSET)
                .load(std::sync::atomic::Ordering::Relaxed);
            let size = ring
                .field(MMAP_DATA_SIZE)
                .load(std::sync::atomic::Ordering::Relaxed);
            let cpu = ring.cpu;
            let held = head.wrapping_sub(tail);
            if ring_may_have_dropped(held, size) {
                return Err(format!(
                    "the exec witness's ring for CPU {cpu} holds {held} of {size} bytes, so the \
                     kernel may have dropped a record"
                ));
            }
            // SAFETY: the data area lies inside the mapping, after its first
            // page, as the kernel states in data_offset and data_size.
            let data = unsafe {
                std::slice::from_raw_parts(ring.base.add(offset as usize), size as usize)
            };
            let byte = |at: u64| data[(at % size) as usize];
            let mut at = tail;
            while at < head {
                let mut header = [0u8; 8];
                for (i, b) in header.iter_mut().enumerate() {
                    *b = byte(at + i as u64);
                }
                let kind = u32::from_ne_bytes(header[0..4].try_into().unwrap());
                let misc = u16::from_ne_bytes(header[4..6].try_into().unwrap());
                let len = u16::from_ne_bytes(header[6..8].try_into().unwrap()) as u64;
                if !(8..=WITNESS_MAX_RECORD).contains(&len) || len > head - at {
                    return Err(format!(
                        "the exec witness's ring for CPU {cpu} holds a record of {len} bytes"
                    ));
                }
                // The size of each kind the event writes, at least.
                let need = match kind {
                    PERF_RECORD_LOST | PERF_RECORD_COMM => 24,
                    PERF_RECORD_FORK | PERF_RECORD_EXIT => 32,
                    _ => 8,
                };
                if len < need {
                    return Err(format!(
                        "the exec witness's ring for CPU {cpu} holds a record of kind {kind} \
                         of {len} bytes, short of {need}"
                    ));
                }
                let body: Vec<u8> = (8..len).map(|i| byte(at + i)).collect();
                let word =
                    |i: usize| u32::from_ne_bytes(body[4 * i..4 * i + 4].try_into().unwrap());
                match kind {
                    PERF_RECORD_LOST => {
                        let lost = u64::from_ne_bytes(body[8..16].try_into().unwrap());
                        return Err(format!(
                            "the kernel dropped {lost} records of the exec witness on CPU {cpu}"
                        ));
                    }
                    PERF_RECORD_FORK => {
                        let (pid, ppid, tid) = (word(0), word(1), word(2));
                        if pid == tid {
                            self.parents.insert(pid, ppid);
                        }
                    }
                    PERF_RECORD_EXIT => {}
                    PERF_RECORD_COMM => {
                        if misc & PERF_RECORD_MISC_COMM_EXEC != 0 {
                            let name = &body[8..];
                            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
                            self.execs.push((word(0), name[..end].to_vec()));
                        }
                    }
                    _ => {
                        return Err(format!(
                            "the exec witness's ring for CPU {cpu} holds a record of kind \
                             {kind}, which its event does not write"
                        ));
                    }
                }
                at += len;
            }
            ring.field(MMAP_DATA_TAIL)
                .store(head, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }

    /// Why the records cannot be complete, if the online CPUs changed since
    /// the witness opened: a CPU brought online since has no ring.
    fn cpus_changed(&self) -> Option<String> {
        match online_cpus() {
            Ok((online, _)) if online == self.online => None,
            Ok((online, _)) => Some(format!(
                "the online CPUs changed from {} to {online} while the exec witness ran",
                self.online
            )),
            Err(why) => Some(why),
        }
    }

    /// A process that executed a program named `name` (`exec_name`) and that
    /// is `root` or descends from it, by the records drained so far.
    fn guest(&self, root: u32, name: &[u8]) -> Option<u32> {
        self.guests(root, name).first().copied()
    }

    /// Every exec of a program named `name` (`exec_name`) by `root` or a
    /// process that descends from it, by the records drained so far: the
    /// process of each, in the order drained.
    fn guests(&self, root: u32, name: &[u8]) -> Vec<u32> {
        let descends = |mut pid: u32| {
            // Each step follows one FORK record, so a chain has no more steps
            // than there are records.
            for _ in 0..=self.parents.len() {
                if pid == root {
                    return true;
                }
                match self.parents.get(&pid) {
                    Some(&parent) => pid = parent,
                    None => return false,
                }
            }
            false
        };
        self.execs
            .iter()
            .filter(|(pid, exec)| exec == name && descends(*pid))
            .map(|&(pid, _)| pid)
            .collect()
    }
}

/// Drain the cell's exec witness, if it runs one, and give `phases` the sight
/// of a guest that its records show executing the program named `name` in
/// `root`'s tree, at `at` with `cpu` used.
fn take_exec_records(
    witness: Option<&mut ExecWitness>,
    phases: &mut PhaseClock,
    root: u32,
    name: &[u8],
    at: Instant,
    cpu: Duration,
) -> Result<(), String> {
    let Some(witness) = witness else {
        return Ok(());
    };
    witness.drain()?;
    if let Some(pid) = witness.guest(root, name) {
        phases.observe_exec_record(pid, at, cpu);
    }
    Ok(())
}

/// The cell's CPU by process before a failed cell's kill, largest first: did
/// Hermit, the guest or a helper burn it. It finds the processes as the cell's
/// readings do (`source`); it runs once per failure. The root's line includes
/// its waited-for descendants.
fn cpu_breakdown(root: u32, source: TreeSource) -> String {
    let tck = clock_ticks_per_second() as f64;
    let mut entries: Vec<(u32, String, Duration)> = Vec::new();
    let walked = visit_tree(root, source, |pid, stat| {
        let ticks = if pid == root {
            stat.own_ticks.saturating_add(stat.reaped_ticks)
        } else {
            stat.own_ticks
        };
        let cpu = Duration::from_secs_f64(ticks as f64 / tck);
        entries.push((pid, stat.comm.clone(), cpu));
    });
    if let Err(why) = walked {
        return format!("no process-tree CPU before the kill: {why}");
    }
    if entries.is_empty() {
        return "no process-tree CPU before the kill: Hermit had already exited".to_string();
    }
    entries.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    let total: Duration = entries.iter().map(|(_, _, cpu)| *cpu).sum();
    let mut text = format!(
        "process-tree CPU before the kill: {:.2}s over {} processes, largest first \
         (the root includes its waited-for descendants):",
        total.as_secs_f64(),
        entries.len()
    );
    for (pid, comm, cpu) in entries.iter().take(8) {
        text.push_str(&format!("\n  pid {pid} ({comm}) {:.2}s", cpu.as_secs_f64()));
    }
    if entries.len() > 8 {
        text.push_str(&format!("\n  ... {} more", entries.len() - 8));
    }
    text
}

thread_local! {
    /// When this test began, the children-CPU reading then, and how many
    /// cells it has started.
    /// Every test runs its cells on its own thread, under Cargo's harness and
    /// under nextest alike.
    static TEST_CELLS: Cell<Option<(Instant, Duration, usize)>> = const { Cell::new(None) };
}

fn test_started() -> (Instant, Duration) {
    TEST_CELLS.with(|cells| {
        let (started, cpu_baseline, count) =
            cells.get().unwrap_or((Instant::now(), children_cpu(), 0));
        cells.set(Some((started, cpu_baseline, count)));
        (started, cpu_baseline)
    })
}

/// The running test's wall backstop deadline: 8x its former wall budget
/// after the test began (its first guest setup or first cell). The CPU
/// budget is primary; this only catches a no-progress hang with this
/// harness's own report.
fn test_wall_deadline() -> Instant {
    let (started, _) = test_started();
    started + test_wall_budget() * 8
}

/// CPU this test's completed cells and setup have burned so far.
fn test_cpu_used() -> Duration {
    let (_, baseline) = test_started();
    children_cpu().saturating_sub(baseline)
}

/// Count a new cell of the running test and print a progress line for it, so
/// that a test the runner stops still names the cell it was in. Returns the
/// cell's 1-based number, the test's wall backstop deadline, and the test
/// CPU already used before this cell.
fn begin_cell(describe: &str) -> (usize, Instant, Duration) {
    let (started, _) = test_started();
    let index = TEST_CELLS.with(|cells| {
        let (started, cpu_baseline, count) = cells
            .get()
            .expect("test_started initialized the cell state");
        cells.set(Some((started, cpu_baseline, count + 1)));
        count + 1
    });
    let used = test_cpu_used();
    eprintln!(
        "[esi] cell {index}: {describe}; {:.1}s CPU of the test's {:.1}s CPU budget used \
         ({:.1}s wall)",
        used.as_secs_f64(),
        TEST_CPU_BUDGET.as_secs_f64(),
        started.elapsed().as_secs_f64(),
    );
    (index, started + test_wall_budget() * 8, used)
}

/// The deadline of one phase of a cell that began at `start`: `bound` later,
/// but never past `test_deadline`. Also says which of the two applies.
fn phase_deadline(
    start: Instant,
    bound: Duration,
    test_deadline: Instant,
) -> (Instant, &'static str) {
    let own = start + bound;
    if own <= test_deadline {
        (own, "its phase bound")
    } else {
        (test_deadline, "the test's wall backstop")
    }
}

/// Each phase of a cell ends by the test's wall backstop deadline, startup
/// included, so a hung cell fails with this harness's report; the CPU
/// bounds are the primary limits and must nest inside the cell and test
/// CPU budgets.
#[test]
fn every_cell_phase_ends_by_the_tests_wall_deadline() {
    let start = Instant::now();
    let soon = start + Duration::from_secs(5);
    for bound in [
        STARTUP_BOUND,
        RESULT_BOUND,
        COMPARE_BOUND,
        POST_RESULT_BOUND,
        WATCHDOG_BACKSTOP,
    ] {
        assert_eq!(
            phase_deadline(start, bound, soon),
            (soon, "the test's wall backstop"),
            "a {bound:?} phase must end at a test deadline 5 s away"
        );
        let late = start + bound + Duration::from_secs(1);
        assert_eq!(
            phase_deadline(start, bound, late),
            (start + bound, "its phase bound"),
            "a {bound:?} phase must keep its own bound when the test has time left"
        );
    }
    assert!(
        STARTUP_CPU_BOUND + RESULT_CPU_BOUND <= CELL_CPU_BOUND
            && COMPARE_CPU_BOUND <= CELL_CPU_BOUND
            && POST_RESULT_CPU_BOUND <= CELL_CPU_BOUND
            && CELL_CPU_BOUND <= TEST_CPU_BUDGET,
        "phase CPU bounds must nest in the cell and test CPU budgets"
    );
}

/// How a cell's guest runs show this harness their phases (`PhaseClock`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellMode {
    /// Without `--verify`, for a guest that prints `READY`: the guest's stdout
    /// file grows as the guest writes, and `READY` ends its startup.
    Streaming,
    /// Without `--verify`, for a guest that prints no `READY` (`ReadyLine::Never`):
    /// the first sight of its process ends its startup.
    StreamingWithoutReady,
    /// Under `--verify`, Hermit writes the guest's stdout only after both runs
    /// and their comparison (`emit_compared_guest_output` in
    /// hermit-cli/src/bin/hermit/verify.rs), so readings of the cell's process
    /// tree mark its phases (`TreeClock`).
    Verified,
}

/// Whether a cell's guest prints `READY` before it blocks, as the cell
/// declares it. Every guest mode of tests/c/external_signal_interrupt.c does
/// except its trial modes (`pdeath_main`, `exit_signal_main`, `stop_hup_main`
/// and `hangup_main`), which print a `TRIAL` line per trial and then `RESULT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadyLine {
    Printed,
    Never,
}

/// A guest process: its pid, and its start time in clock ticks after boot
/// (`/proc/<pid>/stat` field 22), which tells a reused pid apart.
type Guest = (u32, u64);

/// Now in clock ticks after boot (`CLOCK_BOOTTIME`), the clock and unit of a
/// process's start time in `/proc/<pid>/stat`.
fn boot_ticks() -> u64 {
    let tck = clock_ticks_per_second();
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_BOOTTIME) failed");
    now.tv_sec as u64 * tck + now.tv_nsec as u64 * tck / 1_000_000_000
}

/// One phase of a cell, for its phase line: its name, its CPU, and how it
/// ended (`open` for the phase still open when the cell ended).
#[derive(Clone, Debug)]
struct Span {
    name: String,
    cpu: Duration,
    end: String,
}

impl Span {
    fn new(name: impl Into<String>, cpu: Duration, end: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            cpu,
            end: end.into(),
        }
    }
}

impl std::fmt::Display for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.cpu.as_secs_f64();
        write!(f, "{} {seconds:.2}s ({})", self.name, self.end)
    }
}

/// The phase clock of a streaming cell: from starting Hermit to the end of its
/// startup (`STARTUP_CPU_BOUND`, `STARTUP_BOUND`), then to the guest's `RESULT`
/// line (`RESULT_CPU_BOUND`, `RESULT_BOUND`). The startup ends at the guest's
/// `READY` line or, for a guest that prints none, at the first sight of its
/// process; such a guest's teardown after `RESULT`, until Hermit exits, has a
/// phase of its own (`POST_RESULT_CPU_BOUND`, `POST_RESULT_BOUND`).
struct StdoutClock {
    started: Instant,
    test_deadline: Instant,
    ready_line: ReadyLine,
    /// When the startup ended, the cell's CPU then, and how it ended.
    ready: Option<(Instant, Duration, String)>,
    /// When the guest's `READY` line appeared.
    stdout_ready: Option<Instant>,
    /// Whether the guest's `RESULT` line has appeared.
    has_result: bool,
    /// When the `RESULT` line first appeared, and the cell's CPU then.
    result: Option<(Instant, Duration)>,
    /// Whether a guest declared to print no `READY` printed one.
    ready_contradicted: bool,
}

impl StdoutClock {
    fn observe_stdout(&mut self, ready: bool, result: bool, cpu: Duration, now: Instant) {
        if ready && self.stdout_ready.is_none() {
            self.stdout_ready = Some(now);
            match self.ready_line {
                ReadyLine::Printed => self.ready = Some((now, cpu, "READY".to_string())),
                ReadyLine::Never => self.ready_contradicted = true,
            }
        }
        if result && self.result.is_none() {
            self.result = Some((now, cpu));
        }
        self.has_result = result;
    }

    /// Why the cell's `ReadyLine` declaration is wrong, if its guest showed it.
    fn contradiction(&self) -> Option<String> {
        if !self.ready_contradicted {
            return None;
        }
        let why = "the cell declares that its guest prints no READY line (`ReadyLine::Never`), \
                   but it printed one";
        Some(why.to_string())
    }

    /// Why a guest that prints no `READY` has not let Hermit exit in time after
    /// its `RESULT` line, at `now` with `cpu` used, if it has not.
    fn post_result_failure(&self, cell: usize, cpu: Duration, now: Instant) -> Option<String> {
        if self.ready_line == ReadyLine::Printed || self.ready.is_none() {
            return None;
        }
        let (since, since_cpu) = self.result?;
        let (deadline, limit) = phase_deadline(since, POST_RESULT_BOUND, self.test_deadline);
        let used = cpu.saturating_sub(since_cpu);
        if used < POST_RESULT_CPU_BOUND && now < deadline {
            return None;
        }
        Some(format!(
            "cell {cell}: Hermit still running {:.1}s after the guest's RESULT line \
             ({:.2}s CPU of {:.1}s post-RESULT CPU bound), at {limit}: the guest's \
             teardown or Hermit's exit did not finish",
            now.saturating_duration_since(since).as_secs_f64(),
            used.as_secs_f64(),
            POST_RESULT_CPU_BOUND.as_secs_f64(),
        ))
    }

    fn observe_guests(&mut self, guests: &[Guest], cpu: Duration, at: Instant) {
        if self.ready_line == ReadyLine::Never
            && self.ready.is_none()
            && let Some(&(pid, _)) = guests.first()
        {
            self.ready = Some((at, cpu, format!("guest pid {pid}")));
        }
    }

    /// The kernel's exec record of guest process `pid` (`ExecWitness`), taken
    /// at `at` with `cpu` used: a sight of the guest, as a reading's is.
    fn observe_exec_record(&mut self, pid: u32, cpu: Duration, at: Instant) {
        if self.ready_line == ReadyLine::Never && self.ready.is_none() {
            self.ready = Some((at, cpu, format!("guest pid {pid}'s exec record")));
        }
    }

    fn startup_failure(&self, cell: usize, cpu: Duration, now: Instant) -> Option<String> {
        if self.ready.is_some() {
            return None;
        }
        let (deadline, limit) = phase_deadline(self.started, STARTUP_BOUND, self.test_deadline);
        if cpu < STARTUP_CPU_BOUND && now < deadline {
            return None;
        }
        let awaited = match self.ready_line {
            ReadyLine::Printed => "no READY line",
            ReadyLine::Never => "no guest process seen",
        };
        Some(format!(
            "cell {cell}: {awaited} {:.1}s after starting Hermit \
             ({:.2}s CPU of {:.1}s startup CPU bound), at {limit}",
            now.saturating_duration_since(self.started).as_secs_f64(),
            cpu.as_secs_f64(),
            STARTUP_CPU_BOUND.as_secs_f64(),
        ))
    }

    fn result_failure(
        &self,
        cell: usize,
        cpu: Duration,
        now: Instant,
        external: bool,
    ) -> Option<String> {
        let (ready, ready_cpu, _) = self.ready.as_ref()?;
        if self.has_result {
            return None;
        }
        let (deadline, limit) = phase_deadline(*ready, RESULT_BOUND, self.test_deadline);
        let result_cpu = cpu.saturating_sub(*ready_cpu);
        if result_cpu < RESULT_CPU_BOUND && now < deadline {
            return None;
        }
        let since = match self.ready_line {
            ReadyLine::Printed => "READY",
            ReadyLine::Never => "its guest process was seen",
        };
        Some(format!(
            "cell {cell}: no RESULT line {:.1}s after {since} \
             ({:.2}s CPU of {:.1}s result CPU bound), at {limit} \
             (external={external}): the blocked call was not interrupted",
            now.saturating_duration_since(*ready).as_secs_f64(),
            result_cpu.as_secs_f64(),
            RESULT_CPU_BOUND.as_secs_f64(),
        ))
    }

    /// Why a cell that Hermit finished still fails: a guest that prints no
    /// `READY` whose process was never seen, by a reading of the tree or by
    /// its exec record.
    fn end_failure(&self) -> Option<String> {
        if self.ready_line == ReadyLine::Printed || self.ready.is_some() {
            return None;
        }
        Some("no guest process with the guest's argv[0] was seen".to_string())
    }

    /// The phases so far, the open one last.
    fn spans(&self, cell_cpu: Duration) -> Vec<Span> {
        let Some((_, ready_cpu, how)) = &self.ready else {
            return vec![Span::new("startup", cell_cpu, "open")];
        };
        let startup = Span::new("startup", *ready_cpu, how.as_str());
        let Some((_, result_cpu)) = self.result else {
            let open = cell_cpu.saturating_sub(*ready_cpu);
            return vec![startup, Span::new("result", open, "open")];
        };
        let result = Span::new("result", result_cpu.saturating_sub(*ready_cpu), "RESULT");
        if self.ready_line == ReadyLine::Printed {
            return vec![startup, result];
        }
        let after = cell_cpu.saturating_sub(result_cpu);
        vec![startup, result, Span::new("after RESULT", after, "open")]
    }
}

/// Which phase of a verified cell is open (`TreeClock`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreePhase {
    /// From the start of a guest run to the first sight of its guest process.
    Startup,
    /// From that sight until none of the run's guest processes is alive.
    Rest,
    /// After run 2, until Hermit exits or a rerun's guest process is seen.
    Compare,
}

/// The phase clock of a verified cell. Only readings of the cell's process
/// tree move it from phase to phase, so when this harness reads a line of
/// Hermit's stderr cannot move a boundary. Run 1's startup runs from starting
/// Hermit to the first sight of a guest process (by argv[0]); the run's rest
/// runs until none of its guest processes is alive; then run 2 starts and the
/// same follows; after run 2 the compare phase runs until Hermit exits.
///
/// A process counts as a new run's guest only if it started (`/proc/<pid>/stat`
/// field 22, the time of its fork) no earlier than the last reading that saw
/// the previous run's guest processes alive, or, for run 1, than the tick just
/// before Hermit was spawned. Hermit forks a run's guest only after the
/// previous run's processes are gone, so a real guest always passes, however
/// long its setup keeps it from its exec, while a process forked during the
/// previous run before that reading is refused. A straggler forked after that
/// reading, and never seen in its own run, would make a run of its own; the
/// run count then fails the cell by name (`end_failure`), unless the straggler
/// lives on beside the next run's guest, which needs Hermit to start a run
/// while a process of the previous one lives.
///
/// If Hermit reruns the pair, the compare phase ends at the rerun's guest
/// process and so also holds the rerun's own startup. Hermit's run lines are
/// checked against the runs seen (`observe_line`).
///
/// A guest can start and exit between two readings. Hermit's INFO log of each
/// run is a file, which does not vanish between readings, so a run whose log
/// shows a syscall of its guest was seen (`VerifyLogs`, `observe_logged_run`):
/// the cell reads that log when Hermit's run line ends a run that no reading
/// saw, before it gives the clock the line. Run 2's log is deleted after a
/// match, so run 2's sight is pending when its `:: Comparing...` line comes
/// (`observe_pending_run_two`): the line and the readings after it are taken
/// on time, and only the verdict on run 2 waits for Hermit's verdict on the
/// comparison (`resolve_pending_run_two`, `HeldRunTwo`).
struct TreeClock {
    test_deadline: Instant,
    phase: TreePhase,
    /// The pair of runs (2 once Hermit has rerun the pair) and the run in it.
    attempt: u32,
    run: u8,
    since: Instant,
    since_cpu: Duration,
    /// The open run's guest processes.
    members: std::collections::HashSet<Guest>,
    /// Every guest process seen so far.
    known: std::collections::HashSet<Guest>,
    /// The earliest start a new run's guest may have: the tick of the last
    /// reading that saw a run's guest processes alive, or the spawn tick
    /// before any.
    guest_floor: u64,
    /// The runs whose guest process was seen, by a reading or in Hermit's log
    /// of the run, or, for a run 2, whose sight is pending (`pending_run_two`).
    runs_found: usize,
    /// Hermit's run lines so far, in arrival order.
    lines: Vec<HermitRunLine>,
    /// Why the cell already fails: a run line out of order, or a run that
    /// ended without its guest process being seen.
    fault: Option<String>,
    spans: Vec<Span>,
    /// A sight of run 2 that waits for Hermit's verdict on the comparison
    /// (`observe_pending_run_two`): the index of the span it closed.
    pending_run_two: Option<usize>,
}

impl TreeClock {
    fn new(started: Instant, start_tick: u64, test_deadline: Instant) -> Self {
        Self {
            test_deadline,
            phase: TreePhase::Startup,
            attempt: 1,
            run: 1,
            since: started,
            since_cpu: Duration::ZERO,
            members: std::collections::HashSet::new(),
            known: std::collections::HashSet::new(),
            guest_floor: start_tick,
            runs_found: 0,
            lines: Vec::new(),
            fault: None,
            spans: Vec::new(),
            pending_run_two: None,
        }
    }

    /// The open phase's name, for the phase line and the failure texts.
    fn name(&self) -> String {
        let phase = match self.phase {
            TreePhase::Startup => format!("run {} startup", self.run),
            TreePhase::Rest => format!("run {} rest", self.run),
            TreePhase::Compare => "compare".to_string(),
        };
        if self.attempt > 1 {
            format!("attempt {} {phase}", self.attempt)
        } else {
            phase
        }
    }

    /// Close the open phase at `at` with `cpu` used, as `end` says, and open
    /// `next`.
    fn close(&mut self, end: String, at: Instant, cpu: Duration, next: TreePhase) {
        let span = Span::new(self.name(), cpu.saturating_sub(self.since_cpu), end);
        self.spans.push(span);
        self.phase = next;
        self.since = at;
        self.since_cpu = cpu;
    }

    /// A reading of the tree that began at `at`, at `tick` clock ticks after
    /// boot, with `cpu` used and these `guests` alive.
    fn observe_tree(&mut self, at: Instant, tick: u64, cpu: Duration, guests: &[Guest]) {
        let mut fresh: Vec<Guest> = guests
            .iter()
            .copied()
            .filter(|guest| guest.1 >= self.guest_floor && !self.known.contains(guest))
            .collect();
        fresh.sort_unstable_by_key(|&(pid, start)| (start, pid));
        if self.phase == TreePhase::Rest {
            if guests.iter().any(|guest| self.members.contains(guest)) {
                // A process forked by the run's guest joins the run.
                self.members.extend(guests.iter().copied());
                self.guest_floor = tick;
                fresh.clear();
            } else {
                let next = if self.run == 1 {
                    TreePhase::Startup
                } else {
                    TreePhase::Compare
                };
                self.close("guest exit".to_string(), at, cpu, next);
                if next == TreePhase::Startup {
                    self.run = 2;
                }
            }
        }
        let first = fresh.first().map(|&(pid, _)| pid);
        if let Some(pid) = first
            && self.phase != TreePhase::Rest
        {
            let rerun = self.phase == TreePhase::Compare;
            let end = if rerun {
                format!("rerun guest pid {pid}")
            } else {
                format!("guest pid {pid}")
            };
            self.close(end, at, cpu, TreePhase::Rest);
            if rerun {
                self.attempt += 1;
                self.run = 1;
            }
            self.runs_found += 1;
            self.members = fresh.into_iter().collect();
            self.guest_floor = tick;
        }
        self.known.extend(guests.iter().copied());
    }

    /// The run that Hermit's run line `line` ends, the guest runs that must have
    /// been seen once it has ended, and the pairs of runs Hermit has begun;
    /// `None` for `:: Run1...`, which ends no run.
    fn run_ended_by(&self, line: HermitRunLine) -> Option<(u8, usize, usize)> {
        let pairs = self
            .lines
            .iter()
            .filter(|&&seen| seen == HermitRunLine::Run1)
            .count();
        match line {
            HermitRunLine::Run1 => None,
            HermitRunLine::Run2 => Some((1, 2 * pairs - 1, pairs)),
            HermitRunLine::Comparing => Some((2, 2 * pairs, pairs)),
        }
    }

    /// The run, and the number of its pair, that Hermit's run line `line`
    /// would end with no sight of its guest process: the run that
    /// `observe_line` fails by name unless Hermit's log of it shows its guest
    /// first (`observe_logged_run`), or, for run 2, unless its sight is made
    /// pending first (`observe_pending_run_two`). `None` for a line out of
    /// order, which fails by its own name, and once the cell already fails.
    fn unseen_run_ended_by(&self, line: HermitRunLine) -> Option<(u8, usize)> {
        if self.fault.is_some() || line != next_run_line(self.lines.last().copied()) {
            return None;
        }
        let (run, needed, pairs) = self.run_ended_by(line)?;
        (self.runs_found < needed).then_some((run, pairs))
    }

    /// Hermit's INFO log of run 1, which the next run line (`:: Run2...`)
    /// ends, shows a syscall of its guest, though no reading saw a guest
    /// process: the guest started and exited between two readings, and the
    /// run counts as seen.
    /// No phase gains CPU by it. The run's CPU, all of it between readings,
    /// stayed in the phase open since the previous run ended (the cell's
    /// first startup, or the compare phase before a rerun), under that
    /// phase's bound; that phase now closes at `at` with `cpu` used, and the
    /// next opens there, as at the reading that sees a seen run's guest exit.
    /// In any other phase this changes nothing: a rest is a seen run's, and
    /// run 2's sight goes through `observe_pending_run_two`.
    fn observe_logged_run(&mut self, at: Instant, cpu: Duration) {
        match (self.phase, self.run) {
            (TreePhase::Startup, 1) => {
                self.close(LOGGED_RUN.to_string(), at, cpu, TreePhase::Startup);
                self.run = 2;
            }
            (TreePhase::Compare, _) => {
                self.close(format!("rerun {LOGGED_RUN}"), at, cpu, TreePhase::Startup);
                self.attempt += 1;
                self.run = 2;
            }
            _ => return,
        }
        self.runs_found += 1;
    }

    /// No reading saw run 2's guest when Hermit's `:: Comparing...` line came,
    /// and Hermit deletes run 2's log after a match, so run 2's sight is
    /// pending until Hermit's verdict on the comparison
    /// (`resolve_pending_run_two`). Until then the run counts as seen: the
    /// open startup closes at `at` with `cpu` used, the compare phase opens
    /// there, and the line then reaches `observe_line` on time. A reading in
    /// the meantime is therefore taken as after a seen run 2: a rerun's guest
    /// ends the compare phase, and cannot stand for run 2. Only the verdict on
    /// run 2 waits. Whether run 2's sight is now pending: only in run 2's
    /// startup.
    fn observe_pending_run_two(&mut self, at: Instant, cpu: Duration) -> bool {
        if self.phase != TreePhase::Startup || self.run != 2 || self.pending_run_two.is_some() {
            return false;
        }
        let pending = "no reading saw its guest; Hermit's verdict on the comparison decides";
        self.close(pending.to_string(), at, cpu, TreePhase::Compare);
        self.runs_found += 1;
        self.pending_run_two = Some(self.spans.len() - 1);
        true
    }

    /// Hermit's verdict on the comparison has decided run 2's pending sight
    /// (`HeldRunTwo::release`). If its guest was `seen`, the sight stands. If
    /// not, the sight is withdrawn and the cell fails by name, with
    /// `observe_line`'s text for run 2.
    fn resolve_pending_run_two(&mut self, seen: bool) {
        let Some(span) = self.pending_run_two.take() else {
            return;
        };
        if seen {
            self.spans[span].end = LOGGED_RUN.to_string();
            return;
        }
        self.spans[span].end = "no guest seen, by a reading or a log".to_string();
        self.runs_found -= 1;
        if self.fault.is_none() {
            self.fault = Some(never_seen_fault(2, HermitRunLine::Comparing));
        }
    }

    /// One of Hermit's run lines. It must come in Hermit's order, and a line
    /// that ends a run must find that run's guest process already seen;
    /// otherwise the cell fails by name.
    fn observe_line(&mut self, line: HermitRunLine) {
        let due = next_run_line(self.lines.last().copied());
        self.lines.push(line);
        if self.fault.is_some() {
            return;
        }
        if line != due {
            self.fault = Some(format!(
                "Hermit's `{}` line came where its `{}` line was due",
                line.text(),
                due.text()
            ));
            return;
        }
        let Some((run, needed, _)) = self.run_ended_by(line) else {
            return;
        };
        if self.runs_found < needed {
            self.fault = Some(never_seen_fault(run, line));
        }
    }

    /// Why the open phase, if it is `phase`, has run out at `now` with `cpu`
    /// used, if it has.
    fn phase_failure(
        &self,
        cell: usize,
        cpu: Duration,
        now: Instant,
        phase: TreePhase,
    ) -> Option<String> {
        if self.phase != phase {
            return None;
        }
        let (cpu_bound, wall_bound, bound) = match phase {
            TreePhase::Startup => (STARTUP_CPU_BOUND, STARTUP_BOUND, "startup"),
            TreePhase::Rest => (RESULT_CPU_BOUND, RESULT_BOUND, "result"),
            TreePhase::Compare => (COMPARE_CPU_BOUND, COMPARE_BOUND, "compare"),
        };
        let (deadline, limit) = phase_deadline(self.since, wall_bound, self.test_deadline);
        let used = cpu.saturating_sub(self.since_cpu);
        if used < cpu_bound && now < deadline {
            return None;
        }
        let state = match phase {
            TreePhase::Startup => "no guest process seen since the run began",
            TreePhase::Rest => {
                "its guest processes still alive since the first was seen (the blocked \
                 call was not interrupted, or the guest did not finish)"
            }
            TreePhase::Compare => {
                "Hermit still running since run 2's guest processes exited (the \
                 comparison did not finish)"
            }
        };
        Some(format!(
            "cell {cell}: {}: {state}, {:.1}s ({:.2}s CPU of {:.1}s {bound} CPU bound), \
             at {limit}",
            self.name(),
            now.saturating_duration_since(self.since).as_secs_f64(),
            used.as_secs_f64(),
            cpu_bound.as_secs_f64(),
        ))
    }

    /// Why a verified cell that Hermit finished still fails, if it does.
    fn end_failure(&self) -> Option<String> {
        if let Some(fault) = &self.fault {
            return Some(fault.clone());
        }
        // A run 2 whose sight no verdict of Hermit's decided was never seen: a
        // pending sight is never a pass (`resolve_pending_run_two`).
        if self.pending_run_two.is_some() {
            return Some(never_seen_fault(2, HermitRunLine::Comparing));
        }
        let due = next_run_line(self.lines.last().copied());
        if due != HermitRunLine::Run1 || self.lines.is_empty() {
            return Some(format!("Hermit exited without its `{}` line", due.text()));
        }
        let pairs = self
            .lines
            .iter()
            .filter(|&&seen| seen == HermitRunLine::Comparing)
            .count();
        if self.runs_found == 2 * pairs {
            return None;
        }
        Some(format!(
            "{} guest runs were seen for {pairs} verified pair(s) of runs: the guest \
             processes could not be told apart by run",
            self.runs_found
        ))
    }

    /// The phases so far, the open one last.
    fn spans(&self, cell_cpu: Duration) -> Vec<Span> {
        let mut spans = self.spans.clone();
        let open = cell_cpu.saturating_sub(self.since_cpu);
        spans.push(Span::new(self.name(), open, "open"));
        spans
    }
}

/// The Hermit run line due after `last` (`None`: before any).
fn next_run_line(last: Option<HermitRunLine>) -> HermitRunLine {
    match last {
        None | Some(HermitRunLine::Comparing) => HermitRunLine::Run1,
        Some(HermitRunLine::Run1) => HermitRunLine::Run2,
        Some(HermitRunLine::Run2) => HermitRunLine::Comparing,
    }
}

/// How a run that no reading saw ended, for the phase line, when Hermit's log
/// of it shows a syscall of its guest (for run 2, possibly by a match with run
/// 1's kept log, which shows one): its guest started and exited between two
/// readings.
const LOGGED_RUN: &str = "guest ran between readings, by Hermit's run log";

/// Why the cell fails when the run `run` that Hermit's run line `line` ended
/// was never seen: no reading saw its guest process, and neither its log nor,
/// for run 2, a match shows its guest (`TreeClock::observe_line`,
/// `TreeClock::resolve_pending_run_two`). The text is `observe_line`'s landed
/// one.
fn never_seen_fault(run: u8, line: HermitRunLine) -> String {
    format!(
        "run {run} ended (Hermit's `{}` line) but no guest process with the \
         guest's argv[0] was seen in it",
        line.text()
    )
}

/// The phase clock of one cell, as its `CellMode` says.
struct PhaseClock {
    mode: CellMode,
    stdout: StdoutClock,
    tree: TreeClock,
}

impl PhaseClock {
    /// A clock for a cell whose Hermit started at `started` (no earlier than
    /// `start_tick`, in clock ticks after boot) and that runs as `mode` says.
    fn new(started: Instant, start_tick: u64, test_deadline: Instant, mode: CellMode) -> Self {
        let ready_line = if mode == CellMode::StreamingWithoutReady {
            ReadyLine::Never
        } else {
            ReadyLine::Printed
        };
        Self {
            mode,
            stdout: StdoutClock {
                started,
                test_deadline,
                ready_line,
                ready: None,
                stdout_ready: None,
                has_result: false,
                result: None,
                ready_contradicted: false,
            },
            tree: TreeClock::new(started, start_tick, test_deadline),
        }
    }

    /// What the guest's stdout file holds at `now`: whether it has the `READY`
    /// line and the `RESULT` line. `cpu` is the cell's CPU then.
    fn observe_stdout(&mut self, ready: bool, result: bool, cpu: Duration, now: Instant) {
        self.stdout.observe_stdout(ready, result, cpu, now);
    }

    /// When the guest's `READY` line appeared on its stdout.
    fn stdout_ready_at(&self) -> Option<Instant> {
        self.stdout.stdout_ready
    }

    /// A reading of the cell's process tree that began at `at` (`tick` in
    /// clock ticks after boot): the tree's CPU and its guest processes.
    fn observe_tree(&mut self, at: Instant, tick: u64, cpu: Duration, guests: &[Guest]) {
        match self.mode {
            CellMode::Streaming => {}
            CellMode::StreamingWithoutReady => self.stdout.observe_guests(guests, cpu, at),
            CellMode::Verified => self.tree.observe_tree(at, tick, cpu, guests),
        }
    }

    /// The kernel's exec record of guest process `pid` (`ExecWitness`), taken
    /// at `at` with `cpu` used. Only a streaming cell whose guest prints no
    /// `READY` runs the witness.
    fn observe_exec_record(&mut self, pid: u32, at: Instant, cpu: Duration) {
        if self.mode == CellMode::StreamingWithoutReady {
            self.stdout.observe_exec_record(pid, cpu, at);
        }
    }

    /// One line of Hermit's stderr.
    fn observe_hermit_line(&mut self, line: &str) {
        if self.mode == CellMode::Verified
            && let Some(run_line) = hermit_run_line(line)
        {
            self.tree.observe_line(run_line);
        }
    }

    /// For a verified cell, the run and the number of its pair that Hermit's
    /// stderr line `line` ends with no sight yet of the run's guest process:
    /// the run whose log the cell must read before it gives the clock `line`
    /// (`VerifyLogs::guest_ran`).
    fn unseen_run_ended_by(&self, line: &str) -> Option<(u8, usize)> {
        if self.mode != CellMode::Verified {
            return None;
        }
        self.tree.unseen_run_ended_by(hermit_run_line(line)?)
    }

    /// Hermit's INFO log of run 1, which `line` (`:: Run2...`) ends with no
    /// sight yet of its guest (`unseen_run_ended_by`), shows a syscall of its
    /// guest; `cpu` is the cell's CPU at `at`. Run 2 goes through
    /// `observe_pending_run_two`.
    fn observe_run_logged(&mut self, line: &str, at: Instant, cpu: Duration) {
        if matches!(self.unseen_run_ended_by(line), Some((1, _))) {
            self.tree.observe_logged_run(at, cpu);
        }
    }

    /// Hermit's stderr line `line` (`:: Comparing...`) ends a run 2 that no
    /// reading saw (`unseen_run_ended_by`), at `at` with `cpu` used: make its
    /// sight pending (`TreeClock::observe_pending_run_two`) before the line
    /// reaches the clock, so that the line reaches it on time. Whether the
    /// sight is now pending; `resolve_pending_run_two` then settles it.
    fn observe_pending_run_two(&mut self, line: &str, at: Instant, cpu: Duration) -> bool {
        matches!(self.unseen_run_ended_by(line), Some((2, _)))
            && self.tree.observe_pending_run_two(at, cpu)
    }

    /// Hermit's verdict on the comparison has decided a verified cell's
    /// pending sight of run 2: its guest was `seen`, or the cell fails by name
    /// (`TreeClock::resolve_pending_run_two`).
    fn resolve_pending_run_two(&mut self, seen: bool) {
        if self.mode == CellMode::Verified {
            self.tree.resolve_pending_run_two(seen);
        }
    }

    /// Why the cell already fails: a verified cell's Hermit run line out of
    /// order or a run whose guest process was never seen, or a guest declared
    /// to print no `READY` that printed one.
    fn fault(&self, cell: usize) -> Option<String> {
        let fault = match self.mode {
            CellMode::Streaming => None,
            CellMode::StreamingWithoutReady => self.stdout.contradiction(),
            CellMode::Verified => self.tree.fault.clone(),
        };
        fault.map(|fault| format!("cell {cell}: {fault}"))
    }

    /// Why the open run's startup has run out at `now` with `cpu` used, if it
    /// has.
    fn startup_failure(&self, cell: usize, cpu: Duration, now: Instant) -> Option<String> {
        match self.mode {
            CellMode::Verified => self.tree.phase_failure(cell, cpu, now, TreePhase::Startup),
            _ => self.stdout.startup_failure(cell, cpu, now),
        }
    }

    /// Why the rest of the open run has run out at `now` with `cpu` used, if it
    /// has.
    fn result_failure(
        &self,
        cell: usize,
        cpu: Duration,
        now: Instant,
        external: bool,
    ) -> Option<String> {
        match self.mode {
            CellMode::Verified => self.tree.phase_failure(cell, cpu, now, TreePhase::Rest),
            _ => self.stdout.result_failure(cell, cpu, now, external),
        }
    }

    /// Why the cell's last phase has run out at `now` with `cpu` used, if it
    /// has: a verified cell's comparison, or the teardown after `RESULT` of a
    /// guest that prints no `READY`.
    fn last_phase_failure(&self, cell: usize, cpu: Duration, now: Instant) -> Option<String> {
        match self.mode {
            CellMode::Streaming => None,
            CellMode::StreamingWithoutReady => self.stdout.post_result_failure(cell, cpu, now),
            CellMode::Verified => self.tree.phase_failure(cell, cpu, now, TreePhase::Compare),
        }
    }

    /// Why a cell that Hermit finished (`hermit_succeeded`) still fails, if it
    /// does: a verified cell's missing run line or unmatched runs, or a guest
    /// process never seen where the startup waited for one. A failed Hermit
    /// run reports its own failure.
    fn end_failure(&self, cell: usize, hermit_succeeded: bool) -> Option<String> {
        if !hermit_succeeded {
            return None;
        }
        let why = match self.mode {
            CellMode::Streaming => None,
            CellMode::StreamingWithoutReady => self.stdout.end_failure(),
            CellMode::Verified => self.tree.end_failure(),
        };
        why.map(|why| format!("cell {cell}: {why}"))
    }

    /// The cell's phase line, all in tree-read CPU: each phase's CPU and how it
    /// ended, the rest of `tree_cpu` (Hermit's work outside the phases), and
    /// `tree_cpu`, the cell's CPU at its last tree reading.
    fn summary(&self, tree_cpu: Duration) -> String {
        let spans = match self.mode {
            CellMode::Verified => self.tree.spans(tree_cpu),
            _ => self.stdout.spans(tree_cpu),
        };
        let phases: Duration = spans.iter().map(|span| span.cpu).sum();
        let mut parts: Vec<String> = spans.iter().map(ToString::to_string).collect();
        let other = tree_cpu.saturating_sub(phases);
        parts.push(format!("other {:.2}s", other.as_secs_f64()));
        parts.push(format!("tree readings {:.2}s CPU", tree_cpu.as_secs_f64()));
        parts.join(", ")
    }
}

/// The whole cell's limits: `CELL_CPU_BOUND`, what is left of the test's
/// `TEST_CPU_BUDGET`, and the cell's wall backstop.
struct CellBudget {
    started: Instant,
    deadline: Instant,
    limit: &'static str,
    test_cpu_before: Duration,
}

impl CellBudget {
    fn new(started: Instant, test_deadline: Instant, test_cpu_before: Duration) -> Self {
        let (deadline, limit) = phase_deadline(started, WATCHDOG_BACKSTOP, test_deadline);
        Self {
            started,
            deadline,
            limit,
            test_cpu_before,
        }
    }

    /// Why the cell is out of budget at `now` with `cell_cpu` used, if it is.
    fn failure(
        &self,
        cell: usize,
        cell_cpu: Duration,
        now: Instant,
        process_exited: bool,
        ready: bool,
    ) -> Option<String> {
        if cell_cpu < CELL_CPU_BOUND
            && self.test_cpu_before + cell_cpu < TEST_CPU_BUDGET
            && now < self.deadline
        {
            return None;
        }
        Some(format!(
            "cell {cell}: watchdog deadline {:.1}s after starting Hermit, at {}; \
             cell CPU {:.2}s of {:.1}s, test CPU {:.2}s of {:.1}s; \
             process_exited={process_exited}, ready={ready}",
            now.saturating_duration_since(self.started).as_secs_f64(),
            self.limit,
            cell_cpu.as_secs_f64(),
            CELL_CPU_BOUND.as_secs_f64(),
            (self.test_cpu_before + cell_cpu).as_secs_f64(),
            TEST_CPU_BUDGET.as_secs_f64(),
        ))
    }
}

/// The lines of Hermit's `run --verify` stderr that mark its guest runs, as
/// Hermit prints them: `:: Run1...` and `:: Run2...` as each run starts
/// (`diagnostic_eprintln!(":: {}", "Run1...".yellow().bold())` and the same for
/// `Run2...`, hermit-cli/src/bin/hermit/run.rs:19582 and 19806), and
/// `:: Comparing captured verification logs...` after both (an `eprintln!` in
/// hermit-cli/src/bin/hermit/verify.rs:2293-2296).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HermitRunLine {
    Run1,
    Run2,
    Comparing,
}

impl HermitRunLine {
    const ALL: [Self; 3] = [Self::Run1, Self::Run2, Self::Comparing];

    /// The line as Hermit prints it, without colour.
    fn text(self) -> &'static str {
        match self {
            Self::Run1 => ":: Run1...",
            Self::Run2 => ":: Run2...",
            Self::Comparing => ":: Comparing captured verification logs...",
        }
    }
}

/// Which of those lines `line` is, ignoring the colour escapes Hermit may add.
fn hermit_run_line(line: &str) -> Option<HermitRunLine> {
    let plain = strip_sgr(line);
    HermitRunLine::ALL
        .into_iter()
        .find(|run_line| plain.trim_end() == run_line.text())
}

/// `text` without its ANSI SGR escapes (`ESC [ ... m`).
fn strip_sgr(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.clone().next() == Some('[') {
            // Skip the escape through its final `m`.
            chars.by_ref().find(|&c| c == 'm');
        } else {
            plain.push(c);
        }
    }
    plain
}

/// Hermit's INFO logs of a verified cell's runs, kept in a directory of the
/// cell's trial by `--keep-logs --verify-log-dir`. For each pair of runs Hermit
/// creates one `run1_log_*` and one `run2_log_*` file there before it prints
/// that pair's `:: Run1...` line (`temp_log_files_in` in
/// hermit-cli/src/bin/hermit/verify.rs, called from the verified run in
/// run.rs), and writes each run's INFO records to its file while the run goes
/// on. A run's file stays when its guest process is gone, so, unlike a reading
/// of the process tree, it cannot miss a guest that lived less than one
/// reading. Hermit keeps run 1's log on every path, and both logs after any
/// outcome but a match; after a match it deletes run 2's log
/// (`compare_two_runs` in verify.rs), which is why the verdict on a run 2
/// waits for Hermit's verdict (`HeldRunTwo`).
struct VerifyLogs {
    dir: PathBuf,
    /// Every log file found so far, held open so that a file removed later is
    /// still read: its device and inode, its name, and the open file.
    held: Vec<((u64, u64), String, fs::File)>,
}

impl VerifyLogs {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            held: Vec::new(),
        }
    }

    /// Whether run `run` (1 or 2) of Hermit's `pair`-th pair of runs had a
    /// guest: whether at least `pair` of the run-`run` logs show a syscall
    /// that a guest thread completed (`log_shows_a_guest_syscall`). Hermit
    /// begins a pair only after both runs of the pair before it ran (it reruns
    /// a pair only after comparing two finished runs), so the earlier pairs'
    /// logs count `pair - 1`, and a later pair's log, which a late read of
    /// Hermit's line may already find, exists only if this pair's run ran.
    fn guest_ran(&mut self, run: u8, pair: usize) -> Result<bool, String> {
        self.hold_new_logs()?;
        let prefix = format!("run{run}_log_");
        let mut shown = 0;
        for (_, name, file) in &self.held {
            if !name.starts_with(&prefix) {
                continue;
            }
            match log_shows_a_guest_syscall(file) {
                Ok(true) => shown += 1,
                Ok(false) => {}
                Err(error) => {
                    return Err(format!(
                        "cannot read Hermit's verification log {name} in {}: {error}",
                        self.dir.display()
                    ));
                }
            }
        }
        Ok(shown >= pair)
    }

    /// Open and hold every run log in the directory that is not held yet.
    fn hold_new_logs(&mut self) -> Result<(), String> {
        let unlisted = |error: std::io::Error| {
            format!(
                "cannot list Hermit's verification logs in {}: {error}",
                self.dir.display()
            )
        };
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(unlisted)? {
            let entry = entry.map_err(unlisted)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("run1_log_") || name.starts_with("run2_log_")) {
                continue;
            }
            let file = match fs::File::open(entry.path()) {
                Ok(file) => file,
                // A file removed since the listing has nothing left to hold.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(format!(
                        "cannot open Hermit's verification log {name} in {}: {error}",
                        self.dir.display()
                    ));
                }
            };
            let metadata = file.metadata().map_err(|error| {
                format!("cannot stat Hermit's verification log {name}: {error}")
            })?;
            found.push(((metadata.dev(), metadata.ino()), name, file));
        }
        for (id, name, file) in found {
            if !self.held.iter().any(|(held, _, _)| *held == id) {
                self.held.push((id, name, file));
            }
        }
        Ok(())
    }

    /// Move the logs out of the trial `trial`, which is deleted when the cell
    /// returns, to the directory beside it, and say where they went. Explicit
    /// `--keep-logs` turns off Hermit's own store for the logs of a failed
    /// comparison (`failed_log_retention` in run.rs), so the cell keeps them.
    fn keep_beside(&self, trial: &Path) -> String {
        let kept = PathBuf::from(format!("{}-verify-logs", trial.display()));
        match fs::rename(&self.dir, &kept) {
            Ok(()) => format!("Hermit's verification logs are kept in {}", kept.display()),
            Err(error) => format!(
                "Hermit's verification logs could not be kept: moving {} to {} failed: {error}",
                self.dir.display(),
                kept.display()
            ),
        }
    }
}

/// Hermit's line after a matched comparison, when it deleted run 2's log and
/// kept run 1's (`compare_two_runs` in hermit-cli/src/bin/hermit/verify.rs,
/// with the labels `run 1` and `run 2` that `run --verify` gives the runs).
const DELETED_RUN_TWO_LOG_LINE: &str =
    ":: Deleted run 2's log: it matched run 1's, which is kept as the golden log";

/// Whether Hermit's stderr line `line` is `DELETED_RUN_TWO_LOG_LINE`.
fn is_deleted_run_two_log_line(line: &str) -> bool {
    strip_sgr(line).trim_end() == DELETED_RUN_TWO_LOG_LINE
}

/// A verified cell's run 2 that no reading saw, whose sight is pending
/// (`PhaseClock::observe_pending_run_two`) because Hermit deletes its log if
/// the comparison matches: the number of its pair of runs. Its
/// `:: Comparing captured verification logs...` line has reached the phase
/// clock on time; only the verdict on the run waits for Hermit's verdict on
/// the comparison.
struct HeldRunTwo {
    pair: usize,
}

impl HeldRunTwo {
    /// Whether Hermit's stderr line `line` decides a held run 2: the line
    /// after a match that deleted run 2's log, or a run line, after which
    /// Hermit has moved on.
    fn decided_by(line: &str) -> bool {
        is_deleted_run_two_log_line(line) || hermit_run_line(line).is_some()
    }

    /// Decide the held run 2 by Hermit's stderr line `next` (`decided_by`), or
    /// by the end of Hermit's stderr (`None`), and settle its pending sight in
    /// `phases` (`PhaseClock::resolve_pending_run_two`). After a match that
    /// deleted run 2's log, run 2 was seen if the pair's run 1 log, which
    /// Hermit keeps, shows a guest syscall: the match compared every INFO
    /// record of the two logs exactly, the guest syscall records included
    /// (`BitwiseInfoV1`), so run 2's log held the same record. After any other
    /// outcome Hermit keeps run 2's log, and run 2 was seen only if that log
    /// shows a guest syscall. A run 2 seen neither way fails by name with
    /// `observe_line`'s text; a log that cannot be read is also the error
    /// returned. A reading taken while the run was held cannot stand for it:
    /// its line had already closed its startup and opened the compare phase.
    fn release(
        self,
        next: Option<&str>,
        phases: &mut PhaseClock,
        logs: &mut VerifyLogs,
    ) -> Result<(), String> {
        let run = if next.is_some_and(is_deleted_run_two_log_line) {
            1
        } else {
            2
        };
        let seen = logs.guest_ran(run, self.pair);
        phases.resolve_pending_run_two(matches!(seen, Ok(true)));
        seen.map(|_| ())
    }
}

/// Whether the Hermit INFO log open as `file` holds, from its start, a Detcore
/// record of a syscall that a guest thread completed (`is_guest_syscall_record`).
fn log_shows_a_guest_syscall(file: &fs::File) -> std::io::Result<bool> {
    let mut reader = file;
    reader.seek(std::io::SeekFrom::Start(0))?;
    for line in BufReader::new(reader).split(b'\n') {
        if is_guest_syscall_record(&String::from_utf8_lossy(&line?)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether one line of a Hermit INFO log is a Detcore record of a syscall that
/// a guest thread completed: a `DETLOG` record whose structured suffix
/// (` DETLOG_RECORD=` and its JSON: `RECORD_SEPARATOR` and `DetLogRecord` in
/// detcore/src/detlog.rs) has the event kind `syscall_result`, which Detcore
/// gives only to syscalls that guest threads complete (`DetLogEvent`). Its
/// other records, such as scheduler turns, prove nothing about a guest.
fn is_guest_syscall_record(line: &str) -> bool {
    let line = strip_sgr(line);
    let Some((message, record)) = line.rsplit_once(" DETLOG_RECORD=") else {
        return false;
    };
    message.contains("DETLOG ")
        && serde_json::from_str::<serde_json::Value>(record.trim_end())
            .is_ok_and(|record| record["event"]["kind"] == "syscall_result")
}

/// CPU seconds, for the phase-clock tests' timelines.
fn cpu_secs(secs: f64) -> Duration {
    Duration::from_secs_f64(secs)
}

/// A test deadline far past every phase-clock test's timeline, so that only
/// the CPU bounds and each phase's own wall bound apply.
fn far_deadline(t0: Instant) -> Instant {
    t0 + Duration::from_secs(10_000)
}

/// Give `clock` a reading of the tree taken `secs` into a timeline that began
/// at `t0`: at tick `secs * 100`, with `secs` of CPU used (CPU follows wall
/// time here, as it nearly did in the measured cells) and these `guests`.
fn read_tree(clock: &mut PhaseClock, t0: Instant, secs: f64, guests: &[Guest]) {
    let tick = (secs * 100.0).round() as u64;
    clock.observe_tree(t0 + cpu_secs(secs), tick, cpu_secs(secs), guests);
}

/// Under `--verify`, Hermit forwards the guest's stdout only after both runs
/// and their comparison, so `READY` cannot end a verified run's startup. This
/// timeline is synthetic: it follows the order of a failing CI cell on a Xeon
/// Platinum 8321HC host (2026-11-29), whose Hermit had printed both run lines
/// and was comparing when its 4.86 CPU-s were charged to startup, but the
/// split of that CPU between the runs is made up.
#[test]
fn a_verified_cells_startup_bound_charges_each_runs_startup_not_the_whole_cell() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    read_tree(&mut clock, t0, 0.10, &[]);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 2.20, &[(101, 20)]);
    read_tree(&mut clock, t0, 2.30, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 2.55, &[(202, 240)]);
    read_tree(&mut clock, t0, 4.50, &[(202, 240)]);
    read_tree(&mut clock, t0, 4.60, &[]);
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    let (cpu, now) = (cpu_secs(4.86), t0 + cpu_secs(4.86));
    clock.observe_stdout(false, false, cpu, now);
    assert_eq!(clock.startup_failure(1, cpu, now), None);
    assert_eq!(clock.result_failure(1, cpu, now, false), None);
}

/// A verified run whose guest process was seen and then never ended lost its
/// interruption: the run's result bound fails it, not its startup bound.
#[test]
fn a_hang_after_the_guest_started_is_charged_to_the_result_bound() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    let hung = 0.25 + RESULT_CPU_BOUND.as_secs_f64() + 0.01;
    read_tree(&mut clock, t0, hung, &[(101, 20)]);
    let (cpu, now) = (cpu_secs(hung), t0 + cpu_secs(hung));
    let failure = clock
        .startup_failure(1, cpu, now)
        .or_else(|| clock.result_failure(1, cpu, now, false));
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("run 1") && text.contains("result CPU bound")),
        "expected run 1's result bound, got {failure:?}"
    );
}

/// A verified run whose guest process is never seen is held to the startup
/// bound.
#[test]
fn a_run_whose_guest_never_starts_fails_by_the_startup_bound() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    let below = STARTUP_CPU_BOUND.as_secs_f64() - 0.01;
    read_tree(&mut clock, t0, below, &[]);
    let (cpu, now) = (cpu_secs(below), t0 + cpu_secs(below));
    assert_eq!(clock.startup_failure(1, cpu, now), None);
    let (cpu, now) = (STARTUP_CPU_BOUND, t0 + STARTUP_CPU_BOUND);
    let failure = clock.startup_failure(1, cpu, now);
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("startup CPU bound")),
        "{failure:?}"
    );
}

/// A verified cell's second run whose guest process is never seen is held to
/// the startup bound too.
#[test]
fn a_second_runs_slow_startup_fails_by_the_startup_bound() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 2.30, &[]);
    clock.observe_hermit_line(":: Run2...");
    let slow = 2.30 + STARTUP_CPU_BOUND.as_secs_f64() + 0.01;
    read_tree(&mut clock, t0, slow, &[]);
    let failure = clock.startup_failure(1, cpu_secs(slow), t0 + cpu_secs(slow));
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("startup CPU bound")),
        "{failure:?}"
    );
}

/// The whole-cell bound and the test's CPU budget apply whatever the phases.
#[test]
fn a_verified_cell_over_its_cell_bound_fails_by_the_cell_bound() {
    let t0 = Instant::now();
    let budget = CellBudget::new(t0, far_deadline(t0), Duration::ZERO);
    let below = cpu_secs(CELL_CPU_BOUND.as_secs_f64() - 0.01);
    assert_eq!(budget.failure(1, below, t0 + below, false, false), None);
    let failure = budget.failure(1, CELL_CPU_BOUND, t0 + CELL_CPU_BOUND, false, false);
    let bound = format!(
        "cell CPU {:.2}s of {:.1}s",
        CELL_CPU_BOUND.as_secs_f64(),
        CELL_CPU_BOUND.as_secs_f64()
    );
    assert!(
        failure.as_deref().is_some_and(|text| text.contains(&bound)),
        "{failure:?}"
    );
    let spent = CellBudget::new(t0, far_deadline(t0), TEST_CPU_BUDGET - cpu_secs(1.0));
    assert!(
        spent
            .failure(1, cpu_secs(1.0), t0 + cpu_secs(1.0), false, false)
            .is_some()
    );
}

/// A streaming cell keeps today's rule exactly: its guest's `RESULT` line ends
/// its phases, and a guest that never prints one after `READY` fails by the
/// result bound, with today's text.
#[test]
fn a_streaming_cell_keeps_its_result_bound() {
    let t0 = Instant::now();
    let mut ended = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Streaming);
    ended.observe_stdout(true, false, cpu_secs(0.40), t0 + cpu_secs(0.40));
    ended.observe_stdout(true, true, cpu_secs(1.20), t0 + cpu_secs(1.20));
    // Past the result bound: once RESULT is printed, no phase bound applies.
    let past = 1.20 + RESULT_CPU_BOUND.as_secs_f64() + 1.0;
    let (cpu, now) = (cpu_secs(past), t0 + cpu_secs(past));
    assert_eq!(ended.startup_failure(1, cpu, now), None);
    assert_eq!(ended.result_failure(1, cpu, now, true), None);
    let mut hung = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Streaming);
    hung.observe_stdout(true, false, cpu_secs(0.40), t0 + cpu_secs(0.40));
    let bound = RESULT_CPU_BOUND.as_secs_f64();
    let (cpu, now) = (cpu_secs(0.40 + bound), t0 + cpu_secs(0.40 + bound));
    hung.observe_stdout(true, false, cpu, now);
    let expected = format!(
        "cell 1: no RESULT line {bound:.1}s after READY \
         ({bound:.2}s CPU of {bound:.1}s result CPU bound), at its phase bound \
         (external=true): the blocked call was not interrupted"
    );
    assert_eq!(
        hung.result_failure(1, cpu, now, true).as_deref(),
        Some(expected.as_str())
    );
}

/// A process that started (was forked) before the last reading that saw run
/// 1's guest processes alive belongs to run 1, however late it is first seen:
/// Hermit forks run 2's guest only after run 1's processes are gone. So it
/// cannot end run 2's startup, which goes on.
#[test]
fn a_process_left_from_run_one_does_not_end_run_twos_startup() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 2.20, &[(101, 20)]);
    read_tree(&mut clock, t0, 2.30, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 2.40, &[(150, 200)]);
    let slow = 2.30 + STARTUP_CPU_BOUND.as_secs_f64() + 0.01;
    read_tree(&mut clock, t0, slow, &[(150, 200)]);
    let failure = clock.startup_failure(1, cpu_secs(slow), t0 + cpu_secs(slow));
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("startup CPU bound")),
        "{failure:?}"
    );
}

/// Hermit colours its run lines when it colours its stderr.
#[test]
fn hermits_run_lines_are_recognised_with_or_without_colour() {
    assert_eq!(hermit_run_line(":: Run1..."), Some(HermitRunLine::Run1));
    assert_eq!(hermit_run_line(":: Run2..."), Some(HermitRunLine::Run2));
    assert_eq!(
        hermit_run_line(":: \u{1b}[1;33mRun2...\u{1b}[0m"),
        Some(HermitRunLine::Run2)
    );
    assert_eq!(
        hermit_run_line(":: \u{1b}[1;33mComparing captured verification logs...\u{1b}[0m"),
        Some(HermitRunLine::Comparing)
    );
    assert_eq!(hermit_run_line("guest: :: Run2..."), None);
    assert_eq!(hermit_run_line(":: Run3..."), None);
}

/// A verified cell's phase boundaries come from readings of its process tree,
/// so a Hermit run line that this harness reads early or late moves none of
/// them: the same readings give the same phases and verdicts wherever the
/// line arrives, except before any reading has seen run 1's guest. There the
/// line says run 1 ended with no guest seen, and the cell fails by name.
#[test]
fn a_late_run_line_does_not_move_a_boundary() {
    let t0 = Instant::now();
    let readings: Vec<(f64, Vec<Guest>)> = vec![
        (0.25, vec![(101, 20)]),
        (2.20, vec![(101, 20)]),
        (2.30, vec![]),
        (2.55, vec![(202, 240)]),
        (4.50, vec![(202, 240)]),
        (4.60, vec![]),
    ];
    let phases_with_run2_before = |reading: usize| {
        let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
        clock.observe_hermit_line(":: Run1...");
        for (index, (secs, guests)) in readings.iter().enumerate() {
            if index == reading {
                clock.observe_hermit_line(":: Run2...");
            }
            read_tree(&mut clock, t0, *secs, guests);
        }
        if reading == readings.len() {
            clock.observe_hermit_line(":: Run2...");
        }
        clock.observe_hermit_line(":: Comparing captured verification logs...");
        (clock.summary(cpu_secs(4.86)), clock.end_failure(1, true))
    };
    let on_time = phases_with_run2_before(3);
    for reading in [1, 2, 4, 5, 6] {
        assert_eq!(
            phases_with_run2_before(reading),
            on_time,
            "Run2 read before reading {reading}"
        );
    }
    assert!(
        on_time.0.contains("run 2 startup 0.25s (guest pid 202)"),
        "{on_time:?}"
    );
    assert_eq!(on_time.1, None);
    let too_early = phases_with_run2_before(0);
    let expected = "cell 1: run 1 ended (Hermit's `:: Run2...` line) but no guest process \
                    with the guest's argv[0] was seen in it";
    assert_eq!(too_early.1.as_deref(), Some(expected));
}

/// When Hermit reruns the pair because a host input changed, the comparison
/// runs on until the rerun's guest process is seen (so it also holds the
/// rerun's own startup), and the rerun's runs are bounded and counted like the
/// first pair's.
#[test]
fn a_rerun_pair_is_bounded_and_counted() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 1.00, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 1.25, &[(202, 110)]);
    read_tree(&mut clock, t0, 2.00, &[]);
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 2.50, &[(303, 230)]);
    read_tree(&mut clock, t0, 3.00, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 3.25, &[(404, 310)]);
    let summary = clock.summary(cpu_secs(3.25));
    for part in [
        "compare 0.50s (rerun guest pid 303)",
        "attempt 2 run 1 rest 0.50s (guest exit)",
        "attempt 2 run 2 startup 0.25s (guest pid 404)",
    ] {
        assert!(summary.contains(part), "{part:?} not in {summary:?}");
    }
    let hung = 3.25 + RESULT_CPU_BOUND.as_secs_f64() + 0.01;
    read_tree(&mut clock, t0, hung, &[(404, 310)]);
    let failure = clock.result_failure(1, cpu_secs(hung), t0 + cpu_secs(hung), false);
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("attempt 2 run 2 rest")),
        "{failure:?}"
    );
    read_tree(&mut clock, t0, hung + 0.04, &[]);
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    assert_eq!(clock.fault(1), None);
    assert_eq!(clock.end_failure(1, true), None);
}

/// The comparison after a verified cell's two runs keeps its own bound.
#[test]
fn the_comparison_keeps_its_own_bound() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 1.00, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 1.25, &[(202, 110)]);
    read_tree(&mut clock, t0, 2.00, &[]);
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    let bound = COMPARE_CPU_BOUND.as_secs_f64();
    let (cpu, now) = (
        cpu_secs(2.00 + bound - 0.01),
        t0 + cpu_secs(2.00 + bound - 0.01),
    );
    assert_eq!(clock.last_phase_failure(1, cpu, now), None);
    let (cpu, now) = (cpu_secs(2.00 + bound), t0 + cpu_secs(2.00 + bound));
    let expected = format!(
        "cell 1: compare: Hermit still running since run 2's guest processes exited \
         (the comparison did not finish), {bound:.1}s ({bound:.2}s CPU of {bound:.1}s compare CPU bound), \
         at its phase bound"
    );
    let failure = clock.last_phase_failure(1, cpu, now);
    assert_eq!(failure.as_deref(), Some(expected.as_str()));
    assert_eq!(clock.startup_failure(1, cpu, now), None);
    assert_eq!(clock.result_failure(1, cpu, now, false), None);
}

/// Hermit's run lines must come in its order, and a verified cell that Hermit
/// finished must have shown every one: otherwise the cell fails by name.
#[test]
fn an_out_of_order_or_missing_run_line_fails_by_name() {
    let t0 = Instant::now();
    let new_clock = || PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    let mut skipped = new_clock();
    skipped.observe_hermit_line(":: Run1...");
    read_tree(&mut skipped, t0, 0.25, &[(101, 20)]);
    skipped.observe_hermit_line(":: Comparing captured verification logs...");
    let fault = skipped.fault(1);
    assert!(
        fault
            .as_deref()
            .is_some_and(|text| text.ends_with("line came where its `:: Run2...` line was due")),
        "{fault:?}"
    );
    let mut unfinished = new_clock();
    unfinished.observe_hermit_line(":: Run1...");
    read_tree(&mut unfinished, t0, 0.25, &[(101, 20)]);
    read_tree(&mut unfinished, t0, 1.00, &[]);
    unfinished.observe_hermit_line(":: Run2...");
    read_tree(&mut unfinished, t0, 1.25, &[(202, 110)]);
    let expected = "cell 1: Hermit exited without its \
                    `:: Comparing captured verification logs...` line";
    assert_eq!(unfinished.end_failure(1, true).as_deref(), Some(expected));
    let silent = new_clock();
    let expected = "cell 1: Hermit exited without its `:: Run1...` line";
    assert_eq!(silent.end_failure(1, true).as_deref(), Some(expected));
}

/// A verified run whose guest truly never started, so that no reading saw its
/// process and Hermit's log of the run shows no syscall of a guest, fails by
/// name as soon as Hermit's next run line says that the run is over (arm a).
/// A run whose guest did run, but started and exited between two readings,
/// was seen in Hermit's log of the run and passes (arm b): the shape of the
/// cells that failed in continuous CI on 2026-11-30, whose run 2 guest lived
/// less than one reading. The same shape with no sight in a log fails by name
/// on run 2 (the control for arm b).
#[test]
fn a_verified_run_whose_guest_is_never_found_fails_by_name() {
    let t0 = Instant::now();
    // (a) Run 1's guest never started: no reading saw it, and its log shows no
    // guest syscall, so the cell reports no sight of it before the line.
    let mut unseen = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    unseen.observe_hermit_line(":: Run1...");
    read_tree(&mut unseen, t0, 0.25, &[]);
    assert_eq!(unseen.unseen_run_ended_by(":: Run2..."), Some((1, 1)));
    unseen.observe_hermit_line(":: Run2...");
    let expected = "cell 1: run 1 ended (Hermit's `:: Run2...` line) but no guest process \
                    with the guest's argv[0] was seen in it";
    assert_eq!(unseen.fault(1).as_deref(), Some(expected), "arm (a)");
    // (b) Run 2's guest ran between the readings at 1.00 s and 2.00 s. The
    // cell makes its sight pending at Hermit's next run line, before the line
    // itself, which then reaches the clock on time; Hermit's verdict on the
    // comparison shows its guest (`HeldRunTwo::release`).
    let mut short = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    short.observe_hermit_line(":: Run1...");
    read_tree(&mut short, t0, 0.25, &[(101, 20)]);
    read_tree(&mut short, t0, 1.00, &[]);
    short.observe_hermit_line(":: Run2...");
    read_tree(&mut short, t0, 2.00, &[]);
    let comparing = ":: Comparing captured verification logs...";
    assert_eq!(short.unseen_run_ended_by(comparing), Some((2, 1)));
    assert!(short.observe_pending_run_two(comparing, t0 + cpu_secs(2.00), cpu_secs(2.00)));
    short.observe_hermit_line(comparing);
    short.resolve_pending_run_two(true);
    assert_eq!(short.fault(1), None, "arm (b)");
    assert_eq!(short.end_failure(1, true), None, "arm (b)");
    let summary = short.summary(cpu_secs(2.10));
    assert!(
        summary.contains("run 2 startup 1.00s (guest ran between readings, by Hermit's run log)"),
        "arm (b): {summary}"
    );
    // Control for (b): the same readings and lines with no sight in a log fail
    // by name on run 2, as a run 2 whose guest never started must.
    let mut never = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    never.observe_hermit_line(":: Run1...");
    read_tree(&mut never, t0, 0.25, &[(101, 20)]);
    read_tree(&mut never, t0, 1.00, &[]);
    never.observe_hermit_line(":: Run2...");
    read_tree(&mut never, t0, 2.00, &[]);
    never.observe_hermit_line(comparing);
    let expected = "cell 1: run 2 ended (Hermit's `:: Comparing captured verification logs...` \
                    line) but no guest process with the guest's argv[0] was seen in it";
    assert_eq!(
        never.fault(1).as_deref(),
        Some(expected),
        "control for arm (b)"
    );
}

/// A verified run 1 that no reading saw, but whose guest Hermit's run log
/// shows, counts as seen when Hermit's `:: Run2...` line ends it: in the first
/// pair, from run 1's startup, and in a rerun pair, from the compare phase
/// (`observe_logged_run`). The cell passes, and the next reading's guest opens
/// run 2's phases. The first timeline is the shape of a cell that failed in
/// continuous CI on 2026-11-30, whose run 1 guest lived less than one reading.
/// The same timelines with no sight in a log fail by name on run 1 (the
/// controls).
#[test]
fn a_verified_run_one_seen_only_in_its_log_counts_as_seen() {
    let t0 = Instant::now();
    let comparing = ":: Comparing captured verification logs...";
    let expected = "cell 1: run 1 ended (Hermit's `:: Run2...` line) but no guest process \
                    with the guest's argv[0] was seen in it";
    // (1) The first pair: no reading saw run 1's guest; its log shows one.
    let mut first = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    first.observe_hermit_line(":: Run1...");
    read_tree(&mut first, t0, 0.50, &[]);
    assert_eq!(first.unseen_run_ended_by(":: Run2..."), Some((1, 1)));
    first.observe_run_logged(":: Run2...", t0 + cpu_secs(0.50), cpu_secs(0.50));
    first.observe_hermit_line(":: Run2...");
    assert_eq!(first.fault(1), None, "(1) run 1 seen by its log");
    read_tree(&mut first, t0, 0.75, &[(202, 60)]);
    read_tree(&mut first, t0, 1.50, &[]);
    first.observe_hermit_line(comparing);
    assert_eq!(first.fault(1), None, "(1)");
    assert_eq!(first.end_failure(1, true), None, "(1)");
    let summary = first.summary(cpu_secs(1.60));
    for part in [
        "run 1 startup 0.50s (guest ran between readings, by Hermit's run log)",
        "run 2 startup 0.25s (guest pid 202)",
        "run 2 rest 0.75s (guest exit)",
    ] {
        assert!(summary.contains(part), "(1): {part:?} not in {summary:?}");
    }
    // (2) Control for (1): the same readings and lines with no sight in a log.
    let mut first_never = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    first_never.observe_hermit_line(":: Run1...");
    read_tree(&mut first_never, t0, 0.50, &[]);
    first_never.observe_hermit_line(":: Run2...");
    assert_eq!(first_never.fault(1).as_deref(), Some(expected), "(2)");
    // (3) A rerun pair: after a seen pair, no reading saw the rerun's run 1
    // guest; its log shows one.
    let rerun_clock = || {
        let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
        clock.observe_hermit_line(":: Run1...");
        read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
        read_tree(&mut clock, t0, 1.00, &[]);
        clock.observe_hermit_line(":: Run2...");
        read_tree(&mut clock, t0, 1.25, &[(202, 110)]);
        read_tree(&mut clock, t0, 2.00, &[]);
        clock.observe_hermit_line(comparing);
        clock.observe_hermit_line(":: Run1...");
        read_tree(&mut clock, t0, 2.50, &[]);
        clock
    };
    let mut rerun = rerun_clock();
    assert_eq!(rerun.unseen_run_ended_by(":: Run2..."), Some((1, 2)));
    rerun.observe_run_logged(":: Run2...", t0 + cpu_secs(2.50), cpu_secs(2.50));
    rerun.observe_hermit_line(":: Run2...");
    assert_eq!(rerun.fault(1), None, "(3) rerun's run 1 seen by its log");
    read_tree(&mut rerun, t0, 2.75, &[(404, 260)]);
    let summary = rerun.summary(cpu_secs(2.75));
    for part in [
        "compare 0.50s (rerun guest ran between readings, by Hermit's run log)",
        "attempt 2 run 2 startup 0.25s (guest pid 404)",
    ] {
        assert!(summary.contains(part), "(3): {part:?} not in {summary:?}");
    }
    // (4) Control for (3): the same rerun with no sight in a log.
    let mut rerun_never = rerun_clock();
    rerun_never.observe_hermit_line(":: Run2...");
    assert_eq!(rerun_never.fault(1).as_deref(), Some(expected), "(4)");
}

/// A Detcore record of a syscall that a guest thread completed, as a Hermit
/// INFO log holds it: the message of a `finish syscall` record (the form
/// tests/common/kvm_waitid_copyout.rs reads from real logs) and its structured
/// suffix (`RECORD_SEPARATOR` and `DetLogRecord` in detcore/src/detlog.rs).
const GUEST_SYSCALL_RECORD: &str = "DETLOG [syscall][detcore, dtid 3] finish syscall #1: \
     brk(0x0) = 0x5555555a3000 DETLOG_RECORD={\"schema\":1,\"event\":{\"kind\":\
     \"syscall_result\",\"finished_syscall_number\":1}}";

/// A real `finish syscall` record, copied byte for byte from line 17 of the
/// kept `run1_log_*` of a passing ptrace `--verify` cell, the manifest's
/// `c-programs/add-key-enosys`, in one validation run of Hermit 39a8580d
/// (2026-11-30). It is a form fixture: it shows that a record as Hermit's file
/// log writes it, with its timestamp and target prefix, reads as a guest's
/// completed syscall. It does not come from an `external_signal_interrupt`
/// cell: before this change the harness kept no run logs of its cells.
const CAPTURED_GUEST_SYSCALL_RECORD: &str = r#"2026-11-30T11:01:23.065113Z  INFO detcore: DETLOG [syscall][detcore, dtid 3] finish syscall #2: brk(NULL) = Ok(93824992251904) DETLOG_RECORD={"schema":1,"event":{"kind":"syscall_result","finished_syscall_number":2}}"#;

/// A Detcore record that is not a guest's completed syscall.
const SCHEDULER_RECORD: &str =
    "DETLOG [scheduler] committed turn DETLOG_RECORD={\"schema\":1,\"event\":{\"kind\":\"other\"}}";

/// Only a record of a syscall that a guest thread completed shows a run's
/// guest, whatever the log line's prefix and colour; Detcore's other records,
/// a syscall only entered, text that merely contains the suffix, and a suffix
/// that does not parse do not. Hermit builds its file logs without colour
/// (`with_ansi(false)` in hermit-cli/src/bin/hermit/tracing.rs), so the colour
/// case guards a change there: a reset after the record's JSON would otherwise
/// make the JSON unreadable.
#[test]
fn a_run_log_shows_its_guest_only_by_a_completed_guest_syscall() {
    assert!(is_guest_syscall_record(GUEST_SYSCALL_RECORD));
    assert!(
        is_guest_syscall_record(CAPTURED_GUEST_SYSCALL_RECORD),
        "{CAPTURED_GUEST_SYSCALL_RECORD:?}"
    );
    let coloured =
        format!("\u{1b}[32m INFO\u{1b}[0m detcore::syscalls: {GUEST_SYSCALL_RECORD}\u{1b}[0m");
    assert!(is_guest_syscall_record(&coloured), "{coloured:?}");
    let entered = GUEST_SYSCALL_RECORD.replace(
        "\"syscall_result\",\"finished_syscall_number\":1",
        "\"syscall\"",
    );
    for line in [
        SCHEDULER_RECORD,
        entered.as_str(),
        "the guest wrote DETLOG_RECORD={\"schema\":1,\"event\":{\"kind\":\"syscall_result\"}}",
        "DETLOG [syscall][detcore, dtid 3] finish syscall #1 DETLOG_RECORD={\"schema\":",
        "",
    ] {
        assert!(!is_guest_syscall_record(line), "{line:?}");
    }
}

/// Run `r` of Hermit's `k`-th pair of runs had a guest when at least `k` of the
/// run-`r` logs show a completed guest syscall: a rerun pair's log counts only
/// once it shows its own guest, a file that is not a run log never counts, and
/// a log already found is still read after it is removed.
#[test]
fn verify_logs_count_a_guest_syscall_in_each_pairs_run_log() {
    let dir = tempfile::tempdir().expect("failed to create a log directory");
    let write = |name: &str, text: String| {
        fs::write(dir.path().join(name), text).expect("failed to write a run log");
    };
    write(
        "run1_log_aaaaa",
        format!("{SCHEDULER_RECORD}\n{GUEST_SYSCALL_RECORD}\n"),
    );
    write("run2_log_bbbbb", format!("{SCHEDULER_RECORD}\n"));
    write("verify.json", format!("{GUEST_SYSCALL_RECORD}\n"));
    let mut logs = VerifyLogs::new(dir.path().to_path_buf());
    assert_eq!(logs.guest_ran(1, 1), Ok(true));
    assert_eq!(logs.guest_ran(2, 1), Ok(false));
    write("run1_log_ccccc", format!("{SCHEDULER_RECORD}\n"));
    assert_eq!(logs.guest_ran(1, 2), Ok(false));
    write(
        "run1_log_ccccc",
        format!("{SCHEDULER_RECORD}\n{GUEST_SYSCALL_RECORD}\n"),
    );
    assert_eq!(logs.guest_ran(1, 2), Ok(true));
    fs::remove_file(dir.path().join("run1_log_aaaaa")).expect("failed to remove a run log");
    assert_eq!(logs.guest_ran(1, 2), Ok(true));
}

/// A run log that vanished after the listing is skipped, but a run log that
/// cannot be opened for any other reason fails by name instead of reading as
/// a run without a guest.
#[test]
fn verify_logs_fail_by_name_on_a_log_they_cannot_open() {
    let dir = tempfile::tempdir().expect("failed to create a log directory");
    std::os::unix::fs::symlink("nowhere", dir.path().join("run2_log_gone"))
        .expect("failed to make a dangling link");
    let mut logs = VerifyLogs::new(dir.path().to_path_buf());
    assert_eq!(logs.guest_ran(2, 1), Ok(false));
    std::os::unix::fs::symlink("run1_log_loop", dir.path().join("run1_log_loop"))
        .expect("failed to make a looping link");
    let opened = logs.guest_ran(1, 1);
    let named = "cannot open Hermit's verification log run1_log_loop";
    assert!(
        opened.as_ref().is_err_and(|why| why.starts_with(named)),
        "{opened:?}"
    );
}

/// A run 2 that no reading saw, whose sight is pending while its
/// `:: Comparing...` line reaches the clock on time (`HeldRunTwo`), is seen
/// after a match that deleted its log only if the pair's run 1 log shows a
/// guest syscall, and after any other outcome only if its own log does;
/// otherwise its release fails it by name, with `observe_line`'s text.
#[test]
fn a_held_comparing_line_sees_run_two_only_by_its_match_or_its_log() {
    let t0 = Instant::now();
    let comparing = ":: Comparing captured verification logs...";
    let expected = "cell 1: run 2 ended (Hermit's `:: Comparing captured verification logs...` \
                    line) but no guest process with the guest's argv[0] was seen in it";
    // Run 1 seen, run 2 never in a reading: its sight is pending, and its
    // comparing line reaches the clock on time without failing it yet.
    let held_clock = || {
        let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
        clock.observe_hermit_line(":: Run1...");
        read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
        read_tree(&mut clock, t0, 1.00, &[]);
        clock.observe_hermit_line(":: Run2...");
        read_tree(&mut clock, t0, 2.00, &[]);
        assert_eq!(clock.unseen_run_ended_by(comparing), Some((2, 1)));
        assert!(clock.observe_pending_run_two(comparing, t0 + cpu_secs(2.00), cpu_secs(2.00)));
        clock.observe_hermit_line(comparing);
        assert_eq!(clock.fault(1), None, "a pending run 2 has not failed yet");
        (clock, HeldRunTwo { pair: 1 })
    };
    let logs_with = |run1: &str, run2: Option<&str>| {
        let dir = tempfile::tempdir().expect("failed to create a log directory");
        fs::write(dir.path().join("run1_log_aaaaa"), run1).expect("failed to write a run log");
        if let Some(run2) = run2 {
            fs::write(dir.path().join("run2_log_bbbbb"), run2).expect("failed to write a run log");
        }
        let logs = VerifyLogs::new(dir.path().to_path_buf());
        (dir, logs)
    };
    let guest = format!("{SCHEDULER_RECORD}\n{GUEST_SYSCALL_RECORD}\n");
    let no_guest = format!("{SCHEDULER_RECORD}\n");
    // A match deleted run 2's log, and run 1's kept log shows a guest syscall.
    let (mut clock, held) = held_clock();
    let (_dir, mut logs) = logs_with(&guest, None);
    let released = held.release(Some(DELETED_RUN_TWO_LOG_LINE), &mut clock, &mut logs);
    assert_eq!(released, Ok(()));
    assert_eq!(clock.fault(1), None, "a match, run 1 showing a guest");
    assert_eq!(
        clock.end_failure(1, true),
        None,
        "a match, run 1 showing a guest"
    );
    // A match, but run 1's kept log shows no guest syscall.
    let (mut clock, held) = held_clock();
    let (_dir, mut logs) = logs_with(&no_guest, None);
    let released = held.release(Some(DELETED_RUN_TWO_LOG_LINE), &mut clock, &mut logs);
    assert_eq!(released, Ok(()));
    assert_eq!(
        clock.fault(1).as_deref(),
        Some(expected),
        "a match, run 1 showing none"
    );
    // No match, so Hermit kept run 2's log, and it shows a guest syscall.
    let (mut clock, held) = held_clock();
    let (_dir, mut logs) = logs_with(&guest, Some(&guest));
    assert_eq!(held.release(None, &mut clock, &mut logs), Ok(()));
    assert_eq!(clock.fault(1), None, "no match, run 2 showing a guest");
    // No match and run 2's log shows none, or no delete line and no run 2 log.
    for run2 in [Some(no_guest.as_str()), None] {
        let (mut clock, held) = held_clock();
        let (_dir, mut logs) = logs_with(&guest, run2);
        assert_eq!(
            held.release(Some(":: Run1..."), &mut clock, &mut logs),
            Ok(())
        );
        assert_eq!(clock.fault(1).as_deref(), Some(expected), "{run2:?}");
    }
}

/// When Hermit reruns the pair after a divergence, a reading taken while run
/// 2's sight is pending can see the rerun's run 1 guest before Hermit's
/// `:: Run1...` line reaches this harness. That reading ends the compare phase
/// as the rerun's (`rerun guest pid N`): it cannot stand for the run 2 whose
/// log, kept after the divergence, shows no guest, and that run 2 fails by
/// name when the rerun's line releases it.
#[test]
fn a_rerun_guest_seen_while_run_two_is_held_does_not_stand_for_run_two() {
    let t0 = Instant::now();
    let comparing = ":: Comparing captured verification logs...";
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 1.00, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 2.00, &[]);
    assert!(clock.observe_pending_run_two(comparing, t0 + cpu_secs(2.00), cpu_secs(2.00)));
    clock.observe_hermit_line(comparing);
    let held = HeldRunTwo { pair: 1 };
    // The rerun's run 1 guest, forked after the comparison.
    read_tree(&mut clock, t0, 2.50, &[(303, 230)]);
    let summary = clock.summary(cpu_secs(2.50));
    assert!(
        summary.contains("compare 0.50s (rerun guest pid 303)"),
        "{summary}"
    );
    // Run 1's kept log shows a guest; run 2's, kept after the divergence,
    // shows none.
    let dir = tempfile::tempdir().expect("failed to create a log directory");
    let guest = format!("{SCHEDULER_RECORD}\n{GUEST_SYSCALL_RECORD}\n");
    fs::write(dir.path().join("run1_log_aaaaa"), guest).expect("failed to write a run log");
    fs::write(
        dir.path().join("run2_log_bbbbb"),
        format!("{SCHEDULER_RECORD}\n"),
    )
    .expect("failed to write a run log");
    let mut logs = VerifyLogs::new(dir.path().to_path_buf());
    assert_eq!(
        held.release(Some(":: Run1..."), &mut clock, &mut logs),
        Ok(())
    );
    let expected = "cell 1: run 2 ended (Hermit's `:: Comparing captured verification logs...` \
                    line) but no guest process with the guest's argv[0] was seen in it";
    assert_eq!(clock.fault(1).as_deref(), Some(expected));
    let summary = clock.summary(cpu_secs(2.50));
    assert!(
        summary.contains("run 2 startup 1.00s (no guest seen, by a reading or a log)"),
        "{summary}"
    );
}

/// A run 2 whose sight is still pending when Hermit has finished, because no
/// verdict of Hermit's on the comparison ever decided it, fails by name with
/// the never-seen text, though the runs counted balance the pairs: a pending
/// sight is never a pass.
#[test]
fn a_run_two_still_pending_when_hermit_finishes_fails_by_name() {
    let t0 = Instant::now();
    let comparing = ":: Comparing captured verification logs...";
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 1.00, &[]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 2.00, &[]);
    assert!(clock.observe_pending_run_two(comparing, t0 + cpu_secs(2.00), cpu_secs(2.00)));
    clock.observe_hermit_line(comparing);
    assert_eq!(clock.fault(1), None, "a pending run 2 has not failed yet");
    let expected = "cell 1: run 2 ended (Hermit's `:: Comparing captured verification logs...` \
                    line) but no guest process with the guest's argv[0] was seen in it";
    assert_eq!(clock.end_failure(1, true).as_deref(), Some(expected));
}

/// Hermit's line after a matched comparison is pinned to its source: the
/// literal that `compare_two_runs` prints (hermit-cli/src/bin/hermit/verify.rs),
/// with the labels that `run --verify` gives the runs, `run 1` and `run 2`
/// (run.rs). It is recognised with or without a colour reset, and the line
/// that would say run 1's log was deleted is not it. If Hermit rewords the
/// line, no match is recognised, and run 2 is decided by its own log, which
/// Hermit deleted: fail-closed, never a pass without a sight of its guest.
#[test]
fn the_deleted_run_two_log_line_is_hermits_exact_line() {
    let (label1, label2) = ("run 1", "run 2");
    let hermits = format!(
        ":: Deleted {label2}'s log: it matched {label1}'s, which is kept as the golden log"
    );
    assert_eq!(DELETED_RUN_TWO_LOG_LINE, hermits);
    assert!(is_deleted_run_two_log_line(DELETED_RUN_TWO_LOG_LINE));
    let reset = format!("{DELETED_RUN_TWO_LOG_LINE}\u{1b}[0m");
    assert!(is_deleted_run_two_log_line(&reset), "{reset:?}");
    let run_one = ":: Deleted run 1's log: it matched run 2's, which is kept as the golden log";
    assert!(!is_deleted_run_two_log_line(run_one), "{run_one:?}");
}

/// Guest runs that do not match Hermit's pairs of runs, such as a third
/// generation of guest processes within one pair, fail the cell by name
/// instead of being assigned to runs by guesswork.
#[test]
fn guest_runs_that_do_not_match_hermits_pairs_fail_by_name() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    read_tree(&mut clock, t0, 0.50, &[]);
    read_tree(&mut clock, t0, 0.75, &[(102, 60)]);
    read_tree(&mut clock, t0, 1.00, &[]);
    read_tree(&mut clock, t0, 1.25, &[(103, 110)]);
    read_tree(&mut clock, t0, 1.50, &[]);
    clock.observe_hermit_line(":: Run2...");
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    let expected = "cell 1: 3 guest runs were seen for 1 verified pair(s) of runs: the guest \
                    processes could not be told apart by run";
    assert_eq!(clock.end_failure(1, true).as_deref(), Some(expected));
}

/// `cell_tree` finds a process in the tree by its argv[0], with its start
/// time, by the parent scan on every kernel, by the `children` files where
/// the kernel has them (`CONFIG_PROC_CHILDREN`), and by this kernel's choice
/// (`ChildDiscovery::for_kernel`).
#[test]
fn cell_tree_finds_a_guest_by_argv0_on_either_discovery_path() {
    let root = std::process::id();
    // The path ends in `sleep`: a multicall `sleep` (coreutils, BusyBox)
    // dispatches on the basename of argv[0] and would exit at once as an
    // unknown program under any other name, leaving each reading of the
    // tree to race the probe's exit. The full path stays unique to this
    // probe, which is what the readings match.
    let argv0 = PathBuf::from(format!("/nonexistent/esi-argv0-probe-{root}/sleep"));
    let before = boot_ticks();
    let mut child = Command::new("sleep")
        .arg0(&argv0)
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("failed to spawn sleep");
    let pid = child.id();
    let found = |discovery| {
        let sample = cell_tree_by(root, Some(argv0.as_path()), TreeSource::Walk(discovery));
        let guests = sample.map(|sample| sample.guests).unwrap_or_default();
        guests
            .iter()
            .any(|&(pid, start)| pid == child.id() && start >= before)
    };
    let by_scan = found(ChildDiscovery::ParentScan);
    let has_children_files = ChildDiscovery::for_kernel(root) == ChildDiscovery::ChildrenFiles;
    let by_files = has_children_files.then(|| found(ChildDiscovery::ChildrenFiles));
    let by_kernel = cell_tree(root, Some(argv0.as_path()))
        .map(|sample| sample.guests)
        .unwrap_or_default()
        .iter()
        .any(|&(pid, _)| pid == child.id());
    let unnamed = cell_tree_by(root, None, TreeSource::Walk(ChildDiscovery::ParentScan))
        .expect("the parent scan failed")
        .guests;
    let probe_alive = child
        .try_wait()
        .expect("failed to poll the argv0 probe")
        .is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        probe_alive,
        "the argv0 probe (pid {pid}) exited before every reading of the tree"
    );
    assert!(by_scan, "the parent scan missed pid {pid}");
    // Only a kernel with CONFIG_PROC_CHILDREN can serve the children files.
    assert_ne!(by_files, Some(false), "children files missed pid {pid}");
    assert!(by_kernel, "this kernel's choice missed pid {pid}");
    assert!(unnamed.is_empty(), "{unnamed:?}");
}

/// The first `sleep` on this process's PATH.
fn sleep_binary() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("sleep"))
                .find(|candidate| candidate.is_file())
        })
        .expect("no sleep on PATH")
}

/// A cell's own leaf (`CellCgroup`) holds every process the cell starts: a
/// reading through the leaf finds a grandchild by its argv[0] with no walk, as
/// the parent scan does, and the grandchild's parent, read while it is alive,
/// is in the leaf and is not the root; the leaf's CPU covers what the root has
/// reaped, so it counts processes that have exited; the CPU breakdown through
/// the leaf names the cell's processes; `kill` ends the whole cell; dropping
/// the cell removes its leaf. It also reports what one reading costs the
/// harness on each source, on the same tree. Where this host gives the test no
/// leaf, the test records a named skip (the cells then fall back, which
/// `a_cell_without_a_cgroup_falls_back_by_name` plants); a leaf that was made
/// but that the root did not join fails the test, since that is a broken join.
#[test]
fn a_cell_cgroup_holds_every_process_of_the_cell() {
    const TEST: &str = "a_cell_cgroup_holds_every_process_of_the_cell";
    let leaf = match CellCgroup::create() {
        Ok(leaf) => leaf,
        Err(why) => {
            hermit_binary::test_skip::record_test_skip(
                TEST,
                &format!("this host gives the test no cell cgroup: {why}"),
            );
            return;
        }
    };
    // A multicall `sleep` dispatches on the basename of argv[0] (see
    // `cell_tree_finds_a_guest_by_argv0_on_either_discovery_path`), so the
    // probe is a link named `sleep` at a path unique to this test process.
    let probe_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("esi-cgroup-probe-{}", std::process::id()));
    fs::create_dir_all(&probe_dir).expect("failed to create the probe's directory");
    let probe = probe_dir.join("sleep");
    let _ = fs::remove_file(&probe);
    std::os::unix::fs::symlink(sleep_binary(), &probe).expect("failed to link the probe");
    // The root burns some CPU in a subshell it waits for, then starts a
    // subshell that starts the probe and waits for it: the probe is the root's
    // grandchild.
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "(i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done); ( \"$0\" 30 & wait ) & wait",
        ])
        .arg(&probe)
        .stdin(Stdio::null())
        .process_group(0);
    let (mut child, tree) =
        CellTree::spawn_with(&mut command, Ok(leaf)).expect("failed to spawn the cell");
    let root = child.id();
    let described = tree.describe();
    let leaf = match &tree {
        CellTree::Leaf { leaf, .. } => leaf,
        CellTree::Walk { .. } => {
            tree.kill(&mut child);
            let _ = child.wait();
            let _ = fs::remove_file(&probe);
            let _ = fs::remove_dir(&probe_dir);
            panic!("a leaf was made, but the cell did not land in it: {described}");
        }
    };
    let leaf_dir = leaf.dir.clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    let found = |source: TreeSource| {
        cell_tree_by(root, Some(probe.as_path()), source)
            .map(|sample| sample.guests)
            .unwrap_or_default()
    };
    let mut by_leaf = Vec::new();
    while by_leaf.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
        by_leaf = found(tree.source());
    }
    // Read while the probe and its parent are alive.
    let probe_parent = by_leaf
        .first()
        .and_then(|&(pid, _)| proc_stat(pid))
        .map(|stat| stat.ppid);
    let leaf_members = leaf.procs();
    let by_scan = found(TreeSource::Walk(ChildDiscovery::ParentScan));
    let leaf_cpu = tree.cpu();
    let root_cpu = proc_stat(root).map(|stat| {
        Duration::from_secs_f64(
            stat.own_ticks.saturating_add(stat.reaped_ticks) as f64
                / clock_ticks_per_second() as f64,
        )
    });
    let breakdown = cpu_breakdown(root, tree.source());
    let cost = |source: TreeSource, readings: u32| {
        let mut cost = ReadingCost::default();
        for _ in 0..readings {
            let _ = cost.measure(|| cell_tree_by(root, Some(probe.as_path()), source));
        }
        cost
    };
    let leaf_cost = cost(tree.source(), 20);
    let scan_cost = cost(TreeSource::Walk(ChildDiscovery::ParentScan), 3);
    let processes = fs::read_dir("/proc")
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.parse::<u32>().is_ok())
                })
                .count()
        })
        .unwrap_or(0);
    eprintln!(
        "[esi] one reading's harness CPU on this host ({processes} processes): \
         Cgroup ({leaf_cost}), ParentScan ({scan_cost})"
    );
    let probe_pids: Vec<u32> = by_leaf.iter().map(|&(pid, _)| pid).collect();
    tree.kill(&mut child);
    let _ = child.wait();
    // The killed probe is an orphan: its new parent, a child subreaper above
    // this test or the pid namespace's init, may reap it only later, so a
    // zombie is not alive (`process_alive`).
    let mut alive = by_leaf.clone();
    while !alive.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
        alive.retain(|&(pid, start)| process_alive(pid, start));
    }
    drop(tree);
    let _ = fs::remove_file(&probe);
    let _ = fs::remove_dir(&probe_dir);
    assert_eq!(described, "Cgroup");
    assert_eq!(by_leaf.len(), 1, "the leaf's reading found {by_leaf:?}");
    assert_eq!(
        by_scan.iter().map(|&(pid, _)| pid).collect::<Vec<_>>(),
        probe_pids,
        "the parent scan and the leaf disagree"
    );
    let probe_pid = probe_pids[0];
    let probe_parent =
        probe_parent.unwrap_or_else(|| panic!("the probe {probe_pid} had no stat while alive"));
    assert_ne!(
        probe_parent, root,
        "the probe {probe_pid} is the root's child, not its grandchild"
    );
    let leaf_members = leaf_members.expect("the leaf's processes");
    assert!(
        leaf_members.contains(&probe_parent) && leaf_members.contains(&root),
        "the leaf lists {leaf_members:?}, not the root {root} and the probe's parent \
         {probe_parent}"
    );
    for pid in [root, probe_pid] {
        assert!(
            breakdown.contains(&format!("pid {pid} (")),
            "the breakdown through the leaf misses pid {pid}: {breakdown}"
        );
    }
    let (leaf_cpu, root_cpu) = (
        leaf_cpu.expect("the leaf's CPU"),
        root_cpu.expect("the root's stat"),
    );
    // To the clock-tick precision of the root's stat.
    let tick = Duration::from_secs_f64(1.0 / clock_ticks_per_second() as f64);
    assert!(
        leaf_cpu + tick >= root_cpu,
        "the leaf counts {leaf_cpu:?}, less than the root's own and reaped {root_cpu:?}"
    );
    assert!(alive.is_empty(), "kill left {alive:?} alive");
    assert!(!leaf_dir.exists(), "{} was not removed", leaf_dir.display());
}

/// A real leaf tells whether a root joined it (`CellCgroup::landed`), by name:
/// a process started without the join hook did not join, and the leaf, which
/// has used no CPU, says so exactly and is removed without touching that
/// process; a short busy process started with the hook and already reaped has
/// left the leaf's `cgroup.procs`, but the leaf's CPU shows that it joined (it
/// runs for several clock ticks, so the leaf is charged before it exits). A
/// cell given a leaf that is gone before its root starts cannot tell whether
/// the root joined, so it falls back by name without a kill. Where this host
/// gives the test no leaf, it records a named skip.
#[test]
fn a_cell_leaf_tells_whether_its_root_joined() {
    const TEST: &str = "a_cell_leaf_tells_whether_its_root_joined";
    let create = || match CellCgroup::create() {
        Ok(leaf) => Some(leaf),
        Err(why) => {
            hermit_binary::test_skip::record_test_skip(
                TEST,
                &format!("this host gives the test no cell cgroup: {why}"),
            );
            None
        }
    };
    let Some(leaf) = create() else {
        return;
    };
    let dir = leaf.dir.clone();
    let mut outside = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("failed to spawn sleep");
    let not_joined = leaf.landed(outside.id());
    let unused = leaf.cpu();
    drop(leaf);
    let alive = outside.try_wait().expect("failed to poll sleep").is_none();
    let _ = outside.kill();
    let _ = outside.wait();
    assert_eq!(
        not_joined,
        Err(format!("the root did not join {}", dir.display()))
    );
    assert_eq!(unused, Ok(Duration::ZERO));
    assert!(!dir.exists(), "{} was not removed", dir.display());
    assert!(
        alive,
        "a process outside the leaf died when the leaf was removed"
    );

    let Some(leaf) = create() else {
        return;
    };
    let dir = leaf.dir.clone();
    let mut command = Command::new("sh");
    command
        .args(["-c", "i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done"])
        .stdin(Stdio::null());
    // SAFETY: the hook makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(leaf.join_hook());
    }
    let mut joined = command.spawn().expect("failed to spawn sh");
    let pid = joined.id();
    let status = joined.wait().expect("failed to wait for sh");
    let procs = leaf.procs();
    let used = leaf.cpu();
    let landed = leaf.landed(pid);
    drop(leaf);
    assert!(status.success(), "{status}");
    assert_eq!(procs, Ok(Vec::new()));
    assert!(
        used.as_ref().is_ok_and(|cpu| *cpu > Duration::ZERO),
        "{used:?}"
    );
    assert_eq!(landed, Ok(()));
    assert!(!dir.exists(), "{} was not removed", dir.display());

    let Some(leaf) = create() else {
        return;
    };
    let dir = leaf.dir.clone();
    fs::remove_dir(&dir).expect("failed to remove the fresh leaf");
    let mut command = Command::new("sleep");
    command.arg("30").stdin(Stdio::null()).process_group(0);
    let (mut child, tree) =
        CellTree::spawn_with(&mut command, Ok(leaf)).expect("failed to spawn sleep");
    let described = tree.describe();
    let walked = matches!(tree, CellTree::Walk { .. });
    drop(tree);
    let alive = child.try_wait().expect("failed to poll sleep").is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(walked, "{described}");
    assert!(
        described.contains(&format!(
            " (no cell cgroup: cannot tell whether the root joined {}: cannot read ",
            dir.display()
        )),
        "{described}"
    );
    assert!(alive, "the root was killed although the cell fell back");
}

/// Where the host gives the test no leaf, `CellTree` finds the tree as the
/// kernel allows and names why in the cell's report.
#[test]
fn a_cell_without_a_cgroup_falls_back_by_name() {
    let mut command = Command::new("sleep");
    command.arg("30").stdin(Stdio::null()).process_group(0);
    let (mut child, tree) = CellTree::spawn_with(&mut command, Err("planted: no leaf".to_string()))
        .expect("failed to spawn sleep");
    let described = tree.describe();
    let walked =
        matches!(tree, CellTree::Walk { .. }) && matches!(tree.source(), TreeSource::Walk(_));
    let cpu = tree.cpu();
    tree.kill(&mut child);
    let _ = child.wait();
    assert!(walked, "{described}");
    assert!(
        described.ends_with(" (no cell cgroup: planted: no leaf)"),
        "{described}"
    );
    assert!(cpu.is_ok(), "{cpu:?}");
}

/// The stderr of one failing verified CI cell (2026-11-29), copied line for
/// line from its test report, which shows no colour escapes.
const CAPTURED_VERIFIED_STDERR: &str = ":: Run1...
hermit: warning: /proc is mounted read-only; guest writes to procfs may fail with EROFS.
:: Run2...
hermit: warning: /proc is mounted read-only; guest writes to procfs may fail with EROFS.
:: Comparing captured verification logs...";

/// The run lines this harness recognises are the ones Hermit printed in that
/// record, in its order, and a verified clock fed that stderr, with matching
/// readings of the tree, finds nothing wrong.
#[test]
fn hermits_run_lines_match_what_hermit_prints() {
    let parsed: Vec<HermitRunLine> = CAPTURED_VERIFIED_STDERR
        .lines()
        .filter_map(hermit_run_line)
        .collect();
    assert_eq!(parsed, HermitRunLine::ALL);
    let printed: Vec<&str> = CAPTURED_VERIFIED_STDERR
        .lines()
        .filter(|line| line.starts_with(":: "))
        .collect();
    let texts: Vec<&str> = parsed.iter().map(|run_line| run_line.text()).collect();
    assert_eq!(printed, texts);
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    let readings: Vec<(f64, Vec<Guest>)> = vec![
        (0.25, vec![(101, 20)]),
        (1.00, vec![]),
        (1.25, vec![(202, 110)]),
        (2.00, vec![]),
    ];
    for (secs, guests) in &readings {
        read_tree(&mut clock, t0, *secs, guests);
    }
    for line in CAPTURED_VERIFIED_STDERR.lines() {
        clock.observe_hermit_line(line);
    }
    assert_eq!(clock.fault(1), None);
    assert_eq!(clock.end_failure(1, true), None);
}

/// A streaming cell keeps today's rule exactly: the tree's readings and
/// Hermit's lines change nothing, and its startup fails with today's text.
#[test]
fn a_streaming_cell_ignores_the_tree_and_hermits_lines() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Streaming);
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    clock.observe_hermit_line(":: Run2...");
    let bound = STARTUP_CPU_BOUND.as_secs_f64();
    read_tree(&mut clock, t0, bound, &[(101, 20)]);
    let (cpu, now) = (cpu_secs(bound), t0 + cpu_secs(bound));
    clock.observe_stdout(false, false, cpu, now);
    let expected = format!(
        "cell 1: no READY line {bound:.1}s after starting Hermit \
         ({bound:.2}s CPU of {bound:.1}s startup CPU bound), at its phase bound"
    );
    let failure = clock.startup_failure(1, cpu, now);
    assert_eq!(failure.as_deref(), Some(expected.as_str()));
    assert_eq!(clock.fault(1), None);
    assert_eq!(clock.end_failure(1, true), None);
}

/// A streaming guest mode that prints no `READY` (`ReadyLine::Never`) ends its
/// startup at the first sight of its process and keeps the result bound up to
/// its `RESULT` line; one whose process is never seen fails by name.
#[test]
fn a_streaming_guest_without_ready_starts_at_its_process() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    let bound = RESULT_CPU_BOUND.as_secs_f64();
    read_tree(&mut clock, t0, 0.25 + bound - 0.01, &[(101, 20)]);
    let (cpu, now) = (
        cpu_secs(0.25 + bound - 0.01),
        t0 + cpu_secs(0.25 + bound - 0.01),
    );
    clock.observe_stdout(false, false, cpu, now);
    assert_eq!(clock.startup_failure(1, cpu, now), None);
    assert_eq!(clock.result_failure(1, cpu, now, false), None);
    let over = 0.25 + bound + 0.01;
    let (cpu, now) = (cpu_secs(over), t0 + cpu_secs(over));
    let expected = format!(
        "cell 1: no RESULT line {:.1}s after its guest process was seen \
         ({:.2}s CPU of {bound:.1}s result CPU bound), at its phase bound \
         (external=false): the blocked call was not interrupted",
        over - 0.25,
        over - 0.25
    );
    let failure = clock.result_failure(1, cpu, now, false);
    assert_eq!(failure.as_deref(), Some(expected.as_str()));
    let mut unseen = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    read_tree(&mut unseen, t0, 1.0, &[]);
    unseen.observe_stdout(false, true, cpu_secs(1.0), t0 + cpu_secs(1.0));
    let expected = "cell 1: no guest process with the guest's argv[0] was seen";
    assert_eq!(unseen.end_failure(1, true).as_deref(), Some(expected));
}

/// A link to /bin/true named `name` in `dir`, as a trial links its guest.
/// `name` must be a program that a multicall /bin/true (coreutils, BusyBox)
/// provides and that exits 0 without arguments: a multicall binary dispatches
/// on the basename of argv[0], and under a name it does not know it exits at
/// once as an unknown program. A standalone /bin/true ignores argv[0].
fn true_link(dir: &Path, name: &str) -> PathBuf {
    let link = dir.join(name);
    std::os::unix::fs::symlink("/bin/true", &link).expect("failed to link /bin/true");
    link
}

/// The kernel's exec record (`ExecWitness`) is the sight of a guest that no
/// reading saw, for a streaming guest that prints no `READY`, only when it
/// comes from the cell's own tree and names the guest program. The negative
/// control: a tree in which no process executes the guest program still
/// fails as never seen, though the witness recorded the same program run
/// outside it.
#[test]
fn an_exec_record_from_the_cells_tree_is_the_sight_of_its_guest() {
    let dir = tempfile::tempdir().expect("failed to create a scratch directory");
    // The guest program is the link's name, `echo`. It differs both from its
    // target's name and from the program the negative control runs (`true`
    // each), so a witness that named an exec by its target would fail.
    let guest = true_link(dir.path(), "echo");
    let name = exec_name(&guest);
    assert_eq!(name, b"echo".to_vec());
    let mut witness =
        ExecWitness::open(WITNESS_DATA_PAGES).expect("the exec witness did not start");
    // A multicall `echo` prints a newline: each run's stdout goes to a scratch
    // file, not to the test's output.
    let stdout_path = dir.path().join("stdout");
    let run = |command: &mut Command| {
        let stdout = fs::File::create(&stdout_path).expect("failed to create a run's stdout");
        let mut child = command
            .stdout(Stdio::from(stdout))
            .spawn()
            .expect("failed to spawn");
        assert!(child.wait().expect("failed to wait").success());
        child.id()
    };
    // A root whose child executes the guest program, as Hermit's does.
    let root = run(Command::new("/bin/sh")
        .args(["-c", "\"$0\"; exit $?"])
        .arg(&guest));
    // A root that executes only another program.
    let other = run(&mut Command::new("/bin/true"));
    // The guest program, run outside both trees.
    let outside = run(&mut Command::new(&guest));
    let t0 = Instant::now();
    let mut seen = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    read_tree(&mut seen, t0, 0.25, &[]);
    take_exec_records(
        Some(&mut witness),
        &mut seen,
        root,
        &name,
        t0,
        cpu_secs(0.25),
    )
    .expect("the exec witness's records were not complete");
    let guest = witness
        .guest(root, &name)
        .expect("no exec of the guest in the root's tree");
    assert!(guest != root && guest != outside, "guest pid {guest}");
    seen.observe_stdout(false, true, cpu_secs(0.30), t0 + cpu_secs(0.30));
    assert_eq!(seen.end_failure(1, true), None);
    let mut unseen = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    read_tree(&mut unseen, t0, 0.25, &[]);
    take_exec_records(
        Some(&mut witness),
        &mut unseen,
        other,
        &name,
        t0,
        cpu_secs(0.25),
    )
    .expect("the exec witness's records were not complete");
    unseen.observe_stdout(false, true, cpu_secs(0.30), t0 + cpu_secs(0.30));
    let expected = "cell 1: no guest process with the guest's argv[0] was seen";
    assert_eq!(unseen.end_failure(1, true).as_deref(), Some(expected));
    // The records hold both other execs, each under its own name and root.
    assert_eq!(witness.guest(other, b"true"), Some(other));
    assert_eq!(witness.guest(outside, &name), Some(outside));
    // Only a streaming cell without READY takes the sight.
    let mut verified = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    verified.observe_exec_record(guest, t0, cpu_secs(0.25));
    assert!(verified.end_failure(1, true).is_some());
}

/// The kernel keeps one byte of a ring free, so a ring may have dropped a
/// record exactly when its free space less that byte cannot hold the largest
/// record: a dropped 32-byte record can leave 32 bytes unheld.
#[test]
fn a_ring_short_of_room_for_the_largest_record_may_have_dropped_one() {
    let size = 4096;
    let largest = WITNESS_MAX_RECORD;
    assert!(ring_may_have_dropped(size - largest, size));
    assert!(!ring_may_have_dropped(size - largest - 1, size));
    assert!(!ring_may_have_dropped(size - largest - 8, size));
    assert!(!ring_may_have_dropped(0, size));
    assert!(ring_may_have_dropped(size - 1, size));
    assert!(ring_may_have_dropped(size, size));
    assert!(ring_may_have_dropped(0, 0));
}

/// A ring that may have dropped a record fails the cell by name: one data page
/// cannot hold the records of 200 processes created on one CPU.
#[test]
fn the_exec_witness_fails_by_name_when_a_ring_may_have_dropped_a_record() {
    // SAFETY: a zeroed cpu_set_t is the empty set, filled in by the kernel.
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: sched_getaffinity(2) on this thread, into a set of `size` bytes.
    assert_eq!(unsafe { libc::sched_getaffinity(0, size, &mut allowed) }, 0);
    // SAFETY: CPU_ISSET reads the set, for CPU numbers inside it.
    let cpu = (0..libc::CPU_SETSIZE as usize)
        .find(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        .expect("this thread may run on no CPU");
    let mut witness = ExecWitness::open(1).expect("the exec witness did not start");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "i=0; while [ $i -lt 200 ]; do /bin/true; i=$((i+1)); done",
    ]);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            let mut one: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut one);
            if libc::sched_setaffinity(0, size, &one) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(command.status().expect("failed to run the shell").success());
    let why = witness
        .drain()
        .expect_err("a one-page ring took the records of 200 processes");
    assert!(
        why.contains(&format!("ring for CPU {cpu}")) && why.contains("may have dropped a record"),
        "{why}"
    );
}

/// The cell's phase line says how each phase ended.
#[test]
fn the_phase_line_says_how_each_phase_ended() {
    let t0 = Instant::now();
    let mut verified = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    read_tree(&mut verified, t0, 0.25, &[(101, 20)]);
    read_tree(&mut verified, t0, 2.30, &[]);
    read_tree(&mut verified, t0, 2.55, &[(202, 240)]);
    read_tree(&mut verified, t0, 4.60, &[]);
    assert_eq!(
        verified.summary(cpu_secs(4.86)),
        "run 1 startup 0.25s (guest pid 101), run 1 rest 2.05s (guest exit), \
         run 2 startup 0.25s (guest pid 202), run 2 rest 2.05s (guest exit), \
         compare 0.26s (open), other 0.00s, tree readings 4.86s CPU"
    );
    let mut streaming = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Streaming);
    streaming.observe_stdout(true, false, cpu_secs(0.40), t0 + cpu_secs(0.40));
    streaming.observe_stdout(true, true, cpu_secs(1.20), t0 + cpu_secs(1.20));
    assert_eq!(
        streaming.summary(cpu_secs(1.50)),
        "startup 0.40s (READY), result 0.80s (RESULT), other 0.30s, tree readings 1.50s CPU"
    );
}

/// Only a cell that Hermit finished is checked at its end: a failed Hermit run
/// reports its own failure, and a streaming cell with `READY` has nothing left
/// to check.
#[test]
fn end_failure_applies_only_to_a_cell_hermit_finished() {
    let t0 = Instant::now();
    let silent = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    assert!(silent.end_failure(1, true).is_some());
    assert_eq!(silent.end_failure(1, false), None);
    let streaming = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Streaming);
    assert_eq!(streaming.end_failure(1, true), None);
}

/// The CPU breakdown taken before a failed cell's kill names the processes of
/// the tree, largest first.
#[test]
fn the_cpu_breakdown_names_the_trees_processes() {
    let root = std::process::id();
    let mut child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("failed to spawn sleep");
    // The test process is in no leaf of its own, so the scan finds its tree.
    let breakdown = cpu_breakdown(root, TreeSource::Walk(ChildDiscovery::ParentScan));
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        breakdown.starts_with("process-tree CPU before the kill:"),
        "{breakdown}"
    );
    assert!(breakdown.contains(&format!("pid {root} (")), "{breakdown}");
    assert!(
        breakdown.contains(&format!("pid {} (", child.id())),
        "{breakdown}"
    );
    let seconds: Vec<f64> = breakdown
        .lines()
        .filter_map(|line| line.trim().strip_prefix("pid "))
        .filter_map(|line| line.rsplit(' ').next()?.strip_suffix('s')?.parse().ok())
        .collect();
    assert!(seconds.len() >= 2, "{breakdown}");
    assert!(
        seconds.windows(2).all(|pair| pair[0] >= pair[1]),
        "{breakdown}"
    );
    // A root that has gone says so, rather than reporting 0 s over 0 processes.
    assert_eq!(
        cpu_breakdown(u32::MAX, TreeSource::Walk(ChildDiscovery::ParentScan)),
        "no process-tree CPU before the kill: Hermit had already exited"
    );
}

/// Hermit forks a run's guest and sets it up before its exec, and a reading in
/// between sees the process under Hermit's own argv[0], not the guest's. A
/// guest forked before such a reading and seen only after its exec still ends
/// its run's startup: its start is checked against the last reading that saw
/// the previous run's guest processes alive (the spawn tick for run 1), not
/// against the reading just before it.
#[test]
fn a_guest_forked_before_a_reading_and_execd_after_it_ends_the_startup() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    // Run 1's guest is forked at tick 3, before the empty reading at tick 10.
    read_tree(&mut clock, t0, 0.10, &[]);
    read_tree(&mut clock, t0, 0.25, &[(101, 3)]);
    read_tree(&mut clock, t0, 2.30, &[(101, 3)]);
    // Run 2's guest is forked at tick 233, after the last reading that saw run
    // 1's guest (230) and before the empty reading at tick 235.
    read_tree(&mut clock, t0, 2.35, &[]);
    read_tree(&mut clock, t0, 2.40, &[(202, 233)]);
    let summary = clock.summary(cpu_secs(2.40));
    for part in [
        "run 1 startup 0.25s (guest pid 101)",
        "run 2 startup 0.05s (guest pid 202)",
    ] {
        assert!(summary.contains(part), "{part:?} not in {summary:?}");
    }
}

/// If a process of run 1 were still alive when run 2's guest appeared, run 1
/// could not end and run 2's guest would join it, so the cell fails by name at
/// Hermit's comparison line: two runs were announced and one was seen.
#[test]
fn a_run_one_process_alive_beside_run_twos_guest_fails_by_name() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::Verified);
    clock.observe_hermit_line(":: Run1...");
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    clock.observe_hermit_line(":: Run2...");
    read_tree(&mut clock, t0, 1.25, &[(101, 20), (202, 110)]);
    read_tree(&mut clock, t0, 2.00, &[]);
    clock.observe_hermit_line(":: Comparing captured verification logs...");
    let fault = clock.fault(1);
    assert!(
        fault
            .as_deref()
            .is_some_and(|text| text.starts_with("cell 1: run 2 ended")),
        "{fault:?}"
    );
}

/// A streaming guest that prints no `READY` keeps a bound after its `RESULT`
/// line, until Hermit exits, where before the whole cell had the startup's.
#[test]
fn a_streaming_guest_without_ready_has_a_post_result_bound() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    read_tree(&mut clock, t0, 0.25, &[(101, 20)]);
    clock.observe_stdout(false, true, cpu_secs(1.20), t0 + cpu_secs(1.20));
    let bound = POST_RESULT_CPU_BOUND.as_secs_f64();
    let (cpu, now) = (
        cpu_secs(1.20 + bound - 0.01),
        t0 + cpu_secs(1.20 + bound - 0.01),
    );
    assert_eq!(clock.last_phase_failure(1, cpu, now), None);
    assert_eq!(clock.result_failure(1, cpu, now, false), None);
    let (cpu, now) = (cpu_secs(1.20 + bound), t0 + cpu_secs(1.20 + bound));
    let expected = format!(
        "cell 1: Hermit still running {bound:.1}s after the guest's RESULT line \
         ({bound:.2}s CPU of {bound:.1}s post-RESULT CPU bound), at its phase bound: the \
         guest's teardown or Hermit's exit did not finish"
    );
    let failure = clock.last_phase_failure(1, cpu, now);
    assert_eq!(failure.as_deref(), Some(expected.as_str()));
    assert_eq!(
        clock.summary(cpu_secs(1.20 + bound)),
        format!(
            "startup 0.25s (guest pid 101), result 0.95s (RESULT), after RESULT {bound:.2}s (open), \
             other 0.00s, tree readings {:.2}s CPU",
            1.20 + bound
        )
    );
}

/// A cell that declares its guest prints no `READY` (`ReadyLine::Never`), but
/// whose guest prints one, fails by name: the declaration cannot quietly take
/// the other rule.
#[test]
fn a_guest_declared_without_ready_that_prints_ready_fails_by_name() {
    let t0 = Instant::now();
    let mut clock = PhaseClock::new(t0, 0, far_deadline(t0), CellMode::StreamingWithoutReady);
    assert_eq!(clock.fault(1), None);
    clock.observe_stdout(true, false, cpu_secs(0.40), t0 + cpu_secs(0.40));
    let expected = "cell 1: the cell declares that its guest prints no READY line \
                    (`ReadyLine::Never`), but it printed one";
    assert_eq!(clock.fault(1).as_deref(), Some(expected));
}

/// A parent scan that cannot list `/proc`, or that lists a directory without
/// this process in it, fails by name rather than handing a walk an empty
/// table.
#[test]
fn the_parent_scan_fails_by_name_when_proc_cannot_be_listed() {
    let missing = parent_table_in(Path::new("/nonexistent/esi-proc"));
    assert!(
        missing
            .as_ref()
            .is_err_and(|why| why.starts_with("cannot scan /nonexistent/esi-proc")),
        "{missing:?}"
    );
    let empty = tempfile::tempdir().expect("failed to create an empty directory");
    let listed = parent_table_in(empty.path());
    assert!(
        listed
            .as_ref()
            .is_err_and(|why| why.ends_with("does not list this process")),
        "{listed:?}"
    );
    assert!(parent_table().is_ok_and(|table| !table.is_empty()));
}

/// Run one cell. With `external`, send `SIGUSR1` to the guest process from
/// this host process `EXTERNAL_SIGNAL_DELAY` after it prints `READY`.
fn run_cell(backend: &str, mode: FutexMode, args: &[&str], external: bool) -> GuestRun {
    let signals: &[libc::c_int] = if external { &[libc::SIGUSR1] } else { &[] };
    run_cell_with_external_signals(backend, mode, args, signals)
}

/// Run one cell, sending each of `external_signals`, in order and back to back,
/// to the guest process from this host process `EXTERNAL_SIGNAL_DELAY` after it
/// prints `READY`; with more than one, this process then writes one byte to the
/// guest's standard input, which the guest's `usr2` option waits for. A cell
/// with no external signal runs under strict verification instead.
fn run_cell_with_external_signals(
    backend: &str,
    mode: FutexMode,
    args: &[&str],
    external_signals: &[libc::c_int],
) -> GuestRun {
    run_cell_observed(
        backend,
        mode,
        args,
        external_signals,
        Observe::Default,
        ReadyLine::Printed,
    )
}

/// Run one cell as `run_cell_with_external_signals` does, observed as `observe`
/// says.
/// The arguments every cell passes to `hermit` after its global options.
/// `--backend` is a global option and goes before the subcommand. The guest
/// gets a minimal environment instead of the test's: under Cargo and Nextest,
/// LD_LIBRARY_PATH names the build's deps directory, which concurrent builds
/// write to while a cell runs, so the guest's dynamic loader stat'ed a
/// directory whose size could change between `--verify`'s two runs, and the
/// cell failed bitwise parity on a host input, not on Hermit.
fn cell_run_args(backend: &str) -> [&str; 6] {
    [
        "--backend",
        backend,
        "run",
        "--strict",
        detcore_model::config::CANONICAL_TEST_EPOCH_ARG,
        "--base-env=minimal",
    ]
}

/// Hermit's counted work bounds a deterministic cell's work whatever the load:
/// a run over either bound is a runaway, named by the count that ran away.
#[test]
fn counted_work_over_its_bound_is_a_runaway() {
    let at = CellCounts {
        sched_turns: SCHED_TURNS_BOUND,
        syscalls: Some(SYSCALLS_BOUND),
        virttime_elapsed_ns: 1,
    };
    assert_eq!(at.over_bound(SCHED_TURNS_BOUND, SYSCALLS_BOUND), None);
    let turns = CellCounts {
        sched_turns: SCHED_TURNS_BOUND + 1,
        ..at
    };
    let failure = turns.over_bound(SCHED_TURNS_BOUND, SYSCALLS_BOUND);
    let named = format!(
        "{} scheduler turns, over the bound of {SCHED_TURNS_BOUND}",
        SCHED_TURNS_BOUND + 1
    );
    assert!(
        failure.as_deref().is_some_and(|text| text.contains(&named)),
        "{failure:?}"
    );
    let calls = CellCounts {
        syscalls: Some(SYSCALLS_BOUND + 1),
        ..at
    };
    let failure = calls.over_bound(SCHED_TURNS_BOUND, SYSCALLS_BOUND);
    let named = format!(
        "{} syscalls, over the bound of {SYSCALLS_BOUND}",
        SYSCALLS_BOUND + 1
    );
    assert!(
        failure.as_deref().is_some_and(|text| text.contains(&named)),
        "{failure:?}"
    );
    let unrecorded = CellCounts {
        syscalls: None,
        ..at
    };
    assert_eq!(
        unrecorded.over_bound(SCHED_TURNS_BOUND, SYSCALLS_BOUND),
        None
    );
}

/// A real deterministic cell reports Hermit's counted work, inside the bound,
/// and the same counts against a bound just below them are named as a runaway:
/// the summary Hermit writes is the one the bound reads.
#[test]
fn a_real_cells_counted_work_is_read_and_bounded() {
    let run = run_cell("ptrace", FutexMode::Precise, &["futex", "timer"], false);
    assert!(run.status.success(), "{}\n{}", run.status, run.stderr);
    let counts = run
        .counts
        .unwrap_or_else(|| panic!("the cell wrote no run summary:\n{}", run.stderr));
    assert!(counts.sched_turns > 0, "{counts}");
    let syscalls = counts
        .syscalls
        .unwrap_or_else(|| panic!("the summary recorded no syscall count: {counts}"));
    let succeeded = run.status.success();
    assert_eq!(
        counted_work_failure(
            Some(&counts),
            false,
            succeeded,
            SCHED_TURNS_BOUND,
            SYSCALLS_BOUND
        ),
        None
    );
    let failure = counted_work_failure(
        Some(&counts),
        false,
        succeeded,
        counts.sched_turns - 1,
        syscalls - 1,
    );
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("scheduler turns") && text.contains("syscalls")),
        "{failure:?}"
    );
}

/// The counted bound fails closed: a deterministic cell whose run succeeded
/// must have written its run summary, with a syscall count, or it fails by
/// name instead of skipping the bound. A cell with an external signal has no
/// counted bound, and a run that did not succeed fails on its own, so neither
/// needs a summary; counts that are present are bounded either way.
#[test]
fn a_deterministic_cell_without_its_counts_fails_by_name() {
    let bounds = (SCHED_TURNS_BOUND, SYSCALLS_BOUND);
    let failure = counted_work_failure(None, false, true, bounds.0, bounds.1);
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("Hermit wrote no run summary")),
        "{failure:?}"
    );
    let unrecorded = CellCounts {
        sched_turns: 1,
        syscalls: None,
        virttime_elapsed_ns: 1,
    };
    let failure = counted_work_failure(Some(&unrecorded), false, true, bounds.0, bounds.1);
    assert!(
        failure
            .as_deref()
            .is_some_and(|text| text.contains("records no syscall count")),
        "{failure:?}"
    );
    assert_eq!(
        counted_work_failure(None, true, true, bounds.0, bounds.1),
        None
    );
    assert_eq!(
        counted_work_failure(None, false, false, bounds.0, bounds.1),
        None
    );
    let within = CellCounts {
        syscalls: Some(1),
        ..unrecorded
    };
    assert_eq!(
        counted_work_failure(Some(&within), false, true, bounds.0, bounds.1),
        None
    );
    let runaway = CellCounts {
        sched_turns: SCHED_TURNS_BOUND + 1,
        ..within
    };
    assert!(counted_work_failure(Some(&runaway), false, false, bounds.0, bounds.1).is_some());
}

/// The guest of every cell runs without the test's environment, so a
/// directory on the test's LD_LIBRARY_PATH never reaches its dynamic loader
/// (`cell_run_args`).
#[test]
fn cells_give_the_guest_a_minimal_environment() {
    const MARKER: &str = "/hermit-esi-ld-library-path-marker";
    let output = hermit_binary::hermit_output(
        "hermit run",
        Command::new(hermit_binary::hermit_binary())
            .args(cell_run_args("ptrace"))
            .arg("--")
            .arg("/usr/bin/env")
            .env("LD_LIBRARY_PATH", MARKER)
            .stdin(Stdio::null()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "hermit env failed: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.lines().any(|line| line.starts_with("PATH=")),
        "the minimal environment sets PATH:\n{stdout}"
    );
    assert!(
        !stdout.contains(MARKER),
        "the guest inherited the test's LD_LIBRARY_PATH:\n{stdout}"
    );
}

fn run_cell_observed(
    backend: &str,
    mode: FutexMode,
    args: &[&str],
    external_signals: &[libc::c_int],
    observe: Observe,
    ready_line: ReadyLine,
) -> GuestRun {
    run_cell_with_run_options(
        backend,
        mode,
        &[],
        args,
        external_signals,
        observe,
        ready_line,
    )
}

/// [`run_cell_observed`] with `run_options` added to `hermit run`'s options,
/// such as a chaos schedule.
fn run_cell_with_run_options(
    backend: &str,
    mode: FutexMode,
    run_options: &[&str],
    args: &[&str],
    external_signals: &[libc::c_int],
    observe: Observe,
    ready_line: ReadyLine,
) -> GuestRun {
    // A typed PMU skid-overshoot refusal, and nothing else, runs the cell
    // again in a fresh trial directory (hermit_binary::hermit_output_with).
    let label = format!(
        "{backend} {mode:?} {args:?} external_signals={external_signals:?} observe={observe:?}"
    );
    let (output, (_trial, verify_report, info_log, summary)) =
        hermit_binary::hermit_output_with(&label, || {
            run_cell_attempt(
                backend,
                mode,
                run_options,
                args,
                external_signals,
                observe,
                ready_line,
            )
        });
    let stdout = String::from_utf8(output.stdout).expect("guest stdout should be UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let verify_report = verify_report.map(|report| {
        let bytes = fs::read(&report).unwrap_or_else(|error| {
            panic!(
                "{backend} {mode:?} {args:?}: strict verification did not publish its report: \
                 {error}\nguest stdout:\n{stdout}\nhermit stderr:\n{stderr}"
            )
        });
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!("{backend} {mode:?} {args:?}: invalid verification report: {error}")
        })
    });
    let info_log = info_log.map(|log| {
        fs::read_to_string(&log).unwrap_or_else(|error| {
            panic!(
                "{backend} {mode:?} {args:?}: Hermit did not write its INFO log: {error}\nguest \
                 stdout:\n{stdout}\nhermit stderr:\n{stderr}"
            )
        })
    });
    let counts = CellCounts::read(&summary);
    if let Some(counts) = counts {
        eprintln!("[esi] counts ({label}): {counts}");
    }
    if let Some(failure) = counted_work_failure(
        counts.as_ref(),
        !external_signals.is_empty(),
        output.status.success(),
        SCHED_TURNS_BOUND,
        SYSCALLS_BOUND,
    ) {
        panic!("{label}: {failure}\nguest stdout:\n{stdout}\nhermit stderr:\n{stderr}");
    }
    GuestRun {
        status: output.status,
        stdout,
        stderr,
        verify_report,
        info_log,
        counts,
    }
}

/// Why a finished cell fails its counted-work bound (`SCHED_TURNS_BOUND`), or
/// `None`. A cell with an external signal is timed by this host process and
/// has no counted bound. Any other cell is held to the bounds whenever Hermit
/// wrote its counts, and one whose run succeeded must have written them, with
/// a syscall count: without them the bound would be skipped without a word,
/// so that fails by name. A run that did not succeed fails on its own.
fn counted_work_failure(
    counts: Option<&CellCounts>,
    external: bool,
    succeeded: bool,
    sched_turns_bound: u64,
    syscalls_bound: u64,
) -> Option<String> {
    if external {
        return None;
    }
    match counts {
        Some(counts) if succeeded && counts.syscalls.is_none() => Some(format!(
            "a deterministic cell's run summary records no syscall count ({counts}), so its \
             syscalls cannot be bounded"
        )),
        Some(counts) => counts.over_bound(sched_turns_bound, syscalls_bound),
        None if succeeded => Some(
            "a deterministic cell succeeded but Hermit wrote no run summary, so its counted \
             work cannot be bounded"
                .to_string(),
        ),
        None => None,
    }
}

/// Hermit's own count of the work one run did, from its `--summary-json`.
/// Unlike the host CPU the cell's process tree used, these do not move with
/// the load on the host: for a given guest build, environment and Hermit, a
/// strict run's scheduler turns and syscalls are fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellCounts {
    sched_turns: u64,
    syscalls: Option<u64>,
    virttime_elapsed_ns: u64,
}

impl CellCounts {
    /// The counts in the summary Hermit wrote at `path`, or `None` when it
    /// wrote none (a run that did not complete).
    fn read(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok().filter(|bytes| !bytes.is_empty())?;
        let summary: detcore_model::summary::RunSummary = serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("{}: invalid run summary: {error}", path.display()));
        Some(Self {
            sched_turns: summary.sched_turns,
            syscalls: summary.syscalls,
            virttime_elapsed_ns: summary.virttime_elapsed,
        })
    }
}

impl CellCounts {
    /// Why this run did more work than a deterministic cell may, if it did:
    /// more scheduler turns than `sched_turns_bound` or more syscalls than
    /// `syscalls_bound`. A run that recorded no syscall count is held to the
    /// scheduler-turn bound alone.
    fn over_bound(&self, sched_turns_bound: u64, syscalls_bound: u64) -> Option<String> {
        let mut over = Vec::new();
        if self.sched_turns > sched_turns_bound {
            over.push(format!(
                "{} scheduler turns, over the bound of {sched_turns_bound}",
                self.sched_turns
            ));
        }
        if let Some(syscalls) = self.syscalls
            && syscalls > syscalls_bound
        {
            over.push(format!(
                "{syscalls} syscalls, over the bound of {syscalls_bound}"
            ));
        }
        (!over.is_empty()).then(|| {
            format!(
                "Hermit's counted work ({self}) is a runaway for a deterministic cell: {}",
                over.join("; ")
            )
        })
    }
}

impl std::fmt::Display for CellCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sched_turns={} syscalls={} virttime_elapsed_ns={}",
            self.sched_turns,
            self.syscalls
                .map_or_else(|| "unrecorded".to_string(), |n| n.to_string()),
            self.virttime_elapsed_ns
        )
    }
}

/// One attempt of [`run_cell_with_run_options`]: run the cell in a new trial
/// directory and return Hermit's output, with the trial directory (kept alive
/// for the reports) and the report and log paths.
#[allow(clippy::type_complexity)]
fn run_cell_attempt(
    backend: &str,
    mode: FutexMode,
    run_options: &[&str],
    args: &[&str],
    external_signals: &[libc::c_int],
    observe: Observe,
    ready_line: ReadyLine,
) -> (
    std::process::Output,
    (tempfile::TempDir, Option<PathBuf>, Option<PathBuf>, PathBuf),
) {
    let external = !external_signals.is_empty();
    // Compiling the guest also creates the directory that holds every trial.
    let guest = guest();
    let trial = tempfile::Builder::new()
        .prefix("trial-")
        .tempdir_in(build_root())
        .expect("failed to create trial directory");
    let program = trial.path().join("esi");
    std::os::unix::fs::symlink(guest, &program).expect("failed to link the guest");
    let stdout_path = trial.path().join("stdout");
    let stdout_writer = fs::File::create(&stdout_path).expect("failed to create guest stdout");

    // Strict verification replays the guest, so it needs a sender inside Hermit.
    let verify_report =
        (!external && observe == Observe::Default).then(|| trial.path().join("verify.json"));
    let info_log = (observe == Observe::InfoLog).then(|| trial.path().join("info.log"));
    let mut command = Command::new(hermit_binary::hermit_binary());
    // Not cargo's `LD_LIBRARY_PATH`, under which the guest's dynamic loader
    // stats build directories that other validation nodes are writing, so the
    // two runs of a `--verify` pair could see different directory sizes
    // (https://github.com/rrnewton/hermit/issues/3846).
    command.env_remove("LD_LIBRARY_PATH");
    if verify_report.is_some() {
        command.arg("--log=info");
    }
    if let Some(log) = &info_log {
        command.arg("--log=info").arg("--log-file").arg(log);
    }
    command.args(cell_run_args(backend));
    command.args(run_options);
    // Hermit's own count of the work the run did (`CellCounts`): run 2's under
    // `--verify`, whose strict report proves it equal to run 1's.
    let summary = trial.path().join("summary.json");
    command.arg("--summary-json").arg(&summary);
    if let FutexMode::Polling = mode {
        command.arg("--debug-futex-mode=polling");
    }
    // Hermit writes each verified run's INFO log in the trial and keeps run
    // 1's, and run 2's unless the two matched; the cell reads them for a guest
    // that no reading of the tree saw (`VerifyLogs`, `HeldRunTwo`).
    let verify_log_dir = verify_report.is_some().then(|| {
        let dir = trial.path().join("verify-logs");
        fs::create_dir(&dir).expect("failed to create the verification log directory");
        dir
    });
    if let Some(report) = &verify_report {
        command
            .args(["--verify", "--verify-strict", "--verify-json"])
            .arg(report);
    }
    if let Some(dir) = &verify_log_dir {
        command.arg("--keep-logs").arg("--verify-log-dir").arg(dir);
    }
    command
        .arg("--")
        .arg(&program)
        .args(args)
        .process_group(0)
        .stdout(Stdio::from(stdout_writer))
        .stderr(Stdio::piped());
    // A guest sent more than one signal (the `usr2` option) waits, before its
    // bounded wait for their handlers, for one byte on its standard input,
    // which this process writes once it has sent them all: so every signal is
    // queued before that wait begins, however the host schedules the kills.
    let mut sent_word = (external_signals.len() > 1).then(|| {
        let (read, write) = std::io::pipe().expect("failed to create the guest's stdin pipe");
        command.stdin(Stdio::from(read));
        write
    });

    let (cell, test_deadline, test_cpu_before) = begin_cell(&format!(
        "{backend} {mode:?} {args:?} external_signals={external_signals:?} observe={observe:?}"
    ));
    let cell_mode = match (verify_report.is_some(), ready_line) {
        (true, _) => CellMode::Verified,
        (false, ReadyLine::Printed) => CellMode::Streaming,
        (false, ReadyLine::Never) => CellMode::StreamingWithoutReady,
    };
    // Opened on this thread before Hermit starts, so that it records Hermit
    // and every process Hermit creates (`ExecWitness`). Only a guest that
    // prints no `READY` is waited for by its sight alone.
    let mut witness = (cell_mode == CellMode::StreamingWithoutReady).then(|| {
        ExecWitness::open(WITNESS_DATA_PAGES)
            .unwrap_or_else(|why| panic!("cell {cell}: the exec witness did not start: {why}"))
    });
    let guest_name = exec_name(&program);
    // Read before Hermit starts, so every process of the cell starts after it.
    let spawn_tick = boot_ticks();
    let (mut child, tree) = CellTree::spawn(&mut command)
        .unwrap_or_else(|error| panic!("failed to spawn hermit: {error}"));
    let stderr = child.stderr.take().expect("stderr was piped");
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            match line {
                Ok(line) => {
                    if send.send(StderrEvent::Line(line)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = send.send(StderrEvent::Error(error.to_string()));
                    return;
                }
            }
        }
        let _ = send.send(StderrEvent::Eof);
    });

    let started = Instant::now();
    let source = tree.source();
    let mut reading_cost = ReadingCost::default();
    let guest_argv0 = (cell_mode != CellMode::Streaming).then_some(program.as_path());
    let mut verify_logs = verify_log_dir.map(VerifyLogs::new);
    let mut held_run_two: Option<HeldRunTwo> = None;
    let mut phases = PhaseClock::new(started, spawn_tick, test_deadline, cell_mode);
    let budget = CellBudget::new(started, test_deadline, test_cpu_before);
    let mut lines = Vec::new();
    let mut truncated = false;
    let mut stderr_eof = false;
    let mut status = None;
    let mut cell_cpu = Duration::ZERO;
    let mut last_cpu_sample = Instant::now()
        .checked_sub(Duration::from_millis(100))
        .unwrap_or_else(Instant::now);
    let mut signalled = !external;
    let mut failure = None;

    while status.is_none() || !stderr_eof {
        if status.is_none() {
            status = child.try_wait().expect("failed to poll hermit");
        }
        if status.is_none() && last_cpu_sample.elapsed() >= Duration::from_millis(50) {
            last_cpu_sample = Instant::now();
            match take_reading(
                &mut phases,
                child.id(),
                guest_argv0,
                source,
                &mut reading_cost,
            ) {
                Ok(cpu) => cell_cpu = cpu,
                Err(why) => {
                    if failure.is_none() {
                        failure = Some(format!("cell {cell}: {why}"));
                    }
                }
            }
            if let Err(why) = take_exec_records(
                witness.as_mut(),
                &mut phases,
                child.id(),
                &guest_name,
                last_cpu_sample,
                cell_cpu,
            ) && failure.is_none()
            {
                failure = Some(format!("cell {cell}: {why}"));
            }
        }
        let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
        phases.observe_stdout(
            stdout.lines().any(|line| line == "READY"),
            stdout.lines().any(|line| line.starts_with("RESULT ")),
            cell_cpu,
            Instant::now(),
        );
        let now = Instant::now();
        if failure.is_none() {
            failure = phases.fault(cell);
        }
        if failure.is_none() && status.is_none() {
            failure = phases.startup_failure(cell, cell_cpu, now);
        }
        if let Some(ready) = phases.stdout_ready_at()
            && !signalled
            && ready.elapsed() >= EXTERNAL_SIGNAL_DELAY
        {
            // The guest is looked for in this cell's tree only.
            match tree.pids_with_argv0(&program) {
                Ok(pids) if pids.len() == 1 => {
                    let pid = pids[0];
                    for &signal in external_signals {
                        // SAFETY: plain kill(2) on a pid read from the cell's tree.
                        if unsafe { libc::kill(pid, signal) } != 0 {
                            failure = Some(format!(
                                "kill({pid}, {signal}) failed: {}",
                                std::io::Error::last_os_error()
                            ));
                            break;
                        }
                    }
                    if failure.is_none()
                        && let Some(word) = sent_word.as_mut()
                        && let Err(error) = std::io::Write::write_all(word, b"S")
                    {
                        failure = Some(format!(
                            "failed to tell the guest that its signals were sent: {error}"
                        ));
                    }
                }
                Ok(pids) => {
                    failure = Some(format!(
                        "expected exactly one guest process with argv[0] {} in the cell, \
                         found {pids:?}",
                        program.display()
                    ));
                }
                Err(why) => failure = Some(format!("cell {cell}: {why}")),
            }
            signalled = true;
        }
        if failure.is_none() {
            failure = phases.result_failure(cell, cell_cpu, now, external);
        }
        if failure.is_none() && status.is_none() {
            failure = phases.last_phase_failure(cell, cell_cpu, now);
        }
        if failure.is_none() {
            failure = budget.failure(
                cell,
                cell_cpu,
                now,
                status.is_some(),
                phases.stdout_ready_at().is_some(),
            );
        }
        if failure.is_some() {
            break;
        }
        match receive.recv_timeout(Duration::from_millis(10)) {
            Ok(StderrEvent::Line(line)) => {
                if status.is_none() && hermit_run_line(&line).is_some() {
                    // One more reading, taken in order like every other. It can
                    // only observe a boundary earlier than the next periodic
                    // reading would, never decide one, and it cannot help the
                    // check this line triggers: Hermit prints a run line only
                    // after that run's guest is gone.
                    match take_reading(
                        &mut phases,
                        child.id(),
                        guest_argv0,
                        source,
                        &mut reading_cost,
                    ) {
                        Ok(cpu) => cell_cpu = cpu,
                        Err(why) => {
                            if failure.is_none() {
                                failure = Some(format!("cell {cell}: {why}"));
                            }
                        }
                    }
                }
                // Hermit's verdict on a comparison decides the run 2 whose
                // sight is pending (`HeldRunTwo`).
                if HeldRunTwo::decided_by(&line)
                    && let Some(held) = held_run_two.take()
                    && let Some(logs) = verify_logs.as_mut()
                    && let Err(why) = held.release(Some(&line), &mut phases, logs)
                    && failure.is_none()
                {
                    failure = Some(format!("cell {cell}: {why}"));
                }
                // A run that this line ends and that no reading saw may have had
                // a guest that lived less than one reading. Run 1's log, kept
                // and complete before Hermit prints `:: Run2...`, is read now.
                // Run 2's log may be deleted on a match, so its sight is made
                // pending, and only the verdict on it waits for Hermit's
                // verdict on the comparison; the line itself reaches the clock
                // now, on time, like every other line.
                if let Some((run, pair)) = phases.unseen_run_ended_by(&line)
                    && let Some(logs) = verify_logs.as_mut()
                {
                    if run == 2 {
                        if phases.observe_pending_run_two(&line, Instant::now(), cell_cpu) {
                            held_run_two = Some(HeldRunTwo { pair });
                        }
                    } else {
                        match logs.guest_ran(run, pair) {
                            Ok(true) => phases.observe_run_logged(&line, Instant::now(), cell_cpu),
                            Ok(false) => {}
                            Err(why) => {
                                if failure.is_none() {
                                    failure = Some(format!("cell {cell}: {why}"));
                                }
                            }
                        }
                    }
                }
                phases.observe_hermit_line(&line);
                if lines.len() < MAX_DIAGNOSTIC_LINES {
                    lines.push(line);
                } else {
                    truncated = true;
                }
            }
            Ok(StderrEvent::Error(error)) => {
                failure = Some(format!("failed while draining hermit stderr: {error}"));
                break;
            }
            Ok(StderrEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => stderr_eof = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    // Who burned the tree's CPU, read before the kill scatters it.
    let breakdown = failure.is_some().then(|| cpu_breakdown(child.id(), source));
    if failure.is_some() {
        tree.kill(&mut child);
    }
    // Always reap the process here, on timeout, normal exit, and failure.
    let waited_status = child.wait().expect("failed to wait for hermit");
    status.get_or_insert(waited_status);
    reader.join().expect("stderr reader panicked");
    // Hermit's stderr has ended with no verdict line, so a held run 2 is
    // decided by the logs Hermit left (`HeldRunTwo::release`).
    if let Some(held) = held_run_two.take()
        && let Some(logs) = verify_logs.as_mut()
        && let Err(why) = held.release(None, &mut phases, logs)
        && failure.is_none()
    {
        failure = Some(format!("cell {cell}: {why}"));
    }
    // Every exec of the cell's processes was recorded when it happened, so
    // once Hermit is reaped the rings hold the sight of a guest that lived
    // between two readings, if no earlier drain took it.
    if let Err(why) = take_exec_records(
        witness.as_mut(),
        &mut phases,
        child.id(),
        &guest_name,
        Instant::now(),
        cell_cpu,
    ) && failure.is_none()
    {
        failure = Some(format!("cell {cell}: {why}"));
    }
    if let Some(why) = witness.as_ref().and_then(ExecWitness::cpus_changed)
        && failure.is_none()
    {
        failure = Some(format!("cell {cell}: {why}"));
    }
    if failure.is_none() {
        failure = phases.fault(cell);
    }
    // Read once Hermit has been reaped, so that every process it waited for is
    // counted, its final teardown included.
    let cell_total = test_cpu_used().saturating_sub(test_cpu_before);
    if failure.is_none() {
        failure = phases.end_failure(cell, status.is_some_and(|status| status.success()));
    }
    // A diverged pair's logs are the evidence of what differed (Hermit exits
    // nonzero on a divergence), and a failed cell's are the evidence of why.
    if let Some(logs) = &verify_logs
        && (failure.is_some() || !status.is_some_and(|status| status.success()))
    {
        eprintln!("[esi] cell {cell}: {}", logs.keep_beside(trial.path()));
    }
    eprintln!(
        "[esi] cell {cell} ended: {:.2}s CPU by rusage after Hermit exited ({:.1}s wall); \
         children found by {} ({reading_cost}); phases by tree readings: {}",
        cell_total.as_secs_f64(),
        started.elapsed().as_secs_f64(),
        tree.describe(),
        phases.summary(cell_cpu),
    );
    let stdout = fs::read_to_string(&stdout_path).expect("failed to read guest stdout");
    let mut stderr = lines.join("\n");
    if truncated {
        stderr.push_str(&format!(
            "\n[watchdog retained the first {MAX_DIAGNOSTIC_LINES} stderr lines]"
        ));
    }
    let output = std::process::Output {
        status: status.expect("hermit status should be collected"),
        stdout: stdout.clone().into_bytes(),
        stderr: stderr.clone().into_bytes(),
    };
    hermit_binary::abort_on_host_fact_v3_refusal(
        &format!("{backend} {mode:?} {args:?}"),
        &command,
        &output,
    );
    if let Some(reason) = failure {
        let breakdown = breakdown
            .as_deref()
            .unwrap_or("(Hermit had exited: no process-tree CPU)");
        panic!(
            "{backend} {mode:?} {args:?}: {reason}\n{breakdown}\nguest stdout:\n{stdout}\nhermit stderr:\n{stderr}"
        );
    }
    (output, (trial, verify_report, info_log, summary))
}

/// Why a strict verification report is not determinism evidence, or `None` when
/// it is. The two runs must have matched under the canonical comparison of their
/// INFO logs, the report must certify bitwise parity, and each run must have
/// supplied INFO messages to compare. A match alone is not enough: an empty
/// comparison also matches, and Hermit's verifier then reports
/// `bitwise_parity: false` (`verification_report` in
/// hermit-cli/src/bin/hermit/verify.rs).
fn strict_verification_gap(report: &serde_json::Value) -> Option<String> {
    let mut gaps = Vec::new();
    if report["verdict"] != "matched" {
        gaps.push(format!("verdict is {}, not \"matched\"", report["verdict"]));
    }
    if report["verified"] != true {
        gaps.push(format!("verified is {}, not true", report["verified"]));
    }
    let comparison = &report["comparison"];
    if comparison["strictness"] != "canonical" {
        gaps.push(format!(
            "comparison.strictness is {}, not \"canonical\"",
            comparison["strictness"]
        ));
    }
    if comparison["log_scope"] != "info" {
        gaps.push(format!(
            "comparison.log_scope is {}, not \"info\"",
            comparison["log_scope"]
        ));
    }
    if report["bitwise_parity"] != true {
        gaps.push(format!(
            "bitwise_parity is {}, not true",
            report["bitwise_parity"]
        ));
    }
    for side in ["left", "right"] {
        let count = &report["compared_log_messages"][side];
        if !count.as_u64().is_some_and(|count| count > 0) {
            gaps.push(format!(
                "compared_log_messages.{side} is {count}, not a positive count"
            ));
        }
    }
    (!gaps.is_empty()).then(|| gaps.join("; "))
}

/// Require determinism evidence from a cell that ran under `--verify`: a matched
/// canonical comparison of nonzero INFO messages with bitwise parity
/// (`strict_verification_gap`).
fn assert_verified(backend: &str, mode: FutexMode, args: &[&str], run: &GuestRun) {
    let Some(report) = &run.verify_report else {
        return;
    };
    if let Some(gap) = strict_verification_gap(report) {
        panic!(
            "{backend} {mode:?} {args:?}: strict verification is not determinism evidence: \
             {gap}\n{}",
            run.describe()
        );
    }
}

/// A change that `verification_report_with` makes to a matching report.
type ReportEdit = fn(&mut serde_json::Value);

/// A strict verification report with the fields `strict_verification_gap` reads,
/// as Hermit's verifier writes them for two runs that matched on 412 INFO
/// messages each, after `edit`.
fn verification_report_with(edit: ReportEdit) -> serde_json::Value {
    let mut report = serde_json::json!({
        "verified": true,
        "bitwise_parity": true,
        "verdict": "matched",
        "comparison": {"strictness": "canonical", "log_scope": "info"},
        "compared_log_messages": {"left": 412, "right": 412},
    });
    edit(&mut report);
    report
}

/// `assert_verified` accepts only a matched canonical INFO comparison with
/// bitwise parity and nonzero message counts on both sides. Every other report
/// below is refused, including the empty comparison that also matches.
#[test]
fn strict_verification_requires_bitwise_parity_over_compared_info_messages() {
    assert_eq!(
        strict_verification_gap(&verification_report_with(|_| {})),
        None
    );
    let refused: [(&str, ReportEdit); 10] = [
        ("an empty comparison", |report| {
            report["compared_log_messages"] = serde_json::json!({"left": 0, "right": 0});
        }),
        ("an empty right side", |report| {
            report["compared_log_messages"]["right"] = serde_json::json!(0);
        }),
        ("no message counts", |report| {
            report["compared_log_messages"] = serde_json::Value::Null;
        }),
        ("no bitwise parity", |report| {
            report["bitwise_parity"] = serde_json::json!(false);
        }),
        ("an absent bitwise parity", |report| {
            report
                .as_object_mut()
                .expect("the report is an object")
                .remove("bitwise_parity");
        }),
        ("a diverged verdict", |report| {
            report["verdict"] = serde_json::json!("diverged");
        }),
        ("an unverified report", |report| {
            report["verified"] = serde_json::json!(false);
        }),
        ("a stripped comparison", |report| {
            report["comparison"]["strictness"] = serde_json::json!("stripped");
        }),
        ("a deterministic-log comparison", |report| {
            report["comparison"]["log_scope"] = serde_json::json!("deterministic");
        }),
        ("no comparison", |report| {
            report["comparison"] = serde_json::Value::Null;
        }),
    ];
    for (case, edit) in refused {
        assert!(
            strict_verification_gap(&verification_report_with(edit)).is_some(),
            "{case} was accepted as determinism evidence"
        );
    }
}

/// Run a cell and require a clean exit, the expected `RESULT` line, and `DONE`.
fn assert_cell(backend: &str, mode: FutexMode, args: &[&str], external: bool, expected: &str) {
    let run = run_cell(backend, mode, args, external);
    assert!(
        run.status.success() && run.result_line() == Some(expected),
        "{backend} {mode:?} {args:?}: expected `{expected}`\n{}",
        run.describe()
    );
    assert!(
        run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {mode:?} {args:?}: guest did not finish\n{}",
        run.describe()
    );
    assert_verified(backend, mode, args, &run);
}

/// A signal that must not end the wait: the call returns `expected`, its timeout
/// result or the result of a wakeup the guest schedules at 300 ms, and it took
/// those 300 ms. A must-not-wake cell expects `handler=0`; a `held` cell expects
/// `handler=1`, from the handler that ran once the call returned.
fn assert_quiet_cell(backend: &str, mode: FutexMode, args: &[&str], expected: &str) {
    let run = run_cell(backend, mode, args, false);
    assert!(
        run.status.success()
            && run.result_line() == Some(expected)
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {mode:?} {args:?}: expected `{expected}`\n{}",
        run.describe()
    );
    let elapsed = run.elapsed_ms();
    assert!(
        elapsed.is_some_and(|ms| {
            (QUIET_TIMEOUT_MS..QUIET_TIMEOUT_MS + QUIET_OVERSHOOT_MS).contains(&ms)
        }),
        "{backend} {mode:?} {args:?}: the wait took {elapsed:?} ms, not its \
         {QUIET_TIMEOUT_MS} ms timeout\n{}",
        run.describe()
    );
    assert_verified(backend, mode, args, &run);
}

/// A signal the wait must end: the call returns `expected`, and it returned near
/// the signal, well before any timeout.
fn assert_woken_cell(backend: &str, mode: FutexMode, args: &[&str], expected: &str) {
    let run = run_cell(backend, mode, args, false);
    assert!(
        run.status.success()
            && run.result_line() == Some(expected)
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {mode:?} {args:?}: expected `{expected}`\n{}",
        run.describe()
    );
    let floor = if args.contains(&"exit") || args.contains(&"tstp") {
        EXIT_WAKE_FLOOR_MS
    } else {
        SIGNAL_DELAY_MS
    };
    let elapsed = run.elapsed_ms();
    assert!(
        elapsed.is_some_and(|ms| (floor..SIGNAL_DELAY_MS + WAKE_SLACK_MS).contains(&ms)),
        "{backend} {mode:?} {args:?}: the wait took {elapsed:?} ms, not the \
         {SIGNAL_DELAY_MS} ms until the signal\n{}",
        run.describe()
    );
    assert_verified(backend, mode, args, &run);
}

/// A role cell: the main thread's call returns `expected` within `elapsed` ms,
/// the SIGCHLD handler ran on the thread `handler` names, and the run exits
/// cleanly with `DONE` and a matched strict report.
fn assert_role_cell(
    backend: &str,
    mode: FutexMode,
    args: &[&str],
    expected: &str,
    handler: &str,
    elapsed: std::ops::Range<u64>,
) -> GuestRun {
    assert_role_cell_under(backend, mode, &[], args, expected, handler, elapsed)
}

/// [`assert_role_cell`] with `run_options` added to `hermit run`'s options.
fn assert_role_cell_under(
    backend: &str,
    mode: FutexMode,
    run_options: &[&str],
    args: &[&str],
    expected: &str,
    handler: &str,
    elapsed: std::ops::Range<u64>,
) -> GuestRun {
    let run = run_cell_with_run_options(
        backend,
        mode,
        run_options,
        args,
        &[],
        Observe::Default,
        ReadyLine::Printed,
    );
    assert!(
        run.status.success()
            && run.result_line() == Some(expected)
            && run.line("HANDLER ") == Some(handler)
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {mode:?} {args:?}: expected `{expected}` and `{handler}`\n{}",
        run.describe()
    );
    let ms = run.elapsed_ms();
    assert!(
        ms.is_some_and(|ms| elapsed.contains(&ms)),
        "{backend} {mode:?} {args:?}: the wait took {ms:?} ms, outside {elapsed:?}\n{}",
        run.describe()
    );
    assert_verified(backend, mode, args, &run);
    run
}

/// Fix A: a polling-mode futex wait must observe a signal that Hermit did not
/// send. Before the fix the retry loop never looked for one and spun until the
/// watchdog fired. The cell runs `EXTERNAL_TRIALS` trials, split into two
/// tests of half as many each (`trials`) so that each test stays inside the
/// per-test wall and CPU bounds with room to spare.
fn assert_polling_futex_wait_observes_external_signal(
    backend: &str,
    trials: std::ops::Range<usize>,
) {
    for trial in trials {
        let run = run_cell(backend, FutexMode::Polling, &["futex", "external"], true);
        assert!(
            run.status.success() && run.result_line() == Some(EINTR_FUTEX),
            "{backend} trial {trial}/{EXTERNAL_TRIALS}: expected `{EINTR_FUTEX}`\n{}",
            run.describe()
        );
    }
}

#[test]
fn ptrace_polling_futex_wait_is_interrupted_by_an_external_signal() {
    assert_polling_futex_wait_observes_external_signal("ptrace", FIRST_HALF_OF_EXTERNAL_TRIALS);
}

#[test]
fn ptrace_polling_futex_wait_is_interrupted_by_an_external_signal_in_later_trials() {
    assert_polling_futex_wait_observes_external_signal("ptrace", SECOND_HALF_OF_EXTERNAL_TRIALS);
}

/// Fix C: a precise-mode futex waiter woken for a signal must return EINTR, not
/// 0 as if a FUTEX_WAKE had arrived. The thread sender is Hermit-internal
/// (tgkill) and wakes the futex 100 ms later.
#[test]
fn precise_futex_wait_is_interrupted_by_a_sibling_thread_signal() {
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["futex", "thread"],
        false,
        EINTR_FUTEX,
    );
}

/// A signal from a guest process that stays alive. Before the fix a parked
/// precise waiter was never woken for it and the run hung.
#[test]
fn precise_futex_wait_is_interrupted_by_a_live_sibling_process_signal() {
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["futex", "process"],
        false,
        EINTR_FUTEX,
    );
}

/// SIGALRM from ITIMER_REAL, which Hermit's scheduler delivers itself.
#[test]
fn futex_wait_is_interrupted_by_a_timer_signal() {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        assert_cell("ptrace", mode, &["futex", "timer"], false, EINTR_FUTEX);
    }
}

/// Internal senders in polling mode: a sibling thread (tgkill) and a live
/// sibling process (kill). Before the fix the thread case returned EAGAIN once
/// the word changed and the process case hung.
#[test]
fn polling_futex_wait_is_interrupted_by_internal_signals() {
    for sender in ["thread", "process"] {
        assert_cell(
            "ptrace",
            FutexMode::Polling,
            &["futex", sender],
            false,
            EINTR_FUTEX,
        );
    }
}

/// Linux returns EINTR from a timed FUTEX_WAIT even under SA_RESTART
/// (ERESTART_RESTARTBLOCK), so the timeout does not silently restart.
#[test]
fn timed_futex_wait_returns_eintr_under_sa_restart() {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for sender in ["thread", "process", "timer"] {
            assert_cell(
                "ptrace",
                mode,
                &["futex", sender, "restart", "timed"],
                false,
                EINTR_FUTEX,
            );
        }
    }
}

/// Control: an untimed FUTEX_WAIT restarts under SA_RESTART. The handler runs
/// and the call never reports EINTR. The waker thread sets the word and wakes the
/// futex only after the handler has run, so the wait must have been interrupted.
/// Natively the restarted wait is woken by the thread's FUTEX_WAKE and returns
/// 0; precise mode reproduces that. Polling mode's deterministic schedule runs
/// the restarted wait after the thread has set the word, which Linux also
/// permits and reports as EAGAIN. Each mode's result is pinned.
#[test]
fn untimed_futex_wait_restarts_under_sa_restart() {
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["futex", "thread", "restart"],
        false,
        "RESULT call=futex ret=0 errno=none handler=1",
    );
    assert_cell(
        "ptrace",
        FutexMode::Polling,
        &["futex", "thread", "restart"],
        false,
        "RESULT call=futex ret=-1 errno=EAGAIN handler=1",
    );
}

/// `poll`, `epoll_wait`, glibc `select` (pselect6 with no mask), and the
/// `select` system call end with EINTR for a caught signal from a sibling
/// thread or a live sibling process, SA_RESTART or not, as Linux does. The 16
/// cells are split by sender, the `thread` cells in one test and the `process`
/// cells in another, so that each test stays inside the per-test CPU bound with
/// room to spare.
fn assert_readiness_waits_are_interrupted(backend: &str, sender: &str) {
    for call in READINESS_CALLS {
        for restart in [None, Some("restart")] {
            let mut args = vec![call, sender];
            args.extend(restart);
            assert_cell(
                backend,
                FutexMode::Precise,
                &args,
                false,
                &format!("RESULT call={call} ret=-1 errno=EINTR handler=1"),
            );
        }
    }
}

#[test]
fn ptrace_readiness_waits_are_interrupted_by_internal_signals() {
    assert_readiness_waits_are_interrupted("ptrace", "thread");
}

#[test]
fn ptrace_readiness_waits_are_interrupted_by_internal_process_signals() {
    assert_readiness_waits_are_interrupted("ptrace", "process");
}

/// An ignored, blocked, or default-ignored signal does not end `poll`,
/// `epoll_wait`, or either `select`: each returns 0 at its 300 ms timeout.
/// Every one of these 24 cells is strict-verified, so they are split by sender
/// and pair of calls, `poll` and `epoll_wait` in one test and the two `select`s
/// in another, to keep each test inside the per-test wall and CPU bounds with
/// room to spare.
fn assert_readiness_waits_are_not_ended(backend: &str, sender: &str, calls: [&str; 2]) {
    for call in calls {
        for quiet in ["ignored", "blocked", "winch"] {
            assert_quiet_cell(
                backend,
                FutexMode::Precise,
                &[call, sender, quiet],
                &format!("RESULT call={call} ret=0 errno=none handler=0"),
            );
        }
    }
}

/// The two halves of `READINESS_CALLS` that `assert_readiness_waits_are_not_ended`
/// runs in separate tests.
const POLL_AND_EPOLL: [&str; 2] = ["poll", "epoll"];
const SELECTS: [&str; 2] = ["select", "rawselect"];

#[test]
fn ptrace_readiness_waits_are_not_ended_by_non_interrupting_thread_signals() {
    assert_readiness_waits_are_not_ended("ptrace", "thread", POLL_AND_EPOLL);
}

#[test]
fn ptrace_selects_are_not_ended_by_non_interrupting_thread_signals() {
    assert_readiness_waits_are_not_ended("ptrace", "thread", SELECTS);
}

#[test]
fn ptrace_readiness_waits_are_not_ended_by_non_interrupting_process_signals() {
    assert_readiness_waits_are_not_ended("ptrace", "process", POLL_AND_EPOLL);
}

#[test]
fn ptrace_selects_are_not_ended_by_non_interrupting_process_signals() {
    assert_readiness_waits_are_not_ended("ptrace", "process", SELECTS);
}

/// `POLL_AND_EPOLL` and `SELECTS` together are exactly `READINESS_CALLS`, so
/// splitting the not-ended cells between them drops none.
#[test]
fn the_not_ended_call_pairs_cover_every_readiness_call() {
    let mut split: Vec<&str> = POLL_AND_EPOLL.iter().chain(&SELECTS).copied().collect();
    let mut all = READINESS_CALLS.to_vec();
    split.sort_unstable();
    all.sort_unstable();
    assert_eq!(split, all);
}

/// A call that does not wait reports its result although a caught signal races
/// it: a ready descriptor for `poll` and `ppoll`, a queued event for
/// `epoll_wait` and `epoll_pwait`, or an argument error, EINVAL for
/// `epoll_wait` with maxevents 0, EBADF for `epoll_wait` on a descriptor that is
/// not open, and EFAULT for `rt_sigtimedwait` with a set it cannot read. Linux
/// looks at pending signals only after those checks: do_poll returns a ready
/// count before it checks signal_pending, ep_poll hands over queued events
/// first, and do_epoll_wait and rt_sigtimedwait check their arguments first.
/// So in each of the guest's six trials, wherever the sibling's SIGUSR1 lands,
/// the call returns its result and the handler runs once; the cell is
/// strict-verified. Before round 7 of
/// https://github.com/rrnewton/hermit/pull/3361, Hermit's first probe of these
/// calls saw the pending signal first and returned EINTR in the trial where
/// the signal was already pending when the call began (`matched=5`).
fn assert_racing_call(backend: &str, call: &str) {
    assert_racing_sender(backend, call, "racing");
}

/// `assert_racing_call` with the guest's `sender`: `racing` sends SIGUSR1 and
/// `racingchld` sends SIGCHLD, caught in both.
fn assert_racing_sender(backend: &str, call: &str, sender: &str) {
    assert_cell(
        backend,
        FutexMode::Precise,
        &[call, sender],
        false,
        &format!("RESULT call={call} role={sender} trials={RACING_TRIALS} matched={RACING_TRIALS}"),
    );
}

#[test]
fn ptrace_poll_reports_a_ready_descriptor_before_a_racing_signal() {
    assert_racing_call("ptrace", "poll");
}

#[test]
fn ptrace_ppoll_reports_a_ready_descriptor_before_a_racing_signal() {
    assert_racing_call("ptrace", "ppoll");
}

#[test]
fn ptrace_epoll_wait_reports_a_queued_event_before_a_racing_signal() {
    assert_racing_call("ptrace", "epoll");
}

#[test]
fn ptrace_epoll_pwait_reports_a_queued_event_before_a_racing_signal() {
    assert_racing_call("ptrace", "epollpwait");
}

#[test]
fn ptrace_epoll_wait_reports_einval_for_zero_maxevents_before_a_racing_signal() {
    assert_racing_call("ptrace", "epollinval");
}

#[test]
fn ptrace_epoll_wait_reports_ebadf_for_a_closed_descriptor_before_a_racing_signal() {
    assert_racing_call("ptrace", "epollbadf");
}

#[test]
fn ptrace_rt_sigtimedwait_reports_efault_for_an_unreadable_set_before_a_racing_signal() {
    assert_racing_call("ptrace", "sigtimedwaitfault");
}

/// `select` and `pselect6` report a ready descriptor although a caught SIGCHLD
/// races them: Linux's core_sys_select returns the count of ready descriptors
/// and looks at pending signals only when none is ready. So in each of the six
/// trials of the guest's `select racingchld` (glibc's select, which issues
/// pselect6 with no mask) and `rawselect racingchld` (the select system call),
/// wherever the sibling's SIGCHLD lands, the call returns 1 with the pipe set
/// and the handler runs once; each cell is strict-verified. A select wait holds
/// no signal until it returns (`KernelSignalWait::for_select`), so a pending
/// caught SIGCHLD does end it when nothing is ready, as on Linux. Before round
/// 12 of https://github.com/rrnewton/hermit/pull/3361, Hermit read the kernel's
/// signal state before the first probe of these calls and returned EINTR in a
/// trial where the signal was already pending when the call began (round-11
/// self-finding "select and pselect6 report a pending signal before a ready
/// descriptor or EBADF").
#[test]
fn ptrace_selects_report_a_ready_descriptor_before_a_racing_sigchld() {
    for call in SELECTS {
        assert_racing_sender("ptrace", call, "racingchld");
    }
}

/// `select` and `pselect6` report EBADF for a descriptor that is not open
/// although a caught SIGUSR1 races them: core_sys_select rejects it
/// (max_select_fd) before it looks at pending signals. The guest's
/// `selectbadf racing` and `rawselectbadf racing` cells, as above.
#[test]
fn ptrace_selects_report_ebadf_for_a_closed_descriptor_before_a_racing_signal() {
    for call in ["selectbadf", "rawselectbadf"] {
        assert_racing_call("ptrace", call);
    }
}

/// Trials in the guest's `parkready` and `parkclose` modes (`PARKED_TRIALS` in
/// the guest).
const PARKED_TRIALS: usize = 4;

/// `assert_cell` for the guest's `parkready` or `parkclose` `sender` with
/// `call`, `select` or `rawselect`.
fn assert_parked_sender(backend: &str, call: &str, sender: &str) {
    assert_cell(
        backend,
        FutexMode::Precise,
        &[call, sender],
        false,
        &format!("RESULT call={call} role={sender} trials={PARKED_TRIALS} matched={PARKED_TRIALS}"),
    );
}

/// `select` and `pselect6` report a descriptor that becomes ready while they
/// wait, although a caught SIGUSR1 follows before they look again: Linux's
/// do_select polls every descriptor on each pass and returns the count of
/// ready descriptors before it looks at pending signals. In each of the four
/// trials of the guest's `select parkready` (glibc's select, which issues
/// pselect6) and `rawselect parkready` (the select system call), the call
/// finds the pipe empty and waits; a sibling then writes to the pipe and sends
/// SIGUSR1, caught with SA_RESTART, after zero to three sched_yield calls. The
/// call returns 1 with the pipe set and the handler runs once, as natively on
/// Linux 7.1.3 in 4 of 4 trials; each cell is strict-verified. Before round 13
/// of https://github.com/rrnewton/hermit/pull/3361, each turn of these waits
/// after the first read the kernel's signal state before its probe and
/// returned EINTR when the signal was already pending at that turn (round-12
/// Medium). For the select system call that was a regression of this pull
/// request: at its base, `rawselect parkready` matched in 4 of 4 trials. Its
/// base already returned EINTR in 2 of the 4 trials of `select parkready`, so
/// for pselect6 the gap predates this pull request; it is fixed here as well.
#[test]
fn ptrace_selects_report_a_descriptor_made_ready_before_a_later_signal() {
    for call in SELECTS {
        assert_parked_sender("ptrace", call, "parkready");
    }
}

/// `select` and `pselect6` report EBADF for the descriptor they wait on when a
/// sibling closes it while they wait and then sends a caught SIGUSR1, in the
/// guest's `select parkclose` and `rawselect parkclose` cells, as above. This
/// is Hermit's result and not Linux's: each probe Hermit makes is a new select
/// call, which rejects the closed descriptor (max_select_fd), while Linux
/// 7.1.3 polls it on the next pass and returns 1 with it set (measured
/// natively). The cell pins that the call reports the descriptor and not the
/// signal: before round 13 of https://github.com/rrnewton/hermit/pull/3361,
/// each turn after the first returned EINTR when the signal was already
/// pending at that turn (round-12 Medium). As above, that was a regression of
/// this pull request for the select system call (EBADF in 4 of 4 trials of
/// `rawselect parkclose` at its base), while its base already returned EINTR
/// in 2 of the 4 trials of `select parkclose`.
#[test]
fn ptrace_selects_report_ebadf_for_a_descriptor_closed_before_a_later_signal() {
    for call in SELECTS {
        assert_parked_sender("ptrace", call, "parkclose");
    }
}

/// An ignored, blocked, or default-ignored signal does not end a timed futex wait
/// in either mode: it returns ETIMEDOUT at its original 300 ms deadline.
fn assert_timed_futex_wait_is_not_ended(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for sender in ["thread", "process"] {
            for quiet in ["ignored", "blocked", "winch"] {
                assert_quiet_cell(
                    backend,
                    mode,
                    &["futex", sender, quiet],
                    "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=0",
                );
            }
        }
    }
}

#[test]
fn ptrace_timed_futex_wait_is_not_ended_by_non_interrupting_signals() {
    assert_timed_futex_wait_is_not_ended("ptrace");
}

/// The waits whose Linux restart keeps the absolute deadline (`poll` with a
/// positive timeout, a timed `FUTEX_WAIT`, and a timed `FUTEX_WAIT_BITSET`, here
/// glibc's `sem_timedwait`) keep it when a SIGTSTP left at SIG_DFL arrives in an
/// orphaned process group (the guest's `tstp` option). Linux discards that
/// signal: the process does not stop, no handler runs, and the kernel restarts
/// the interrupted call with the end time it saved, so these calls return their
/// timeout result at 300 ms. Detcore leaves them waiting through a default
/// SIGTSTP, SIGTTIN or SIGTTOU, as hermit main does for the first two, instead
/// of ending them: the backend holds such a signal, and a wait ended for a held
/// signal other than SIGSTOP restarts as ERESTARTNOHAND, which re-arms a
/// relative timeout and reads an absolute deadline again. Ending them returned
/// near 400 ms (review of https://github.com/rrnewton/hermit/pull/3361 at
/// `cbb36408`, finding 4). `sem_timedwait` joined this group when its restart
/// began to keep the deadline it copied (round-10 finding Medium 4); its cell
/// was in the control test below before, with the same expected result.
fn assert_discarded_default_stop_leaves_rearming_waits(backend: &str) {
    for sender in ["thread", "process"] {
        for mode in [FutexMode::Precise, FutexMode::Polling] {
            assert_quiet_cell(
                backend,
                mode,
                &["futex", sender, "tstp"],
                "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=0",
            );
        }
        assert_quiet_cell(
            backend,
            FutexMode::Precise,
            &["poll", sender, "tstp"],
            "RESULT call=poll ret=0 errno=none handler=0",
        );
    }
    assert_quiet_cell(
        backend,
        FutexMode::Precise,
        &["sem", "thread", "tstp"],
        "RESULT call=sem ret=-1 errno=ETIMEDOUT handler=0",
    );
}

#[test]
fn ptrace_timed_futex_wait_and_poll_keep_their_deadline_through_a_discarded_default_stop() {
    assert_discarded_default_stop_leaves_rearming_waits("ptrace");
}

/// How many SIGCHLDs the `chldflood` cells send before their SIGUSR1.
const SIGCHLD_FLOOD: usize = 20_000;

/// `poll` and a timed polling `FUTEX_WAIT` keep their deadline after a flood of
/// default-ignored SIGCHLD from outside Hermit (the guest's `chldflood`
/// option). Linux neither ends nor restarts either call for that signal, so
/// both return their timeout result at 300 ms. The harness sends the whole
/// flood first and SIGUSR1 last, and the guest starts its wait only once its
/// SIGUSR1 handler has run. `kill` returns once the signal is queued, so every
/// SIGCHLD has been sent before the wait starts and none arrives while it runs.
/// Standard signals merge, so at most one may still be pending in the kernel
/// then; if one is, the first `/proc` read shows it, and the stop it makes is
/// identified and held to the call's return (`HeldKind::Precious`). Nothing
/// here requires that a SIGCHLD is still pending, so this test covers the
/// deadline after a flood, not arrivals during the wait.
///
/// The flood used to follow the SIGUSR1, so it raced the wait's first probe and
/// its mask change, the two injections that run under the guest's own mask. A
/// SIGCHLD that arrives after Detcore's `/proc` read and before such an
/// injection stops it in a way `/proc` cannot identify, because the backend
/// does not say which signal it holds. A second SIGCHLD pending before the
/// next injection would replace that unidentified held signal, which may be
/// one whose loss matters, so since round 10 of
/// https://github.com/rrnewton/hermit/pull/3361 the wait is refused there,
/// fail-closed, before the injection (`KernelSignalWait::inject_absorbing`,
/// `HeldSignalLoss::Replaced`), and the run ends with HERMIT_POLICY_REFUSAL.
/// Whether two flood signals land in that window is host timing, so the cell
/// was refused intermittently, most often on a loaded host, and a refused run
/// also made the harness's remaining `kill` calls fail with ESRCH. The Detcore
/// unit tests pin each decision of that path:
/// `a_stop_that_cannot_be_identified_keeps_a_timed_wait_and_its_deadline`, and
/// `a_sigchld_after_an_unidentified_stop_is_refused_before_it_replaces_it` for
/// the refusal. A racing flood can pass every run only once Detcore no longer
/// has to guess the held signal: for example if the backend names it, keeps
/// every held signal, or lets Detcore change the mask without an injection.
fn assert_sigchld_flood_leaves_timed_waits_their_deadline(backend: &str) {
    let mut signals = vec![libc::SIGCHLD; SIGCHLD_FLOOD];
    signals.push(libc::SIGUSR1);
    let cells: [(&[&str], &str); 2] = [
        (
            &["poll", "external", "chldflood"],
            "RESULT call=poll ret=0 errno=none handler=1",
        ),
        (
            &["futex", "external", "timed", "chldflood"],
            "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=1",
        ),
    ];
    for (args, expected) in cells {
        let run = run_cell_with_external_signals(backend, FutexMode::Polling, args, &signals);
        assert!(
            run.status.success()
                && run.result_line() == Some(expected)
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {args:?}: expected `{expected}`\n{}",
            run.describe()
        );
        let elapsed = run.elapsed_ms();
        assert!(
            elapsed.is_some_and(|ms| {
                (QUIET_TIMEOUT_MS..QUIET_TIMEOUT_MS + QUIET_OVERSHOOT_MS).contains(&ms)
            }),
            "{backend} {args:?}: the wait took {elapsed:?} ms, not its \
             {QUIET_TIMEOUT_MS} ms timeout\n{}",
            run.describe()
        );
    }
}

#[test]
fn ptrace_timed_futex_wait_and_poll_keep_their_deadline_after_a_sigchld_flood() {
    assert_sigchld_flood_leaves_timed_waits_their_deadline("ptrace");
}

/// Control for the test above: the same discarded SIGTSTP still ends, or
/// restarts, every other wait as Linux does. glibc `select` and the `select`
/// system call restart with their deadline kept (Detcore writes the time left
/// back for both), so they return their timeout result at 300 ms. `epoll_wait`
/// is not restarted: Linux returns EINTR when the signal arrives, although no
/// handler runs. (`sem_timedwait` moved to the test above in round 11.)
fn assert_discarded_default_stop_is_handled_as_on_linux(backend: &str) {
    for (call, expected) in [
        ("select", "RESULT call=select ret=0 errno=none handler=0"),
        (
            "rawselect",
            "RESULT call=rawselect ret=0 errno=none handler=0",
        ),
    ] {
        assert_quiet_cell(
            backend,
            FutexMode::Precise,
            &[call, "thread", "tstp"],
            expected,
        );
    }
    for sender in ["thread", "process"] {
        assert_woken_cell(
            backend,
            FutexMode::Precise,
            &["epoll", sender, "tstp"],
            "RESULT call=epoll ret=-1 errno=EINTR handler=0",
        );
    }
}

#[test]
fn ptrace_other_waits_take_a_discarded_default_stop_as_on_linux() {
    assert_discarded_default_stop_is_handled_as_on_linux("ptrace");
}

/// SIGSTOP and then SIGCONT, neither with a handler, interrupt `poll` and a
/// relative timed `FUTEX_WAIT` 100 ms into their 300 ms timeout (the guest's
/// `stopcont` mode). Linux restarts both through the restart block it saved
/// (`do_restart_poll`, `futex_wait_restart`), which keeps the original absolute
/// deadline, so they return their timeout result 300 ms after they began.
/// Detcore ends these waits with Linux's code, `ERESTART_RESTARTBLOCK`, and
/// resumes the `restart_syscall` the kernel then runs with the deadline it
/// kept. It used to end them with `ERESTARTNOHAND`, so the kernel ran the
/// original call again and its relative timeout started again: they returned
/// near 400 ms (https://github.com/rrnewton/hermit/issues/3358, item 1).
fn assert_stop_and_continue_keep_the_deadline(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        assert_quiet_cell(
            backend,
            mode,
            &["futex", "stopcont"],
            "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=0",
        );
    }
    assert_quiet_cell(
        backend,
        FutexMode::Precise,
        &["poll", "stopcont"],
        "RESULT call=poll ret=0 errno=none handler=0",
    );
}

#[test]
fn ptrace_timed_futex_wait_and_poll_keep_their_deadline_through_sigstop_and_sigcont() {
    assert_stop_and_continue_keep_the_deadline("ptrace");
}

/// A timed `FUTEX_WAIT_BITSET` keeps the absolute deadline it copied when the
/// wait began (the guest's `bitset` call in its `stopcont` mode). The guest's
/// child moves that deadline 200 ms later in shared memory and then sends
/// SIGSTOP and SIGCONT. Linux copied the deadline into the restart block, which
/// `futex_wait_restart` uses, so the move has no effect and the call returns
/// ETIMEDOUT 300 ms after it began. Detcore used to end this wait with
/// `ERESTARTNOHAND`, so the kernel ran the call again with its original
/// arguments, which read the moved deadline (round-10 finding Medium 4 on
/// https://github.com/rrnewton/hermit/pull/3361).
fn assert_a_timed_bitset_wait_keeps_its_copied_deadline(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        assert_quiet_cell(
            backend,
            mode,
            &["bitset", "stopcont"],
            "RESULT call=bitset ret=-1 errno=ETIMEDOUT handler=0",
        );
    }
}

#[test]
fn ptrace_a_timed_futex_wait_bitset_keeps_its_copied_deadline_through_sigstop_and_sigcont() {
    assert_a_timed_bitset_wait_keeps_its_copied_deadline("ptrace");
}

/// The wait that resumes after SIGCONT is still a wait a caught signal ends:
/// SIGUSR1, caught with flags 0, arrives 50 ms after SIGCONT (the guest's
/// `stopcontusr1` mode), and the call returns -1 with EINTR before its deadline,
/// as on Linux, where a handler turns the restart code into EINTR. The wait
/// cannot end before the SIGSTOP 100 ms in, and must end before its 300 ms
/// deadline.
fn assert_a_caught_signal_ends_the_wait_resumed_after_sigcont(backend: &str) {
    for (call, mode) in [
        ("futex", FutexMode::Precise),
        ("futex", FutexMode::Polling),
        ("poll", FutexMode::Precise),
    ] {
        let args = [call, "stopcontusr1"];
        let expected = format!("RESULT call={call} ret=-1 errno=EINTR handler=1");
        let run = run_cell(backend, mode, &args, false);
        assert!(
            run.status.success()
                && run.result_line() == Some(expected.as_str())
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {mode:?} {args:?}: expected `{expected}`\n{}",
            run.describe()
        );
        let elapsed = run.elapsed_ms();
        assert!(
            elapsed.is_some_and(|ms| (SIGNAL_DELAY_MS..QUIET_TIMEOUT_MS).contains(&ms)),
            "{backend} {mode:?} {args:?}: the wait took {elapsed:?} ms, not between the \
             SIGSTOP at {SIGNAL_DELAY_MS} ms and its {QUIET_TIMEOUT_MS} ms deadline\n{}",
            run.describe()
        );
        assert_verified(backend, mode, &args, &run);
    }
}

#[test]
fn ptrace_a_caught_signal_ends_a_timed_wait_resumed_after_sigcont() {
    assert_a_caught_signal_ends_the_wait_resumed_after_sigcont("ptrace");
}

/// A caught handler whose first syscall is `restart_syscall` resumes the wait
/// the signal interrupted, as on Linux (the guest's `restartfirst` mode). A
/// sibling thread interrupts a timed `FUTEX_WAIT` or `FUTEX_WAIT_BITSET`, made
/// through libc's `syscall()`, with SIGUSR1 100 ms after it began, and the
/// handler calls `syscall(SYS_restart_syscall)` through the same wrapper, so the
/// call stops at the address of the interrupted one. Linux resets the restart
/// block only at sigreturn (`restore_sigcontext`), so the handler's call runs
/// `futex_wait_restart` with the copied arguments and absolute deadline: it
/// returns ETIMEDOUT at the original deadline, and the interrupted call returns
/// EINTR after the handler, 300 ms after it began. Round-10 finding Medium 3 on
/// https://github.com/rrnewton/hermit/pull/3361 asked Detcore to discard its
/// record when a handler takes control; a native run of this guest shows the
/// Linux behavior asserted here instead.
fn assert_a_handlers_first_restart_syscall_resumes_the_interrupted_wait(backend: &str) {
    for call in ["futex", "bitset"] {
        let args = [call, "restartfirst"];
        let expected = format!("RESULT call={call} ret=-1 errno=EINTR handler=1");
        let run = run_cell(backend, FutexMode::Precise, &args, false);
        assert!(
            run.status.success()
                && run.result_line() == Some(expected.as_str())
                && run
                    .stdout
                    .lines()
                    .any(|line| line == "RESTART ret=-1 errno=ETIMEDOUT")
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {args:?}: expected `{expected}` and `RESTART ret=-1 errno=ETIMEDOUT`\n{}",
            run.describe()
        );
        let elapsed = run.elapsed_ms();
        assert!(
            elapsed.is_some_and(|ms| {
                (QUIET_TIMEOUT_MS..QUIET_TIMEOUT_MS + QUIET_OVERSHOOT_MS).contains(&ms)
            }),
            "{backend} {args:?}: the wait took {elapsed:?} ms, not its original \
             {QUIET_TIMEOUT_MS} ms deadline\n{}",
            run.describe()
        );
        assert_verified(backend, FutexMode::Precise, &args, &run);
    }
}

#[test]
fn ptrace_a_handlers_first_restart_syscall_resumes_the_interrupted_timed_futex_wait() {
    assert_a_handlers_first_restart_syscall_resumes_the_interrupted_wait("ptrace");
}

/// Positive control: `select` already observed an external signal before the
/// fix, on both backends.
#[test]
fn select_is_interrupted_by_an_external_signal() {
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["select", "external"],
        true,
        "RESULT call=select ret=-1 errno=EINTR handler=1",
    );
}

/// The guest options that catch SIGCHLD in a process that never had a child,
/// that reaped one, and that has a live one.
const EXTERNAL_SIGCHLD_OPTIONS: [&str; 3] = ["extchld", "extchldreaped", "extchldlive"];

/// A caught SIGCHLD sent with kill(2) from outside Hermit ends glibc's `select`,
/// which is `pselect6` with no mask, and the `select` system call with EINTR,
/// as on Linux, whether or not the process has had a child. Before select and
/// pselect6 stopped asking the scheduler whether a pending SIGCHLD may end the
/// wait, the scheduler, which only makes the SIGCHLD it can order eligible,
/// held this one in a process that had had a child, and the wait never ended
/// (https://github.com/rrnewton/hermit/issues/3146).
fn assert_external_sigchld_ends_selects(backend: &str) {
    for option in EXTERNAL_SIGCHLD_OPTIONS {
        for call in ["select", "rawselect"] {
            let args = [call, "external", option];
            let run = run_cell_with_external_signals(
                backend,
                FutexMode::Precise,
                &args,
                &[libc::SIGCHLD],
            );
            let expected = format!("RESULT call={call} ret=-1 errno=EINTR handler=1");
            assert!(
                run.status.success() && run.result_line() == Some(expected.as_str()),
                "{backend} {args:?}: expected `{expected}`\n{}",
                run.describe()
            );
            assert!(
                run.stdout.lines().any(|line| line == "DONE"),
                "{backend} {args:?}: guest did not finish\n{}",
                run.describe()
            );
        }
    }
}

#[test]
fn ptrace_selects_are_ended_by_an_external_sigchld_with_or_without_a_child() {
    assert_external_sigchld_ends_selects("ptrace");
}

/// Positive control: `wait4` and `waitid` on a live child already returned
/// EINTR for a signal from that child before the fix.
#[test]
fn child_waits_are_interrupted_by_a_live_sibling_process_signal() {
    for call in ["wait4", "waitid"] {
        assert_cell(
            "ptrace",
            FutexMode::Precise,
            &[call, "process"],
            false,
            &format!("RESULT call={call} ret=-1 errno=EINTR handler=1"),
        );
    }
}

/// A signal whose disposition a sibling changes to caught while the waiter is
/// parked ends the wait with EINTR near the send, timed or not, as Linux does:
/// SIGUSR1 turned from SIG_IGN to a handler. Before
/// https://github.com/rrnewton/hermit/pull/3361 stopped filtering on the
/// disposition read when the wait began, the precise wait ran to its timeout
/// and the untimed one never ended. The SIGCHLD half of this cell (`chldlate`)
/// moved to `assert_caught_sigchld_is_held_by_futex_wait`: a SIGCHLD no longer
/// ends a gated wait.
fn assert_caught_after_parking_ends_futex_wait(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for timed in [None, Some("timed")] {
            let mut args = vec!["futex", "thread", "ign2caught"];
            args.extend(timed);
            assert_woken_cell(backend, mode, &args, EINTR_FUTEX);
        }
    }
}

#[test]
fn ptrace_futex_wait_is_ended_by_a_signal_caught_after_it_parked() {
    assert_caught_after_parking_ends_futex_wait("ptrace");
}

/// A SIGCHLD whose disposition a sibling changes to caught while the waiter is
/// parked, from a child that then dies by `exit_group` (`chldlate`), by SIGKILL
/// (`chldkill`), or by its only thread calling `exit` (`chldthrexit`).
///
/// In both futex modes, for every death the SIGCHLD ends the wait with EINTR
/// near the child's death, timed or not, as on Linux
/// (https://github.com/rrnewton/hermit/issues/4005): for a child that calls
/// `exit_group`; one that a sibling SIGKILLs (the kill commits its CLD_KILLED
/// notification, https://github.com/rrnewton/hermit/issues/3994); and one
/// whose only thread calls `exit`, which ends the process as `exit_group`
/// does and has registered the timer since
/// https://github.com/rrnewton/hermit/issues/3895. In precise mode the
/// scheduler commits the SIGCHLD to the parked waiter through its child-exit
/// timer. Round 9 of https://github.com/rrnewton/hermit/pull/3361 had made it
/// hold the SIGCHLD.
///
/// Linux: the sibling blocks SIGCHLD, so `complete_signal`
/// (kernel/signal.c:963 at v6.17) passes over the forking sibling, which does
/// not want the signal (`wants_signal`, 946), and wakes the waiter, the only
/// thread that does. A timed `futex_wait` that a signal interrupts returns
/// -ERESTART_RESTARTBLOCK (kernel/futex/waitwake.c:724-732), and with a
/// handler `handle_signal` makes that EINTR (arch/x86/kernel/signal.c:267-269),
/// so the wait is not restarted. Natively all six cells print EINTR at
/// 100-101 ms, 10 of 10 runs each (2026-11-10; 2026-10-13 for the precise
/// cells).
///
/// Until https://github.com/rrnewton/hermit/pull/5259, polling mode held the
/// SIGCHLD until the call returned (the guest's `held` option): a timed wait
/// returned ETIMEDOUT at its 300 ms deadline, and an untimed one was ended by
/// the sibling's FUTEX_WAKE, which polling mode reports as EAGAIN. With that
/// change it ends with EINTR as precise mode does. The polling test keeps its
/// name, which the PMU nodes' case filters in
/// ci/manifest-plan/src/validation_dag_static.rs select it by. Each futex mode
/// is its own test, to stay inside the per-test wall and CPU bounds.
fn assert_caught_sigchld_after_parking(backend: &str, mode: FutexMode) {
    for flip in ["chldlate", "chldkill", "chldthrexit"] {
        for timed in [None, Some("timed")] {
            let mut args = vec!["futex", "thread", flip, "held"];
            args.extend(timed);
            assert_woken_cell(backend, mode, &args, EINTR_FUTEX);
        }
    }
}

#[test]
fn ptrace_precise_futex_wait_is_ended_by_a_sigchld_caught_after_it_parked() {
    assert_caught_sigchld_after_parking("ptrace", FutexMode::Precise);
}

#[test]
fn ptrace_polling_futex_wait_holds_a_sigchld_caught_after_it_parked_until_it_returns() {
    assert_caught_sigchld_after_parking("ptrace", FutexMode::Polling);
}

/// A signal whose disposition a sibling changes to ignored while the waiter is
/// parked does not end the wait: a timed wait returns ETIMEDOUT at its original
/// 300 ms deadline, not after a restart with a fresh timeout, and an untimed
/// wait is ended only by the sibling's FUTEX_WAKE 200 ms after the signal.
/// Precise mode reports that wake as 0; polling mode runs its next probe after
/// the sibling set the word and reports EAGAIN, as in
/// `untimed_futex_wait_restarts_under_sa_restart`.
fn assert_ignored_after_parking_leaves_futex_wait(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for flip in ["caught2ign", "chldign"] {
            assert_quiet_cell(
                backend,
                mode,
                &["futex", "thread", flip, "timed"],
                "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=0",
            );
            let untimed = match mode {
                FutexMode::Precise => "RESULT call=futex ret=0 errno=none handler=0",
                FutexMode::Polling => "RESULT call=futex ret=-1 errno=EAGAIN handler=0",
            };
            assert_quiet_cell(backend, mode, &["futex", "thread", flip], untimed);
        }
    }
}

#[test]
fn ptrace_futex_wait_is_not_ended_by_a_signal_ignored_after_it_parked() {
    assert_ignored_after_parking_leaves_futex_wait("ptrace");
}

/// A caught SIGCHLD from a child that exits during the wait ends a futex wait
/// with EINTR near the exit, as on Linux: the scheduler commits it through the
/// child-exit timer, and only that committed wake decides
/// (https://github.com/rrnewton/hermit/issues/4005). The kernel posts its own
/// SIGCHLD for the exit at a host-timed moment, which must not decide the
/// result, so each cell is strict-verified `SIGCHLD_TRIALS` times. Round 9 of
/// https://github.com/rrnewton/hermit/pull/3361 had made it hold the SIGCHLD to
/// the 300 ms deadline (the guest's `held` option). Each futex mode is its own
/// test, to stay inside the per-test wall and CPU bounds.
fn assert_child_exit_sigchld_ends_futex_wait(backend: &str, mode: FutexMode) {
    for _ in 0..SIGCHLD_TRIALS {
        assert_woken_cell(backend, mode, &["futex", "exit", "held"], EINTR_FUTEX);
    }
}

#[test]
fn ptrace_precise_futex_wait_is_ended_by_the_sigchld_of_an_exiting_child() {
    assert_child_exit_sigchld_ends_futex_wait("ptrace", FutexMode::Precise);
}

#[test]
fn ptrace_polling_futex_wait_is_ended_by_the_sigchld_of_an_exiting_child() {
    assert_child_exit_sigchld_ends_futex_wait("ptrace", FutexMode::Polling);
}

/// The same child-exit SIGCHLD ends `poll` and `epoll_wait` with EINTR near
/// the exit, as on Linux, each strict-verified `SIGCHLD_TRIALS` times
/// (https://github.com/rrnewton/hermit/issues/4005). Round 9 of
/// https://github.com/rrnewton/hermit/pull/3361 had made each run to its
/// 300 ms timeout.
fn assert_child_exit_sigchld_ends_readiness_waits(backend: &str) {
    for _ in 0..SIGCHLD_TRIALS {
        for call in ["poll", "epoll"] {
            assert_woken_cell(
                backend,
                FutexMode::Precise,
                &[call, "exit", "held"],
                &format!("RESULT call={call} ret=-1 errno=EINTR handler=1"),
            );
        }
    }
}

/// `rt_sigtimedwait` for a blocked SIGUSR1 with a 1 s timeout, while a child
/// exits after 100 ms, under `run --strict --verify --verify-strict`
/// (tests/c/record_replay_sigtimedwait_child_exit.c). Linux ends the wait with
/// EINTR when the guest catches SIGCHLD, and lets it time out with EAGAIN when
/// SIGCHLD is blocked or left at its default. Hermit returned EAGAIN in the
/// caught case too (https://github.com/rrnewton/hermit/issues/4005).
#[test]
fn ptrace_rt_sigtimedwait_is_ended_by_the_sigchld_of_an_exiting_child() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("sigtimedwait_child_exit.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/record_replay_sigtimedwait_child_exit.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for (mode, errno) in [
        ("caught", libc::EINTR),
        ("blocked", libc::EAGAIN),
        ("default", libc::EAGAIN),
    ] {
        let trial = tempfile::Builder::new()
            .prefix("trial-")
            .tempdir_in(&root)
            .expect("failed to create trial directory");
        let report = trial.path().join("verify.json");
        let output = hermit_binary::hermit_output(
            "hermit run",
            Command::new("timeout")
                .args(["--kill-after=5s", "120s"])
                .arg(hermit_binary::hermit_binary())
                .env_remove("LD_LIBRARY_PATH")
                .arg("--log=info")
                .args(cell_run_args("ptrace"))
                .args(["--verify", "--verify-strict", "--verify-json"])
                .arg(&report)
                .arg("--")
                .arg(&witness)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = format!("mode={mode} result=-1 errno={errno} ");
        assert!(
            output.status.success() && stdout.contains(&expected),
            "{mode}: expected `{expected}`, as Linux returns, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let verdict: serde_json::Value = serde_json::from_slice(
            &fs::read(&report).expect("strict verification wrote no verdict"),
        )
        .expect("strict verification verdict is valid JSON");
        if let Some(gap) = strict_verification_gap(&verdict) {
            panic!("{mode}: strict verification is not determinism evidence: {gap}");
        }
    }
    let _ = fs::remove_file(&witness);
}

/// A `pause` or a 10 s `nanosleep` of the thread that forked a child, beside a
/// sibling spinning without system calls until a SIGCHLD handler has run
/// (tests/c/sleep_sigchld_taker.c), under `run --strict --verify
/// --verify-strict`. Linux gives the child's SIGCHLD to the sleeping forker:
/// the sleep ends with EINTR and the handler runs on it. Hermit woke the sleep
/// but resumed the sibling first, which took the process-directed copy: the
/// `pause` never returned and the `nanosleep` ran its full 10 s and returned 0,
/// at the default schedule and under `--chaos --sched-seed=2`
/// (https://github.com/rrnewton/hermit/issues/4333).
#[test]
fn ptrace_a_sleep_takes_the_sigchld_of_a_child_that_exits_beside_a_running_sibling() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("sleep_sigchld_taker.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/sleep_sigchld_taker.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    // The sibling spins without system calls, so each run takes many precise
    // PMU stops, and a late PMU interrupt makes Hermit refuse it (exit 122):
    // a property of the host's interrupt latency, not of the guest. Such a
    // typed skid-overshoot refusal, and nothing else, is run again, as the
    // other PMU-node cases do (https://github.com/rrnewton/hermit/issues/1845);
    // any other outcome is checked in full. Measured at load averages of
    // 332-340 on 316 CPUs: 11 of 91 attempts refused, about 1 in 8, and two
    // cells refused twice in a row. Five attempts (hermit_binary::SKID_ATTEMPTS)
    // bring the host's share of failures to about 1 in 10,000; three would
    // leave about 0.7% of runs of its four cells failing on the host alone.
    // The validate of hermit 3aae303a failed on one.
    for mode in ["pause", "nanosleep"] {
        for schedule in [&[][..], &["--chaos", "--sched-seed=2"][..]] {
            let name = format!("{mode} {schedule:?}");
            let (output, (_trial, report)) = hermit_binary::hermit_output_with(&name, || {
                let trial = tempfile::Builder::new()
                    .prefix("trial-")
                    .tempdir_in(&root)
                    .expect("failed to create trial directory");
                let report = trial.path().join("verify.json");
                let mut command = Command::new("timeout");
                command
                    .args(["--kill-after=5s", "120s"])
                    .arg(hermit_binary::hermit_binary())
                    .env_remove("LD_LIBRARY_PATH")
                    .arg("--log=info")
                    .args(cell_run_args("ptrace"))
                    .args(schedule)
                    .args(["--verify", "--verify-strict", "--verify-json"])
                    .arg(&report)
                    .arg("--")
                    .arg(&witness)
                    .arg(mode)
                    .stdin(Stdio::null());
                let output = command.output().expect("failed to run hermit");
                hermit_binary::abort_on_host_fact_v3_refusal(
                    &format!("{mode} {schedule:?}"),
                    &command,
                    &output,
                );
                (output, (trial, report))
            });
            let stdout = String::from_utf8_lossy(&output.stdout);
            let expected = format!(
                "mode={mode} result=-1 errno={} handler_main=1 handler_sibling=0",
                libc::EINTR
            );
            assert!(
                output.status.success() && stdout.contains(&expected),
                "{mode} {schedule:?}: expected `{expected}`, as Linux gives, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            let verdict: serde_json::Value = serde_json::from_slice(
                &fs::read(&report).expect("strict verification wrote no verdict"),
            )
            .expect("strict verification verdict is valid JSON");
            if let Some(gap) = strict_verification_gap(&verdict) {
                panic!(
                    "{mode} {schedule:?}: strict verification is not determinism evidence: {gap}"
                );
            }
        }
    }
    let _ = fs::remove_file(&witness);
}

/// The parent catches SIGCHLD and waits in `rt_sigtimedwait` for a blocked
/// SIGUSR1, which its child sends before it calls `exit_group`
/// (tests/c/sigtimedwait_queued_signal_before_child_exit.c). Linux returns the
/// queued SIGUSR1, with the child's siginfo, before it considers EINTR for the
/// child's SIGCHLD. Hermit returned EINTR once the committed SIGCHLD ended the
/// wait before the turn's probe, leaving SIGUSR1 queued (Codex review of
/// https://github.com/rrnewton/hermit/pull/4039).
#[test]
fn ptrace_rt_sigtimedwait_takes_a_queued_signal_before_the_sigchld_of_an_exiting_child() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("sigtimedwait_queued.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(repository.join("tests/c/sigtimedwait_queued_signal_before_child_exit.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let trial = tempfile::Builder::new()
        .prefix("trial-")
        .tempdir_in(&root)
        .expect("failed to create trial directory");
    let report = trial.path().join("verify.json");
    let output = hermit_binary::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after=5s", "120s"])
            .arg(hermit_binary::hermit_binary())
            .env_remove("LD_LIBRARY_PATH")
            .arg("--log=info")
            .args(cell_run_args("ptrace"))
            .args(["--verify", "--verify-strict", "--verify-json"])
            .arg(&report)
            .arg("--")
            .arg(&witness)
            .stdin(Stdio::null()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("wait_result={} wait_errno=0 ", libc::SIGUSR1);
    assert!(
        output.status.success() && stdout.contains(&expected),
        "expected `{expected}`, as Linux returns, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(&report).expect("strict verification wrote no verdict"))
            .expect("strict verification verdict is valid JSON");
    if let Some(gap) = strict_verification_gap(&verdict) {
        panic!("strict verification is not determinism evidence: {gap}");
    }
    let _ = fs::remove_file(&witness);
}

/// A pselect6 with nfds=65 sleeps outside the scheduler, and a sibling
/// rewrites its mask buffer before the call reaches the kernel
/// (tests/c/pselect_large_mutating_mask.c). The call must sleep under the mask
/// it was entered with and return 1 when the sibling writes the pipe after its
/// 20 ms sleep, as natively. The scheduler waited for a mask the kernel never
/// installed, withheld the sibling's timer, and the call returned 0 at its 2 s
/// timeout (Codex review of https://github.com/rrnewton/hermit/pull/4053).
#[test]
fn ptrace_large_pselect6_sleeps_under_its_entry_mask_while_a_sibling_rewrites_it() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!(
        "pselect_large_mutating_mask.{}",
        std::process::id()
    ));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/pselect_large_mutating_mask.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for mode in ["stable", "mutable"] {
        let trial = tempfile::Builder::new()
            .prefix("trial-")
            .tempdir_in(&root)
            .expect("failed to create trial directory");
        let report = trial.path().join("verify.json");
        let output = hermit_binary::hermit_output(
            "hermit run",
            Command::new("timeout")
                .args(["--kill-after=5s", "120s"])
                .arg(hermit_binary::hermit_binary())
                .env_remove("LD_LIBRARY_PATH")
                .arg("--log=info")
                .args(cell_run_args("ptrace"))
                .args(["--verify", "--verify-strict", "--verify-json"])
                .arg(&report)
                .arg("--")
                .arg(&witness)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = format!("mode={mode} result=1 errno=0 ready=1 writer_ok=1 oracle=1");
        assert!(
            output.status.success() && stdout.contains(&expected),
            "{mode}: expected `{expected}`, as natively, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let verdict: serde_json::Value = serde_json::from_slice(
            &fs::read(&report).expect("strict verification wrote no verdict"),
        )
        .expect("strict verification verdict is valid JSON");
        if let Some(gap) = strict_verification_gap(&verdict) {
            panic!("{mode}: strict verification is not determinism evidence: {gap}");
        }
    }
    let _ = fs::remove_file(&witness);
}

/// A pselect6 with more than 64 descriptors and a temporary mask is valid on a
/// stack with no writable memory below its red zone, and Hermit stages its
/// private copy of the mask (`stage_private_cells`) somewhere else there.
/// tests/c/pselect_tight_stack.c makes a ready call, a call ended by a SIGALRM
/// that only the temporary mask unblocks, a call the kernel restarts for an
/// ignored SIGCONT (re-reading its mask), a ready call again, and a ready call
/// whose fd set and timeout sit in the red zone, and (at the adjacent and ample
/// depths) one whose fd set fills it, on a stack
/// 144, 160 and 1024 bytes into its page, then two batches of four threads
/// make the ready call on stacks of their own, and the bytes mapped must not
/// change; a pattern in the red zone below each call's stack must survive it.
/// It must print what Linux prints. Staging the copy on the stack
/// returned EFAULT in the tight mode; unmapping a transient page after the
/// call restarted the signal-ended call forever; a per-thread page left a
/// mapping behind for every thread that used it; staging at the top of the
/// red zone corrupted an fd set the guest kept there (Codex re-checks of
/// https://github.com/rrnewton/hermit/pull/4053). A call whose fd set fills
/// the red zone leaves no room for the copy and is refused by name.
#[test]
fn ptrace_large_pselect6_on_a_stack_with_no_scratch_behaves_as_natively() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("pselect_tight_stack.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/pselect_tight_stack.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for mode in ["tight", "adjacent", "ample"] {
        let trial = tempfile::Builder::new()
            .prefix("trial-")
            .tempdir_in(&root)
            .expect("failed to create trial directory");
        let report = trial.path().join("verify.json");
        let output = hermit_binary::hermit_output(
            "hermit run",
            Command::new("timeout")
                .args(["--kill-after=5s", "120s"])
                .arg(hermit_binary::hermit_binary())
                .env_remove("LD_LIBRARY_PATH")
                .arg("--log=info")
                .args(cell_run_args("ptrace"))
                .args(["--verify", "--verify-strict", "--verify-json"])
                .arg(&report)
                .arg("--")
                .arg(&witness)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        // The crowded call leaves no red-zone window on the tight stack, so
        // only adjacent and ample make it here; mode crowded covers tight.
        let crowded = if mode == "tight" { "none" } else { "1" };
        let expected = format!(
            "mode={mode} ready=1 signal=-4 alarms=1 restart=0 again=1 aliased=1 crowded={crowded} maps=1 threads=1 red_zone=1 oracle=1"
        );
        assert!(
            output.status.success() && stdout.contains(&expected),
            "{mode}: expected `{expected}`, as natively, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let verdict: serde_json::Value = serde_json::from_slice(
            &fs::read(&report).expect("strict verification wrote no verdict"),
        )
        .expect("strict verification verdict is valid JSON");
        if let Some(gap) = strict_verification_gap(&verdict) {
            panic!("{mode}: strict verification is not determinism evidence: {gap}");
        }
    }
    // Mode crowded: nfds 1024 and an fd set filling the red zone leave no room
    // for the private copy. A fail-closed run refuses the call by name, never
    // forwarding a mask the scheduler did not record (Codex re-check #4); a
    // run that allows unsupported operations gets Linux's answer.
    let refused = hermit_binary::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after=5s", "120s"])
            .arg(hermit_binary::hermit_binary())
            .env_remove("LD_LIBRARY_PATH")
            .args(cell_run_args("ptrace"))
            .arg("--")
            .arg(&witness)
            .arg("crowded")
            .stdin(Stdio::null()),
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused.status.code() == Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            && refused_stderr
                .contains("unsupported: pselect6 with a temporary signal mask, on a stack")
            && !String::from_utf8_lossy(&refused.stdout).contains("mode=crowded"),
        "crowded: expected the named policy refusal; got {}\nstdout:\n{}\nstderr:\n{refused_stderr}",
        refused.status,
        String::from_utf8_lossy(&refused.stdout)
    );
    let allowed = hermit_binary::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after=5s", "120s"])
            .arg(hermit_binary::hermit_binary())
            .env_remove("LD_LIBRARY_PATH")
            .args(["--backend", "ptrace", "run", "--allow-unsupported-syscalls"])
            .args(["--base-env=minimal", "--"])
            .arg(&witness)
            .arg("crowded")
            .stdin(Stdio::null()),
    );
    let allowed_stdout = String::from_utf8_lossy(&allowed.stdout);
    assert!(
        allowed.status.success() && allowed_stdout.contains("mode=crowded crowded=1 oracle=1"),
        "crowded with --allow-unsupported-syscalls: expected Linux's answer; got {}\nstdout:\n{allowed_stdout}\nstderr:\n{}",
        allowed.status,
        String::from_utf8_lossy(&allowed.stderr)
    );
    let _ = fs::remove_file(&witness);
}

/// Under `hermit record`, a pselect6 with a temporary mask that may wait runs
/// on a private copy of the mask (https://github.com/rrnewton/hermit/issues/4095).
/// Mode crowded's call, on a stack with no scratch below its red zone and a
/// fd set filling the red zone, leaves no room for the copy, so a fail-closed
/// recording refuses it by name rather than handing the kernel the guest's
/// wrapper (Claude review of https://github.com/rrnewton/hermit/pull/4166).
#[test]
fn ptrace_record_refuses_a_crowded_pselect6_on_a_tight_stack_by_name() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("pselect_tight_stack_record.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/pselect_tight_stack.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let data = tempfile::Builder::new()
        .prefix("record-")
        .tempdir_in(&root)
        .expect("failed to create recording directory");
    let refused = hermit_binary::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after=5s", "120s"])
            .arg(hermit_binary::hermit_binary())
            .env_remove("LD_LIBRARY_PATH")
            .args(["--backend", "ptrace", "record", "start", "--strict"])
            .arg(format!("--data-dir={}", data.path().display()))
            .arg("--")
            .arg(&witness)
            .arg("crowded")
            .stdin(Stdio::null()),
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused.status.code() == Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            && refused_stderr
                .contains("unsupported: pselect6 with a temporary signal mask, on a stack")
            && !String::from_utf8_lossy(&refused.stdout).contains("mode=crowded"),
        "record crowded: expected the named policy refusal; got {}\nstdout:\n{}\nstderr:\n{refused_stderr}",
        refused.status,
        String::from_utf8_lossy(&refused.stdout)
    );
    let _ = fs::remove_file(&witness);
}

/// A ppoll on a stack with no writable memory below its red zone is valid,
/// and Hermit stages its private zero timeout and mask copy in the red zone,
/// clear of the pollfd array and, for a call the kernel waits in, the timeout
/// (`stage_private_cells`). Each mode of tests/c/record_replay_select.c below
/// must print what Linux prints, under strict verification, with the pattern
/// it keeps in the red zone intact. These calls returned EFAULT before
/// (https://github.com/rrnewton/hermit/issues/4113). At 8 bytes no 24-byte
/// window is writable, and a fail-closed run refuses the call by name.
#[test]
fn ptrace_ppoll_on_a_stack_with_no_scratch_behaves_as_natively() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository");
    let root = build_root();
    fs::create_dir_all(&root).expect("failed to create guest build directory");
    let witness = root.join(format!("ppoll_tight_stack.{}", std::process::id()));
    let compiled = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread"])
        .arg(repository.join("tests/c/record_replay_select.c"))
        .arg("-o")
        .arg(&witness)
        .stdin(Stdio::null())
        .output()
        .expect("failed to start the witness's compiler");
    assert!(
        compiled.status.success(),
        "failed to compile the witness: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for (mode, expected) in [
        (
            "ppoll-mask-zero-raise-tight24",
            "result=-0000000004 handled=1 revents=00",
        ),
        (
            "ppoll-mask-raise-tight24",
            "result=-0000000004 handled=1 revents=00",
        ),
        (
            "ppoll-mask-raise-tight128",
            "result=-0000000004 handled=1 revents=00",
        ),
        (
            "ppoll-zero-tight16",
            "result=00000000000 handled=0 revents=00",
        ),
        (
            "ppoll-mask-redzone-pollfd",
            "result=00000000001 handled=0 revents=01",
        ),
    ] {
        let trial = tempfile::Builder::new()
            .prefix("trial-")
            .tempdir_in(&root)
            .expect("failed to create trial directory");
        let report = trial.path().join("verify.json");
        let output = hermit_binary::hermit_output(
            "hermit run",
            Command::new("timeout")
                .args(["--kill-after=5s", "120s"])
                .arg(hermit_binary::hermit_binary())
                .env_remove("LD_LIBRARY_PATH")
                .arg("--log=info")
                .args(cell_run_args("ptrace"))
                .args(["--verify", "--verify-strict", "--verify-json"])
                .arg(&report)
                .arg("--")
                .arg(&witness)
                .arg(mode)
                .stdin(Stdio::null()),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = format!("{expected} red_zone_changed=000");
        assert!(
            output.status.success() && stdout.contains(&expected),
            "{mode}: expected `{expected}`, as natively, with exit 0; got {}\nstdout:\n{stdout}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let verdict: serde_json::Value = serde_json::from_slice(
            &fs::read(&report).expect("strict verification wrote no verdict"),
        )
        .expect("strict verification verdict is valid JSON");
        if let Some(gap) = strict_verification_gap(&verdict) {
            panic!("{mode}: strict verification is not determinism evidence: {gap}");
        }
    }
    let refused = hermit_binary::hermit_output(
        "hermit run",
        Command::new("timeout")
            .args(["--kill-after=5s", "120s"])
            .arg(hermit_binary::hermit_binary())
            .env_remove("LD_LIBRARY_PATH")
            .args(cell_run_args("ptrace"))
            .arg("--")
            .arg(&witness)
            .arg("ppoll-mask-raise-tight8")
            .stdin(Stdio::null()),
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused.status.code() == Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            && refused_stderr
                .contains("unsupported: ppoll on a stack with no room below its red zone")
            && !String::from_utf8_lossy(&refused.stdout).contains("ppoll-mask-raise-tight8"),
        "ppoll-mask-raise-tight8: expected the named policy refusal; got {}\nstdout:\n{}\nstderr:\n{refused_stderr}",
        refused.status,
        String::from_utf8_lossy(&refused.stdout)
    );
    let _ = fs::remove_file(&witness);
}

#[test]
fn ptrace_poll_and_epoll_are_ended_by_the_sigchld_of_an_exiting_child() {
    assert_child_exit_sigchld_ends_readiness_waits("ptrace");
}

/// The same child-exit SIGCHLD ends both `select`s with EINTR near the exit,
/// as on Linux, each strict-verified `SIGCHLD_TRIALS` times: select and
/// pselect6 are not gated.
fn assert_child_exit_ends_selects(backend: &str) {
    for _ in 0..SIGCHLD_TRIALS {
        for call in ["select", "rawselect"] {
            assert_woken_cell(
                backend,
                FutexMode::Precise,
                &[call, "exit"],
                &format!("RESULT call={call} ret=-1 errno=EINTR handler=1"),
            );
        }
    }
}

#[test]
fn ptrace_selects_are_ended_by_a_caught_sigchld_from_an_exiting_child() {
    assert_child_exit_ends_selects("ptrace");
}

/// A child's SIGCHLD goes to the thread that forked it when that thread does
/// not block it and is running (Linux's `complete_signal`). Here a sibling forks
/// a child that dies at once and stays runnable until the handler has run, so
/// the main thread's futex wait is not interrupted. A timed wait returns
/// ETIMEDOUT at its original 300 ms deadline; an untimed one is ended by the
/// sibling's FUTEX_WAKE 100 ms after the handler ran, which precise mode reports
/// as 0 and polling mode as EAGAIN, as in
/// `untimed_futex_wait_restarts_under_sa_restart`. The child dies by
/// `exit_group`, by SIGKILL, and by its only thread calling `exit`. Each wait
/// runs from a cold and from a warm call site (the guest's `warm` option, which
/// matters to a backend that patches a call site at its first execution).
/// Timed and untimed waits are separate tests so that each test stays within
/// two thirds of the per-test CPU budget.
///
/// Before https://github.com/rrnewton/hermit/pull/3361 was fixed Hermit also
/// woke the main thread for the sibling's SIGCHLD in precise mode. The kernel
/// then restarted a timed wait with a fresh timeout, ending it near 400 ms, and
/// at LiteInst's patched site the kernel-internal errno 512 or 514 reached the
/// guest. Polling mode already left the wait alone; its cells guard that. The
/// ptrace precise untimed cell also passes without the fix, because there the
/// kernel restarts an untimed `FUTEX_WAIT` transparently.
fn assert_runnable_sibling_takes_the_sigchld(backend: &str, mode: FutexMode, timed: bool) {
    let (expected, elapsed) = match (timed, mode) {
        (true, _) => (
            "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=1",
            QUIET_TIMEOUT_MS..QUIET_TIMEOUT_MS + QUIET_OVERSHOOT_MS,
        ),
        (false, FutexMode::Precise) => (
            "RESULT call=futex ret=0 errno=none handler=1",
            STEAL_WAKE_MS..STEAL_WAKE_MS + QUIET_OVERSHOOT_MS,
        ),
        (false, FutexMode::Polling) => (
            "RESULT call=futex ret=-1 errno=EAGAIN handler=1",
            STEAL_WAKE_MS..STEAL_WAKE_MS + QUIET_OVERSHOOT_MS,
        ),
    };
    for death in ["stealgrp", "stealkill", "stealthrexit"] {
        for warm in [false, true] {
            let mut args = vec!["futex", "thread"];
            if timed {
                args.push("timed");
            }
            if warm {
                args.push("warm");
            }
            args.push(death);
            assert_role_cell(
                backend,
                mode,
                &args,
                expected,
                HANDLED_BY_SIBLING,
                elapsed.clone(),
            );
        }
    }
}

#[test]
fn ptrace_precise_timed_futex_wait_keeps_its_deadline_when_a_runnable_sibling_takes_the_sigchld() {
    assert_runnable_sibling_takes_the_sigchld("ptrace", FutexMode::Precise, true);
}

#[test]
fn ptrace_precise_untimed_futex_wait_keeps_waiting_when_a_runnable_sibling_takes_the_sigchld() {
    assert_runnable_sibling_takes_the_sigchld("ptrace", FutexMode::Precise, false);
}

#[test]
fn ptrace_polling_timed_futex_wait_keeps_its_deadline_when_a_runnable_sibling_takes_the_sigchld() {
    assert_runnable_sibling_takes_the_sigchld("ptrace", FutexMode::Polling, true);
}

#[test]
fn ptrace_polling_untimed_futex_wait_keeps_waiting_when_a_runnable_sibling_takes_the_sigchld() {
    assert_runnable_sibling_takes_the_sigchld("ptrace", FutexMode::Polling, false);
}

/// As above, but the sibling that forks the child, which dies 100 ms later,
/// then parks in a 300 ms FUTEX_WAIT of its own. For a child that calls
/// `exit_group` (`forkgrp`), that the main thread SIGKILLs (`forkkill`; the
/// kill commits its CLD_KILLED notification,
/// https://github.com/rrnewton/hermit/issues/3994), or whose only thread
/// calls `exit` (`forkthrexit`; that ends the process as `exit_group` does,
/// https://github.com/rrnewton/hermit/issues/3895), the scheduler commits the
/// SIGCHLD to the sibling through its child-exit timer, which ends the
/// sibling's wait with EINTR near 100 ms, as on Linux
/// (https://github.com/rrnewton/hermit/issues/4005; natively `SIBLING
/// ret=-1 errno=EINTR ms=100` for all three, measured 2026-10-13). The main
/// thread's timed wait runs to ETIMEDOUT at its 300 ms deadline in every
/// case. Round 9 of https://github.com/rrnewton/hermit/pull/3361 had made
/// every sibling wait hold the SIGCHLD.
fn assert_parked_forker_takes_the_sigchld(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for death in ["forkgrp", "forkkill", "forkthrexit"] {
            let args = ["futex", "thread", "timed", death];
            let run = assert_role_cell(
                backend,
                mode,
                &args,
                "RESULT call=futex ret=-1 errno=ETIMEDOUT handler=1",
                HANDLED_BY_SIBLING,
                QUIET_TIMEOUT_MS..QUIET_TIMEOUT_MS + QUIET_OVERSHOOT_MS,
            );
            let ms = run.sibling_ms();
            let prefix = "SIBLING ret=-1 errno=EINTR ms=";
            let window = SIGNAL_DELAY_MS..SIGNAL_DELAY_MS + WAKE_SLACK_MS;
            assert!(
                run.line("SIBLING ")
                    .is_some_and(|line| line.starts_with(prefix))
                    && ms.is_some_and(|ms| window.contains(&ms)),
                "{backend} {mode:?} {args:?}: expected the sibling's wait to end as \
                 `{prefix}` within {window:?} ms, not after {ms:?} ms\n{}",
                run.describe()
            );
        }
    }
}

#[test]
fn ptrace_futex_wait_of_the_thread_that_forked_the_child_takes_its_sigchld() {
    assert_parked_forker_takes_the_sigchld("ptrace");
}

/// The thread that forked the child takes its SIGCHLD while it waits, as
/// Linux offers the signal to that thread first, although a sibling that does
/// not block SIGCHLD is running. Here the main thread forks a child that dies
/// after 100 ms and waits, while that sibling spins in user code, with no
/// system calls, until a handler has run. The handler runs once, on the main
/// thread, and its wait ends with EINTR, timed (a 10 s timeout) or untimed,
/// for every death: `exit_group`, a self-SIGKILL, or the raw `exit` of the
/// child's only thread. Natively all six cells give exactly this, at 100 ms
/// (measured 2026-10-13). Precise mode only; see the module documentation for
/// polling mode.
///
/// The wait ends within `SPIN_WAKE_BOUND_MS`, at 454-455 ms for all six cells
/// (measured 2026-10-14), later than natively: the spinning sibling runs in
/// timeslices of virtual time, and the child's wake and its exit each wait
/// for one to end. The child dies at least `EXIT_WAKE_FLOOR_MS` into the
/// wait, and the timed cell ending this early shows the SIGCHLD ended it, not
/// its deadline.
///
/// Before https://github.com/rrnewton/hermit/issues/4304, the scheduler
/// chose the main thread, but deferred its woken turn behind the runnable
/// sibling; the sibling resumed first, and the kernel, which skips a
/// ptrace-stopped thread, gave it the signal. The handler ran on the sibling,
/// an untimed wait returned EAGAIN after the sibling's wake, and a timed one
/// ran to its deadline. Until round 9 of
/// https://github.com/rrnewton/hermit/pull/3361 both cells asserted this
/// EINTR and the main thread's handler.
///
/// The kernel also posts its own SIGCHLD for the exit at a host-timed moment,
/// and the scheduler's process-directed copy must reach the main thread
/// whichever thread the kernel's lands on, so each cell is
/// strict-verified `SIGCHLD_TRIALS` times. Each death is its own test, so
/// that each stays inside the per-test CPU and wall bounds.
fn assert_waiting_forker_takes_its_childs_sigchld(backend: &str, death: &str) {
    for _ in 0..SIGCHLD_TRIALS {
        for args in [
            ["futex", "exit", death].as_slice(),
            &["futex", "exit", "timed", death],
        ] {
            assert_role_cell(
                backend,
                FutexMode::Precise,
                args,
                EINTR_FUTEX,
                HANDLED_BY_MAIN,
                EXIT_WAKE_FLOOR_MS..SPIN_WAKE_BOUND_MS,
            );
        }
    }
    // A chaos schedule that runs the sibling first. Before the woken waiter
    // was resumed first, the sibling took the signal there; and once it did,
    // a kernel copy it dropped cancelled its preemption timer, so it spun
    // about 4e10 branches past its slice and the run was refused for a skid
    // overshoot. Chaos stretches the timeline, so only the end before the
    // timeout is required.
    for chaos in [
        ["--chaos", CHAOS_SIBLING_FIRST_SEED].as_slice(),
        &[
            "--chaos",
            "--chaos-target-races",
            TARGET_RACES_WAITER_LAST_SEED,
        ],
    ] {
        assert_role_cell_under(
            backend,
            FutexMode::Precise,
            chaos,
            &["futex", "exit", "timed", death],
            EINTR_FUTEX,
            HANDLED_BY_MAIN,
            EXIT_WAKE_FLOOR_MS..LONG_TIMEOUT_MS,
        );
    }
}

/// A `--chaos-target-races` seed under which the waiting main thread keeps
/// the lowest priority while the spinning sibling redraws a higher one every
/// slice. The waiter the scheduler's copy woke is resumed first all the same
/// (`first_sigchld_taker`); before, the sibling took the signal (measured
/// 2026-10-14, the Claude re-review of
/// https://github.com/rrnewton/hermit/issues/4304).
const TARGET_RACES_WAITER_LAST_SEED: &str = "--sched-seed=1";

/// A chaos seed under which, for the spin role, the spinning sibling resumes
/// before the waiting main thread after the child's exit. With the
/// scheduler's copy sent process-directed, its timed cell gave ETIMEDOUT at
/// 10003 ms with the handler on the sibling for all three deaths (measured
/// 2026-10-14).
const CHAOS_SIBLING_FIRST_SEED: &str = "--sched-seed=3";

#[test]
fn ptrace_precise_futex_wait_takes_the_sigchld_of_a_child_that_exits_beside_a_running_sibling() {
    assert_waiting_forker_takes_its_childs_sigchld("ptrace", "spin");
}

#[test]
fn ptrace_precise_futex_wait_takes_the_sigchld_of_a_child_that_kills_itself_beside_a_running_sibling()
 {
    assert_waiting_forker_takes_its_childs_sigchld("ptrace", "spinkill");
}

#[test]
fn ptrace_precise_futex_wait_takes_the_sigchld_of_a_child_whose_thread_exits_beside_a_running_sibling()
 {
    assert_waiting_forker_takes_its_childs_sigchld("ptrace", "spinthrexit");
}

/// A thread other than the thread-group leader forks a child and waits for it in
/// `rt_sigsuspend` with SIGCHLD unblocked, while the leader blocks SIGCHLD and
/// waits in `pthread_join`. Linux sends the child's SIGCHLD to the thread that
/// forked it, so each of the guest's six trials ends with the creator's handler
/// running once and `sigsuspend` returning EINTR after the child's exit, and the
/// cell is strict-verified. Hermit's scheduler does not keep a thread in
/// `rt_sigsuspend` on its run queue; it delivers the signal by arming the
/// sleeper and ordering its continuation at a fixed point of the schedule. A
/// second run, with Hermit's INFO log written to a file, counts the arm and
/// release lines of that path: one each per trial. Before
/// https://github.com/rrnewton/hermit/pull/3361 round 7, Hermit panicked when the
/// child's exit sent its SIGCHLD to the sleeping creator ("should be parked",
/// exit status 125).
fn assert_nonleader_creator_takes_its_childs_sigchld_in_sigsuspend(backend: &str) {
    let args = ["sigsuspend", "creator"];
    let expected = format!(
        "RESULT call=sigsuspend role=creator trials={CREATOR_TRIALS} matched={CREATOR_TRIALS}"
    );
    assert_cell(backend, FutexMode::Precise, &args, false, &expected);
    let run = run_cell_observed(
        backend,
        FutexMode::Precise,
        &args,
        &[],
        Observe::InfoLog,
        ReadyLine::Printed,
    );
    assert!(
        run.status.success()
            && run.result_line() == Some(expected.as_str())
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {args:?} with an INFO log: expected `{expected}`\n{}",
        run.describe()
    );
    let log = run
        .info_log
        .as_deref()
        .expect("an InfoLog run keeps its log");
    let armed = log.matches(SIGNALED_BACKGROUND_ARMED).count();
    let released = log.matches(SIGNALED_BACKGROUND_RELEASED).count();
    assert!(
        armed == CREATOR_TRIALS && released == CREATOR_TRIALS,
        "{backend} {args:?}: expected {CREATOR_TRIALS} `{SIGNALED_BACKGROUND_ARMED}` and \
         {CREATOR_TRIALS} `{SIGNALED_BACKGROUND_RELEASED}` INFO lines, one per trial; found \
         {armed} and {released}\n{}",
        run.describe()
    );
}

#[test]
fn ptrace_nonleader_creator_takes_its_childs_sigchld_in_sigsuspend() {
    assert_nonleader_creator_takes_its_childs_sigchld_in_sigsuspend("ptrace");
}

/// A child that armed SIGCHLD as its parent-death signal (`PR_SET_PDEATHSIG`)
/// polls no descriptors for 300 ms while another guest process kills its parent,
/// which sleeps outside Hermit's run queue (the guest's `poll pdeathchld` mode).
/// The child has never had a child. Linux returns EINTR when the parent dies.
/// Detcore sends a parent-death SIGCHLD itself, at the turn the committed
/// SIGKILL retires the parent (https://github.com/rrnewton/hermit/issues/4440),
/// so in each trial the poll ends with EINTR as on Linux, at a turn the
/// schedule fixes, and the handler ran once (measured natively: matched 3 of
/// 3). One run is strict-verified (`assert_cell`: bitwise parity over nonzero
/// INFO counts), then `PDEATH_RUNS` more must match too. Before, the kernel
/// posted it at an instant set by the host, no gated wait ended for it, and
/// the poll kept its full timeout, the handler running afterwards (round 9 of
/// https://github.com/rrnewton/hermit/pull/3361).
#[test]
fn ptrace_parent_death_sigchld_interrupts_a_childless_poll_as_on_linux() {
    let expected =
        format!("RESULT call=poll role=pdeathchld trials={PDEATH_TRIALS} matched={PDEATH_TRIALS}");
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["poll", "pdeathchld"],
        false,
        &expected,
    );
    assert_parent_death_signal_matches_in_every_run("ptrace", "pdeathchld");
}

/// Runs the guest's `poll <role>` parent-death mode `PDEATH_RUNS` times under
/// `--strict` without `--verify`; every trial of every run must match, with
/// its signal handled by the time its poll returned (the guest's `at_return`).
fn assert_parent_death_signal_matches_in_every_run(backend: &str, role: &str) {
    let args = ["poll", role];
    let expected =
        format!("RESULT call=poll role={role} trials={PDEATH_TRIALS} matched={PDEATH_TRIALS}");
    for attempt in 0..PDEATH_RUNS {
        // The trial modes print no `READY` (`ReadyLine`).
        let run = run_cell_observed(
            backend,
            FutexMode::Precise,
            &args,
            &[],
            Observe::InfoLog,
            ReadyLine::Never,
        );
        assert!(
            run.status.success()
                && run.result_line() == Some(expected.as_str())
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {args:?} run {attempt} of {PDEATH_RUNS}: expected `{expected}`\n{}",
            run.describe()
        );
        assert_trials_handled_at_return(&format!("{backend} {args:?} run {attempt}"), &run);
    }
}

/// Each trial's signal must have reached the polling process by the time its
/// poll returned (the guest's `at_return=1`). One that came later, in the naps
/// after the poll, would let a poll that keeps its deadline match without the
/// signal ever landing inside it.
fn assert_trials_handled_at_return(label: &str, run: &GuestRun) {
    let late: Vec<&str> = run
        .stdout
        .lines()
        .filter(|line| line.starts_with("TRIAL ") && !line.contains(" at_return=1 "))
        .collect();
    assert!(
        late.is_empty(),
        "{label}: the signal reached the polling process only after its poll returned, so the \
         poll was not tested against it: {late:?}\n{}",
        run.describe()
    );
}

/// The same cell with SIGUSR1 as the parent-death signal (the guest's
/// `poll pdeathusr1` mode). The child catches SIGUSR1 and arms it with
/// `PR_SET_PDEATHSIG`; Linux returns EINTR when the parent dies. Detcore sends
/// a parent-death SIGUSR1 itself, at the turn the committed SIGKILL retires
/// the parent (https://github.com/rrnewton/hermit/issues/4440), so in each
/// trial the poll ends with EINTR as on Linux, at a turn the schedule fixes,
/// and the handler ran once (measured natively: matched 3 of 3). One run is
/// strict-verified (`assert_cell`: bitwise parity over nonzero INFO counts),
/// then `PDEATH_RUNS` more must match too. Before,
/// the kernel posted it at an instant set by the host, the arming call
/// recorded SIGUSR1 as host-timed for the child's process, and the poll kept
/// its full timeout, the handler running afterwards
/// (https://github.com/rrnewton/hermit/issues/3146).
#[test]
fn ptrace_parent_death_usr1_interrupts_a_poll_as_on_linux() {
    let expected =
        format!("RESULT call=poll role=pdeathusr1 trials={PDEATH_TRIALS} matched={PDEATH_TRIALS}");
    assert_cell(
        "ptrace",
        FutexMode::Precise,
        &["poll", "pdeathusr1"],
        false,
        &expected,
    );
    assert_parent_death_signal_matches_in_every_run("ptrace", "pdeathusr1");
}

/// A child's exit signal other than SIGCHLD (the guest's `poll exitusr1`
/// mode). A process catches SIGUSR1, creates a child with the raw clone system
/// call and SIGUSR1 as its exit signal, and polls; the child exits 50 ms later.
/// Linux returns EINTR when the child exits. Under Hermit the kernel posts that
/// SIGUSR1 at the child's physical exit, an instant set by the host, so the
/// clone call records SIGUSR1 as host-timed for the creating process, in its
/// turn and before the child exists, and no gated wait of that process ends for
/// it afterwards: in each trial the poll returns 0 after its full timeout and
/// the handler runs once afterwards. Before that record, the poll returned EINTR
/// at 53 ms in every measured trial, at the first turn after the host posted the
/// signal (https://github.com/rrnewton/hermit/issues/3146).
/// Unlike the parent-death cells, no guest kills a parked process here, so the
/// cell runs once under strict verification and must show bitwise parity.
#[test]
fn ptrace_child_exit_usr1_keeps_a_poll_to_its_deadline() {
    let backend = "ptrace";
    let args = ["poll", "exitusr1"];
    let expected =
        format!("RESULT call=poll role=exitusr1 trials={PDEATH_TRIALS} matched={PDEATH_TRIALS}");
    let run = run_cell(backend, FutexMode::Precise, &args, false);
    assert!(
        run.status.success()
            && run.result_line() == Some(expected.as_str())
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {args:?}: expected `{expected}`\n{}",
        run.describe()
    );
    assert_trials_handled_at_return(&format!("{backend} {args:?}"), &run);
    assert_verified(backend, FutexMode::Precise, &args, &run);
}

/// A send of a default-stop signal (the guest's `poll stophup` mode). A process
/// catches SIGHUP, sends SIGTSTP to a child that ignores it, and polls; another
/// guest process sends it SIGHUP 50 ms later. Linux returns EINTR then. A
/// stopped member lets an exit orphan its process group, and Linux then sends
/// the group SIGHUP and SIGCONT at the exiting process's physical exit, an
/// instant set by the host (`kill_orphaned_pgrp`). Hermit cannot tell that
/// SIGHUP from a guest's, so the SIGTSTP send records SIGHUP and SIGCONT as
/// host-timed for every process of the container, in the sender's turn and
/// whatever the target's disposition, and no gated wait ends for them
/// afterwards: in each trial the poll returns 0 after its full timeout and the
/// handler runs once afterwards (https://github.com/rrnewton/hermit/issues/4034).
/// No guest kills a parked process, so the cell runs under strict verification
/// and must show bitwise parity.
#[test]
fn ptrace_a_stop_signal_send_keeps_a_sighup_poll_to_its_deadline() {
    let backend = "ptrace";
    let args = ["poll", "stophup"];
    let expected =
        format!("RESULT call=poll role=stophup trials={PDEATH_TRIALS} matched={PDEATH_TRIALS}");
    let run = run_cell(backend, FutexMode::Precise, &args, false);
    assert!(
        run.status.success()
            && run.result_line() == Some(expected.as_str())
            && run.stdout.lines().any(|line| line == "DONE"),
        "{backend} {args:?}: expected `{expected}`\n{}",
        run.describe()
    );
    assert_trials_handled_at_return(&format!("{backend} {args:?}"), &run);
    assert_verified(backend, FutexMode::Precise, &args, &run);
}

/// A terminal hangup (the guest's `poll hupopen` and `poll hupctty` modes). A
/// session leader makes a pseudoterminal's slave its controlling terminal and
/// sleeps outside Hermit's run queue; its child, in the terminal's foreground
/// group, catches SIGHUP and polls no descriptors for 300 ms while another
/// guest process kills the leader. When a session leader whose controlling
/// terminal is a pseudoterminal exits, Linux sends SIGHUP to the terminal's
/// foreground group, so natively the poll returns EINTR when the leader dies,
/// 50 ms in. Under Hermit the leader exits physically at an instant set by the
/// host, so the call that gives the session its controlling terminal records
/// SIGHUP and SIGCONT as host-timed for every process of the container, in the
/// caller's turn, and no gated wait ends for them afterwards: in each trial the
/// poll returns 0 after its full timeout and the handler runs once afterwards.
/// `hupopen` gains the terminal by opening the slave without O_NOCTTY,
/// `hupctty` by TIOCSCTTY. Round-9 High 2 of
/// https://github.com/rrnewton/hermit/pull/3361: neither call recorded those
/// signals, and in every trial the poll returned EINTR at a turn the host
/// chose, 51 to 54 ms in by the guest's clock
/// (https://github.com/rrnewton/hermit/issues/3146).
///
/// Unverified. Killing the parked leader from another guest is not itself
/// host-timed: Detcore commits the kill at the killer's turn, and host timing
/// decides only how long the fence that waits for the leader's physical exit
/// lasts (detcore/src/scheduler/sigkill_retirement.rs). Whether a strict pair
/// of this cell matches is not established.
#[test]
fn ptrace_terminal_hangup_after_open_keeps_a_poll_to_its_deadline() {
    assert_parent_death_signal_matches_in_every_run("ptrace", "hupopen");
}

/// The same cell, with the controlling terminal gained by TIOCSCTTY.
#[test]
fn ptrace_terminal_hangup_after_tiocsctty_keeps_a_poll_to_its_deadline() {
    assert_parent_death_signal_matches_in_every_run("ptrace", "hupctty");
}

/// The end of the guest's `poll hupinherit` or `poll winchinherit` RESULT line
/// when the poll keeps its deadline and the handler runs once afterwards: the
/// line is `TerminalEvent::kept_prefix`, the guest's `elapsed` milliseconds,
/// then this suffix.
const INHERITED_KEPT_SUFFIX: &str = " handled=1 ok=1";

/// What this process does to the guest of an inherited-terminal cell once it
/// sees the guest waiting in its poll (`guest_poll_state`), from outside the
/// container.
#[derive(Clone, Copy, Debug)]
enum TerminalEvent {
    /// Send the guest SIGHUP, standing for the terminal's hangup (the guest's
    /// `poll hupinherit` mode).
    Hangup,
    /// Set a new window size on the terminal's master (TIOCSWINSZ), as a
    /// user's resize would, so that Linux sends SIGWINCH to the terminal's
    /// foreground process group, which holds the guest (the guest's
    /// `poll winchinherit` mode).
    Resize,
}

impl TerminalEvent {
    /// The guest's mode for this event, which is also its RESULT line's role.
    fn role(self) -> &'static str {
        match self {
            TerminalEvent::Hangup => "hupinherit",
            TerminalEvent::Resize => "winchinherit",
        }
    }

    /// The start of the guest's RESULT line when the poll keeps its deadline,
    /// up to the guest's `elapsed` milliseconds (see `INHERITED_KEPT_SUFFIX`).
    fn kept_prefix(self) -> String {
        format!(
            "RESULT call=poll role={} ret=0 errno=none elapsed=",
            self.role()
        )
    }
}

/// One run of the guest's `poll hupinherit` or `poll winchinherit` mode under
/// a session leader that owns a pseudoterminal.
struct InheritedTerminalRun {
    event: TerminalEvent,
    /// How the session leader that started Hermit ended, which is how Hermit
    /// ended: the leader exits with Hermit's status.
    status: ExitStatus,
    stdout: String,
    stderr: String,
    /// Host wall time from the guest's READY line to its RESULT line.
    ready_to_result: Option<Duration>,
}

impl InheritedTerminalRun {
    fn line(&self, prefix: &str) -> Option<&str> {
        self.stdout.lines().find(|line| line.starts_with(prefix))
    }

    fn has_line(&self, want: &str) -> bool {
        self.stdout.lines().any(|line| line == want)
    }

    fn kept_its_deadline(&self) -> bool {
        self.line("RESULT ").is_some_and(|line| {
            line.starts_with(&self.event.kept_prefix()) && line.ends_with(INHERITED_KEPT_SUFFIX)
        })
    }

    fn describe(&self) -> String {
        format!(
            "status={:?} ready_to_result={:?}\nguest stdout:\n{}\nhermit stderr:\n{}",
            self.status, self.ready_to_result, self.stdout, self.stderr
        )
    }
}

/// Where a guest of an inherited-terminal cell is, by its current system call
/// (`/proc/<pid>/syscall`), for the rendezvous that puts the cell's event
/// inside the guest's poll.
#[derive(Debug, PartialEq, Eq)]
enum PollState {
    /// In its poll of the controlling terminal for `INHERITED_POLL_MS`: one
    /// descriptor at a real array, the only poll these guest modes make, and
    /// the harness reads it only after the guest's READY line, from the exact
    /// process its exec record named. Hermit waits the call out with
    /// nonblocking polls of the same call, so the call's number and its two
    /// descriptor arguments are the guest's own while it waits. A poll of no
    /// descriptors would be the wrong wait here, because nothing a host can
    /// change is in it and a lone guest's scheduler jumps virtual time
    /// straight to its deadline.
    InPoll,
    /// Running, or stopped outside a system call: no answer yet.
    Undecided,
    /// In another system call: past its poll, or not yet in it.
    Elsewhere(String),
    /// Its syscall file couldn't be read. Usually the guest is gone, but a
    /// transient error on a live guest reads the same way, so a confirmation
    /// read keeps trying rather than ending the rendezvous on one failure.
    Unreadable(String),
    /// In the signal-mask call Detcore injects around the poll's own probes.
    /// That call is part of the wait rather than a place past it, which is
    /// what a loaded host showed when a confirmation read landed there and
    /// failed a cell whose event had come inside the poll.
    InjectedMask,
}

/// How far an inherited-terminal cell's event has come.
#[derive(Debug, PartialEq, Eq)]
enum TerminalSend {
    /// Waiting for the guest's exec record (`ExecWitness`), which names its
    /// process.
    AwaitingGuest,
    /// Waiting to see guest `pid` in its poll.
    AwaitingPoll(libc::pid_t),
    /// Caused while guest `pid` was seen in its poll; waiting to see it there
    /// still.
    Sent(libc::pid_t),
    /// The guest was seen in its poll after the event: the event came while
    /// the poll waited.
    Confirmed,
}

/// The system calls glibc's `poll` issues: poll on x86-64, ppoll elsewhere.
#[cfg(target_arch = "x86_64")]
const GUEST_POLL_CALLS: &[libc::c_long] = &[libc::SYS_poll, libc::SYS_ppoll];
#[cfg(not(target_arch = "x86_64"))]
const GUEST_POLL_CALLS: &[libc::c_long] = &[libc::SYS_ppoll];

/// Where guest `pid` is (`PollState`). The kernel's line is the call's number
/// and arguments in hex, `-1` and two addresses outside a call, or `running`.
fn guest_poll_state(pid: libc::pid_t) -> PollState {
    let line = match fs::read_to_string(format!("/proc/{pid}/syscall")) {
        Ok(line) => line,
        Err(error) => return PollState::Unreadable(format!("gone ({error})")),
    };
    parse_poll_state(&line)
}

/// Where a guest is, from one `/proc/<pid>/syscall` line. Only a poll of
/// exactly one descriptor at a real array counts, because that's the
/// inherited terminal the guest keeps open. A poll of nothing also appears
/// in this file with the full timeout, and accepting it once cost weeks:
/// Hermit jumps virtual time to such a wait's deadline, so it proves no
/// rendezvous at all.
fn parse_poll_state(line: &str) -> PollState {
    let mut fields = line.split_whitespace();
    let number = match fields.next() {
        None | Some("running") | Some("-1") => return PollState::Undecided,
        Some(number) => number,
    };
    let hex = |field: Option<&str>| {
        field
            .and_then(|field| field.strip_prefix("0x"))
            .and_then(|field| u64::from_str_radix(field, 16).ok())
    };
    let (descriptors, count) = (hex(fields.next()), hex(fields.next()));
    match number.parse::<libc::c_long>() {
        Ok(call)
            if GUEST_POLL_CALLS.contains(&call)
                && descriptors.is_some_and(|descriptors| descriptors != 0)
                && count == Some(1) =>
        {
            PollState::InPoll
        }
        Ok(call) if call == libc::SYS_rt_sigprocmask => PollState::InjectedMask,
        _ => PollState::Elsewhere(format!("in system call {}", line.trim())),
    }
}

/// Where guest `pid` is, read now and again until it answers. The read
/// continues through states that aren't an answer: running, an unreadable
/// syscall file, and the signal-mask call Detcore injects around the poll's
/// probes. It ends only on the same one-descriptor poll, on a later state
/// that puts the guest past that poll, or when `deadline`, the cell's
/// watchdog, passes first.
fn guest_poll_answer(pid: libc::pid_t, deadline: Instant) -> PollState {
    loop {
        let state = guest_poll_state(pid);
        let retry = matches!(state, PollState::Undecided | PollState::InjectedMask)
            || (matches!(state, PollState::Unreadable(_))
                && std::path::Path::new(&format!("/proc/{pid}")).exists());
        if !retry || Instant::now() >= deadline {
            return state;
        }
        thread::yield_now();
    }
}

/// Run the guest's mode for `event` under Hermit, started by a shell that
/// leads a new session whose controlling terminal is a pseudoterminal's slave,
/// so that Hermit and the guest inherit that terminal and none of the three
/// standard descriptors is a terminal. After the guest's READY line, once this
/// process sees the guest waiting in its poll (`guest_poll_state`), it causes
/// `event`, from outside the container: it sends the guest SIGHUP, or it
/// checks that the guest's process group is the terminal's foreground group
/// and sets a new window size on the master. Then it must see the guest still
/// in that poll: that is the proof that the event came while the poll waited.
/// An event that might have come after the poll returned fails the cell by
/// name, since a late event would let the poll keep its deadline untested.
/// This process keeps the master open until the run ends, so the terminal
/// never hangs up.
fn run_inherited_terminal_cell(namespace: bool, event: TerminalEvent) -> InheritedTerminalRun {
    // A typed PMU skid-overshoot refusal, and nothing else, runs the cell
    // again with a new terminal and trial directory.
    let label = format!("ptrace poll {} namespace={namespace}", event.role());
    hermit_binary::hermit_output_with(&label, || {
        let run = run_inherited_terminal_cell_attempt(namespace, event);
        let output = std::process::Output {
            status: run.status,
            stdout: run.stdout.clone().into_bytes(),
            stderr: run.stderr.clone().into_bytes(),
        };
        (output, run)
    })
    .1
}

/// One attempt of [`run_inherited_terminal_cell`].
fn run_inherited_terminal_cell_attempt(
    namespace: bool,
    event: TerminalEvent,
) -> InheritedTerminalRun {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let describe = format!("ptrace poll {} namespace={namespace}", event.role());
    // Compiling the guest also creates the directory that holds every trial.
    let guest = guest();
    let trial = tempfile::Builder::new()
        .prefix("trial-")
        .tempdir_in(build_root())
        .expect("failed to create trial directory");
    let program = trial.path().join("esi");
    std::os::unix::fs::symlink(guest, &program).expect("failed to link the guest");
    let stdout_path = trial.path().join("stdout");
    let stdout_writer = fs::File::create(&stdout_path).expect("failed to create guest stdout");

    let master = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/ptmx")
        .expect("failed to open /dev/ptmx");
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: plain calls on a descriptor this process owns; `name` has room
    // for any pseudoterminal path, and ptsname_r terminates it.
    let slave_path = unsafe {
        assert_eq!(libc::grantpt(master.as_raw_fd()), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(master.as_raw_fd()), 0, "unlockpt failed");
        assert_eq!(
            libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()),
            0,
            "ptsname_r failed"
        );
        std::ffi::CStr::from_ptr(name.as_ptr())
            .to_str()
            .expect("the pseudoterminal path should be UTF-8")
            .to_owned()
    };
    let slave = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&slave_path)
        .unwrap_or_else(|error| panic!("failed to open {slave_path}: {error}"));
    let slave_fd = slave.as_raw_fd();

    // The shell stays the session leader, as a login shell would, and exits
    // with Hermit's status.
    let mut command = Command::new("/bin/sh");
    command
        // As above: keep the guest's loader out of the build directories.
        .env_remove("LD_LIBRARY_PATH")
        .arg("-c")
        .arg(r#""$@"; exit "$?""#)
        .arg("sh")
        .arg(hermit_binary::hermit_binary())
        .args(["--backend", "ptrace", "run"]);
    // `--strict` refuses `--no-namespace`, which shares the host's network.
    if namespace {
        command.args(["--strict", detcore_model::config::CANONICAL_TEST_EPOCH_ARG]);
    } else {
        command.arg("--no-namespace");
    }
    command
        .arg("--")
        .arg(&program)
        .args(["poll", event.role()])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_writer))
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls run between fork and exec, on a
    // descriptor that stays open until exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let (cell, test_deadline, test_cpu_before) = begin_cell(&describe);
    // Opened on this thread before the leader starts, so the guest's own exec
    // record names its pid as soon as it runs, before its READY line, with no
    // scan of the host's processes (`ExecWitness`).
    let mut witness = ExecWitness::open(WITNESS_DATA_PAGES)
        .unwrap_or_else(|why| panic!("cell {cell}: the exec witness did not start: {why}"));
    let guest_name = exec_name(&program);
    let (mut leader, tree) = CellTree::spawn(&mut command)
        .unwrap_or_else(|error| panic!("failed to spawn the session leader: {error}"));
    drop(slave);
    let leader_pid = leader.id() as libc::pid_t;
    let stderr = leader.stderr.take().expect("stderr was piped");
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            match line {
                Ok(line) => {
                    if send.send(StderrEvent::Line(line)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = send.send(StderrEvent::Error(error.to_string()));
                    return;
                }
            }
        }
        let _ = send.send(StderrEvent::Eof);
    });

    let started = Instant::now();
    let (startup_deadline, startup_limit) = phase_deadline(started, STARTUP_BOUND, test_deadline);
    let (cell_deadline, cell_limit) = phase_deadline(started, WATCHDOG_BACKSTOP, test_deadline);
    let mut status: Option<ExitStatus> = None;
    let mut ready_at: Option<Instant> = None;
    let mut ready_cpu = None;
    let mut cell_cpu = Duration::ZERO;
    let mut reading_cost = ReadingCost::default();
    let mut last_cpu_sample = Instant::now()
        .checked_sub(Duration::from_millis(100))
        .unwrap_or_else(Instant::now);
    let mut result_at: Option<Instant> = None;
    let mut send = TerminalSend::AwaitingGuest;
    let mut lines = Vec::new();
    let mut truncated = false;
    let mut stderr_eof = false;
    let mut failure = None;

    while status.is_none() || !stderr_eof {
        if status.is_none() {
            status = leader
                .try_wait()
                .expect("failed to poll the session leader");
        }
        if status.is_none() && last_cpu_sample.elapsed() >= Duration::from_millis(50) {
            last_cpu_sample = Instant::now();
            match reading_cost.measure(|| tree.cpu()) {
                Ok(cpu) => cell_cpu = cpu,
                Err(why) => {
                    if failure.is_none() {
                        failure = Some(format!("cell {cell}: {why}"));
                    }
                }
            }
        }
        let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
        let now = Instant::now();
        if ready_at.is_none() && stdout.lines().any(|line| line == "READY") {
            ready_at = Some(now);
            ready_cpu = Some(cell_cpu);
        }
        if result_at.is_none() && stdout.lines().any(|line| line.starts_with("RESULT ")) {
            result_at = Some(now);
        }
        // Until the event is caused, the leader's tree must hold exactly one
        // exec of the guest program: the process the event goes to.
        if failure.is_none()
            && matches!(
                send,
                TerminalSend::AwaitingGuest | TerminalSend::AwaitingPoll(_)
            )
        {
            match witness.drain() {
                Ok(()) => match witness.guests(leader_pid as u32, &guest_name)[..] {
                    [] => {}
                    [pid] => {
                        if send == TerminalSend::AwaitingGuest {
                            send = TerminalSend::AwaitingPoll(pid as libc::pid_t);
                        }
                    }
                    ref many => {
                        failure = Some(format!(
                            "cell {cell}: expected exactly one exec of the guest program {} in \
                             the session leader's tree, found processes {many:?}",
                            program.display()
                        ));
                    }
                },
                Err(why) => failure = Some(format!("cell {cell}: {why}")),
            }
        }
        if failure.is_none()
            && ready_at.is_none()
            && status.is_none()
            && (cell_cpu >= STARTUP_CPU_BOUND || now >= startup_deadline)
        {
            failure = Some(format!(
                "cell {cell}: no READY line {:.1}s after starting Hermit \
                 ({:.2}s CPU of {:.1}s startup CPU bound), at {startup_limit}",
                (now - started).as_secs_f64(),
                cell_cpu.as_secs_f64(),
                STARTUP_CPU_BOUND.as_secs_f64(),
            ));
        }
        if let Some(ready) = ready_at {
            // A failure already found in this pass, such as an unreadable
            // tree, is kept: the send below sets `failure` to its own result.
            if failure.is_none() && status.is_none() {
                match send {
                    // The guest's exec record has not been drained yet.
                    TerminalSend::AwaitingGuest => {}
                    TerminalSend::AwaitingPoll(pid) => {
                        if guest_poll_state(pid) == PollState::InPoll {
                            failure = match event {
                                TerminalEvent::Hangup => send_terminal_hangup(pid),
                                TerminalEvent::Resize => resize_foreground_terminal(&master, pid),
                            };
                            send = TerminalSend::Sent(pid);
                        }
                    }
                    TerminalSend::Sent(_) | TerminalSend::Confirmed => {}
                }
                // The guest's place, read at once once the event's kill or
                // ioctl has returned, and again until it answers: a guest seen
                // still in its poll now was in it when the event came.
                if failure.is_none()
                    && let TerminalSend::Sent(pid) = send
                {
                    match guest_poll_answer(pid, cell_deadline) {
                        PollState::InPoll => send = TerminalSend::Confirmed,
                        PollState::Undecided
                        | PollState::Unreadable(_)
                        | PollState::InjectedMask => {}
                        PollState::Elsewhere(seen) => {
                            failure = Some(format!(
                                "cell {cell}: {event:?} caused while guest {pid} was in its \
                                 poll, but the guest was next seen {seen}, not still in the \
                                 poll: the event may have come after the poll returned"
                            ));
                        }
                    }
                }
            }
            let (result_deadline, result_limit) =
                phase_deadline(ready, RESULT_BOUND, test_deadline);
            let result_cpu = cell_cpu.saturating_sub(ready_cpu.unwrap_or(Duration::ZERO));
            if failure.is_none()
                && result_at.is_none()
                && (result_cpu >= RESULT_CPU_BOUND || now >= result_deadline)
            {
                failure = Some(format!(
                    "cell {cell}: no RESULT line {:.1}s after READY \
                     ({:.2}s CPU of {:.1}s result CPU bound), at {result_limit}",
                    (now - ready).as_secs_f64(),
                    result_cpu.as_secs_f64(),
                    RESULT_CPU_BOUND.as_secs_f64(),
                ));
            }
        }
        if failure.is_none()
            && (cell_cpu >= CELL_CPU_BOUND
                || test_cpu_before + cell_cpu >= TEST_CPU_BUDGET
                || now >= cell_deadline)
        {
            failure = Some(format!(
                "cell {cell}: watchdog deadline {:.1}s after starting Hermit, at {cell_limit}; \
                 cell CPU {:.2}s of {:.1}s, test CPU {:.2}s of {:.1}s; \
                 status={status:?}, ready={}",
                (now - started).as_secs_f64(),
                cell_cpu.as_secs_f64(),
                CELL_CPU_BOUND.as_secs_f64(),
                (test_cpu_before + cell_cpu).as_secs_f64(),
                TEST_CPU_BUDGET.as_secs_f64(),
                ready_at.is_some(),
            ));
        }
        if failure.is_some() {
            break;
        }
        match receive.recv_timeout(Duration::from_millis(10)) {
            Ok(StderrEvent::Line(line)) => {
                if lines.len() < MAX_DIAGNOSTIC_LINES {
                    lines.push(line);
                } else {
                    truncated = true;
                }
            }
            Ok(StderrEvent::Error(error)) => {
                failure = Some(format!("failed while draining hermit stderr: {error}"));
                break;
            }
            Ok(StderrEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => stderr_eof = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    // A run whose event was never caused, or never seen to come inside the
    // guest's poll, did not test the poll keeping its deadline.
    if failure.is_none() && send != TerminalSend::Confirmed {
        failure = Some(format!(
            "cell {cell}: {event:?} was not seen to come while the guest waited in its \
             poll ({send:?} when the run ended)"
        ));
    }
    // Where a failed cell's processes were waiting, recorded before the kill
    // (https://github.com/rrnewton/hermit/issues/4820). A leader that had
    // already exited took its process tree with it.
    let snapshot = failure.is_some().then(|| match status {
        Some(status) => format!("(the session leader had already exited: {status})\n"),
        None => process_tree::process_tree_snapshot(leader_pid as u32),
    });
    if failure.is_some() {
        // The cell's leaf, or else the leader's process group, holds Hermit and
        // every guest process.
        tree.kill(&mut leader);
    }
    // Always reap the leader here, on normal exit and failure alike.
    let status = match status {
        Some(status) => status,
        None => leader
            .wait()
            .expect("failed to wait for the session leader"),
    };
    drop(master);
    reader.join().expect("stderr reader panicked");
    // Read once the leader has been reaped, so every process it waited for
    // is counted.
    let cell_total = test_cpu_used().saturating_sub(test_cpu_before);
    eprintln!(
        "[esi] cell {cell} ended: {:.2}s CPU by rusage after the leader exited ({:.1}s wall); \
         children found by {} ({reading_cost})",
        cell_total.as_secs_f64(),
        started.elapsed().as_secs_f64(),
        tree.describe(),
    );
    let stdout = fs::read_to_string(&stdout_path).expect("failed to read guest stdout");
    let mut stderr = lines.join("\n");
    if truncated {
        stderr.push_str(&format!(
            "\n[watchdog retained the first {MAX_DIAGNOSTIC_LINES} stderr lines]"
        ));
    }
    if let Some(reason) = failure {
        panic!(
            "{describe}: {reason}\nguest stdout:\n{stdout}\nhermit stderr:\n{stderr}\n\
             process tree before the kill:\n{}",
            snapshot.unwrap_or_default()
        );
    }
    let ready_to_result = ready_at
        .zip(result_at)
        .map(|(ready, result)| result - ready);
    eprintln!(
        "[esi] cell {cell}: {}; READY to RESULT {ready_to_result:?} of host wall time",
        stdout
            .lines()
            .find(|line| line.starts_with("RESULT "))
            .unwrap_or("no RESULT line")
    );
    InheritedTerminalRun {
        event,
        status,
        stdout,
        stderr,
        ready_to_result,
    }
}

/// Send guest process `pid` SIGHUP, as the hangup of its terminal would. The
/// failure to report, if any.
fn send_terminal_hangup(pid: libc::pid_t) -> Option<String> {
    // SAFETY: plain kill(2) on a pid read from /proc.
    if unsafe { libc::kill(pid, libc::SIGHUP) } != 0 {
        return Some(format!(
            "kill({pid}, SIGHUP) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    None
}

/// Check that guest process `pid` is in the foreground process group of the
/// pseudoterminal whose `master` this process holds, then give the terminal a
/// window size it does not have, as a user's resize would: Linux sends
/// SIGWINCH to that group (`pty_resize`). The failure to report, if any.
fn resize_foreground_terminal(master: &fs::File, pid: libc::pid_t) -> Option<String> {
    use std::os::fd::AsRawFd;

    let master = master.as_raw_fd();
    // SAFETY: plain calls on a descriptor this process owns and a pid read
    // from /proc. TIOCGPGRP on a master reads its slave's foreground group.
    let (foreground, group) = unsafe { (libc::tcgetpgrp(master), libc::getpgid(pid)) };
    if foreground <= 0 || foreground != group {
        return Some(format!(
            "guest {pid} is in process group {group}, not in the terminal's foreground \
             process group {foreground}: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes one winsize to `size`.
    if unsafe { libc::ioctl(master, libc::TIOCGWINSZ, &mut size) } != 0 {
        return Some(format!(
            "TIOCGWINSZ failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // Linux signals nothing for a size the terminal already has.
    size.ws_row = if size.ws_row == 40 { 41 } else { 40 };
    size.ws_col = 100;
    // SAFETY: TIOCSWINSZ reads one winsize from `size`.
    if unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &size) } != 0 {
        return Some(format!(
            "TIOCSWINSZ failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    None
}

/// A SIGHUP from outside the container while Hermit holds an inherited
/// controlling terminal (the guest's `poll hupinherit` mode). A shell leads a
/// new session whose controlling terminal is a pseudoterminal and starts
/// Hermit, which the guest inherits the session and the terminal from; the
/// guest doesn't open the slave to gain the terminal or issue TIOCSCTTY,
/// and none of its standard descriptors is a terminal. It catches SIGHUP
/// and polls that terminal for 10 s; once this process sees it waiting in
/// that poll, it sends it SIGHUP, and it must then see the guest still in
/// the poll, so the signal came while the poll waited (`guest_poll_state`).
/// Natively the poll returns EINTR then. Under Hermit that instant is
/// set by the host, and no traced call gives Detcore a turn in which to record
/// it, so Hermit records SIGHUP and SIGCONT as host-timed for the whole
/// container before the guest's first instruction whenever the launch may pass
/// the guest a terminal, and no gated wait ends for them: in each run the poll
/// returns 0 after its full timeout and the handler runs once afterwards.
/// Round-10 High 2 of https://github.com/rrnewton/hermit/pull/3361: nothing
/// recorded those signals for an inherited terminal, and the poll returned
/// EINTR at a turn the host chose
/// (https://github.com/rrnewton/hermit/issues/3146).
///
/// The signal stands for the terminal's own hangup, which cannot be used
/// here: closing the master hangs the terminal up, Linux sends SIGHUP and
/// SIGCONT to the session leader, and the leader's exit sends both to the
/// terminal's foreground process group. That group holds Hermit's container
/// process too, which answers SIGHUP by ending the run with exit code 129
/// (`on_container_init_stop_signal` in hermit-cli's container.rs), in both
/// namespace modes, before the guest's poll returns.
///
/// Each run is a separate launch, `PDEATH_RUNS` of them, and none runs under
/// `--verify`: the signal arrives once per launch, from outside, so the second
/// run of a verified pair would have no signal and would differ in its INFO
/// log whatever Hermit did with the first. `--strict` refuses `--no-namespace`,
/// so this cell runs without it.
#[test]
#[ignore = "CPU budget exceeded under the host's per-open security hook (system CPU); re-enable once Hermit's descriptor cache cuts its file opens"]
fn ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_sighup_without_a_namespace() {
    assert_an_inherited_terminal_keeps_a_poll_to_its_deadline(false, TerminalEvent::Hangup);
}

/// The same cell in the default namespace mode, under `--strict`. A guest
/// started there inherits the launcher's controlling terminal too, since
/// neither Hermit nor Reverie starts a new session or process group for it:
/// the guest prints `CTTY 1`.
#[test]
fn ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_sighup_in_a_namespace() {
    assert_an_inherited_terminal_keeps_a_poll_to_its_deadline(true, TerminalEvent::Hangup);
}

/// A resize of an inherited controlling terminal while the guest polls (the
/// guest's `poll winchinherit` mode), with the terminal set up as in the
/// SIGHUP cells above. The guest catches SIGWINCH and polls that terminal for
/// 10 s; once this process sees it waiting in that poll, it checks that the
/// guest's process group is the terminal's foreground process group and sets
/// a new window size on the terminal's master, and Linux sends SIGWINCH to
/// that group; it must then see the guest still in the poll. Natively the poll returns EINTR then. Under Hermit that instant is
/// set by the host, so Hermit records SIGWINCH as host-timed for the whole
/// container before the guest's first instruction whenever the launch may
/// pass the guest a terminal, with every other signal a terminal sends, and no
/// gated wait ends for it: in each run the poll returns 0 after its full
/// timeout and the handler runs once afterwards. Round-11 finding "Terminal
/// resize remains an admitted host-timed interruption" of
/// https://github.com/rrnewton/hermit/pull/3361: only SIGHUP and SIGCONT were
/// recorded, and the poll returned EINTR at a turn the host chose
/// (https://github.com/rrnewton/hermit/issues/3146). Runs as the SIGHUP cells
/// do: `PDEATH_RUNS` separate launches, none under `--verify`.
#[test]
#[ignore = "CPU budget exceeded under the host's per-open security hook (system CPU); re-enable once Hermit's descriptor cache cuts its file opens"]
fn ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_a_resize_without_a_namespace()
{
    assert_an_inherited_terminal_keeps_a_poll_to_its_deadline(false, TerminalEvent::Resize);
}

/// The same resize cell in the default namespace mode, under `--strict`.
#[test]
fn ptrace_an_inherited_terminal_keeps_a_poll_to_its_deadline_through_a_resize_in_a_namespace() {
    assert_an_inherited_terminal_keeps_a_poll_to_its_deadline(true, TerminalEvent::Resize);
}

fn assert_an_inherited_terminal_keeps_a_poll_to_its_deadline(
    namespace: bool,
    event: TerminalEvent,
) {
    for run_index in 1..=PDEATH_RUNS {
        let run = run_inherited_terminal_cell(namespace, event);
        assert!(
            run.status.success()
                && run.has_line("CTTY 1")
                && run.kept_its_deadline()
                && run.has_line("DONE"),
            "run {run_index} of {PDEATH_RUNS}, namespace={namespace}, poll {}: expected CTTY 1, \
             `{}<ms>{INHERITED_KEPT_SUFFIX}`, DONE, and Hermit exiting 0\n{}",
            event.role(),
            event.kept_prefix(),
            run.describe()
        );
    }
}

/// `wait4` and `waitid` restart under SA_RESTART, as Linux restarts them: the
/// waited child signals the parent near 100 ms and exits 100 ms later. The
/// handler runs near 100 ms, before `HANDLED_BEFORE_EXIT_MS`, the call does not
/// report EINTR, and the restarted wait returns the child near 200 ms.
/// Strict-verified.
fn assert_child_waits_restart_under_sa_restart(backend: &str) {
    for (call, expected) in [
        ("wait4", "RESULT call=wait4 ret=child errno=none handler=1"),
        ("waitid", "RESULT call=waitid ret=0 errno=none handler=1"),
    ] {
        let args = [call, "process", "restart"];
        let run = run_cell(backend, FutexMode::Precise, &args, false);
        assert!(
            run.status.success()
                && run.result_line() == Some(expected)
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {args:?}: expected `{expected}`\n{}",
            run.describe()
        );
        let elapsed = run.elapsed_ms();
        assert!(
            elapsed.is_some_and(|ms| RESTARTED_WAKE_MS.contains(&ms)),
            "{backend} {args:?}: the wait took {elapsed:?} ms, outside \
             {RESTARTED_WAKE_MS:?}\n{}",
            run.describe()
        );
        let handled_at = run.handled_at_ms();
        assert!(
            handled_at.is_some_and(|ms| {
                (EXIT_WAKE_FLOOR_MS as i64..HANDLED_BEFORE_EXIT_MS as i64).contains(&ms)
            }),
            "{backend} {args:?}: the handler first ran at {handled_at:?} ms, not near the \
             child's signal at {SIGNAL_DELAY_MS} ms: the signal did not interrupt the wait\n{}",
            run.describe()
        );
        assert_verified(backend, FutexMode::Precise, &args, &run);
    }
}

#[test]
fn ptrace_child_waits_restart_under_sa_restart() {
    assert_child_waits_restart_under_sa_restart("ptrace");
}

/// A caught signal and a default-ignored SIGCHLD pending together end a futex
/// wait with EINTR near the signal, timed or not, and the handler runs, as on
/// Linux. The sibling reaps a child, whose SIGCHLD stays pending where only the
/// waiter can take it, and then sends SIGUSR1. Under ptrace the kernel queues
/// even a default-ignored signal and stops the guest for it, so both signals
/// reach the backend, and the backend holds one signal per thread.
/// Strict-verified.
fn assert_caught_signal_with_a_pending_sigchld_ends_futex_wait(backend: &str) {
    for mode in [FutexMode::Precise, FutexMode::Polling] {
        for timed in [false, true] {
            let mut args = vec!["futex", "thread", "chldpend"];
            if timed {
                args.push("timed");
            }
            assert_woken_cell(backend, mode, &args, EINTR_FUTEX);
        }
    }
}

#[test]
fn ptrace_futex_wait_is_ended_by_a_caught_signal_pending_with_a_default_ignored_sigchld() {
    assert_caught_signal_with_a_pending_sigchld_ends_futex_wait("ptrace");
}

/// Two caught signals sent together end a polling futex wait with EINTR, and
/// both handlers run, as on Linux: the harness sends SIGUSR1 and SIGUSR2 back to
/// back from outside Hermit, and the guest reports both handlers on its
/// `HANDLED` line. The backend holds one signal per thread, so a second signal
/// that stops the guest must not replace the first. External signals arrive at
/// host-timed moments, so the cell runs `EXTERNAL_TRIALS` trials, split into
/// two tests of half as many each (`trials`) so that each test stays inside the
/// per-test CPU bound with room to spare.
fn assert_two_external_signals_are_both_delivered(backend: &str, trials: std::ops::Range<usize>) {
    let args = ["futex", "external", "usr2"];
    for trial in trials {
        let run = run_cell_with_external_signals(
            backend,
            FutexMode::Polling,
            &args,
            &[libc::SIGUSR1, libc::SIGUSR2],
        );
        assert!(
            run.status.success()
                && run.result_line() == Some(EINTR_FUTEX)
                && run.line("HANDLED ") == Some("HANDLED usr1=1 usr2=1")
                && run.stdout.lines().any(|line| line == "DONE"),
            "{backend} {args:?} trial {trial}/{EXTERNAL_TRIALS}: expected `{EINTR_FUTEX}` and \
             `HANDLED usr1=1 usr2=1`\n{}",
            run.describe()
        );
    }
}

/// The first half of `EXTERNAL_TRIALS`; the second half is
/// `SECOND_HALF_OF_EXTERNAL_TRIALS`.
const FIRST_HALF_OF_EXTERNAL_TRIALS: std::ops::Range<usize> = 0..EXTERNAL_TRIALS / 2;
const SECOND_HALF_OF_EXTERNAL_TRIALS: std::ops::Range<usize> = EXTERNAL_TRIALS / 2..EXTERNAL_TRIALS;

#[test]
fn ptrace_polling_futex_wait_delivers_both_of_two_external_signals() {
    assert_two_external_signals_are_both_delivered("ptrace", FIRST_HALF_OF_EXTERNAL_TRIALS);
}

#[test]
fn ptrace_polling_futex_wait_delivers_both_of_two_external_signals_in_later_trials() {
    assert_two_external_signals_are_both_delivered("ptrace", SECOND_HALF_OF_EXTERNAL_TRIALS);
}

/// The one-descriptor check and the confirmation states, pinned directly.
/// The null-array line below is copied from a busy watcher that caught the old
/// guest, and it must never count as the terminal poll again.
#[test]
fn only_a_poll_of_one_descriptor_counts_as_the_terminal_poll() {
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(
            parse_poll_state("7 0x7ffc12340000 0x1 0x2710 0x0 0x0 0x0 0x0 0x0\n"),
            PollState::InPoll
        );
        for line in [
            "7 0x0 0x0 0x2710 0x0 0x0 0x0 0x0 0x0\n",
            "7 0x7ffc12340000 0x2 0x2710 0x0 0x0 0x0 0x0 0x0\n",
            "7 0x0 0x1 0x2710 0x0 0x0 0x0 0x0 0x0\n",
        ] {
            assert!(
                matches!(parse_poll_state(line), PollState::Elsewhere(_)),
                "{line}"
            );
        }
        assert_eq!(
            parse_poll_state("14 0x2 0x7ffc12340000 0x0 0x8 0x0 0x0 0x0 0x0\n"),
            PollState::InjectedMask
        );
    }
    assert_eq!(parse_poll_state("running\n"), PollState::Undecided);
}
