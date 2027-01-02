/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! CLI-only original container ownership. Library failures never exit the process.
//! Initial workload/result draining is blocking. The two explicit settlement
//! attempts below bound only finalization; configured CLI alarms/outer runners
//! bound a stalled initial drain. The caller must satisfy Container's pre-thread
//! requirement (no other thread, or only one that takes no lock, allocates
//! nothing and leaves signal dispositions alone; see
//! `ContainerInitStopSignalBridge::install`) and its no-competing-reaper one.

use std::any::Any;
use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use hermit::Error;
use hermit::SerializableError;
use reverie::process::ChildCleanupObservation;
use reverie::process::Container;
use reverie::process::ExitStatus;
use reverie::process::OwnedDeferredContainerRun;
use reverie::process::OwnedFinalization;
use reverie::process::OwnedFinalize;
use reverie::process::OwnedRunFailure;
use reverie::process::RunError;
use reverie::process::StartupError;
use reverie::process::StartupOwnedFailure;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::Error as _;

use crate::app::container_clone::CheckedClone;

/// The OUTER tier of the wait for the container child to EXIT after it has
/// published its result: a wall-clock backstop for a teardown that never
/// finishes, applied once before cancelling the child and once after.
/// [`FinalizeDeadlines`] fixes the last deadline it hands out at twice the
/// backstop after the blocking drain (or a startup failure) returns, and
/// [`finish`] does not retry a cancellation. That caps the deadlines, not
/// the elapsed time: a parent the host deschedules can return after the last
/// deadline, and the drain before the deadlines start has no bound here.
///
/// The run is already over at this point; only teardown remains (the child's
/// own exit and, as PID 1 of its namespace, reaping everything left in it).
/// This bound decides nothing about ordinary teardown, however slow: wall time
/// stretches with whatever else the host is doing, so it is a backstop only
/// (testing-principles: outer caps are generous livelock backstops, inner caps
/// catch livelock). The inner tier is [`FINALIZE_CPU_BUDGET`], which is
/// load-invariant.
///
/// The teardown includes waits in the kernel that no cancellation can
/// shorten. The container's mount namespace is a private copy of the host's
/// (`Mount::new("/").rprivate()`), so a host mount that is unmounted while the
/// container runs, such as another tenant's FUSE mount, is still held by the
/// container, and the container's exit performs that superblock's shutdown.
/// On the 316-CPU development host that shutdown waited in
/// `generic_shutdown_super` -> `__flush_workqueue` for more than 122 s, inside
/// `do_exit` of a container init, while the host's own unmounts of ext4 and
/// FUSE superblocks waited 122 to 368 s in the same place (kernel hung-task
/// reports, 2026-12-08). A 20 s bound reported such runs as
/// failed after the guest had finished.
///
/// Publication-to-reap latency was measured on the development host recorded
/// in docs/TESTING_ENVIRONMENTS.md (316 CPUs), for trace-level
/// `hermit run --record-preemptions-to` of rustbin_heap_ptrs on a debug build,
/// every run through safehermit:
///
/// | concurrent runs | samples | p50 | p99 | max |
/// |---|---|---|---|---|
/// | 1 | 30 | 2.4 ms | 2.9 ms | 2.9 ms |
/// | 64 | 640 | 7.6 ms | 63 ms | 64 ms |
/// | 158 | 948 | 9.5 ms | 84 ms | 161 ms |
/// | 316 | 1264 | 18 ms | 1105 ms | 1222 ms |
/// | 316, repeated | 1264 | 15 ms | 94 ms | 100 ms |
/// | 316, `--no-namespace` | 1264 | 179 ms | 747 ms | 1033 ms |
/// | 316, plus 316 CPU + 16 IO stress workers | 948 | 15 ms | 1386 ms | 1520 ms |
/// | 632 | 1896 | 65 ms | 1223 ms | 1409 ms |
/// | 1264 | 2528 | 20 ms | 893 ms | 1096 ms |
///
/// All 10,782 runs exited, and none took longer than 1.52 s, so the former
/// 2 s bound held in every measured condition. The tail's cause was not
/// identified: two identical 316-run sweeps differed 12x in their maximum, and
/// the `--no-namespace` runs were bimodal with a 10x higher median. What was
/// NOT measured is the failure itself: a fully parallel fbsource Buck run
/// (mostly replay and chaos-replay targets) exceeded 2 s in 49 tests, which were
/// then reported as cancelled although they had completed
/// (<https://github.com/rrnewton/hermit/issues/3414>). How far beyond 2 s that
/// teardown went is unknown.
///
/// The kernel waits above are longer than any of those measurements, and their
/// length is set by the host, not by Hermit. 300 s before the cancellation,
/// and after it what remains until a deadline a second 300 s out, keeps every
/// deadline within the 600 s that testing-principles allows a wall backstop.
/// It doesn't cover the longest wait cited above: a child still in a 368 s
/// kernel wait is cancelled at 300 s, although the cancellation's own wait
/// may then observe its exit. What catches a teardown that really
/// hangs: this backstop, which reports the child's threads (scheduler state,
/// kernel wait channel, and whether each has entered exit), and outside
/// Hermit the outer runners' own caps (nextest's slow-timeout, the manifest
/// cell wall limit, safehermit's deadline). A child spinning after
/// publication is cancelled much sooner, by the inner tier.
/// `HERMIT_FINALIZE_BUDGET_MS` overrides both waits.
///
/// A startup failure after the clone follows the same deadlines, and
/// that's a policy change: an unreaped failure gets one settlement wait of
/// one backstop (300 s by default, not the former 20 s), inside which
/// Reverie's retry of the failed owner cancels it once. A reaped child, or
/// one that exited without a wait status, isn't waited for again.
const FINALIZE_BUDGET: Duration = Duration::from_secs(300);
const FINALIZE_BUDGET_ENV: &str = "HERMIT_FINALIZE_BUDGET_MS";
/// The INNER tier: the CPU time the container child may consume after
/// publishing its result before it is refused as a suspected livelock and
/// cancelled.
///
/// After publication the child does nothing but exit: return from the
/// workload, then the kernel's exit work (unmapping its memory, closing its
/// files, releasing its namespaces). A blocked teardown, in the kernel or
/// in a thread that has not returned, consumes no CPU and never reaches this
/// budget, however loaded the host; only a child that keeps executing
/// without exiting does. CPU time is the child's process CPU-time clock:
/// all of its own threads, user and system, but not its descendants'. A
/// descendant that keeps executing while the child waits for it is not
/// counted here; the wall backstop catches it.
///
/// The clock is read once when the wait starts (the baseline) and then every
/// [`FINALIZE_CPU_CHECK_INTERVAL`] while the child is still pending. CPU the
/// child spends before the baseline, or after its last sample and before its
/// exit, is never counted: a child that exits within one interval of its
/// last sample is accepted whatever it spent in that interval, up to the
/// interval's length for each of its threads that runs, longer if the parent
/// is descheduled. So the budget refuses a child that keeps executing; it
/// does not measure, or bound, what a teardown that does exit has spent.
/// Exhausting it is a resource-budget refusal, not a proof that the child
/// made no progress: legitimate teardown work (for example, releasing a large
/// private tmpfs) is finite but grows with the state the run left behind.
///
/// Calibration. The child's own CPU from this tier's baseline to its exit was
/// measured directly: read again once the child had become a zombie but was
/// not yet reaped. That snapshot covers the CPU after this tier's last sample
/// and the child's major exit work before that point: releasing its memory,
/// files and namespaces, and the mount teardown that triggers. It does not
/// include what `do_exit` still runs after the child becomes a zombie, or work
/// the kernel defers to its own threads; and a CPU clock read from another
/// process can lag runtime that a tick or scheduler update has not yet
/// accounted. Over 43 runs on one 316-CPU, 1 TiB development host, the most
/// was 0.67 s, 14.9 times below the default. Those runs left up to 96 GiB in
/// the private `/dev/shm`, 100,000 files there, or 1,000 bind mounts, or were
/// long (3,000 processes, 1,000 threads, 300,000 system calls).
///
/// In those runs the cost grew with the state left behind, not with the
/// run's length. The worst rates measured were 17.5 ms per GiB left in
/// `/dev/shm`, 1.8 us per file and 21 us per mount. As a rough linear
/// planning estimate from that one host, unvalidated beyond the sizes
/// measured, those rates put the default near 500 GiB left in `/dev/shm`,
/// millions of files, or hundreds of thousands of mounts. That is not a
/// supported-resource guarantee: mixed workloads and other systems can cost
/// differently. The private `/dev/shm` is capped at half the host's RAM, and
/// a run under a memory limit is capped by that limit as well. A run expected
/// to leave much more state can raise the budget; about 20 ms per GiB left is
/// the same rough estimate.
///
/// An unreadable clock leaves only the wall backstop for the run.
/// `HERMIT_FINALIZE_CPU_BUDGET_MS` overrides it.
const FINALIZE_CPU_BUDGET: Duration = Duration::from_secs(10);
const FINALIZE_CPU_BUDGET_ENV: &str = "HERMIT_FINALIZE_CPU_BUDGET_MS";
/// How often the parent samples the child's CPU time while waiting for its
/// exit. Every slice still observes the exit itself as soon as it happens.
const FINALIZE_CPU_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Test-only: the container child sleeps this many milliseconds after
/// publishing its result, so the parent's finalize budget can be exercised.
/// Read in the child from the hermit process's environment, never from the
/// guest's; an unset or unparsable value means no stall.
const STALL_AFTER_PUBLICATION_ENV: &str = "HERMIT_INTERNAL_STALL_AFTER_PUBLICATION_MS";
/// Test-only: the container child spins for this many milliseconds of its own
/// CPU time after publishing its result, so the parent's CPU budget can be
/// exercised. Read like [`STALL_AFTER_PUBLICATION_ENV`].
const SPIN_AFTER_PUBLICATION_ENV: &str = "HERMIT_INTERNAL_SPIN_AFTER_PUBLICATION_MS";

/// Temporary dual-pin shim: `StartupOwnedFailure::AfterClone.run` is a
/// plain `OwnedFinalization` at the currently pinned Reverie and a
/// `Box<OwnedFinalization>` after the mount-failure change, while
/// `OwnedFinalize::Failed.cleanup` is unboxed in both. The repin
/// follow-up deletes this trait and restores the explicit `*run`.
trait IntoOwnedFinalization<T> {
    fn into_owned_finalization(self) -> OwnedFinalization<T>;
}

impl<T> IntoOwnedFinalization<T> for OwnedFinalization<T> {
    fn into_owned_finalization(self) -> OwnedFinalization<T> {
        self
    }
}

impl<T> IntoOwnedFinalization<T> for Box<OwnedFinalization<T>> {
    fn into_owned_finalization(self) -> OwnedFinalization<T> {
        *self
    }
}

/// Both tiers of the wait for a published child's exit.
#[derive(Clone, Copy, Debug)]
struct FinalizeBudgets {
    /// Outer tier: wall-clock backstop, applied before and after cancelling.
    wall: Duration,
    /// Inner tier: CPU time the child may consume after publication.
    cpu: Duration,
}

impl FinalizeBudgets {
    /// The budgets for this invocation, refusing a malformed override rather
    /// than silently falling back to a default.
    fn from_env() -> Result<Self, Error> {
        Ok(Self {
            wall: budget_from_env(FINALIZE_BUDGET_ENV, FINALIZE_BUDGET)?,
            cpu: budget_from_env(FINALIZE_CPU_BUDGET_ENV, FINALIZE_CPU_BUDGET)?,
        })
    }
}

/// The deadlines of one finalize wait, fixed when it starts: the backstop,
/// one `wall` later, and the end, one more `wall` after that. No wait gets a
/// deadline after `end`, whichever path reaches it: the one cancellation,
/// after either tier's stop (the CPU tier can stop as late as the backstop),
/// or the one further wait for a failure that settled before its child was
/// reaped. Returning can still happen after `end` if the host deschedules
/// the parent; the cap is on the deadlines handed out.
#[derive(Clone, Copy, Debug)]
struct FinalizeDeadlines {
    backstop: Instant,
    end: Instant,
    wall: Duration,
}

impl FinalizeDeadlines {
    fn starting(now: Instant, wall: Duration) -> Self {
        Self {
            backstop: now + wall,
            end: now + wall + wall,
            wall,
        }
    }

    /// The deadline of a wait that starts at `now`, after the backstop or
    /// after a cancellation: one more `wall`, but never past `end`.
    fn later_wait(&self, now: Instant) -> Instant {
        (now + self.wall).min(self.end)
    }
}

fn budget_from_env(name: &str, default: Duration) -> Result<Duration, Error> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(default);
    };
    let millis = raw
        .to_str()
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{name}={} is not a positive number of milliseconds",
                raw.to_string_lossy()
            )
        })?;
    Ok(Duration::from_millis(millis))
}

/// The CPU time (user and system, every thread) process `pid` has consumed,
/// from its process CPU-time clock. `None` when the clock cannot be read,
/// for example once the process has been reaped.
fn process_cpu_time(pid: i32) -> Option<Duration> {
    let mut clock: libc::clockid_t = 0;
    // SAFETY: clock_getcpuclockid writes one clockid_t through the pointer.
    if unsafe { libc::clock_getcpuclockid(pid, &mut clock) } != 0 {
        return None;
    }
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec through the pointer.
    if unsafe { libc::clock_gettime(clock, &mut now) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

/// Why the parent stopped waiting for a published child, when it did.
#[derive(Debug)]
enum FinalizeStop {
    /// The inner tier: the child kept executing after publication.
    CpuBudget { consumed: Duration },
    /// The outer tier: the wall backstop elapsed; what each of the child's
    /// threads was doing just before the cancellation.
    WallBackstop { threads: String },
}

/// What each thread of process `pid` is doing, from /proc: its scheduler
/// state, the kernel function it waits in (wchan) and whether it has entered
/// exit (PF_EXITING). A thread in state D that has entered exit is waiting in
/// the kernel's own teardown, which no cancellation can shorten. "not in
/// exit" means only that the thread has not begun its exit: it may be
/// running, or blocked in a system call. A thread whose /proc entry cannot be
/// read is left out, and an unreadable wait channel is shown as "-".
fn describe_threads(pid: i32) -> String {
    const PF_EXITING: u64 = 0x4;
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return format!("/proc/{pid}/task unreadable");
    };
    let mut threads: Vec<String> = tasks
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            // Fields after the parenthesised command: state is field 3,
            // flags is field 9 (proc_pid_stat(5)).
            let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
            let flags: u64 = fields.get(6)?.parse().ok()?;
            let wchan = std::fs::read_to_string(entry.path().join("wchan")).unwrap_or_default();
            let wchan = match wchan.trim() {
                "" | "0" => "-",
                name => name,
            };
            Some(format!(
                "thread {} state {} wchan {wchan} {}",
                entry.file_name().to_string_lossy(),
                fields.first()?,
                if flags & PF_EXITING != 0 {
                    "in exit"
                } else {
                    "not in exit"
                }
            ))
        })
        .collect();
    threads.sort();
    if threads.is_empty() {
        format!("no thread of {pid} readable")
    } else {
        threads.join("; ")
    }
}

/// A published child whose exit the finalize wait drives: [`ReverieChild`]
/// in Hermit, and a scripted child on a fake clock in the unit tests, so the
/// tiers' deadlines are tested without wall time.
trait PublishedChild: Sized {
    /// The settled outcome: the child completed, or failed.
    type Settled;
    /// Waits until `deadline` for the child's exit; `Err` returns the child,
    /// still pending.
    fn wait_until(self, deadline: Instant) -> Result<Self::Settled, Self>;
    /// Cancels the child and waits until `deadline` for its exit. The outcome
    /// is final: a child still unreaped at `deadline` is reported as such.
    fn cancel_until(self, deadline: Instant) -> Self::Settled;
    /// The child's own CPU time so far ([`FINALIZE_CPU_BUDGET`]), or `None`
    /// when its clock cannot be read.
    fn cpu_time(&self) -> Option<Duration>;
    /// What each of the child's threads is doing, for the wall backstop.
    fn threads(&self) -> String;
}

/// A published container child in Reverie's ownership: the deferred run
/// before its first wait, the pending finalization after it.
struct ReverieChild<T> {
    owner: ReverieOwner<T>,
    pid: i32,
}

enum ReverieOwner<T> {
    Published(OwnedDeferredContainerRun<T>),
    Pending(OwnedFinalization<T>),
}

impl<T> PublishedChild for ReverieChild<T> {
    type Settled = OwnedFinalize<T>;

    fn wait_until(self, deadline: Instant) -> Result<OwnedFinalize<T>, Self> {
        let pid = self.pid;
        let outcome = match self.owner {
            ReverieOwner::Published(run) => run.finalize_until(deadline),
            ReverieOwner::Pending(cleanup) => cleanup.retry_until(deadline),
        };
        match outcome {
            OwnedFinalize::Pending(cleanup) => Err(Self {
                owner: ReverieOwner::Pending(cleanup),
                pid,
            }),
            settled => Ok(settled),
        }
    }

    fn cancel_until(self, deadline: Instant) -> OwnedFinalize<T> {
        match self.owner {
            ReverieOwner::Published(run) => run.cancel_until(deadline),
            ReverieOwner::Pending(cleanup) => cleanup.cancel_until(deadline),
        }
    }

    fn cpu_time(&self) -> Option<Duration> {
        process_cpu_time(self.pid)
    }

    fn threads(&self) -> String {
        describe_threads(self.pid)
    }
}

/// A failure that settled before its child was reaped (a failed acquisition,
/// lingering workers) is waited for once more, until `deadline`, keeping its
/// original failure; any other outcome stands as it is.
fn settle_owned_failure<T>(settled: OwnedFinalize<T>, deadline: Instant) -> OwnedFinalize<T> {
    match settled {
        OwnedFinalize::Failed { cause, cleanup }
            if matches!(
                cleanup.cleanup().observation(),
                ChildCleanupObservation::Reaped(_)
                    | ChildCleanupObservation::ExitedWithoutWaitStatus
            ) =>
        {
            OwnedFinalize::Failed { cause, cleanup }
        }
        OwnedFinalize::Failed { cleanup, .. } => cleanup.retry_until(deadline),
        other => other,
    }
}

/// How the tiered wait for a published child ended.
enum Finalized<C: PublishedChild> {
    /// The child completed or failed by itself.
    Settled(C::Settled),
    /// A tier stopped waiting; the child is still pending, for [`finish`] to
    /// cancel.
    Stopped(C, FinalizeStop),
}

/// Waits for a published child's actual exit in two tiers: the inner tier
/// stops once the child's CPU time since the wait began exceeds `budgets.cpu`
/// (a suspected livelock), and the outer tier stops at `deadlines.backstop`
/// (a hang). Neither cancels: both return the still-pending child, so the one
/// cancellation is [`finish`]'s. Every slice ends at the backstop at the
/// latest and observes the exit as soon as it happens; a slow teardown that
/// consumes no CPU is simply waited for. `now` is the clock.
fn wait_in_tiers<C: PublishedChild>(
    child: C,
    budgets: FinalizeBudgets,
    deadlines: FinalizeDeadlines,
    now: &impl Fn() -> Instant,
) -> Finalized<C> {
    let next_slice = |at: Instant| (at + FINALIZE_CPU_CHECK_INTERVAL).min(deadlines.backstop);
    // A clock that cannot be read leaves only the outer tier for this run;
    // it never stops the wait by itself.
    let published_cpu = child.cpu_time();
    let mut child = match child.wait_until(next_slice(now())) {
        Ok(settled) => return Finalized::Settled(settled),
        Err(pending) => pending,
    };
    loop {
        let consumed = published_cpu
            .zip(child.cpu_time())
            .map(|(start, at)| at.saturating_sub(start));
        if let Some(consumed) = consumed.filter(|consumed| *consumed > budgets.cpu) {
            return Finalized::Stopped(child, FinalizeStop::CpuBudget { consumed });
        }
        if now() >= deadlines.backstop {
            let threads = child.threads();
            return Finalized::Stopped(child, FinalizeStop::WallBackstop { threads });
        }
        child = match child.wait_until(next_slice(now())) {
            Ok(settled) => return Finalized::Settled(settled),
            Err(pending) => pending,
        };
    }
}

/// Ends the finalize wait with at most ONE cancellation and no deadline past
/// `deadlines.end`. A tier's stop cancels the still-pending child once, until
/// [`FinalizeDeadlines::later_wait`], and that outcome is final: a child the
/// cancellation leaves unreaped is reported, not retried. A settled outcome
/// goes through `settle` (once, under the same deadline); a successful wait
/// never cancels.
fn finish<C: PublishedChild>(
    first: Finalized<C>,
    deadlines: FinalizeDeadlines,
    now: &impl Fn() -> Instant,
    settle: impl FnOnce(C::Settled, Instant) -> C::Settled,
) -> (C::Settled, Option<FinalizeStop>) {
    match first {
        Finalized::Settled(settled) => (settle(settled, deadlines.later_wait(now())), None),
        Finalized::Stopped(child, stop) => {
            (child.cancel_until(deadlines.later_wait(now())), Some(stop))
        }
    }
}

/// Test hook for [`SPIN_AFTER_PUBLICATION_ENV`]: executes until this thread
/// has consumed `amount` of CPU time.
fn spin_for_cpu_time(amount: Duration) {
    let thread_cpu = || {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes one timespec through the pointer.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    };
    let start = thread_cpu();
    while thread_cpu().saturating_sub(start) < amount {
        std::hint::spin_loop();
    }
}
const RETAINED_OWNER_REMEDY: &str = "Stop the affected run through its process supervisor, \
    confirm its entire child tree has stopped, then start a fresh Hermit process; \
    retrying in this process cannot release the retained owner.";
static RETAINED: AtomicBool = AtomicBool::new(false);
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
thread_local! {
    // Deliberate CLI retention, including on origin-thread exit. These owners
    // require process supervision; there is no detached reaper or generic exit.
    static OWNERS: RefCell<ManuallyDrop<Vec<Box<dyn Any>>>> =
        const { RefCell::new(ManuallyDrop::new(Vec::new())) };
}

#[derive(Debug)]
pub(super) struct ParentCleanupUnconfirmed {
    key: u64,
    pid: i32,
    observation: ChildCleanupObservation,
    cause: Option<OwnedRunFailure>,
    reported_kind: Option<hermit::FailureKind>,
    resources: String,
    primary_display: Option<String>,
}

impl ParentCleanupUnconfirmed {
    fn context(mut self, primary: Error) -> Error {
        // The copied headline is display-only. Keep the original typed error
        // underneath this typed retention context for classification/downcasts.
        self.primary_display = Some(primary.to_string());
        // Not `eprintln!`, which panics when stderr's reader has gone (EPIPE)
        // and would replace the primary failure's status with 101.
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "HERMIT_CLEANUP_UNCONFIRMED: {self}");
        primary.context(self)
    }
}

impl std::fmt::Display for ParentCleanupUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(primary) = &self.primary_display {
            write!(f, "{primary}; ")?;
        }
        write!(
            f,
            "container cleanup unconfirmed (retained owner {}, child {}, observation {:?}, original owner failure {:?}, reported primary {:?}); keep backing resources: {}; {RETAINED_OWNER_REMEDY}",
            self.key, self.pid, self.observation, self.cause, self.reported_kind, self.resources
        )
    }
}
impl std::error::Error for ParentCleanupUnconfirmed {}

/// Only the CLI init owns this fallback. Reverie drops it after flushing and
/// closing the serialized error. _exit is a process/group exit; a raw clone
/// callback's ordinary return would exit only its current thread.
struct PublishedFailureExit {
    unresolved: bool,
    _alarm: Option<super::run_timeout::RunTimeoutFallback>,
}
impl Drop for PublishedFailureExit {
    fn drop(&mut self) {
        // Reverie drops this only after the result is flushed and closed, so a
        // stall here is a stall after publication.
        if let Some(millis) = std::env::var(STALL_AFTER_PUBLICATION_ENV)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
        {
            std::thread::sleep(Duration::from_millis(millis));
        }
        if let Some(millis) = std::env::var(SPIN_AFTER_PUBLICATION_ENV)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
        {
            spin_for_cpu_time(Duration::from_millis(millis));
        }
        if self.unresolved {
            unsafe { libc::_exit(125) }
        }
        if super::container::exits_init_after_publication() {
            // The result is encoded, flushed and closed. An unwind still means
            // publication failed, never a success.
            let status = if std::thread::panicking() { 125 } else { 0 };
            unsafe { libc::_exit(status) }
        }
    }
}

#[derive(Debug)]
struct RejectSuccess;
impl<'de> Deserialize<'de> for RejectSuccess {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom(
            "a failed child cannot publish a success value",
        ))
    }
}

/// Never deserialize T from a failed owner. Accept only this same-image error
/// envelope, completely consumed, with an explicit unresolved-owner diagnostic.
fn decode_failed_error(bytes: &[u8]) -> Option<SerializableError> {
    let (decoded, used) = bincode::serde::decode_from_slice::<
        Result<Result<RejectSuccess, SerializableError>, StartupError>,
        _,
    >(bytes, bincode::config::legacy())
    .ok()?;
    match decoded {
        Ok(Err(error)) if used == bytes.len() && error.cleanup_stage().is_some() => Some(error),
        _ => None,
    }
}

fn retain<T: 'static, F: 'static>(
    run: OwnedFinalization<T>,
    factory: F,
    resources: String,
    cause: OwnedRunFailure,
) -> ParentCleanupUnconfirmed {
    let pid = run.cleanup().child_pid().as_raw();
    let observation = run.cleanup().observation();
    retain_owned(run, factory, resources, pid, observation, Some(cause), None)
}

// Complete has already consumed its original successful wait. Retain its actual
// receipt/bytes or decode refusal with the same factory, without inventing a live
// wait owner. Failed/Pending retain their original OwnedFinalization instead.
fn retain_owned<T: 'static, F: 'static>(
    owner: T,
    factory: F,
    resources: String,
    pid: i32,
    observation: ChildCleanupObservation,
    cause: Option<OwnedRunFailure>,
    reported_kind: Option<hermit::FailureKind>,
) -> ParentCleanupUnconfirmed {
    let diagnostic = ParentCleanupUnconfirmed {
        key: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
        pid,
        observation,
        cause,
        reported_kind,
        resources,
        primary_display: None,
    };
    RETAINED.store(true, Ordering::Release);
    OWNERS.with(|owners| owners.borrow_mut().push(Box::new((owner, factory))));
    diagnostic
}

/// On success return the original parent guards, allowing record -> replay to
/// move them onward. On unresolved failure retain the factory, guards, original
/// wait and exact bytes together. `private_pid_namespace` is a caller-supplied
/// fact about the actual Container configuration, never inferred from PID == 1.
pub(super) fn run<G, F, T>(
    container: &mut Container,
    guards: G,
    resources: String,
    private_pid_namespace: bool,
    site: &'static str,
    timeout: Option<Duration>,
    work: F,
) -> Result<(T, G), Error>
where
    G: 'static,
    F: FnMut(&mut G) -> Result<T, Error> + 'static,
    T: Serialize + DeserializeOwned + 'static,
{
    let budgets = FinalizeBudgets::from_env()?;
    if RETAINED.load(Ordering::Acquire) {
        anyhow::bail!(
            "a prior CLI container owner is unresolved; backing resources remain retained; {RETAINED_OWNER_REMEDY}"
        );
    }
    // Probe the host's `/proc/<pid>/mem` forced-write policy here, from the
    // host's own `/proc`, before the clone: the container's `/proc` may be
    // the read-only fallback, and the child inherits the answer for every
    // launch it makes (`hermit::proc_mem_probe`). Every CLI container is
    // cloned here: run, record, replay and verification alike.
    hermit::proc_mem_probe::arm();
    // Hold an `O_CLOEXEC` handle to the outer host `/proc` before cloning into
    // a new PID namespace so container PID 1 (Detcore / GlobalState) can prove
    // Hermit's own supervisor PID/TIDs in any pre-existing outer `proc` bind
    // mount (`WalkedIdentity::OuterProcfs`, #4071). `O_CLOEXEC` ensures no
    // exec'd guest ever inherits this handle.
    let outer_proc = if private_pid_namespace {
        match std::fs::File::open("/proc") {
            Ok(file) => Some(file),
            Err(err) => {
                tracing::warn!(
                    "could not open pre-namespace /proc before cloning container ({err}); \
                     pre-existing outer procfs bind mounts will fail closed"
                );
                None
            }
        }
    } else {
        None
    };
    let state = Rc::new(RefCell::new((guards, work, outer_proc)));
    let mut factory = {
        let state = Rc::clone(&state);
        move || {
            let mut alarm = None;
            let result = super::container::catch_child_panic_at(site, || {
                super::container::stall_container_init_before_arming_if_asked();
                super::container::arm_container_init_guards().map_err(Error::from)?;
                if let Some(limit) = timeout {
                    let after = limit
                        .checked_add(super::run_timeout::RUN_TIMEOUT_UNWIND_GRACE)
                        .ok_or_else(|| anyhow::anyhow!("--timeout grace overflow"))?;
                    alarm = Some(super::run_timeout::RunTimeoutFallback::arm(after)?);
                }
                let mut state = state.borrow_mut();
                let (guards, work, outer_proc) = &mut *state;
                if let Some(dir) = outer_proc.take() {
                    detcore::set_outer_proc_root(dir);
                }
                work(guards)
            });
            let unresolved = result
                .as_ref()
                .err()
                .is_some_and(|e| e.cleanup_stage().is_some());
            if result
                .as_ref()
                .err()
                .is_some_and(|e| e.kind() == hermit::FailureKind::RunTimeout)
            {
                super::run_timeout::stall_the_unwind_if_asked();
            }
            (
                result,
                PublishedFailureExit {
                    unresolved,
                    _alarm: alarm,
                },
            )
        }
    };
    // A virtual-timeout note an earlier child left is not this child's
    // (`classify_container_result`), nor is a replay refusal note or a
    // choice-protocol note.
    super::terminal_outcome_note::clear();
    super::replay_refusal_note::clear();
    super::choice_internal_note::clear();
    // The container init inherits this at clone, and it covers the setup Reverie
    // runs before the factory above can arm the init's own handlers.
    let stop_signal_bridge = super::container::ContainerInitStopSignalBridge::install()?;
    let started = container.checked_run_with_deferred_drop_owned(&mut factory);
    drop(stop_signal_bridge);
    let deadlines = FinalizeDeadlines::starting(Instant::now(), budgets.wall);
    let (first, child_pid) = match started {
        Ok(run) => {
            let pid = run.cleanup().child_pid().as_raw();
            let child = ReverieChild {
                owner: ReverieOwner::Published(run),
                pid,
            };
            (wait_in_tiers(child, budgets, deadlines, &Instant::now), pid)
        }
        Err(StartupOwnedFailure::BeforeClone { cause }) => return Err(Error::new(cause)),
        Err(StartupOwnedFailure::AfterClone { cause, run }) => {
            let pid = run.cleanup().child_pid().as_raw();
            (
                Finalized::Settled(OwnedFinalize::Failed {
                    cause,
                    cleanup: run.into_owned_finalization(),
                }),
                pid,
            )
        }
    };
    // At most ONE cancellation, and no deadline past two backstops (`finish`).
    let (final_result, stop) = finish(first, deadlines, &Instant::now, settle_owned_failure);
    match final_result {
        OwnedFinalize::Complete(result) => {
            let status = result.status();
            // Decoding consumes the receipt. Keep the exact frame when a
            // no-namespace error could require retention after that decode.
            let original_bytes = (!private_pid_namespace).then(|| result.encoded_bytes().to_vec());
            let decoded = match result.decode() {
                Ok(value) => value,
                Err(failure) => {
                    let cause = failure.cause();
                    let primary = anyhow::anyhow!(
                        "container result decode refused: {:?}: {:?}",
                        cause,
                        failure.detail()
                    );
                    if !private_pid_namespace {
                        let retained = retain_owned(
                            failure,
                            factory,
                            resources,
                            child_pid,
                            ChildCleanupObservation::Reaped(status),
                            Some(cause),
                            None,
                        );
                        return Err(retained.context(primary));
                    }
                    return Err(primary);
                }
            };
            // Actual successful wait is required before ordinary decoding, but
            // only a successful workload promises it settled its own workers.
            // A reported error is not proof of no-namespace tree retirement.
            let value = match decoded {
                Ok(value) => value,
                Err(reported) => {
                    let kind = reported.kind();
                    let primary =
                        super::container::classify_container_result::<()>(Ok(Err(reported)))
                            .expect_err("an error envelope remains an error");
                    if !private_pid_namespace {
                        let retained = retain_owned(
                            (status, original_bytes),
                            factory,
                            resources,
                            child_pid,
                            ChildCleanupObservation::Reaped(status),
                            None,
                            Some(kind),
                        );
                        return Err(retained.context(primary));
                    }
                    return Err(primary);
                }
            };
            drop(factory);
            let state = Rc::try_unwrap(state)
                .ok()
                .expect("the original factory was dropped");
            let (guards, _, _) = state.into_inner();
            Ok((value, guards))
        }
        OwnedFinalize::Pending(cleanup) => {
            let cause = cleanup.failure().unwrap_or(OwnedRunFailure::Cancelled);
            let retained = retain(cleanup, factory, resources, cause);
            eprintln!("HERMIT_CLEANUP_UNCONFIRMED: {retained}");
            Err(Error::new(retained))
        }
        OwnedFinalize::Failed { cause, cleanup } => {
            let observation = cleanup.cleanup().observation();
            let reported = if cleanup.result_eof()
                && observation == ChildCleanupObservation::Reaped(ExitStatus::Exited(125))
                && cause == OwnedRunFailure::ChildStatus(ExitStatus::Exited(125))
            {
                decode_failed_error(cleanup.provisional_bytes())
            } else {
                None
            };
            let actual_exit = matches!(observation, ChildCleanupObservation::Reaped(_));
            // A direct-child exit never proves arbitrary descendant retirement;
            // an absent/malformed frame cannot strengthen that evidence.
            let must_retain = !actual_exit || !private_pid_namespace;
            let primary = if let Some(error) = reported {
                eprintln!(
                    "HERMIT_CLEANUP_UNCONFIRMED: backend phase {:?}; namespace retirement observed={}; no backend/recorder cleanup success is claimed",
                    error.cleanup_stage(),
                    private_pid_namespace && actual_exit
                );
                super::container::classify_container_result::<()>(Ok(Err(error)))
                    .expect_err("an error envelope remains an error")
            } else {
                match observation {
                    ChildCleanupObservation::Reaped(status)
                        if matches!(
                            cause,
                            OwnedRunFailure::ChildStatus(_)
                                | OwnedRunFailure::Startup(StartupError::MissingResult)
                        ) && !status.success() =>
                    {
                        super::container::classify_container_result::<()>(Err(
                            RunError::ExitStatus(status),
                        ))
                        .expect_err("an abnormal child status remains an error")
                    }
                    // Name the budget: this child published its result and
                    // then did not exit in time, so hermit killed it. Without
                    // the budget in the message it reads as a guest SIGKILL.
                    _ if cause == OwnedRunFailure::Cancelled && cleanup.result_eof() => match &stop
                    {
                        Some(FinalizeStop::CpuBudget { consumed }) => anyhow::anyhow!(
                            "container child published its result but kept executing \
                                 without exiting: it consumed {consumed:?} of CPU time after \
                                 publishing, more than the {:?} finalize CPU budget \
                                 ({FINALIZE_CPU_BUDGET_ENV} overrides it), so hermit cancelled it \
                                 and discarded the published result; this error is a \
                                 resource-budget refusal (suspected teardown livelock), not \
                                 proof that the teardown made no progress, and says nothing \
                                 about the guest's own outcome; actual child: {observation:?}",
                            budgets.cpu
                        ),
                        _ => {
                            let threads = match &stop {
                                Some(FinalizeStop::WallBackstop { threads }) => threads.as_str(),
                                _ => "not sampled",
                            };
                            anyhow::anyhow!(
                                "container child published its result but did not exit \
                                     within the {:?} finalize budget ({FINALIZE_BUDGET_ENV} \
                                     overrides it), so hermit cancelled it and discarded the \
                                     published result; this error reports a teardown stall and \
                                     says nothing about the guest's own outcome; child threads \
                                     before the cancellation: {threads}; actual child: \
                                     {observation:?}",
                                budgets.wall
                            )
                        }
                    },
                    _ => anyhow::anyhow!(
                        "container result failed: {cause:?}; actual child: {observation:?}"
                    ),
                }
            };
            if must_retain {
                let retained = retain(cleanup, factory, resources, cause);
                // The original primary remains downcastable; the retained-owner
                // context cannot rename a timeout, signal, or child exit.
                Err(retained.context(primary))
            } else {
                drop(cleanup);
                drop(factory);
                Err(primary)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// One call the finalize wait made on a [`ScriptedChild`], with its deadline.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Wait(Instant),
        Cancel(Instant),
        Settle(Instant),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Scripted {
        Exited,
        CancelledUnreaped,
        FailedUnreaped,
    }

    /// A published child on a fake clock. It settles as `settles_as` at
    /// `exits_at` (never when `None`); its own CPU clock reads
    /// `cpu_after(time since start)`, where `None` is a clock that can't be
    /// read; a wait lasts until its deadline (a wait already due still takes
    /// 1 ms) and observes a settlement at the deadline itself; and it
    /// survives a cancellation until the cancellation's deadline, as a child
    /// held in the kernel's teardown does. Every call and every CPU-clock
    /// read is logged, so the tests pin the sampling schedule itself rather
    /// than only where a wait happened to stop.
    struct ScriptedChild {
        clock: Rc<Cell<Instant>>,
        start: Instant,
        exits_at: Option<Instant>,
        settles_as: Scripted,
        cpu_after: Box<dyn Fn(Duration) -> Option<Duration>>,
        log: Rc<RefCell<Vec<Call>>>,
        cpu_reads: Rc<RefCell<Vec<Instant>>>,
    }

    impl PublishedChild for ScriptedChild {
        type Settled = Scripted;

        fn wait_until(self, deadline: Instant) -> Result<Scripted, Self> {
            self.log.borrow_mut().push(Call::Wait(deadline));
            assert!(
                self.log.borrow().len() < 100_000,
                "the finalize wait never stopped"
            );
            let now = self.clock.get();
            match self.exits_at {
                Some(at) if at <= deadline.max(now) => {
                    self.clock.set(now.max(at));
                    Ok(self.settles_as)
                }
                _ => {
                    self.clock.set(deadline.max(now + Duration::from_millis(1)));
                    Err(self)
                }
            }
        }

        fn cancel_until(self, deadline: Instant) -> Scripted {
            self.log.borrow_mut().push(Call::Cancel(deadline));
            self.clock.set(self.clock.get().max(deadline));
            Scripted::CancelledUnreaped
        }

        fn cpu_time(&self) -> Option<Duration> {
            self.cpu_reads.borrow_mut().push(self.clock.get());
            (self.cpu_after)(self.clock.get() - self.start)
        }

        fn threads(&self) -> String {
            "thread 1 state S wchan - not in exit".to_string()
        }
    }

    struct Script {
        start: Instant,
        clock: Rc<Cell<Instant>>,
        log: Rc<RefCell<Vec<Call>>>,
        cpu_reads: Rc<RefCell<Vec<Instant>>>,
        deadlines: FinalizeDeadlines,
        budgets: FinalizeBudgets,
    }

    impl Script {
        fn new(wall: Duration, cpu: Duration) -> Self {
            let start = Instant::now();
            Self {
                start,
                clock: Rc::new(Cell::new(start)),
                log: Rc::new(RefCell::new(Vec::new())),
                cpu_reads: Rc::new(RefCell::new(Vec::new())),
                deadlines: FinalizeDeadlines::starting(start, wall),
                budgets: FinalizeBudgets { wall, cpu },
            }
        }

        fn child(
            &self,
            exits_after: Option<Duration>,
            cpu_after: impl Fn(Duration) -> Duration + 'static,
        ) -> ScriptedChild {
            self.child_with_cpu_clock(exits_after, move |elapsed| Some(cpu_after(elapsed)))
        }

        fn child_with_cpu_clock(
            &self,
            exits_after: Option<Duration>,
            cpu_after: impl Fn(Duration) -> Option<Duration> + 'static,
        ) -> ScriptedChild {
            ScriptedChild {
                clock: Rc::clone(&self.clock),
                start: self.start,
                exits_at: exits_after.map(|after| self.start + after),
                settles_as: Scripted::Exited,
                cpu_after: Box::new(cpu_after),
                log: Rc::clone(&self.log),
                cpu_reads: Rc::clone(&self.cpu_reads),
            }
        }

        /// The exact schedule, as offsets in milliseconds: the deadline of
        /// every wait, and when the CPU clock was read.
        fn assert_schedule(&self, waits: &[u64], reads: &[u64]) {
            let ms = |at: Instant| (at - self.start).as_millis() as u64;
            let waited: Vec<_> = self
                .calls()
                .into_iter()
                .filter_map(|c| match c {
                    Call::Wait(deadline) => Some(ms(deadline)),
                    _ => None,
                })
                .collect();
            assert_eq!(waited, waits, "waits");
            let read: Vec<_> = self.cpu_reads.borrow().iter().map(|at| ms(*at)).collect();
            assert_eq!(read, reads, "CPU reads");
        }

        /// The tiered wait and `finish`, as `run` drives them.
        fn finalize(&self, child: ScriptedChild) -> (Scripted, Option<FinalizeStop>) {
            let now = || self.clock.get();
            let first = wait_in_tiers(child, self.budgets, self.deadlines, &now);
            let log = Rc::clone(&self.log);
            finish(first, self.deadlines, &now, move |settled, deadline| {
                log.borrow_mut().push(Call::Settle(deadline));
                settled
            })
        }

        fn calls(&self) -> Vec<Call> {
            self.log.borrow().clone()
        }

        fn cancels(&self) -> Vec<Instant> {
            self.calls()
                .into_iter()
                .filter_map(|call| match call {
                    Call::Cancel(deadline) => Some(deadline),
                    _ => None,
                })
                .collect()
        }
    }

    fn assert_wall_stop(stop: &Option<FinalizeStop>) {
        assert!(
            matches!(stop, Some(FinalizeStop::WallBackstop { .. })),
            "{stop:?}"
        );
    }
    fn cpu_consumed(stop: Option<FinalizeStop>) -> Duration {
        let Some(FinalizeStop::CpuBudget { consumed }) = stop else {
            panic!("the CPU tier did not stop the wait: {stop:?}");
        };
        consumed
    }
    /// A CPU clock reading `before`, then `after` from `at`.
    fn cpu_jump(at_ms: u64, before: Duration, after: Duration) -> impl Fn(Duration) -> Duration {
        move |elapsed| {
            if elapsed >= Duration::from_millis(at_ms) {
                after
            } else {
                before
            }
        }
    }

    /// The deadline of the wall tier, without wall time: a child that never
    /// exits and spends no CPU is waited for in slices that never outlast
    /// the backstop, stopped exactly at it, and cancelled once, until the end
    /// of the second backstop. With the 500 ms of the cli test's override, a
    /// wait that ran 25 s while reporting the 500 ms budget fails here.
    #[test]
    fn the_wall_tier_stops_at_the_backstop_and_cancels_once() {
        let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
        let child = script.child(None, |_| Duration::ZERO);
        let (outcome, stop) = script.finalize(child);
        assert_wall_stop(&stop);
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        script.assert_schedule(&[100, 200, 300, 400, 500], &[0, 100, 200, 300, 400, 500]);
        assert_eq!(
            script.calls().last(),
            Some(&Call::Cancel(script.deadlines.end))
        );
        assert_eq!(script.cancels().len(), 1);
    }

    /// The same wall tier stops at the backstop to the slice: the stop is
    /// observed at the backstop, not after it.
    #[test]
    fn the_wall_tier_stops_at_the_first_observation_of_the_backstop() {
        let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
        let now = || script.clock.get();
        let first = wait_in_tiers(
            script.child(None, |_| Duration::ZERO),
            script.budgets,
            script.deadlines,
            &now,
        );
        assert!(matches!(
            first,
            Finalized::Stopped(_, FinalizeStop::WallBackstop { .. })
        ));
        assert_eq!(
            script.clock.get() - script.start,
            Duration::from_millis(500),
            "the wall tier stopped {:?} after publication, not at its 500ms backstop",
            script.clock.get() - script.start
        );
    }

    /// The CPU tier stops a child that keeps executing, and the caller
    /// cancels it once: its unreaped outcome is final, never retried, and the
    /// cancellation's deadline is exactly one backstop after the stop.
    #[test]
    fn a_cpu_stop_cancels_once_and_its_unreaped_outcome_is_final() {
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        // One thread spinning: CPU time grows with the clock.
        let child = script.child(None, |elapsed| elapsed);
        let (outcome, stop) = script.finalize(child);
        let Some(FinalizeStop::CpuBudget { consumed }) = stop else {
            panic!("the CPU tier did not stop the wait: {stop:?}");
        };
        // Equal to the budget at 10s, so the stop is one slice later.
        assert_eq!(consumed, Duration::from_millis(10_100));
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        let calls = script.calls();
        assert!(
            matches!(calls.last(), Some(Call::Cancel(_))),
            "nothing may follow the cancellation: {:?}",
            &calls[calls.len().saturating_sub(3)..]
        );
        // One backstop after the stop, not `end` at 600s.
        assert_eq!(
            script.cancels(),
            vec![script.start + Duration::from_millis(310_100)]
        );
        assert!(!calls.iter().any(|call| matches!(call, Call::Settle(_))));
    }

    /// The longest path the review found: the CPU tier stops at the backstop
    /// itself (its check comes first), and the child survives the
    /// cancellation. The cancellation still ends at two backstops, and
    /// nothing follows it; before, a retry added a third backstop (900 s).
    #[test]
    fn a_cpu_stop_at_the_backstop_still_ends_within_two_backstops() {
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        let child = script.child(None, |elapsed| {
            if elapsed >= Duration::from_secs(300) {
                Duration::from_secs(11)
            } else {
                Duration::ZERO
            }
        });
        let (outcome, stop) = script.finalize(child);
        assert!(
            matches!(stop, Some(FinalizeStop::CpuBudget { .. })),
            "{stop:?}"
        );
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        assert_eq!(script.cancels(), vec![script.deadlines.end]);
        assert_eq!(
            script.clock.get() - script.start,
            Duration::from_secs(600),
            "the whole wait must end at two backstops"
        );
        assert!(matches!(script.calls().last(), Some(Call::Cancel(_))));
    }

    /// A child that exits within its slices settles without a stop or a
    /// cancellation.
    #[test]
    fn a_child_that_exits_settles_without_a_cancellation() {
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        let child = script.child(Some(Duration::from_millis(250)), |_| Duration::ZERO);
        let (outcome, stop) = script.finalize(child);
        assert_eq!(outcome, Scripted::Exited);
        assert!(stop.is_none(), "{stop:?}");
        assert!(script.cancels().is_empty());
    }

    /// A failure settled before its child was reaped (here, as at startup,
    /// before any wait) gets one settlement, until exactly one backstop after
    /// it returned, and no tier's cancellation. What that settlement does is the
    /// production adapter's: `settle_owned_failure` retries the failed owner,
    /// and Reverie's retry of an owner that has already failed cancels it
    /// once, which this scripted settle does not model.
    #[test]
    fn a_failure_settled_before_its_reap_is_waited_for_once_within_the_end() {
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        let now = || script.clock.get();
        let log = Rc::clone(&script.log);
        let (outcome, stop) = finish::<ScriptedChild>(
            Finalized::Settled(Scripted::FailedUnreaped),
            script.deadlines,
            &now,
            move |settled, deadline| {
                log.borrow_mut().push(Call::Settle(deadline));
                settled
            },
        );
        assert_eq!(outcome, Scripted::FailedUnreaped);
        assert!(stop.is_none());
        let calls = script.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        let Call::Settle(deadline) = calls[0] else {
            panic!("{calls:?}");
        };
        // One backstop, not two.
        assert_eq!(deadline, script.start + Duration::from_secs(300));
    }

    /// Only CPU spent after the baseline counts, so a child arriving with
    /// an hour behind it isn't cancelled for that hour. Ignoring the
    /// baseline stops both children at the first sample.
    #[test]
    fn a_nonzero_cpu_baseline_is_subtracted_for_blocked_and_spinning_children() {
        const BASELINE: Duration = Duration::from_secs(3_600);
        // Nine more CPU-seconds, then blocked.
        let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
        let child = script.child(
            None,
            cpu_jump(1, BASELINE, BASELINE + Duration::from_secs(9)),
        );
        let (outcome, stop) = script.finalize(child);
        assert_wall_stop(&stop);
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        assert_eq!(script.cancels(), vec![script.deadlines.end]);

        // Spinning from that baseline reports only the delta.
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        let (outcome, stop) = script.finalize(script.child(None, |elapsed| BASELINE + elapsed));
        assert_eq!(cpu_consumed(stop), Duration::from_millis(10_100));
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        assert_eq!(
            script.cancels(),
            vec![script.start + Duration::from_millis(310_100)]
        );
    }

    /// An unreadable clock leaves only the wall backstop. Treating a
    /// missing baseline as zero would cancel the first child, whose clock
    /// appears later reading an hour.
    #[test]
    fn an_unavailable_cpu_clock_leaves_only_the_wall_backstop() {
        type CpuReader = fn(Duration) -> Option<Duration>;
        let unavailable: [(&str, CpuReader); 3] = [
            ("no baseline", |elapsed| {
                (!elapsed.is_zero()).then_some(Duration::from_secs(3_600) + elapsed)
            }),
            ("no later sample", |elapsed| {
                elapsed.is_zero().then_some(Duration::ZERO)
            }),
            ("no clock at all", |_| None),
        ];
        for (name, cpu) in unavailable {
            let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
            let (outcome, stop) = script.finalize(script.child_with_cpu_clock(None, cpu));
            assert_wall_stop(&stop);
            assert_eq!(outcome, Scripted::CancelledUnreaped, "{name}");
            script.assert_schedule(&[100, 200, 300, 400, 500], &[0, 100, 200, 300, 400, 500]);
            assert_eq!(script.cancels(), vec![script.deadlines.end], "{name}");
        }

        // One missing sample doesn't disable the tier.
        let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
        let child = script.child_with_cpu_clock(None, |elapsed| {
            if elapsed == Duration::from_millis(100) {
                None
            } else if elapsed >= Duration::from_millis(200) {
                Some(Duration::from_secs(11))
            } else {
                Some(Duration::ZERO)
            }
        });
        let (outcome, stop) = script.finalize(child);
        assert_eq!(cpu_consumed(stop), Duration::from_secs(11));
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        script.assert_schedule(&[100, 200], &[0, 100, 200]);
        assert_eq!(
            script.cancels(),
            vec![script.start + Duration::from_millis(700)]
        );
    }

    /// Slices clipped at a 550 ms backstop, one sample after each pending
    /// wait, and CPU equal to the budget left alone. One long wait, an
    /// unclipped slice, or `>=` for `>` each fail here.
    #[test]
    fn cpu_sampling_uses_exact_clipped_slices_and_stops_only_above_the_budget() {
        let script = Script::new(Duration::from_millis(550), Duration::from_secs(10));
        let child = script.child(None, cpu_jump(1, Duration::ZERO, Duration::from_secs(10)));
        let (outcome, stop) = script.finalize(child);
        assert_wall_stop(&stop);
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        script.assert_schedule(
            &[100, 200, 300, 400, 500, 550],
            &[0, 100, 200, 300, 400, 500, 550],
        );
        assert_eq!(script.cancels(), vec![script.deadlines.end]);

        // One millisecond past the budget, first seen at the 300 ms sample.
        let script = Script::new(Duration::from_millis(550), Duration::from_secs(10));
        let child = script.child(None, |elapsed| {
            if elapsed >= Duration::from_millis(300) {
                Duration::from_millis(10_001)
            } else if elapsed.is_zero() {
                Duration::ZERO
            } else {
                Duration::from_secs(10)
            }
        });
        let (outcome, stop) = script.finalize(child);
        assert_eq!(cpu_consumed(stop), Duration::from_millis(10_001));
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        script.assert_schedule(&[100, 200, 300], &[0, 100, 200, 300]);
        assert_eq!(
            script.cancels(),
            vec![script.start + Duration::from_millis(850)]
        );
    }

    /// A settlement wins over a tier stop at the exact boundaries too,
    /// given the child's contract that `wait_until` observes an exit at its
    /// deadline. One millisecond past the backstop is a hang.
    #[test]
    fn exits_at_slice_and_backstop_boundaries_settle_without_a_cancellation() {
        // At a slice end and at the backstop, with CPU far past the budget
        // by then: the exit wins, and it isn't sampled again.
        for (exit, waits, reads, settle) in [
            (100, &[100][..], &[0][..], 600),
            (
                500,
                &[100, 200, 300, 400, 500][..],
                &[0, 100, 200, 300, 400][..],
                1_000,
            ),
        ] {
            let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
            let child = script.child(
                Some(Duration::from_millis(exit)),
                cpu_jump(exit, Duration::ZERO, Duration::from_secs(999)),
            );
            let (outcome, stop) = script.finalize(child);
            assert_eq!(outcome, Scripted::Exited, "exit at {exit}ms");
            assert!(stop.is_none() && script.cancels().is_empty(), "{stop:?}");
            script.assert_schedule(waits, reads);
            assert_eq!(
                script.calls().last(),
                Some(&Call::Settle(script.start + Duration::from_millis(settle)))
            );
        }

        // One millisecond past the backstop, the wall tier stops it.
        let script = Script::new(Duration::from_millis(500), Duration::from_secs(10));
        let (outcome, stop) =
            script.finalize(script.child(Some(Duration::from_millis(501)), |_| Duration::ZERO));
        assert_wall_stop(&stop);
        assert_eq!(outcome, Scripted::CancelledUnreaped);
        script.assert_schedule(&[100, 200, 300, 400, 500], &[0, 100, 200, 300, 400, 500]);
        assert_eq!(script.cancels(), vec![script.deadlines.end]);
    }

    /// An early unreaped failure gets one backstop from when it settled.
    /// It stands for any `Failed` observation the adapter retries,
    /// `Unknown` included; this seam can't construct a Reverie owner.
    #[test]
    fn an_early_unreaped_failure_gets_one_exact_settlement_deadline() {
        let script = Script::new(Duration::from_secs(300), Duration::from_secs(10));
        let mut child = script.child(Some(Duration::from_millis(250)), |_| Duration::ZERO);
        child.settles_as = Scripted::FailedUnreaped;
        let (outcome, stop) = script.finalize(child);
        assert_eq!(outcome, Scripted::FailedUnreaped);
        assert!(stop.is_none(), "{stop:?}");
        assert!(script.cancels().is_empty());
        assert_eq!(script.calls().len(), 4, "three waits, one settlement");
        script.assert_schedule(&[100, 200, 300], &[0, 100, 200]);
        assert_eq!(
            script.clock.get() - script.start,
            Duration::from_millis(250)
        );
        assert_eq!(
            script.calls().last(),
            Some(&Call::Settle(
                script.start + Duration::from_secs(300) + Duration::from_millis(250)
            )),
            "one backstop from the settlement, not two from the start"
        );
    }

    #[test]
    fn no_later_finalize_wait_ends_past_two_backstops() {
        let start = Instant::now();
        let wall = Duration::from_secs(300);
        let deadlines = FinalizeDeadlines::starting(start, wall);
        assert_eq!(deadlines.backstop, start + wall);
        assert_eq!(deadlines.end, start + 2 * wall);
        // Exact, not only capped: always `end` fails the first two rows and
        // never capping fails the last two.
        for (offset, expected) in [
            (Duration::ZERO, wall),
            (wall / 2, wall + wall / 2),
            (wall, 2 * wall),
            (2 * wall, 2 * wall),
            (3 * wall, 2 * wall),
        ] {
            assert_eq!(
                deadlines.later_wait(start + offset),
                start + expected,
                "a wait starting {offset:?} after the finalize wait"
            );
        }
    }

    #[test]
    fn a_cpu_cancellation_at_the_backstop_and_its_retry_end_within_two_backstops() {
        // Deadline algebra only: `finish` never retries a cancellation (the
        // scripted tests above pin that nothing follows it). Even a
        // hypothetical later wait starting at the cancellation's deadline
        // would get no deadline past two backstops.
        let start = Instant::now();
        let wall = Duration::from_secs(300);
        let deadlines = FinalizeDeadlines::starting(start, wall);
        let cancelled = deadlines.later_wait(deadlines.backstop);
        let retried = deadlines.later_wait(cancelled);
        assert!(
            retried <= start + 2 * wall,
            "a hypothetical wait after the cancellation gets a deadline {:?} after the start",
            retried - start
        );
    }

    fn reported(
        kind: hermit::FailureKind,
        stage: Option<hermit::HermitCleanupStage>,
    ) -> SerializableError {
        // A wire-format seam, not a fabricated backend outcome/retirement.
        serde_json::from_value(serde_json::json!({
            "error": "original diagnostic", "context": ["later timeout or unsupported syscall prose"],
            "kind": kind, "cleanup_stage": stage,
        })).unwrap()
    }
    fn encode(value: Result<Result<u64, SerializableError>, StartupError>) -> Vec<u8> {
        bincode::serde::encode_to_vec(value, bincode::config::legacy()).unwrap()
    }

    #[test]
    fn failed_wire_accepts_only_complete_staged_error_and_never_success() {
        let error = reported(
            hermit::FailureKind::Error,
            Some(hermit::HermitCleanupStage::PtraceCleanup),
        );
        let frame = encode(Ok(Err(error.clone())));
        assert_eq!(decode_failed_error(&frame), Some(error));
        for end in 0..frame.len() {
            assert!(decode_failed_error(&frame[..end]).is_none(), "prefix {end}");
        }
        let mut trailing = frame;
        trailing.push(0);
        assert!(decode_failed_error(&trailing).is_none());
        assert!(decode_failed_error(&encode(Ok(Ok(73)))).is_none());
        assert!(decode_failed_error(&encode(Err(StartupError::Protocol))).is_none());
        assert!(
            decode_failed_error(&encode(Ok(Err(reported(hermit::FailureKind::Error, None)))))
                .is_none()
        );
        assert!(decode_failed_error(&[255; 64]).is_none());
    }

    #[test]
    fn fallback_error_reapplies_primary_cli_class_and_exit() {
        fn diagnostic(kind: Option<hermit::FailureKind>) -> ParentCleanupUnconfirmed {
            // Formatting/classification seam only: no fabricated cleanup result
            // is passed to a production owner or admitted as tree retirement.
            ParentCleanupUnconfirmed {
                key: 7,
                pid: 123,
                observation: ChildCleanupObservation::Reaped(ExitStatus::Exited(0)),
                cause: None,
                reported_kind: kind,
                resources: "test backing".to_owned(),
                primary_display: None,
            }
        }
        for (kind, code, marker) in [
            (
                hermit::FailureKind::Error,
                125,
                "HERMIT_INTERNAL_FAILURE class=cli-error",
            ),
            (
                hermit::FailureKind::Panic,
                125,
                "HERMIT_INTERNAL_FAILURE class=container-child-panic",
            ),
            (
                hermit::FailureKind::PolicyRefusal,
                122,
                "HERMIT_POLICY_REFUSAL class=policy-refusal",
            ),
            (
                hermit::FailureKind::SkidOvershoot { count: 7 },
                122,
                "HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=7",
            ),
            (
                hermit::FailureKind::RunTimeout,
                124,
                "HERMIT_RUN_TIMEOUT class=run-timeout",
            ),
        ] {
            let error = decode_failed_error(&encode(Ok(Err(reported(
                kind,
                Some(hermit::HermitCleanupStage::GlobalStateCleanup),
            )))))
            .unwrap();
            assert_eq!(error.kind(), kind);
            let error = super::super::container::classify_container_result::<()>(Ok(Err(error)))
                .unwrap_err();
            assert_eq!(crate::app::failure_exit_code(&error), code);
            assert_eq!(crate::app::classify_failure(&error), marker);
            assert!(format!("{error:#}").contains("original diagnostic"));
            let primary_display = error.to_string();
            let error = diagnostic(Some(kind)).context(error);
            assert_eq!(crate::app::failure_exit_code(&error), code);
            assert_eq!(crate::app::classify_failure(&error), marker);
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("{primary_display}; "))
            );
            assert!(error.to_string().contains(RETAINED_OWNER_REMEDY));
            assert!(format!("{error:#}").contains("original diagnostic"));
            assert_eq!(
                error
                    .downcast_ref::<ParentCleanupUnconfirmed>()
                    .unwrap()
                    .reported_kind,
                Some(kind)
            );
        }
        assert!(diagnostic(None).to_string().contains(RETAINED_OWNER_REMEDY));
        let original = Error::new(std::io::Error::from_raw_os_error(libc::EIO));
        let address = original.downcast_ref::<std::io::Error>().unwrap() as *const _;
        let error = diagnostic(None).context(original);
        let preserved = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(preserved as *const _, address);
        assert_eq!(preserved.raw_os_error(), Some(libc::EIO));
    }

    /// Polls an observable state for at most 30 s. The bound is a backstop
    /// against a hang, and no assertion depends on how soon it succeeds.
    fn within_30_seconds<T>(mut probe: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(value) = probe() {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_eintr(what: &str) {
        let error = std::io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::EINTR), "{what}: {error}");
    }

    /// Post-fork only: the kernel kills this process if `parent` dies, and
    /// it exits at once if that already happened, so it can't be orphaned.
    fn die_with_parent(parent: i32) {
        // SAFETY: the Linux prctl call takes a signal number and no pointers.
        // Exit immediately if the kernel cannot arm the parent-death signal.
        unsafe {
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0_usize,
                0_usize,
                0_usize,
            ) != 0
                || libc::getppid() != parent
            {
                libc::_exit(125);
            }
        }
    }

    /// A real forked child whose state the test controls. Dropping it kills
    /// and reaps it within the same bound, so a failure leaves nothing.
    struct ForkedChild {
        pid: i32,
        reaped: bool,
    }

    impl ForkedChild {
        /// `child` runs after a fork of a multithreaded process, so it may
        /// only call async-signal-safe libc functions and must not return.
        fn spawn(child: fn() -> !) -> Self {
            let parent = i32::try_from(std::process::id()).unwrap();
            // SAFETY: the child arms its parent-death signal, then runs only
            // `child`, under the restriction above.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
            if pid == 0 {
                die_with_parent(parent);
                child()
            }
            Self { pid, reaped: false }
        }

        fn paused() -> Self {
            Self::spawn(|| {
                loop {
                    // SAFETY: pause is async-signal-safe.
                    unsafe { libc::pause() };
                }
            })
        }

        fn wait_until_zombie(&self) {
            within_30_seconds(|| {
                // SAFETY: siginfo_t is plain data, and waitid fills it in.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        libc::id_t::try_from(self.pid).unwrap(),
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if result == 0 {
                    // SAFETY: waitid wrote the siginfo.
                    (unsafe { info.si_pid() } == self.pid).then_some(())
                } else {
                    assert_eintr("waitid");
                    None
                }
            })
            .expect("the child did not exit within 30s");
        }

        fn reap(&mut self) -> Option<i32> {
            let pid = self.pid;
            let status = within_30_seconds(|| {
                let mut status = 0;
                // SAFETY: waitpid writes one status through the pointer.
                match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
                    0 => None,
                    reaped if reaped == pid => Some(status),
                    _ => {
                        assert_eintr("waitpid");
                        None
                    }
                }
            });
            self.reaped = status.is_some();
            status
        }
    }

    impl Drop for ForkedChild {
        fn drop(&mut self) {
            if !self.reaped {
                // SAFETY: kill takes a pid and a signal.
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                let _ = self.reap();
            }
        }
    }

    /// One child settles `PF_EXITING` and the clock's scope. It reaps a
    /// descendant that burned 500 ms of CPU, then burns 80 ms and exits, so
    /// its clock reads its own share and far less than the descendant's.
    /// Nothing pauses or opens a descriptor, and load can't move CPU time.
    #[test]
    fn a_zombie_reports_only_its_own_cpu_and_its_exit_state_until_reaped() {
        let mut child = ForkedChild::spawn(|| {
            // SAFETY: only async-signal-safe calls after either fork.
            unsafe {
                let me = libc::getpid();
                let grandchild = libc::fork();
                if grandchild == 0 {
                    die_with_parent(me);
                    spin_for_cpu_time(Duration::from_millis(500));
                    libc::_exit(7);
                }
                let mut status = 0;
                while grandchild < 0 || libc::waitpid(grandchild, &mut status, 0) != grandchild {
                    if grandchild < 0 || *libc::__errno_location() != libc::EINTR {
                        libc::_exit(125);
                    }
                }
                if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 7 {
                    libc::_exit(125);
                }
                spin_for_cpu_time(Duration::from_millis(80));
                libc::_exit(7)
            }
        });
        child.wait_until_zombie();
        let cpu = process_cpu_time(child.pid).expect("a zombie's CPU clock is still readable");
        assert!(
            (Duration::from_millis(80)..Duration::from_millis(250)).contains(&cpu),
            "its own 80ms, not its descendant's 500ms: {cpu:?}"
        );
        assert_eq!(
            describe_threads(child.pid),
            format!("thread {} state Z wchan - in exit", child.pid)
        );
        let status = child.reap().expect("reaping a zombie");
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 7,
            "{status:#x}"
        );
        assert_eq!(process_cpu_time(child.pid), None);
        assert_eq!(
            describe_threads(child.pid),
            format!("/proc/{}/task unreadable", child.pid)
        );
    }

    /// Releases and joins its threads however the test ends.
    struct ParkedThreads {
        releases: Vec<std::sync::mpsc::Sender<()>>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl Drop for ParkedThreads {
        fn drop(&mut self) {
            for release in &self.releases {
                let _ = release.send(());
            }
            for thread in self.threads.drain(..) {
                let _ = thread.join();
            }
        }
    }

    /// Every thread, not only the leader, each by tid and in state S. The
    /// wait channel isn't pinned, since a kernel may hide it.
    #[test]
    fn describe_threads_names_every_parked_thread() {
        use std::sync::mpsc;

        let (tid_tx, tid_rx) = mpsc::channel();
        let mut parked = ParkedThreads {
            releases: Vec::new(),
            threads: Vec::new(),
        };
        for _ in 0..2 {
            let (release_tx, release_rx) = mpsc::channel::<()>();
            parked.releases.push(release_tx);
            let tid_tx = tid_tx.clone();
            parked.threads.push(std::thread::spawn(move || {
                // SAFETY: SYS_gettid takes no arguments.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
                let _ = tid_tx.send(tid);
                drop(tid_tx);
                let _ = release_rx.recv();
            }));
        }
        drop(tid_tx);
        let tids: Vec<i32> = (0..2)
            .map(|_| {
                tid_rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("a parked thread did not report its tid")
            })
            .collect();
        assert_ne!(tids[0], tids[1]);

        let me = i32::try_from(std::process::id()).unwrap();
        let report = within_30_seconds(|| {
            let report = describe_threads(me);
            let blocked = tids.iter().all(|tid| {
                report
                    .split("; ")
                    .any(|e| e.starts_with(&format!("thread {tid} state S ")))
            });
            blocked.then_some(report)
        })
        .expect("the parked threads never blocked");
        for tid in &tids {
            let entry = report
                .split("; ")
                .find(|e| e.starts_with(&format!("thread {tid} ")))
                .unwrap_or_else(|| panic!("no entry for thread {tid}: {report}"));
            let wchan = entry
                .strip_prefix(&format!("thread {tid} state S wchan "))
                .and_then(|rest| rest.strip_suffix(" not in exit"))
                .unwrap_or_else(|| panic!("malformed entry: {entry}"));
            assert!(!wchan.is_empty() && !wchan.contains(' '), "{entry}");
        }
    }

    /// The inner tier reads a process's CPU-time clock: it counts CPU the
    /// process consumed, not wall time that passed, and it stops reading once
    /// the process is reaped instead of reading some other process.
    #[test]
    fn process_cpu_time_counts_consumed_cpu_and_ends_at_the_reap() {
        let me = i32::try_from(std::process::id()).unwrap();
        let before = process_cpu_time(me).expect("this process's CPU clock");
        spin_for_cpu_time(Duration::from_millis(50));
        let after = process_cpu_time(me).expect("this process's CPU clock");
        assert!(
            after.saturating_sub(before) >= Duration::from_millis(50),
            "{before:?} -> {after:?}"
        );

        // A blocked child consumes almost no CPU: the stall the inner tier
        // must never cancel.
        let child = ForkedChild::paused();
        let pid = child.pid;
        let blocked = process_cpu_time(pid).expect("a live child's CPU clock");
        assert!(blocked < Duration::from_secs(1), "{blocked:?}");
        drop(child);
        assert_eq!(process_cpu_time(pid), None);
    }

    /// The outer tier's report names every thread with its state, its kernel
    /// wait channel and whether it has entered exit; an unreadable process is
    /// named as such rather than reported as having no threads.
    #[test]
    fn describe_threads_names_state_wait_and_exit_for_every_thread() {
        let child = ForkedChild::paused();
        let pid = child.pid;
        let report = describe_threads(pid);
        assert!(
            report.starts_with(&format!("thread {pid} state ")),
            "{report}"
        );
        assert!(report.ends_with(" not in exit"), "{report}");
        assert!(report.contains(" wchan "), "{report}");
        drop(child);
        assert_eq!(
            describe_threads(pid),
            format!("/proc/{pid}/task unreadable")
        );
    }

    #[test]
    fn invalid_125_frame_keeps_actual_child_failure_class() {
        assert!(decode_failed_error(&encode(Ok(Ok(73)))).is_none());
        let error = super::super::container::classify_container_result::<()>(Err(
            RunError::ExitStatus(ExitStatus::Exited(125)),
        ))
        .unwrap_err();
        assert_eq!(crate::app::failure_exit_code(&error), 125);
        assert_eq!(
            crate::app::classify_failure(&error),
            "HERMIT_INTERNAL_FAILURE class=container-child-exit status=Exited(125)"
        );
    }
}
