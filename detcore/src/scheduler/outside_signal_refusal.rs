/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Refusing a recording when a signal from outside the run reaches a thread.
//!
//! A recording holds no signal sent from outside the run, so its replay
//! cannot deliver one: the replayed program would silently differ from the
//! recorded one. Under `hermit record` with real time, a timed wait (a sleep,
//! a timed futex or PI-lock wait, a timed `rt_sigtimedwait`, an `accept` or
//! socket wait with a timeout) also lasts its duration on the host clock,
//! which gives such a signal time to arrive. The invariant: a recording never
//! completes after a signal from outside the run reached a thread, for the
//! signals the checks below can see. The run ends instead with
//! `HERMIT_POLICY_REFUSAL_EXIT` and an [`OutsideSignalRefusal`] that names the
//! signal, the thread, the wait (if any) and the check. No errno could make
//! such a recording faithful, so `--allow-unsupported-syscalls` does not
//! soften it.
//!
//! Three checks, all under record only:
//! - **Pending** ([`Scheduler::check_host_clock_waits`]): the scheduler reads
//!   the waiting thread's pending sets from `/proc` when it files a parked
//!   wait or first sees a polling one, then at most every [`READ_INTERVAL`],
//!   and once after a parked wait ends. It refuses a standard signal that
//!   arrived during the wait and that nothing explains ([`unexplained_pending`],
//!   [`PendingBefore`]). A parked wait's thread is in a ptrace stop, which
//!   Linux neither picks nor wakes for a non-fatal signal (`wants_signal`,
//!   kernel/signal.c:957, and `complete_signal`, :973-994, Linux v7.1), so the
//!   signal stays queued for the check.
//! - **Delivery** ([`refusal_at_delivery`]): the guest side, at every
//!   signal-delivery stop, refuses a siginfo that names a sender outside the
//!   run ([`sent_from_outside`]). It names the wait when the thread's current
//!   call armed one (`ThreadState::in_host_clock_wait`).
//! - **Take** ([`Scheduler::check_host_clock_wait_take`]): the scheduler
//!   refuses a standard signal that a host-clock `rt_sigtimedwait` took and
//!   that neither a recorded send nor a copy pending before the wait explains.
//!
//! Named gaps, which these checks do not see:
//! - a blocked signal that arrives after the call's syscall-entry stop and
//!   before the wait's first read, which takes it as pending before the wait
//!   (an unblocked one is refused there, and at its delivery);
//! - real-time signals while pending or taken: the record tracks standard
//!   signals only;
//! - the held signals while pending (host input by policy); a user-sent copy
//!   is still refused at its delivery;
//! - `SIGKILL`, which has no delivery stop;
//! - a process-directed signal that a thread outside any host-clock wait
//!   takes before a read finds it in the shared queue;
//! - a signal that arrives after a wait's last read and is taken by a later
//!   call, or stays blocked;
//! - outside a host-clock wait, a signal the kernel posts (a terminal's
//!   `SIGINT`, `SIGWINCH` or `SIGTSTP`, whose siginfo is `SI_KERNEL`), and a
//!   blocked one that is never delivered;
//! - the delivery check below the container's PID namespace (a process
//!   created with `CLONE_NEWPID`, or its descendants), where the tracer's own
//!   sends carry `si_pid` 0 too;
//! - without a PID namespace for the run (`--no-namespace`), the delivery of a
//!   signal from an outside sender in the run's namespace, whose `si_pid` is
//!   not 0;
//! - replay, and runs where the scheduler does not model the kernel's signal
//!   targets (`models_signal_targets`): the pending and take checks read
//!   nothing.

use std::collections::BTreeMap;
use std::time::Duration;
use std::time::Instant;

use reverie::Errno;

use super::Scheduler;
use super::discarded_at_send::QueueId;
use super::discarded_at_send::STANDARD_SIGNALS;
use super::expiry_log::ExpiryKind;
use super::kernel_signal_bit;
use super::sleep_signal::SleeperStateUnreadable;
use crate::syscalls::KernelSignalState;
use crate::types::DetTid;

/// The code of a refusal for a signal found during a recorded host-clock
/// wait.
pub(crate) const OUTSIDE_SIGNAL_REFUSAL_CODE: &str = "HERMIT_OUTSIDE_SIGNAL_DURING_HOST_WAIT";

/// The sentence a refusal of a signal that arrived during a wait carries.
pub(crate) const OUTSIDE_SIGNAL_SENTENCE: &str = "an outside signal arrived during a recorded \
     host-clock wait; this recording would not replay faithfully";

/// The code of a refusal for a signal delivered outside any recorded
/// host-clock wait.
pub(crate) const OUTSIDE_DELIVERY_REFUSAL_CODE: &str = "HERMIT_OUTSIDE_SIGNAL_DURING_RECORD";

/// The sentence such a refusal carries.
pub(crate) const OUTSIDE_DELIVERY_SENTENCE: &str = "an outside signal was delivered during the \
     recording; this recording would not replay faithfully";

/// The pending check's shortest gap between reads of a running wait: the
/// scheduler loop's longest backoff (`backoff_sleep_micros`), so an idle loop
/// reads at every pass.
const READ_INTERVAL: Duration = Duration::from_millis(10);

/// One host-clock wait the pending check watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchedWait {
    /// The wait's kind, as the expiry log names it.
    kind: ExpiryKind,
    /// Its number in the expiry log: the scheduler's `host_wait_sequence`
    /// for a parked wait, the request's `HostPollSpec::seq` for a polling one.
    sequence: u64,
    /// Filed in the timed waiters, not a polling wait (whose live request is
    /// the wait).
    parked: bool,
    /// When the pending check last read the thread for this wait.
    last_read: Option<Instant>,
    /// Set by the wait's first read.
    before: Option<PendingBefore>,
}

impl WatchedWait {
    fn same_wait(&self, other: &WatchedWait) -> bool {
        (self.kind, self.sequence, self.parked) == (other.kind, other.sequence, other.parked)
    }
}

/// The standard-signal copies a thread had pending before its host-clock
/// wait, by queue: those pending, blocked and unrecorded at the wait's first
/// read, kept while later reads still find them.
///
/// Only a blocked copy can be older than the call. When that read comes, the
/// thread has not returned to user mode since its syscall-entry stop (Detcore
/// injects its calls from there), and whenever a tracer resumes a thread,
/// Linux checks both queues for a signal it does not block and delivers it
/// before user mode (`ptrace_stop` calls `recalc_sigpending_tsk`,
/// kernel/signal.c:2499 and :159-167, Linux v7.1). So an unblocked copy at
/// the first read arrived during the call, while a blocked one may be the
/// thread's own (a `SIGPIPE` its earlier write raised). A copy a later read
/// no longer finds was taken, so a new copy of that signal arrived during the
/// wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingBefore {
    /// Copies in the thread's private queue.
    thread: u64,
    /// Copies in its process's shared queue.
    shared: u64,
}

impl PendingBefore {
    /// The copies pending before the wait after a read that finds `state`
    /// and the recorded copies `recorded_thread` and `recorded_shared`, where
    /// `before` is what the earlier reads found (`None` at the first read).
    fn at_read(
        before: Option<PendingBefore>,
        state: &KernelSignalState,
        recorded_thread: u64,
        recorded_shared: u64,
    ) -> PendingBefore {
        match before {
            None => PendingBefore {
                thread: state.thread_pending & state.blocked & !recorded_thread,
                shared: state.shared_pending & state.blocked & !recorded_shared,
            },
            Some(before) => PendingBefore {
                thread: before.thread & state.thread_pending,
                shared: before.shared & state.shared_pending,
            },
        }
    }
}

/// The state of the pending and take checks (`Scheduler::outside_signals`).
#[derive(Debug, Default)]
pub(crate) struct OutsideSignalWatch {
    /// Each watched thread's host-clock wait.
    waits: BTreeMap<DetTid, WatchedWait>,
    /// The refusal the scheduler loop takes after step 2
    /// (`refuse_outside_signal`).
    refusal: Option<OutsideSignalRefusal>,
    /// How many times the pending check read a thread's signal state.
    #[cfg(test)]
    reads: usize,
}

/// What a check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// The pending check: these standard signals, one bit each.
    Pending(u64),
    /// The delivery check: this signal.
    Delivered(i32),
    /// The take check: this standard signal.
    Taken(i32),
    /// The pending check, failing closed: the state could not be read.
    Unreadable(Errno),
}

/// A refusal of the recording (see the module documentation). It is the
/// honest stopgap: recording the signal's arrival as an event that replay
/// delivers at the same point is the intended capability,
/// https://github.com/facebookexperimental/hermit/issues/596.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutsideSignalRefusal {
    /// The thread the signal reached.
    thread: DetTid,
    /// The kind of the recorded host-clock wait it reached the thread in;
    /// None for a delivery outside any (the delivery check only).
    wait: Option<ExpiryKind>,
    /// The wait's number in the expiry log, where the refusing side knows
    /// it: the scheduler does; the guest side does not know a parked wait's.
    sequence: Option<u64>,
    found: Found,
}

impl std::fmt::Display for OutsideSignalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let wait = self.wait.map(|kind| match self.sequence {
            Some(sequence) => format!("{kind:?} wait #{sequence}"),
            None => format!("{kind:?} wait"),
        });
        let thread = self.thread.as_raw();
        let (signals, check) = match self.found {
            Found::Unreadable(errno) => {
                return write!(
                    f,
                    "{OUTSIDE_SIGNAL_REFUSAL_CODE}: hermit record refused to continue: cannot \
                     read the signal state of thread {thread} during its recorded host-clock \
                     {} ({errno}), so whether a signal from outside the run reached it \
                     cannot be decided",
                    wait.as_deref().unwrap_or("wait")
                );
            }
            Found::Pending(bits) => (
                (1..32)
                    .filter(|signal| bits & kernel_signal_bit(*signal) != 0)
                    .map(signal_label)
                    .collect::<Vec<_>>()
                    .join(", "),
                "found pending for the waiting thread by the scheduler's check of its signal \
                 queues; no guest thread and no Hermit send put it there",
            ),
            Found::Delivered(signal) => (
                signal_label(signal),
                "found at its delivery to the thread, whose siginfo names a user send from \
                 outside the run's PID namespace (si_pid 0)",
            ),
            Found::Taken(signal) => (
                signal_label(signal),
                "found when the thread's rt_sigtimedwait took it; no guest thread and no Hermit \
                 send put it there",
            ),
        };
        match wait {
            Some(wait) => write!(
                f,
                "{OUTSIDE_SIGNAL_REFUSAL_CODE}: hermit record refused to continue: \
                 {OUTSIDE_SIGNAL_SENTENCE}. {signals} reached thread {thread} during its \
                 recorded host-clock {wait}, {check}. The recording does not hold signals sent \
                 from outside the run."
            ),
            None => write!(
                f,
                "{OUTSIDE_DELIVERY_REFUSAL_CODE}: hermit record refused to continue: \
                 {OUTSIDE_DELIVERY_SENTENCE}. {signals} reached thread {thread} outside any \
                 recorded host-clock wait, {check}. The recording does not hold signals sent \
                 from outside the run."
            ),
        }
    }
}

impl std::error::Error for OutsideSignalRefusal {}

/// A signal as a refusal names it: `SIGUSR1 (10)` for a standard signal,
/// `realtime signal 34` for a real-time one.
fn signal_label(signal: i32) -> String {
    match nix::sys::signal::Signal::try_from(signal) {
        Ok(name) => format!("{} ({signal})", name.as_str()),
        Err(_) => format!("realtime signal {signal}"),
    }
}

/// The standard signals pending for a thread with signal state `state` that
/// nothing explains: not explained in their queue (`explained_thread`,
/// `explained_shared`: a recorded send, or a copy pending before the wait),
/// not held (`held`), not discarded by Linux when sent
/// (`KernelSignalState::discarded_at_generation`; ptrace queues those
/// anyway), and not `SIGKILL` or the backend's own signal. The record does
/// not track real-time signals, so they never count.
pub(crate) fn unexplained_pending(
    state: &KernelSignalState,
    explained_thread: u64,
    explained_shared: u64,
    held: u64,
) -> u64 {
    let tracked = STANDARD_SIGNALS
        & !kernel_signal_bit(libc::SIGKILL)
        & !kernel_signal_bit(reverie::PERF_EVENT_SIGNAL as i32);
    ((state.thread_pending & !explained_thread) | (state.shared_pending & !explained_shared))
        & tracked
        & !held
        & !state.discarded_at_generation()
}

/// Whether a delivered signal's siginfo `info` names a sender outside the
/// run: a user send (`SI_USER`, `SI_QUEUE`, `SI_TKILL`) whose `si_pid` is 0.
/// Linux fills `si_pid` with the sender's pid in its own namespace
/// (`prepare_kill_siginfo`, kernel/signal.c:3942, Linux v7.1) and replaces it
/// with 0 when the sender is not visible in the receiver's namespace
/// (`send_signal_locked`, :1208-1211). Detcore's tracer is the container
/// namespace's init, and every scheduled process is in that namespace or
/// below it, so there only a sender outside the run carries 0. Any other code
/// (the kernel's, a timer's) is not a user send.
pub(crate) fn sent_from_outside(info: &[u8; reverie::SIGNAL_INFO_SIZE]) -> bool {
    let code = i32::from_ne_bytes(info[8..12].try_into().unwrap());
    let pid = i32::from_ne_bytes(info[16..20].try_into().unwrap());
    matches!(code, libc::SI_USER | libc::SI_QUEUE | libc::SI_TKILL) && pid == 0
}

/// The delivery check of `signal`, delivered under record to `thread`, with
/// siginfo `info`, in a call that armed a host-clock wait of kind `wait` or
/// outside any (`None`). None below the container's PID namespace
/// (`nested_pid_namespace`), where the tracer's own sends carry `si_pid` 0
/// too, and none without a siginfo.
pub(crate) fn refusal_at_delivery(
    thread: DetTid,
    wait: Option<ExpiryKind>,
    nested_pid_namespace: bool,
    signal: i32,
    info: Option<&[u8; reverie::SIGNAL_INFO_SIZE]>,
) -> Option<OutsideSignalRefusal> {
    (!nested_pid_namespace && info.is_some_and(sent_from_outside)).then_some(OutsideSignalRefusal {
        thread,
        wait,
        sequence: None,
        found: Found::Delivered(signal),
    })
}

impl Scheduler {
    /// Whether the pending and take checks run: under record, where the
    /// scheduler models the kernel's signal targets (ptrace: guest thread IDs
    /// name host tasks, and the discarded-at-send record is kept), with
    /// neither a backend signal control nor the in-guest delivery gate.
    fn watches_outside_signals(&self) -> bool {
        self.host_clock_record
            && self.models_signal_targets
            && !self.signal_control_installed()
            && !self.in_guest_signal_delivery
    }

    /// Watch the parked host-clock wait `sequence` of kind `kind` that
    /// `thread` has just filed (`file_host_wait`), and give it its first read
    /// now, while the thread is still stopped in its call.
    pub(super) fn watch_filed_host_wait(
        &mut self,
        thread: DetTid,
        kind: ExpiryKind,
        sequence: u64,
    ) {
        if !self.watches_outside_signals() {
            return;
        }
        let wait = WatchedWait {
            kind,
            sequence,
            parked: true,
            last_read: Some(Instant::now()),
            before: None,
        };
        self.outside_signals.waits.insert(thread, wait);
        self.read_host_clock_waiter(thread, &wait);
    }

    /// The refusal the pending or take check made, taken once.
    pub(super) fn take_outside_signal_refusal(&mut self) -> Option<OutsideSignalRefusal> {
        self.outside_signals.refusal.take()
    }

    /// The pending check's reads at a pass. Call it after step 2 and before
    /// step 3: every path that ends a parked wait runs in step 2 or in another
    /// thread's turn, and the woken thread runs only once step 3 grants it a
    /// turn, so a parked wait's last read comes before its thread resumes. It
    /// changes only its own state.
    pub(super) fn check_host_clock_waits(&mut self) {
        if !self.watches_outside_signals() {
            return;
        }
        // A polling wait is never filed: its live request is the wait. One
        // first seen here was posted since the last pass, so its thread has
        // not probed yet.
        let polls: Vec<(DetTid, ExpiryKind, u64)> = self
            .next_turns
            .keys()
            .filter_map(|&thread| {
                self.live_host_poll(thread)
                    .map(|(kind, sequence)| (thread, kind, sequence))
            })
            .collect();
        for (thread, kind, sequence) in polls {
            let seen = WatchedWait {
                kind,
                sequence,
                parked: false,
                last_read: None,
                before: None,
            };
            let watched = self.outside_signals.waits.entry(thread).or_insert(seen);
            // A parked wait keeps its entry until its last read below.
            if !watched.parked && !watched.same_wait(&seen) {
                *watched = seen;
            }
        }
        let now = Instant::now();
        let threads: Vec<DetTid> = self.outside_signals.waits.keys().copied().collect();
        for thread in threads {
            let wait = self.outside_signals.waits[&thread];
            if !self.host_wait_still_runs(thread, &wait) {
                self.outside_signals.waits.remove(&thread);
                // A polling wait's last turn ran a real call, which can raise
                // the thread's own SIGPIPE: no read. A parked wait's thread
                // has not run since the wait ended: one last read.
                if !wait.parked {
                    continue;
                }
            } else if wait
                .last_read
                .is_some_and(|at| now.saturating_duration_since(at) < READ_INTERVAL)
            {
                continue;
            } else if let Some(watched) = self.outside_signals.waits.get_mut(&thread) {
                watched.last_read = Some(now);
            }
            self.read_host_clock_waiter(thread, &wait);
        }
    }

    /// The take check: `thread` took `signal` in its turn. Call it before the
    /// take retires the copy's record. The take does not say which queue it
    /// took from, so a recorded or pre-wait copy in either queue explains it.
    pub(super) fn check_host_clock_wait_take(&mut self, thread: DetTid, signal: i32) {
        if !self.watches_outside_signals() {
            return;
        }
        let Some(wait) = self.outside_signals.waits.get(&thread).copied() else {
            return;
        };
        if wait.parked || wait.kind != ExpiryKind::Sigtimedwait {
            return;
        }
        let bit = kernel_signal_bit(signal) & STANDARD_SIGNALS;
        let process = self.sigchld_process(thread);
        let before = wait
            .before
            .map_or(0, |before| before.thread | before.shared);
        if bit == 0
            || before & bit != 0
            || self
                .discarded_at_send
                .has_recorded_copy(QueueId::Thread(thread), signal)
            || self
                .discarded_at_send
                .has_recorded_copy(QueueId::Process(process), signal)
            || self.futex_wait_held_signals(thread) & bit != 0
        {
            return;
        }
        self.refuse_outside_signal(OutsideSignalRefusal {
            thread,
            wait: Some(wait.kind),
            sequence: Some(wait.sequence),
            found: Found::Taken(signal),
        });
    }

    /// The kind and sequence of the host-clock polling wait that `thread`'s
    /// live request stands for, if it stands for one.
    fn live_host_poll(&self, thread: DetTid) -> Option<(ExpiryKind, u64)> {
        self.next_turns
            .get(&thread)?
            .req
            .try_read_with(|request| {
                request
                    .as_ref()
                    .ok()
                    .filter(|request| request.host_deadline.is_some())
                    .and_then(|request| request.host_poll)
                    .map(|poll| (poll.kind, poll.seq))
            })
            .flatten()
    }

    /// Whether `wait` is still `thread`'s current wait: a parked one while
    /// its filed host wait is that wait and current (`host_wait_is_current`),
    /// a polling one while its live request stands for it.
    fn host_wait_still_runs(&self, thread: DetTid, wait: &WatchedWait) -> bool {
        if wait.parked {
            self.blocked
                .timed_waiters
                .host_wait(thread)
                .is_some_and(|filed| {
                    filed.kind == wait.kind
                        && filed.sequence == wait.sequence
                        && self.host_wait_is_current(thread, &filed)
                })
        } else {
            self.live_host_poll(thread) == Some((wait.kind, wait.sequence))
        }
    }

    /// Read `thread` in its host-clock wait `wait`: refuse an unexplained
    /// pending signal, or a state that cannot be read, and update the wait's
    /// [`PendingBefore`]. A thread that is gone is no longer watched.
    fn read_host_clock_waiter(&mut self, thread: DetTid, wait: &WatchedWait) {
        #[cfg(test)]
        {
            self.outside_signals.reads += 1;
        }
        let found = match self.read_sleeper_signal_state(thread) {
            Ok(state) => {
                let state = self.under_published_mask(thread, state);
                let process = self.sigchld_process(thread);
                let recorded_thread = self.discarded_at_send.recorded(QueueId::Thread(thread));
                let recorded_shared = self.discarded_at_send.recorded(QueueId::Process(process));
                let before =
                    PendingBefore::at_read(wait.before, &state, recorded_thread, recorded_shared);
                // A parked wait's last read finds its entry already removed.
                if let Some(watched) = self.outside_signals.waits.get_mut(&thread)
                    && watched.same_wait(wait)
                {
                    watched.before = Some(before);
                }
                let bits = unexplained_pending(
                    &state,
                    recorded_thread | before.thread,
                    recorded_shared | before.shared,
                    self.futex_wait_held_signals(thread),
                );
                if bits == 0 {
                    return;
                }
                Found::Pending(bits)
            }
            Err(SleeperStateUnreadable::Gone) => {
                self.outside_signals.waits.remove(&thread);
                return;
            }
            Err(SleeperStateUnreadable::Unreadable(errno)) => Found::Unreadable(errno),
        };
        self.refuse_outside_signal(OutsideSignalRefusal {
            thread,
            wait: Some(wait.kind),
            sequence: Some(wait.sequence),
            found,
        });
    }

    /// Keep the lowest thread's refusal, so the one printed does not depend
    /// on the order of the reads (a filing's, or a pass's in `DetTid` order).
    fn refuse_outside_signal(&mut self, refusal: OutsideSignalRefusal) {
        tracing::error!("{refusal}");
        let kept = &mut self.outside_signals.refusal;
        if kept
            .as_ref()
            .is_none_or(|earlier| refusal.thread < earlier.thread)
        {
            *kept = Some(refusal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ivar::Ivar;
    use crate::resources::HostPollSpec;
    use crate::resources::Permission;
    use crate::resources::ResourceID;
    use crate::resources::Resources;
    use crate::scheduler::discarded_at_send::DiscardedSignalControl;
    use crate::scheduler::test::register_known_thread_for;
    use crate::types::LogicalTime;

    const WAITER: DetTid = DetTid::from_raw(3);
    const OTHER: DetTid = DetTid::from_raw(4);

    fn bit(signal: i32) -> u64 {
        kernel_signal_bit(signal)
    }

    /// A thread's signal state with these private and shared pending sets,
    /// mask and dispositions.
    fn state(
        thread: u64,
        shared: u64,
        blocked: u64,
        ignored: u64,
        caught: u64,
    ) -> KernelSignalState {
        KernelSignalState {
            pending: thread | shared,
            thread_pending: thread,
            shared_pending: shared,
            blocked,
            ignored,
            caught,
        }
    }

    /// One rule of `unexplained_pending` per row: the state, the recorded
    /// private and shared bits, the held bits, and what is refused.
    #[test]
    fn unexplained_pending_counts_only_unrecorded_standard_signals_linux_keeps() {
        let usr1 = bit(libc::SIGUSR1);
        let rows: [(&str, KernelSignalState, u64, u64, u64, u64); 12] = [
            (
                "an unrecorded shared SIGUSR1",
                state(0, usr1, 0, 0, usr1),
                0,
                0,
                0,
                usr1,
            ),
            (
                "a recorded shared SIGUSR1",
                state(0, usr1, 0, 0, usr1),
                0,
                usr1,
                0,
                0,
            ),
            (
                "recorded in the thread's queue, pending in the shared one",
                state(0, usr1, 0, 0, usr1),
                usr1,
                0,
                0,
                usr1,
            ),
            (
                "an unrecorded private SIGUSR1",
                state(usr1, 0, 0, 0, usr1),
                0,
                0,
                0,
                usr1,
            ),
            (
                "SIGCHLD, held",
                state(0, bit(libc::SIGCHLD), 0, 0, bit(libc::SIGCHLD)),
                0,
                0,
                bit(libc::SIGCHLD),
                0,
            ),
            (
                "a host-timed SIGHUP, held",
                state(0, bit(libc::SIGHUP), 0, 0, 0),
                0,
                0,
                bit(libc::SIGHUP),
                0,
            ),
            (
                "unblocked and SIG_IGN",
                state(usr1, 0, 0, usr1, 0),
                0,
                0,
                0,
                0,
            ),
            (
                "default-ignored SIGWINCH with no handler",
                state(0, bit(libc::SIGWINCH), 0, 0, 0),
                0,
                0,
                0,
                0,
            ),
            (
                "blocked and unrecorded",
                state(usr1, 0, usr1, 0, 0),
                0,
                0,
                0,
                usr1,
            ),
            (
                "real-time 34, not tracked",
                state(bit(34), 0, 0, 0, bit(34)),
                0,
                0,
                0,
                0,
            ),
            ("SIGKILL", state(bit(libc::SIGKILL), 0, 0, 0, 0), 0, 0, 0, 0),
            (
                "the backend's own signal",
                state(bit(reverie::PERF_EVENT_SIGNAL as i32), 0, 0, 0, 0),
                0,
                0,
                0,
                0,
            ),
        ];
        for (name, state, recorded_thread, recorded_shared, held, refused) in rows {
            assert_eq!(
                unexplained_pending(&state, recorded_thread, recorded_shared, held),
                refused,
                "{name}"
            );
        }
    }

    fn siginfo(code: i32, pid: i32) -> [u8; reverie::SIGNAL_INFO_SIZE] {
        let mut info = [0u8; reverie::SIGNAL_INFO_SIZE];
        info[0..4].copy_from_slice(&libc::SIGUSR1.to_ne_bytes());
        info[8..12].copy_from_slice(&code.to_ne_bytes());
        info[16..20].copy_from_slice(&pid.to_ne_bytes());
        info
    }

    /// Only a user send with `si_pid` 0 is from outside the run.
    #[test]
    fn only_a_user_send_with_no_sender_pid_is_from_outside() {
        // Linux's codes for SIGIO and SIGSEGV (asm-generic/siginfo.h), which
        // the libc crate does not define for Linux.
        const POLL_IN: i32 = 1;
        const SEGV_MAPERR: i32 = 1;
        let rows = [
            ("SI_USER, pid 0", siginfo(libc::SI_USER, 0), true),
            (
                "SI_USER from the tracer, pid 1",
                siginfo(libc::SI_USER, 1),
                false,
            ),
            ("SI_QUEUE, pid 0", siginfo(libc::SI_QUEUE, 0), true),
            ("SI_TKILL, pid 0", siginfo(libc::SI_TKILL, 0), true),
            ("SI_KERNEL", siginfo(libc::SI_KERNEL, 0), false),
            (
                "SI_TIMER with timer id 0 over si_pid",
                siginfo(libc::SI_TIMER, 0),
                false,
            ),
            ("CLD_EXITED", siginfo(libc::CLD_EXITED, 0), false),
            (
                "SI_USER with the receiver's own pid (SIGPIPE)",
                siginfo(libc::SI_USER, 7),
                false,
            ),
            ("SI_MESGQ, pid 0", siginfo(libc::SI_MESGQ, 0), false),
            ("SI_ASYNCIO, pid 0", siginfo(libc::SI_ASYNCIO, 0), false),
            ("SI_SIGIO, pid 0", siginfo(libc::SI_SIGIO, 0), false),
            (
                "POLL_IN, a positive code, pid 0",
                siginfo(POLL_IN, 0),
                false,
            ),
            (
                "SEGV_MAPERR, a positive code, pid 0",
                siginfo(SEGV_MAPERR, 0),
                false,
            ),
        ];
        for (name, info, outside) in rows {
            assert_eq!(sent_from_outside(&info), outside, "{name}");
        }
    }

    /// The delivery check refuses an outside copy, naming the signal, the
    /// thread, the wait's kind (or that there is none) and the check, and
    /// passes everything else: a copy from inside the run, a thread below the
    /// container's PID namespace, and a stop with no siginfo.
    #[test]
    fn the_delivery_check_refuses_an_outside_copy_in_the_containers_namespace_only() {
        let outside = siginfo(libc::SI_USER, 0);
        let refusal =
            refusal_at_delivery(WAITER, Some(ExpiryKind::Sleep), false, 36, Some(&outside))
                .expect("an outside copy is refused")
                .to_string();
        for part in [
            OUTSIDE_SIGNAL_REFUSAL_CODE,
            OUTSIDE_SIGNAL_SENTENCE,
            "realtime signal 36",
            "thread 3",
            "Sleep wait",
            "at its delivery",
        ] {
            assert!(refusal.contains(part), "{part:?} in {refusal}");
        }
        let usr1 = refusal_at_delivery(
            WAITER,
            Some(ExpiryKind::Accept),
            false,
            libc::SIGUSR1,
            Some(&outside),
        )
        .expect("an outside SIGUSR1 is refused")
        .to_string();
        assert!(usr1.contains("SIGUSR1 (10)"), "{usr1}");
        assert!(usr1.contains("Accept wait"), "{usr1}");
        let inside = siginfo(libc::SI_TKILL, 1);
        assert_eq!(
            refusal_at_delivery(
                WAITER,
                Some(ExpiryKind::Sleep),
                false,
                libc::SIGUSR1,
                Some(&inside)
            ),
            None
        );
        assert_eq!(
            refusal_at_delivery(
                WAITER,
                Some(ExpiryKind::Sleep),
                true,
                libc::SIGUSR1,
                Some(&outside)
            ),
            None,
            "below the container's namespace the tracer's sends carry si_pid 0 too"
        );
        assert_eq!(
            refusal_at_delivery(WAITER, Some(ExpiryKind::Sleep), false, libc::SIGUSR1, None),
            None
        );
        // Outside any host-clock wait, an outside copy is refused too, by the
        // delivery code and sentence, naming no wait.
        let anywhere = refusal_at_delivery(WAITER, None, false, libc::SIGUSR1, Some(&outside))
            .expect("an outside copy outside any wait is refused")
            .to_string();
        for part in [
            OUTSIDE_DELIVERY_REFUSAL_CODE,
            OUTSIDE_DELIVERY_SENTENCE,
            "SIGUSR1 (10)",
            "thread 3",
            "outside any recorded host-clock wait",
            "at its delivery",
        ] {
            assert!(anywhere.contains(part), "{part:?} in {anywhere}");
        }
        assert!(
            !anywhere.contains(OUTSIDE_SIGNAL_REFUSAL_CODE),
            "{anywhere}"
        );
        assert_eq!(
            refusal_at_delivery(WAITER, None, false, libc::SIGUSR1, Some(&inside)),
            None,
            "a copy from inside the run is no refusal outside a wait either"
        );
    }

    /// A scheduler under `hermit record` with real time on a backend whose
    /// signal targets it models, with `threads` known.
    fn recorder(threads: &[DetTid]) -> Scheduler {
        let mut scheduler = Scheduler::new(&Config::default());
        scheduler.recordreplay_modes = true;
        scheduler.host_clock_record = true;
        scheduler.models_signal_targets = true;
        for &thread in threads {
            register_known_thread_for(&mut scheduler, thread);
        }
        scheduler
    }

    /// `thread` parked in a host-clock sleep to `deadline`: its request is
    /// that sleep, and the wait is filed as `file_timed_wait` files it.
    fn park_sleep(scheduler: &mut Scheduler, thread: DetTid, deadline: u64) {
        let deadline = LogicalTime::from_nanos(deadline);
        let mut sleep = Resources::new(thread);
        sleep.insert(ResourceID::SleepUntil(deadline), Permission::W);
        scheduler.next_turns.get_mut(&thread).unwrap().req = Ivar::full(Ok(sleep));
        scheduler.file_host_wait(thread, deadline, u64::MAX, ExpiryKind::Sleep);
    }

    /// `thread`'s live request a host-clock polling wait of kind `kind` and
    /// sequence `seq`, or (`None`) an attempt that stands for no such wait.
    fn poll_request(scheduler: &mut Scheduler, thread: DetTid, wait: Option<(ExpiryKind, u64)>) {
        let mut request = Resources::new(thread);
        request.insert(ResourceID::InternalIOPolling, Permission::W);
        if let Some((kind, seq)) = wait {
            request.host_deadline = Some(u64::MAX);
            request.host_poll = Some(HostPollSpec {
                kind,
                seq,
                virtual_deadline: LogicalTime::from_nanos(1_000_000_000),
            });
        }
        scheduler.next_turns.get_mut(&thread).unwrap().req = Ivar::full(Ok(request));
    }

    /// A guest's process-directed send of `signal` to `target`'s process,
    /// recorded as its sender records it in its turn (`PreSend`, then `Sent`).
    fn record_process_send(scheduler: &mut Scheduler, target: DetTid, signal: i32) {
        let queue = QueueId::Process(scheduler.sigchld_process(target));
        let token = scheduler.discard_pre_send(target, queue, signal, Some(target));
        scheduler.discard_note_send(token, None, None);
    }

    /// The same, thread-directed.
    fn record_thread_send(scheduler: &mut Scheduler, target: DetTid, signal: i32) {
        let queue = QueueId::Thread(target);
        let token = scheduler.discard_pre_send(target, queue, signal, Some(target));
        scheduler.discard_note_send(token, None, None);
    }

    /// A pass that reads every watched wait still running, whatever the read
    /// interval left since its last read.
    fn read_again(scheduler: &mut Scheduler) {
        for wait in scheduler.outside_signals.waits.values_mut() {
            wait.last_read = None;
        }
        scheduler.check_host_clock_waits();
    }

    /// Marks every watched wait as read later than any pass of the test, so
    /// that a pass reads only the waits that ended, whatever the host's load.
    fn just_read(scheduler: &mut Scheduler) {
        let later = Instant::now() + Duration::from_secs(3600);
        for wait in scheduler.outside_signals.waits.values_mut() {
            wait.last_read = Some(later);
        }
    }

    /// An unrecorded shared SIGUSR1 pending when a sleep is filed is refused
    /// at that first read, naming the thread, the signal, the wait and the
    /// check.
    #[test]
    fn an_unrecorded_signal_pending_during_a_parked_sleep_is_refused() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, usr1, 0, 0, usr1));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the outside SIGUSR1 is refused")
            .to_string();
        for part in [
            OUTSIDE_SIGNAL_REFUSAL_CODE,
            OUTSIDE_SIGNAL_SENTENCE,
            "SIGUSR1 (10)",
            "thread 3",
            "Sleep wait #1",
            "pending for the waiting thread",
        ] {
            assert!(refusal.contains(part), "{part:?} in {refusal}");
        }
        assert_eq!(scheduler.outside_signals.reads, 1);
    }

    /// The same signal after a recorded process-directed send, a guest copy
    /// left pending (a sleep whose virtual deadline had passed when the drain
    /// looked keeps it), is no refusal; nor is a recorded thread-directed
    /// copy.
    #[test]
    fn a_recorded_signal_pending_during_a_parked_sleep_is_no_refusal() {
        let usr1 = bit(libc::SIGUSR1);
        for (name, shared) in [("process-directed", true), ("thread-directed", false)] {
            let mut scheduler = recorder(&[WAITER]);
            if shared {
                scheduler
                    .test_kernel_signal_states
                    .insert(WAITER, state(0, usr1, 0, 0, usr1));
                record_process_send(&mut scheduler, WAITER, libc::SIGUSR1);
            } else {
                scheduler
                    .test_kernel_signal_states
                    .insert(WAITER, state(usr1, 0, 0, 0, usr1));
                record_thread_send(&mut scheduler, WAITER, libc::SIGUSR1);
            }
            park_sleep(&mut scheduler, WAITER, 20_000_000_000);
            assert_eq!(scheduler.take_outside_signal_refusal(), None, "{name}");
            assert_eq!(scheduler.outside_signals.reads, 1, "{name}");
        }
    }

    /// SIGCHLD, a host-timed signal, an ignored one, a real-time one and
    /// SIGKILL pending during a parked sleep are no refusal.
    #[test]
    fn held_ignored_real_time_and_kill_signals_pending_during_a_sleep_are_no_refusal() {
        let hup = bit(libc::SIGHUP);
        let rows = [
            (
                "SIGCHLD",
                state(0, bit(libc::SIGCHLD), 0, 0, bit(libc::SIGCHLD)),
                0,
            ),
            ("host-timed SIGHUP", state(0, hup, 0, 0, hup), hup),
            (
                "ignored SIGUSR2",
                state(bit(libc::SIGUSR2), 0, 0, bit(libc::SIGUSR2), 0),
                0,
            ),
            ("real-time 34", state(bit(34), 0, 0, 0, bit(34)), 0),
            ("SIGKILL", state(bit(libc::SIGKILL), 0, 0, 0, 0), 0),
        ];
        for (name, pending, host_timed) in rows {
            let mut scheduler = recorder(&[WAITER]);
            if host_timed != 0 {
                scheduler.record_host_timed_signals(
                    WAITER,
                    crate::scheduler::HostTimedSignalScope::Caller,
                    host_timed,
                );
            }
            scheduler.test_kernel_signal_states.insert(WAITER, pending);
            park_sleep(&mut scheduler, WAITER, 20_000_000_000);
            assert_eq!(scheduler.take_outside_signal_refusal(), None, "{name}");
            assert_eq!(scheduler.outside_signals.reads, 1, "{name}");
        }
    }

    /// A wait ended by `force_unblock_thread_at` gets one last read, which
    /// refuses an unrecorded pending signal, though a read was made within
    /// the read interval. A wait that ended at its expiry gets its last
    /// read too, and after that the thread is not read: a SIGPIPE its own
    /// later call raises is not the wait's.
    #[test]
    fn a_parked_wait_that_ended_is_read_once_more_and_then_no_longer() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, 0, 0, usr1));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        assert_eq!(scheduler.outside_signals.reads, 1, "read when filed");
        // Within the read interval a running wait is not read again.
        just_read(&mut scheduler);
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 1);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(usr1, 0, 0, 0, usr1));
        let mut woken = Resources::new(WAITER);
        woken.insert(
            ResourceID::InboundSignal(crate::types::SigWrapper(libc::SIGUSR1)),
            Permission::W,
        );
        assert!(scheduler.force_unblock_thread_at(WAITER, woken, true));
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 2, "the last read");
        assert!(scheduler.take_outside_signal_refusal().is_some());
        assert!(scheduler.outside_signals.waits.is_empty());

        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, 0, 0, 0));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        // The wait's expiry ends it (`pop_merged_expiry_pass` takes it out
        // of the timed waiters).
        scheduler.blocked.timed_waiters.remove(WAITER);
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 2, "the last read");
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        scheduler.test_kernel_signal_states.insert(
            WAITER,
            state(bit(libc::SIGPIPE), 0, bit(libc::SIGPIPE), 0, 0),
        );
        scheduler.check_host_clock_waits();
        assert_eq!(
            scheduler.outside_signals.reads, 2,
            "an ended wait is not read"
        );
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
    }

    /// A host wait left filed after the thread's wait ended is not its
    /// current wait (`host_wait_is_current`): it gets its last read and is
    /// not read after it.
    #[test]
    fn a_stale_filed_sleep_is_not_a_running_wait() {
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, 0, 0, 0));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        assert_eq!(scheduler.outside_signals.reads, 1, "read when filed");
        // The thread's request no longer stands for the sleep.
        poll_request(&mut scheduler, WAITER, None);
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 2, "the last read");
        assert!(scheduler.outside_signals.waits.is_empty());
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 2);
    }

    /// A polling wait is watched from the first pass that sees its
    /// request, and an unrecorded pending signal is refused. Once its
    /// request stands for no such wait, it is dropped with no read.
    #[test]
    fn a_polling_wait_is_read_while_its_request_stands_for_it() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        poll_request(&mut scheduler, WAITER, Some((ExpiryKind::Accept, 2)));
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(usr1, 0, 0, 0, usr1));
        scheduler.check_host_clock_waits();
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("refused")
            .to_string();
        assert!(refusal.contains("Accept wait #2"), "{refusal}");

        let mut scheduler = recorder(&[WAITER]);
        poll_request(&mut scheduler, WAITER, Some((ExpiryKind::Socket, 1)));
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, 0, 0, usr1));
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 1);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        poll_request(&mut scheduler, WAITER, None);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(bit(libc::SIGPIPE), 0, 0, 0, 0));
        scheduler.check_host_clock_waits();
        assert_eq!(
            scheduler.outside_signals.reads, 1,
            "an ended poll is not read"
        );
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        assert!(scheduler.outside_signals.waits.is_empty());
    }

    /// The `Take` answer refuses an unrecorded SIGUSR1 that a host-clock
    /// `rt_sigtimedwait` took; not a recorded copy, and not a take by a
    /// thread in no such wait.
    #[test]
    fn a_host_clock_sigtimedwait_take_of_an_unrecorded_signal_is_refused() {
        let take = |scheduler: &mut Scheduler, thread: DetTid| {
            scheduler.discarded_signal_control(
                thread,
                DiscardedSignalControl::Take {
                    signal: libc::SIGUSR1,
                    at: LogicalTime::from_nanos(0),
                    after: None,
                },
            );
        };
        let watched = |recorded: bool| {
            let mut scheduler = recorder(&[WAITER, OTHER]);
            poll_request(&mut scheduler, WAITER, Some((ExpiryKind::Sigtimedwait, 1)));
            scheduler
                .test_kernel_signal_states
                .insert(WAITER, state(0, 0, 0, 0, 0));
            scheduler
                .test_kernel_signal_states
                .insert(OTHER, state(0, 0, 0, 0, 0));
            if recorded {
                record_thread_send(&mut scheduler, WAITER, libc::SIGUSR1);
            }
            scheduler.check_host_clock_waits();
            assert_eq!(scheduler.take_outside_signal_refusal(), None);
            scheduler
        };
        let mut scheduler = watched(false);
        take(&mut scheduler, WAITER);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the take is refused")
            .to_string();
        for part in [
            "SIGUSR1 (10)",
            "Sigtimedwait wait #1",
            "rt_sigtimedwait took it",
        ] {
            assert!(refusal.contains(part), "{part:?} in {refusal}");
        }
        let mut scheduler = watched(true);
        take(&mut scheduler, WAITER);
        assert_eq!(
            scheduler.take_outside_signal_refusal(),
            None,
            "a recorded copy"
        );
        let mut scheduler = watched(false);
        take(&mut scheduler, OTHER);
        assert_eq!(
            scheduler.take_outside_signal_refusal(),
            None,
            "no host-clock wait"
        );
    }

    /// Replay, and a run whose scheduler does not model the kernel's signal
    /// targets, read nothing and refuse nothing.
    #[test]
    fn replay_and_unmodelled_signal_targets_read_nothing() {
        let usr1 = bit(libc::SIGUSR1);
        let mut replay = recorder(&[WAITER, OTHER]);
        replay.host_clock_record = false;
        replay.host_clock_replay = true;
        let mut unmodelled = recorder(&[WAITER, OTHER]);
        unmodelled.models_signal_targets = false;
        for (name, mut scheduler) in [("replay", replay), ("unmodelled", unmodelled)] {
            park_sleep(&mut scheduler, WAITER, 20_000_000_000);
            poll_request(&mut scheduler, OTHER, Some((ExpiryKind::Sigtimedwait, 1)));
            for thread in [WAITER, OTHER] {
                scheduler
                    .test_kernel_signal_states
                    .insert(thread, state(usr1, 0, 0, 0, usr1));
            }
            scheduler.check_host_clock_waits();
            scheduler.check_host_clock_wait_take(OTHER, libc::SIGUSR1);
            assert_eq!(scheduler.outside_signals.reads, 0, "{name}");
            assert!(scheduler.outside_signals.waits.is_empty(), "{name}");
            assert_eq!(scheduler.take_outside_signal_refusal(), None, "{name}");
        }
    }

    /// A thread whose state cannot be read is refused by name, failing
    /// closed; a thread that is gone is no longer watched and is not
    /// refused.
    #[test]
    fn an_unreadable_waiter_is_refused_and_a_gone_one_is_dropped() {
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_sleeper_read_failures
            .insert(WAITER, SleeperStateUnreadable::Unreadable(Errno::EACCES));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("refused")
            .to_string();
        assert!(
            refusal.starts_with(OUTSIDE_SIGNAL_REFUSAL_CODE),
            "{refusal}"
        );
        assert!(
            refusal.contains("cannot read the signal state of thread 3"),
            "{refusal}"
        );

        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_sleeper_read_failures
            .insert(WAITER, SleeperStateUnreadable::Gone);
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        assert!(scheduler.outside_signals.waits.is_empty());
    }

    /// Two refusals keep the lowest thread's, though the higher thread's
    /// wait was filed, and refused, first.
    #[test]
    fn the_lowest_waiting_thread_is_refused_first() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER, OTHER]);
        for thread in [WAITER, OTHER] {
            scheduler
                .test_kernel_signal_states
                .insert(thread, state(usr1, 0, 0, 0, usr1));
        }
        park_sleep(&mut scheduler, OTHER, 20_000_000_000);
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("refused")
            .to_string();
        assert!(refusal.contains("thread 3"), "{refusal}");
    }

    /// A SIGPIPE the thread's own earlier write raised while it blocks
    /// SIGPIPE, pending with no recorded send at its sleep's first read, was
    /// pending before the wait: no refusal at that read or at later ones. A
    /// blocked SIGUSR1 that becomes pending after the first read arrived during
    /// the wait, and is refused by name, without the SIGPIPE.
    #[test]
    fn a_blocked_copy_pending_at_the_first_read_is_older_than_the_wait() {
        let (pipe, usr1) = (bit(libc::SIGPIPE), bit(libc::SIGUSR1));
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(pipe, 0, pipe | usr1, 0, usr1));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        read_again(&mut scheduler);
        assert_eq!(scheduler.outside_signals.reads, 2);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(pipe | usr1, 0, pipe | usr1, 0, usr1));
        read_again(&mut scheduler);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the SIGUSR1 that arrived during the wait is refused")
            .to_string();
        assert!(refusal.contains("SIGUSR1 (10)"), "{refusal}");
        assert!(!refusal.contains("SIGPIPE"), "{refusal}");
    }

    /// An unblocked copy with no recorded send, pending at the wait's first
    /// read in either queue, arrived during the call (Linux would have
    /// delivered an older one when the thread last returned to user mode): it
    /// is refused at that read, and a blocked SIGPIPE beside it is not named.
    #[test]
    fn an_unblocked_copy_pending_at_the_first_read_is_refused() {
        let (pipe, usr2) = (bit(libc::SIGPIPE), bit(libc::SIGUSR2));
        for (name, thread, shared) in [("private", usr2, 0), ("shared", 0, usr2)] {
            let mut scheduler = recorder(&[WAITER]);
            scheduler
                .test_kernel_signal_states
                .insert(WAITER, state(pipe | thread, shared, pipe, 0, usr2));
            park_sleep(&mut scheduler, WAITER, 20_000_000_000);
            assert_eq!(scheduler.outside_signals.reads, 1, "{name}");
            let refusal = scheduler
                .take_outside_signal_refusal()
                .expect("an unblocked copy at the first read is refused")
                .to_string();
            assert!(refusal.contains("SIGUSR2 (12)"), "{name}: {refusal}");
            assert!(!refusal.contains("SIGPIPE"), "{name}: {refusal}");
        }
    }

    /// Each wait takes its own copies pending before it. A sleep that found
    /// nothing pending ends; the thread then raises SIGPIPE with it blocked
    /// and sleeps again: the second sleep's first read takes that SIGPIPE as
    /// pending before it, and no read refuses it.
    #[test]
    fn each_wait_takes_its_own_copies_pending_before_it() {
        let pipe = bit(libc::SIGPIPE);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, pipe, 0, 0));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        // The sleep's expiry ends it; its last read finds nothing either.
        scheduler.blocked.timed_waiters.remove(WAITER);
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 2);
        assert!(scheduler.outside_signals.waits.is_empty());
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(pipe, 0, pipe, 0, 0));
        park_sleep(&mut scheduler, WAITER, 40_000_000_000);
        read_again(&mut scheduler);
        assert_eq!(scheduler.outside_signals.reads, 4);
        assert_eq!(scheduler.outside_signals.waits[&WAITER].sequence, 2);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
    }

    /// A copy pending before the wait that a later read no longer finds was
    /// taken (here from the shared queue, by another thread), so a copy of the
    /// same signal that appears after that arrived during the wait and is
    /// refused.
    #[test]
    fn a_copy_pending_before_the_wait_stops_counting_once_it_is_gone() {
        let usr2 = bit(libc::SIGUSR2);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, usr2, usr2, 0, usr2));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, usr2, 0, usr2));
        read_again(&mut scheduler);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, usr2, usr2, 0, usr2));
        read_again(&mut scheduler);
        assert_eq!(scheduler.outside_signals.reads, 3);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the copy that came back is refused")
            .to_string();
        assert!(refusal.contains("SIGUSR2 (12)"), "{refusal}");
    }

    /// A host-clock `rt_sigtimedwait` that takes a copy pending and blocked
    /// with no recorded send at its wait's first read is no refusal: that
    /// copy was pending before the wait, as a SIGPIPE the thread's own write
    /// raised would be.
    #[test]
    fn a_take_of_a_copy_pending_before_the_wait_is_no_refusal() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        poll_request(&mut scheduler, WAITER, Some((ExpiryKind::Sigtimedwait, 1)));
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(usr1, 0, usr1, 0, 0));
        scheduler.check_host_clock_waits();
        assert_eq!(scheduler.outside_signals.reads, 1);
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        scheduler.discarded_signal_control(
            WAITER,
            DiscardedSignalControl::Take {
                signal: libc::SIGUSR1,
                at: LogicalTime::from_nanos(0),
                after: None,
            },
        );
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
    }

    /// A parked wait's first read comes when the scheduler files it, while
    /// its thread is still stopped in its call. A blocked copy with no
    /// recorded send that arrives after that read arrived during the wait,
    /// and the next pass refuses it; a first read at that pass would have
    /// taken it as pending before the wait.
    #[test]
    fn a_blocked_copy_that_arrives_after_the_wait_is_filed_is_refused() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(0, 0, usr1, 0, usr1));
        park_sleep(&mut scheduler, WAITER, 20_000_000_000);
        assert_eq!(scheduler.outside_signals.reads, 1, "read when filed");
        assert_eq!(scheduler.take_outside_signal_refusal(), None);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(usr1, 0, usr1, 0, usr1));
        read_again(&mut scheduler);
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the copy that arrived after the filing is refused")
            .to_string();
        assert!(refusal.contains("SIGUSR1 (10)"), "{refusal}");
        assert!(refusal.contains("Sleep wait #1"), "{refusal}");
    }

    /// A timed futex wait gets its first read as it parks
    /// (`sleep_futex_waiter`, which files it): an unrecorded, unblocked
    /// SIGUSR1 pending then is refused at that read.
    #[test]
    fn a_timed_futex_wait_is_read_as_it_parks() {
        let usr1 = bit(libc::SIGUSR1);
        let mut scheduler = recorder(&[WAITER]);
        scheduler
            .test_kernel_signal_states
            .insert(WAITER, state(usr1, 0, 0, 0, usr1));
        let futex = crate::types::FutexID::private(crate::types::MmId::initial(WAITER), 0x1000);
        scheduler.sleep_futex_waiter(
            &WAITER,
            futex,
            Some(LogicalTime::from_nanos(20_000_000_000)),
            u32::MAX,
            None,
            Some(u64::MAX),
        );
        assert_eq!(scheduler.outside_signals.reads, 1, "read as it parks");
        let refusal = scheduler
            .take_outside_signal_refusal()
            .expect("the outside SIGUSR1 is refused")
            .to_string();
        assert!(refusal.contains("SIGUSR1 (10)"), "{refusal}");
        assert!(refusal.contains("Futex wait #1"), "{refusal}");
    }
}
