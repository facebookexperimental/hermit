/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

use nix::sys::signal::Signal;
use serde::Deserialize;
use serde::Serialize;

use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::LogicalTime;

/// Encapsulate the set of threads that are waiting for a specific time in the future.
///
/// It's possible (but unlikely) that multiple threads are waiting for the same
/// nanosecond, and this structure must break that symmetry.
#[derive(Debug, Clone, Default)]
pub struct TimedEvents {
    // Inner btreeset is *always* non-empty:
    map: BTreeMap<LogicalTime, BTreeSet<TimedEvent>>,

    // Keep one alarm(2)/setitimer(2) event per process and one event per POSIX timer id.
    signal_timers: BTreeMap<SignalTimerId, SignalTimerState>,
    // Real timers of a backend that provides process signal control recur only after an
    // actual shared SIGALRM dequeue.
    controlled_real_timer_deadlines: BTreeMap<DetPid, LogicalTime>,

    /// Under `--chaos-timed-wait-spread`, a thread whose timed wait is queued
    /// at a wake threshold before its deadline (`insert_spread`): the
    /// threshold and the deadline. When the threshold's event pops, the
    /// scheduler first advances the global clock to the deadline
    /// (`take_promise`), so the waiter never observes less than its duration.
    /// An entry lives exactly while its thread's event is queued at the
    /// threshold, or set aside by `suspend_thread`.
    promised: BTreeMap<DetTid, (LogicalTime, LogicalTime)>,

    /// Under `hermit record` and its replay, the threads whose timed wait runs
    /// on the host clock (`insert_host`), kept apart from `map` so that no
    /// virtual-time pop, jump or peek (`pop_if_before`, `pop`,
    /// `next_deadline`) ever ends one: record ends one at the pass whose host
    /// read finds its host deadline passed (`due_host_waits`, then
    /// `take_host_wait`), and replay where the expiry log says
    /// (`take_host_wait`). Each still counts as a pending
    /// timed event (`is_empty`, `holds_nothing`, `thread_deadline`, `iter`).
    host_waits: BTreeMap<DetTid, HostWait>,

    /// Under `hermit record` with real time, each committed child-exit
    /// SIGCHLD's commit time C: one host CLOCK_MONOTONIC read taken when
    /// the scheduler commits the child's exit (`note_child_exit_commit`),
    /// after the child's last instruction. An expiry pass merges its
    /// SIGCHLDs with its due expiries by host time. An entry lives
    /// exactly while its event is queued; every pop path that can take a
    /// `ChildExit` event drops it. Replay keeps no commit times: it
    /// follows the `sigchld` lines.
    child_exit_commit: BTreeMap<DetPid, u64>,
}

/// A thread's timed wait that runs on the host clock under `hermit record`
/// (`TimedEvents::insert_host`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostWait {
    /// The deadline on the virtual clock, as the wait would have had without
    /// the host clock; virtual time advances to it when the wait ends.
    pub(crate) virtual_deadline: LogicalTime,
    /// The host `CLOCK_MONOTONIC` deadline in nanoseconds, under record;
    /// `None` under replay, which reads no clock.
    pub(crate) host_deadline: Option<u64>,
    /// The thread's count of host-deadline waits when it filed this one
    /// (`Scheduler::host_wait_sequence`), which the expiry log names.
    pub(crate) sequence: u64,
    /// What kind of wait it is, which the expiry log names.
    pub(crate) kind: super::expiry_log::ExpiryKind,
}

/// A host-clock timer's state as `timer_gettime`, `getitimer`, `alarm` and
/// the old values of `setitimer` and `timer_settime` read it under record
/// and its replay: compared with a recorded host read, it gives the
/// remaining time on the host clock the timer fires by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTimerReading {
    /// The host `CLOCK_MONOTONIC` deadline in nanoseconds: the pending
    /// expiry while the timer is armed, a point of its grid otherwise.
    pub host_deadline: u64,
    /// The timer's interval in nanoseconds; 0 for a one-shot.
    pub interval_ns: u64,
    /// Whether the timer is armed (`AlarmPhase::Active`), rather than
    /// waiting for the dequeue of the signal its last expiry sent.
    pub active: bool,
}

impl HostTimerReading {
    /// The remaining time at host read `host_now`: to the deadline while the
    /// timer is armed, at least 1 ns once it is due (`common_timer_get`);
    /// while it waits for the dequeue of its signal, to the first point of
    /// its grid after the read (`hrtimer_forward`).
    pub fn remaining_at(self, host_now: u64) -> u64 {
        if self.active || self.interval_ns == 0 {
            return self.host_deadline.saturating_sub(host_now).max(1);
        }
        if self.host_deadline > host_now {
            return self.host_deadline - host_now;
        }
        let behind = host_now - self.host_deadline;
        self.interval_ns - behind % self.interval_ns
    }

    /// The remaining time of an `ITIMER_REAL` at host read `host_now`, as
    /// `getitimer` and `setitimer`'s old value read it: an armed timer whose
    /// deadline has come reads 1 us, as Linux's `itimer_get_remtime` floors
    /// an active hrtimer (`NSEC_PER_USEC`), so it never reads as disarmed in
    /// microseconds; any other reading is `remaining_at`'s. `timer_gettime`
    /// reads `remaining_at`, whose 1 ns floor is `common_timer_get`'s.
    pub fn itimer_remaining_at(self, host_now: u64) -> u64 {
        if self.active && self.host_deadline <= host_now {
            return 1_000;
        }
        self.remaining_at(host_now)
    }

    /// The remaining time at host read `host_now` of a POSIX timer with no
    /// notification signal (`SIGEV_NONE`), which no expiry ever pops, as
    /// Linux's `common_timer_get` reads it: a periodic one is forwarded
    /// against the read (`timer_forward`), so it reads to the first point of
    /// its grid after the read, as `remaining_at` reads a timer waiting for
    /// its signal's dequeue; a one-shot one reads to its deadline, and 0 once
    /// that has passed ("A single shot SIGEV_NONE timer must return 0, when
    /// it is expired"), where a timer that signals reads 1 ns. `active` is
    /// not read: such a timer is never queued.
    pub fn sigev_none_remaining_at(self, host_now: u64) -> u64 {
        if self.interval_ns == 0 {
            return self.host_deadline.saturating_sub(host_now);
        }
        HostTimerReading {
            active: false,
            ..self
        }
        .remaining_at(host_now)
    }
}

/// How a firing host-clock periodic timer forwards
/// (`TimedEvents::fire_host_timer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimerForward {
    /// Record: past this host `CLOCK_MONOTONIC` read, in nanoseconds, from
    /// the previous host deadline. The timer must be due at the read.
    PastRead(u64),
    /// Replay: by exactly this many intervals, the count record logged with
    /// the firing (`Expiry::steps`).
    Logged(u64),
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#869)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SignalTimerId {
    Alarm(DetPid),
    Posix(DetPid, i32),
    /// A deterministic child-exit `SIGCHLD`, synthesized at the child's
    /// scheduler-ordered `Exit` grant (`t_exit`) rather than delivered by the
    /// host-async kernel signal. `child` is the exiting process (a unique
    /// coalescing key so multiple reaped children never collide); `parent` is
    /// the process that receives the signal. Unlike `Alarm`/`Posix`, a
    /// `ChildExit` event is one-shot and is never re-armed or cancelled, so it
    /// is inserted directly into the timed `map` and bypasses the
    /// `signal_timers` re-arm bookkeeping (see `insert_child_exit`).
    ChildExit {
        child: DetPid,
        parent: DetPid,
    },
}

impl SignalTimerId {
    /// The process the timed signal is delivered to. For `ChildExit` this is the
    /// *parent* (the reaper), not the exiting child.
    pub(super) fn process(self) -> DetPid {
        match self {
            Self::Alarm(pid) | Self::Posix(pid, _) => pid,
            Self::ChildExit { parent, .. } => parent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SignalTimerState {
    /// The pending deadline while `Active`; the last expiry while `Inactive`.
    deadline: LogicalTime,
    interval: LogicalTime,
    phase: AlarmPhase,
    target: SignalTarget,
    sig: TimerSignal,
    /// Under `hermit record` with real time, the host `CLOCK_MONOTONIC`
    /// deadline in nanoseconds the timer fires at; the virtual `deadline`
    /// is its rebased twin, and step2b pops the timer only once the host
    /// clock has reached this. `None` everywhere else.
    host_deadline: Option<u64>,
    /// The key thread's count of host-clock waits and timer armings when
    /// this arming was made (`Scheduler::host_wait_sequence`): with the
    /// key thread, the expiry log names exactly which arming fired. A
    /// re-arm draws anew; a periodic forward draws fresh at pop. Zero
    /// without a host deadline.
    sequence: u64,
}

/// Whether a periodic `ITIMER_REAL` waits for its next expiry or for the
/// dequeue of the copy its last expiry sent
/// (https://github.com/rrnewton/hermit/issues/4139).
///
/// Linux's `it_real_fn` returns `HRTIMER_NORESTART`: an expiry stops the
/// timer, and only a dequeue of a SIGALRM from the process's shared queue
/// restarts it (`posixtimer_rearm_itimer`), on the original grid. So at most
/// one timer SIGALRM is ever outstanding, and missed periods are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlarmPhase {
    /// A deadline is queued in the timed map.
    Active,
    /// The last expiry fired and the timer waits for a shared-queue dequeue;
    /// no deadline is queued. `copy` records that a SIGALRM is known to be in
    /// the process's shared queue.
    Inactive { copy: bool },
}

/// The first point after `t` on the grid `last + k * interval`, for the least
/// `k >= 1` that passes `t` (`k = 1` when `t` is before `last`), or `None`
/// when that point does not fit in 64 bits. Linux's `hrtimer_forward` puts a
/// restarted periodic timer at that point of its grid, dropping the missed
/// periods. Both models of a periodic `ITIMER_REAL` restart there: the traced
/// one (`grid_after`) and the controlled one (`real_timer.rs`).
pub(crate) fn checked_grid_after(
    last: LogicalTime,
    interval: std::num::NonZeroU64,
    t: LogicalTime,
) -> Option<LogicalTime> {
    let k = (t.as_nanos().saturating_sub(last.as_nanos()) / interval).checked_add(1)?;
    k.checked_mul(interval.get())
        .and_then(|step| last.as_nanos().checked_add(step))
        .map(LogicalTime::from_nanos)
}

/// The first point after `t` on the grid `last + k * interval` (k >= 1), as
/// `checked_grid_after` computes it, saturating at the end of time. An
/// interval of zero counts as one nanosecond.
pub(crate) fn grid_after(last: LogicalTime, interval: LogicalTime, t: LogicalTime) -> LogicalTime {
    let interval =
        std::num::NonZeroU64::new(interval.as_nanos()).unwrap_or(std::num::NonZeroU64::MIN);
    checked_grid_after(last, interval, t).unwrap_or(LogicalTime::from_nanos(u64::MAX))
}

/// What a signal timer does when it expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimerSignal {
    /// Send this signal.
    Send(Signal),
    /// End the run with a named refusal. The POSIX timer notifies with this
    /// real-time signal, which Detcore does not deliver from a timer; the timer could be
    /// created and armed as on Linux, and only its expiration is unserviceable
    /// (<https://github.com/rrnewton/hermit/issues/3893>).
    RefuseRealTime(i32),
}

impl From<Signal> for TimerSignal {
    fn from(signal: Signal) -> Self {
        TimerSignal::Send(signal)
    }
}

impl fmt::Display for TimerSignal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TimerSignal::Send(signal) => write!(f, "{}", signal),
            TimerSignal::RefuseRealTime(signo) => write!(f, "real-time signal {}", signo),
        }
    }
}

/// Who receives a signal timer's expiration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SignalTarget {
    /// The timer's process (`SignalTimerId::process`), preferring this thread
    /// when it is live: a process-directed signal, which any thread of the
    /// process that does not block it may take.
    Process(DetTid),
    /// Exactly this thread: a `SIGEV_THREAD_ID` POSIX timer, which Linux
    /// queues on the named thread's private queue and drops once that thread
    /// has exited (<https://github.com/rrnewton/hermit/issues/4164>).
    Thread(DetTid),
}

impl SignalTarget {
    /// The preferred thread of a process-directed expiration, or the named
    /// thread of a thread-directed one.
    pub fn tid(self) -> DetTid {
        match self {
            SignalTarget::Process(tid) | SignalTarget::Thread(tid) => tid,
        }
    }
}

impl fmt::Display for SignalTarget {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            SignalTarget::Process(tid) => write!(f, "{}", tid),
            SignalTarget::Thread(tid) => write!(f, "thread {}", tid),
        }
    }
}

/// An event that occurs at a particular time in the execution, typically at an offset in the future.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimedEvent {
    // An upcoming timer signal and who receives it.
    SignalEvt(SignalTimerId, SignalTarget, TimerSignal),

    /// A timed event on a particular thread (sleep, timeout, etc)
    ThreadEvt(DetTid),
}

impl fmt::Display for TimedEvent {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TimedEvent::ThreadEvt(dt) => write!(f, "ThreadEvt({})", dt),
            TimedEvent::SignalEvt(id, dt, sig) => {
                write!(f, "SignalEvt({:?},{},{})", id, dt, sig)
            }
        }
    }
}

impl TimedEvents {
    /// Queue a thread's timed wait to end at `ns`, its deadline.
    pub fn insert(&mut self, ns: LogicalTime, dt: DetTid) {
        self.promised.remove(&dt);
        self.insert_thread_event(ns, dt);
    }

    /// Queue a thread's timed wait that runs on the host clock (`HostWait`).
    /// It never sits in the virtual-time map, so nothing but its expiry
    /// (`take_host_wait`, at record's pop or replay's logged line) or any
    /// other end of the wait (`remove`) drops it.
    pub(crate) fn insert_host(&mut self, dt: DetTid, wait: HostWait) {
        self.promised.remove(&dt);
        assert!(
            self.thread_deadline(dt).is_none(),
            "TimedEvents::insert_host should not take a DetTid which is *already* waiting: {}",
            dt
        );
        self.host_waits.insert(dt, wait);
    }

    /// The host-clock wait of `dt`, if it has one.
    pub(crate) fn host_wait(&self, dt: DetTid) -> Option<HostWait> {
        self.host_waits.get(&dt).copied()
    }

    /// Every filed host-clock wait, by thread.
    pub(crate) fn host_waits(&self) -> impl Iterator<Item = (DetTid, HostWait)> + '_ {
        self.host_waits.iter().map(|(dt, wait)| (*dt, *wait))
    }

    /// Whether any host-clock wait is filed, current or not. The scheduler
    /// asks whether a current one can wake a thread instead
    /// (`Scheduler::a_current_host_wait_can_wake`).
    #[cfg(test)]
    pub(crate) fn has_host_waits(&self) -> bool {
        !self.host_waits.is_empty()
    }

    /// The earliest host deadline of any host-clock wait, in nanoseconds.
    pub(crate) fn earliest_host_deadline(&self) -> Option<u64> {
        self.host_waits
            .values()
            .filter_map(|wait| wait.host_deadline)
            .min()
    }

    /// Every host-clock wait due at `host_now`, in canonical order (host
    /// deadline, thread, sequence), without removing any: group 3 merges
    /// these with due timers and pollers before popping each in order.
    pub(crate) fn due_host_waits(&self, host_now: u64) -> Vec<(DetTid, HostWait)> {
        let mut due: Vec<(DetTid, HostWait)> = self
            .host_waits
            .iter()
            .filter(|(_, wait)| wait.host_deadline.is_some_and(|due| due <= host_now))
            .map(|(dt, wait)| (*dt, *wait))
            .collect();
        due.sort_by_key(|(dt, wait)| (wait.host_deadline, *dt, wait.sequence));
        due
    }

    /// Under replay, end the host-clock wait of `dt` that the expiry log
    /// names by `sequence` and `kind`; `None`, leaving everything as it was,
    /// when `dt` has no such wait.
    pub(crate) fn take_host_wait(
        &mut self,
        dt: DetTid,
        sequence: u64,
        kind: super::expiry_log::ExpiryKind,
    ) -> Option<HostWait> {
        match self.host_waits.get(&dt) {
            Some(wait) if wait.sequence == sequence && wait.kind == kind => {
                self.host_waits.remove(&dt)
            }
            _ => None,
        }
    }

    /// Queue a thread's timed wait whose deadline is `deadline` to end at the
    /// wake threshold `wake` that `--chaos-timed-wait-spread` drew for it. A
    /// threshold before the deadline is remembered, so that popping it
    /// advances the clock to the deadline first (`take_promise`).
    pub fn insert_spread(&mut self, wake: LogicalTime, deadline: LogicalTime, dt: DetTid) {
        if wake < deadline {
            self.promised.insert(dt, (wake, deadline));
        } else {
            self.promised.remove(&dt);
        }
        self.insert_thread_event(wake, dt);
    }

    /// The deadline promised to `dt`, if its queued wake threshold `at` came
    /// before it (`insert_spread`), without taking it out of the record.
    pub fn promised_deadline(&self, dt: DetTid, at: LogicalTime) -> Option<LogicalTime> {
        match self.promised.get(&dt) {
            Some(&(wake, deadline)) if wake == at => Some(deadline),
            _ => None,
        }
    }

    /// The deadline promised to `dt` whose wake threshold `at` just popped,
    /// taken out of the record; `None` when its wait ended at its deadline.
    pub fn take_promise(&mut self, dt: DetTid, at: LogicalTime) -> Option<LogicalTime> {
        match self.promised.get(&dt) {
            Some(&(wake, deadline)) if wake == at => {
                self.promised.remove(&dt);
                Some(deadline)
            }
            _ => None,
        }
    }

    fn insert_thread_event(&mut self, ns: LogicalTime, dt: DetTid) {
        assert!(
            !self.host_waits.contains_key(&dt),
            "TimedEvents::insert should not take a DetTid which waits on the host clock: {}",
            dt
        );
        let set = self.map.entry(ns).or_default();
        if !set.insert(TimedEvent::ThreadEvt(dt)) {
            panic!(
                "TimedEvents::insert should not take a DetTid which is *already* in the set: {}",
                dt
            );
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    #[allow(
        clippy::too_many_arguments,
        reason = "timer registration mirrors the RPC variants' flat fields"
    )]
    fn insert_signal_timer(
        &mut self,
        id: SignalTimerId,
        ns: LogicalTime,
        target: SignalTarget,
        sig: TimerSignal,
        interval: LogicalTime,
        host_deadline: Option<u64>,
        sequence: u64,
    ) -> Option<SignalTimerState> {
        let old = self.signal_timers.insert(
            id,
            SignalTimerState {
                deadline: ns,
                interval,
                phase: AlarmPhase::Active,
                target,
                sig,
                host_deadline,
                sequence,
            },
        );
        self.clear_old_signal_timer(id, old);

        let set = self.map.entry(ns).or_default();
        let evt = TimedEvent::SignalEvt(id, target, sig);
        if !set.insert(evt) {
            panic!(
                "TimedEvents::insert_signal_timer should not insert an event which is already in the set: {}",
                evt
            );
        }
        old
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    // Return the last alarm state for this pid, if any.
    #[allow(
        clippy::too_many_arguments,
        reason = "timer registration mirrors the RPC variants' flat fields"
    )]
    pub fn insert_alarm(
        &mut self,
        ns: LogicalTime,
        dp: DetPid,
        dt: DetTid,
        sig: Signal,
        interval: LogicalTime,
        host_deadline: Option<u64>,
        sequence: u64,
    ) -> Option<(LogicalTime, LogicalTime)> {
        self.insert_signal_timer(
            SignalTimerId::Alarm(dp),
            ns,
            SignalTarget::Process(dt),
            sig.into(),
            interval,
            host_deadline,
            sequence,
        )
        .map(|state| (state.deadline, state.interval))
    }

    /// Replace a process-owned controlled real-timer deadline without entering legacy recurrence.
    /// Publication is process-owned, and receiver selection is a separate phase;
    /// the task that armed the timer does not own its later delivery.
    pub fn insert_controlled_real_timer_deadline(&mut self, deadline: LogicalTime, pid: DetPid) {
        assert!(!self.signal_timers.contains_key(&SignalTimerId::Alarm(pid)));
        self.remove_controlled_real_timer_deadline(pid);
        self.controlled_real_timer_deadlines.insert(pid, deadline);
        self.map
            .entry(deadline)
            .or_default()
            .insert(TimedEvent::SignalEvt(
                SignalTimerId::Alarm(pid),
                SignalTarget::Process(pid),
                Signal::SIGALRM.into(),
            ));
    }

    pub fn remove_controlled_real_timer_deadline(&mut self, pid: DetPid) {
        let old = self
            .controlled_real_timer_deadlines
            .remove(&pid)
            .map(|deadline| SignalTimerState {
                deadline,
                interval: LogicalTime::ZERO,
                phase: AlarmPhase::Active,
                target: SignalTarget::Process(pid),
                sig: Signal::SIGALRM.into(),
                host_deadline: None,
                sequence: 0,
            });
        self.clear_old_signal_timer(SignalTimerId::Alarm(pid), old);
    }

    pub fn alarm_state(&self, pid: DetPid) -> Option<(LogicalTime, LogicalTime)> {
        self.signal_timers
            .get(&SignalTimerId::Alarm(pid))
            .map(|s| (s.deadline, s.interval))
    }

    /// The host deadline of signal timer `id`, if it has one. Test-only
    /// until step2b's host-timer pop reads it in production.
    #[cfg(test)]
    pub(crate) fn signal_timer_host_deadline(&self, id: SignalTimerId) -> Option<u64> {
        self.signal_timers
            .get(&id)
            .and_then(|state| state.host_deadline)
    }

    pub fn thread_deadline(&self, tid: DetTid) -> Option<LogicalTime> {
        if let Some(wait) = self.host_waits.get(&tid) {
            return Some(wait.virtual_deadline);
        }
        self.map.iter().find_map(|(deadline, events)| {
            events
                .contains(&TimedEvent::ThreadEvt(tid))
                .then_some(*deadline)
        })
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    fn clear_old_signal_timer(&mut self, id: SignalTimerId, old: Option<SignalTimerState>) {
        if let Some(state) = old.filter(|state| state.phase == AlarmPhase::Active) {
            // The `map` entry may already be gone if the alarm fired (was
            // popped by `pop_if_before`) before being cleared. Clearing an
            // already-fired alarm is a no-op rather than an invariant break.
            let Some(set) = self.map.get_mut(&state.deadline) else {
                return;
            };

            // Could use a drain_filter here, but it is nightly only:
            let mut to_remove = None;
            for evt in set.iter() {
                if matches!(evt, TimedEvent::SignalEvt(evt_id, _, _) if *evt_id == id) {
                    assert!(to_remove.is_none());
                    to_remove = Some(*evt);
                }
            }
            if let Some(evt) = to_remove {
                assert!(set.remove(&evt));
            }

            // Preserve the invariant that `map` never holds an empty set, which
            // `is_empty()` and `iter()` rely on.
            if set.is_empty() {
                self.map.remove(&state.deadline);
            }
        }
    }

    // Return the time of any previous alarm on this process.
    pub fn remove_alarm(&mut self, dp: DetPid) -> Option<(LogicalTime, LogicalTime)> {
        self.remove_signal_timer(SignalTimerId::Alarm(dp))
            .map(|state| (state.deadline, state.interval))
    }

    /// Register a one-shot, deterministic child-exit `SIGCHLD` to be delivered to
    /// `parent` at logical time `ns` (the child's `Exit` grant time plus a tick).
    /// `parent_tid` is the thread the delivery prefers: the thread that created
    /// the child where gated waits model interruption, otherwise the leader.
    /// Inserted directly into the timed `map`,
    /// deliberately bypassing the `signal_timers` re-arm/cancel bookkeeping used
    /// by `alarm`/`setitimer`/POSIX timers: a child exit fires exactly once and
    /// is never re-armed or replaced, and its key (`ChildExit{child,parent}`) is
    /// unique per exiting child, so it cannot collide with a concurrent
    /// `Alarm`/`Posix` timer on the same process. If an identical event is
    /// already queued at `ns` (the same child reported twice), the insert is a
    /// no-op — the redundant delivery is coalesced, matching Linux `SIGCHLD`.
    pub fn insert_child_exit(
        &mut self,
        ns: LogicalTime,
        child: DetPid,
        parent: DetPid,
        parent_tid: DetTid,
    ) {
        let evt = TimedEvent::SignalEvt(
            SignalTimerId::ChildExit { child, parent },
            SignalTarget::Process(parent_tid),
            Signal::SIGCHLD.into(),
        );
        // BTreeSet::insert returns false on a duplicate; coalescing it is
        // intentional (see doc comment) rather than a panic.
        self.map.entry(ns).or_default().insert(evt);
    }

    /// Note the commit time C of `child`'s exit, the host read taken when
    /// the scheduler committed it. The first commit wins: a coalesced
    /// duplicate insert is the same exit, not a new one.
    pub(crate) fn note_child_exit_commit(&mut self, child: DetPid, commit: u64) {
        self.child_exit_commit.entry(child).or_insert(commit);
    }

    /// Drop the commit time of `child`'s exit, when its event pops.
    fn drop_child_exit_commit(&mut self, evt: TimedEvent) {
        if let TimedEvent::SignalEvt(SignalTimerId::ChildExit { child, .. }, ..) = evt {
            self.child_exit_commit.remove(&child);
        }
    }

    /// Every queued child-exit SIGCHLD: the exiting child, its event time
    /// and its commit time C. An expiry pass merges these with its due
    /// expiries by host time.
    pub(crate) fn committed_sigchlds(&self) -> Vec<(DetPid, LogicalTime, u64)> {
        let mut committed = Vec::new();
        for (time_ns, set) in self.map.iter() {
            for evt in set.iter() {
                if let TimedEvent::SignalEvt(SignalTimerId::ChildExit { child, .. }, ..) = evt {
                    let commit = self.child_exit_commit.get(child).copied();
                    debug_assert!(
                        commit.is_some(),
                        "a committed SIGCHLD has its commit time in record"
                    );
                    committed.push((*child, *time_ns, commit.unwrap_or(u64::MAX)));
                }
            }
        }
        committed
    }

    /// Take `child`'s queued child-exit event, with its time, for replay's
    /// `sigchld` line naming it; `None`, leaving everything as it was,
    /// when no such event is queued.
    pub(crate) fn take_child_exit(&mut self, child: DetPid) -> Option<(LogicalTime, TimedEvent)> {
        let found = self.map.iter().find_map(|(time_ns, set)| {
            set.iter().find_map(|evt| match evt {
                evt @ TimedEvent::SignalEvt(SignalTimerId::ChildExit { child: queued, .. }, ..)
                    if *queued == child =>
                {
                    Some((*time_ns, *evt))
                }
                _ => None,
            })
        })?;
        let (time_ns, evt) = found;
        let set = self.map.get_mut(&time_ns).expect("scanned entry");
        assert!(set.remove(&evt), "scanned event");
        if set.is_empty() {
            self.map.remove(&time_ns);
        }
        self.child_exit_commit.remove(&child);
        Some((time_ns, evt))
    }

    /// How many child-exit SIGCHLDs are queued: replay's `sigchld` lines
    /// must name exactly these, all of them.
    pub(crate) fn child_exit_count(&self) -> usize {
        self.map
            .values()
            .map(|set| {
                set.iter()
                    .filter(|evt| {
                        matches!(
                            evt,
                            TimedEvent::SignalEvt(SignalTimerId::ChildExit { .. }, ..)
                        )
                    })
                    .count()
            })
            .sum()
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    #[allow(
        clippy::too_many_arguments,
        reason = "timer registration mirrors the RPC variants' flat fields"
    )]
    pub fn insert_posix_timer(
        &mut self,
        ns: LogicalTime,
        dp: DetPid,
        target: SignalTarget,
        timer_id: i32,
        sig: TimerSignal,
        interval: LogicalTime,
        host_deadline: Option<u64>,
        sequence: u64,
    ) {
        self.insert_signal_timer(
            SignalTimerId::Posix(dp, timer_id),
            ns,
            target,
            sig,
            interval,
            host_deadline,
            sequence,
        );
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    pub fn remove_posix_timer(&mut self, dp: DetPid, timer_id: i32) {
        self.remove_signal_timer(SignalTimerId::Posix(dp, timer_id));
    }

    /// Successful exec deletes POSIX timers, but preserves alarm()/ITIMER_REAL.
    /// Cancel both the deadline and periodic rearming state, including timers
    /// armed by a sibling. Other processes and non-timer events are untouched.
    pub fn remove_posix_timers(&mut self, dp: DetPid) {
        let ids: Vec<_> = self
            .signal_timers
            .keys()
            .copied()
            .filter(|id| matches!(id, SignalTimerId::Posix(pid, _) if *pid == dp))
            .collect();
        for id in ids {
            self.remove_signal_timer(id);
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    fn remove_signal_timer(&mut self, id: SignalTimerId) -> Option<SignalTimerState> {
        let old = self.signal_timers.remove(&id);
        self.clear_old_signal_timer(id, old);
        old
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-841): Review non-mutating logical alarm lookup.
    pub fn alarm_time(&self, dp: DetPid) -> Option<LogicalTime> {
        self.signal_timers
            .get(&SignalTimerId::Alarm(dp))
            .filter(|state| state.phase == AlarmPhase::Active)
            .map(|state| state.deadline)
    }

    /// The phase of `dp`'s `ITIMER_REAL`, if one is armed.
    pub(crate) fn alarm_phase(&self, dp: DetPid) -> Option<AlarmPhase> {
        self.signal_timers
            .get(&SignalTimerId::Alarm(dp))
            .map(|state| state.phase)
    }

    /// After the pop at `fired_at` of `dp`'s periodic `ITIMER_REAL` (which
    /// `pop_if_before` re-armed at `fired_at + interval`), replace that
    /// legacy recurrence: `Some(copy)` makes the timer `Inactive`, waiting for
    /// a dequeue; `None` forwards it to the first grid point after `now`
    /// (dropping missed periods). Does nothing unless the timer is still the
    /// one that fired.
    pub(crate) fn alarm_after_fire(
        &mut self,
        dp: DetPid,
        fired_at: LogicalTime,
        inactive_with_copy: Option<bool>,
        now: LogicalTime,
    ) {
        self.signal_timer_after_fire(SignalTimerId::Alarm(dp), fired_at, inactive_with_copy, now);
    }

    /// [`Self::alarm_after_fire`] for any periodic signal timer `id`: a POSIX
    /// timer waits for the dequeue of its signal too
    /// (<https://github.com/rrnewton/hermit/issues/4262>).
    pub(crate) fn signal_timer_after_fire(
        &mut self,
        id: SignalTimerId,
        fired_at: LogicalTime,
        inactive_with_copy: Option<bool>,
        now: LogicalTime,
    ) {
        let Some(state) = self.signal_timers.get(&id).copied() else {
            return;
        };
        if state.phase != AlarmPhase::Active
            || state.interval == LogicalTime::ZERO
            || state.deadline != fired_at + state.interval
        {
            return;
        }
        self.clear_old_signal_timer(id, Some(state));
        let entry = self.signal_timers.get_mut(&id).unwrap();
        match inactive_with_copy {
            Some(copy) => {
                entry.deadline = fired_at;
                entry.phase = AlarmPhase::Inactive { copy };
            }
            None => {
                let next = grid_after(fired_at, state.interval, now);
                entry.deadline = next;
                self.map
                    .entry(next)
                    .or_default()
                    .insert(TimedEvent::SignalEvt(id, state.target, state.sig));
            }
        }
    }

    /// Restart an `Inactive` `ITIMER_REAL` of `dp` at the first grid point
    /// after `t`. Returns the new deadline, or `None` if the timer is not
    /// `Inactive`.
    pub(crate) fn alarm_rearm_after(&mut self, dp: DetPid, t: LogicalTime) -> Option<LogicalTime> {
        self.signal_timer_rearm_after(SignalTimerId::Alarm(dp), t)
    }

    /// [`Self::alarm_rearm_after`] for any signal timer `id`.
    pub(crate) fn signal_timer_rearm_after(
        &mut self,
        id: SignalTimerId,
        t: LogicalTime,
    ) -> Option<LogicalTime> {
        let state = self.signal_timers.get_mut(&id)?;
        let AlarmPhase::Inactive { .. } = state.phase else {
            return None;
        };
        let next = grid_after(state.deadline, state.interval, t);
        state.deadline = next;
        state.phase = AlarmPhase::Active;
        let evt = TimedEvent::SignalEvt(id, state.target, state.sig);
        self.map.entry(next).or_default().insert(evt);
        Some(next)
    }

    /// Signal timer `id`'s deadline (the last expiry while `Inactive`), its
    /// interval and its phase, if it is armed.
    pub(crate) fn signal_timer_state(
        &self,
        id: SignalTimerId,
    ) -> Option<(LogicalTime, LogicalTime, AlarmPhase)> {
        self.signal_timers
            .get(&id)
            .map(|state| (state.deadline, state.interval, state.phase))
    }

    /// Signal timer `id`'s host-clock reading, if it is armed on the host
    /// clock: its host deadline, a point of its grid on the host clock,
    /// with its interval in nanoseconds and whether it is `Active`. The
    /// caller compares it with a recorded host read.
    pub(crate) fn signal_timer_host(&self, id: SignalTimerId) -> Option<HostTimerReading> {
        let state = self.signal_timers.get(&id)?;
        Some(HostTimerReading {
            host_deadline: state.host_deadline?,
            interval_ns: state.interval.as_nanos(),
            active: matches!(state.phase, AlarmPhase::Active),
        })
    }

    /// `dp`'s POSIX timers notifying `signal` that are `Inactive`, waiting for
    /// the dequeue of their entry.
    pub(crate) fn inactive_posix_timers(&self, dp: DetPid, signal: Signal) -> Vec<SignalTimerId> {
        self.signal_timers
            .iter()
            .filter(|(id, state)| {
                matches!(id, SignalTimerId::Posix(owner, _) if *owner == dp)
                    && matches!(state.phase, AlarmPhase::Inactive { .. })
                    && state.sig == TimerSignal::Send(signal)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// The processes whose `ITIMER_REAL` is `Inactive`, in process order.
    pub(crate) fn inactive_alarm_processes(&self) -> Vec<DetPid> {
        self.signal_timers
            .iter()
            .filter_map(|(id, state)| match (id, state.phase) {
                (SignalTimerId::Alarm(pid), AlarmPhase::Inactive { .. }) => Some(*pid),
                _ => None,
            })
            .collect()
    }

    /// Record whether a SIGALRM is known to be in `dp`'s shared queue while
    /// its `ITIMER_REAL` is `Inactive`.
    pub(crate) fn alarm_set_copy(&mut self, dp: DetPid, copy: bool) {
        if let Some(state) = self.signal_timers.get_mut(&SignalTimerId::Alarm(dp))
            && let AlarmPhase::Inactive { .. } = state.phase
        {
            state.phase = AlarmPhase::Inactive { copy };
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    pub fn remove_process_timers(&mut self, dp: DetPid) {
        self.remove_controlled_real_timer_deadline(dp);
        let ids: Vec<_> = self
            .signal_timers
            .keys()
            .copied()
            .filter(|id| match id {
                SignalTimerId::Alarm(pid) | SignalTimerId::Posix(pid, _) => *pid == dp,
                // `ChildExit` events are never stored in `signal_timers`, so this
                // arm is unreachable in practice; it exists only for exhaustiveness.
                SignalTimerId::ChildExit { .. } => false,
            })
            .collect();
        for id in ids {
            self.remove_signal_timer(id);
        }
    }

    /// The number of distinct virtual deadlines, plus the number of
    /// host-clock waits.
    pub fn len(&self) -> usize {
        self.map.len() + self.host_waits.len()
    }

    /// Return the next event if its target time of occurrence is before the supplied time.
    /// Being a "pop", this destructively removes the entry.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    pub fn pop_if_before(
        &mut self,
        current_time: LogicalTime,
    ) -> Option<(LogicalTime, TimedEvent)> {
        let (time_ns, evt) = if let Some(mut entry) = self.map.first_entry() {
            let time_ns = *entry.key();
            if time_ns <= current_time {
                let set = entry.get_mut();
                let evt = set.pop_first().expect("inner set cannot be empty");
                if set.is_empty() {
                    entry.remove();
                }
                Some((time_ns, evt))
            } else {
                None
            }
        } else {
            None
        }?;

        if let TimedEvent::SignalEvt(SignalTimerId::Alarm(pid), _, _) = evt
            && self.controlled_real_timer_deadlines.get(&pid) == Some(&time_ns)
        {
            self.controlled_real_timer_deadlines.remove(&pid);
            return Some((time_ns, evt));
        }
        self.signal_timer_post_pop(evt, time_ns);
        self.drop_child_exit_commit(evt);
        Some((time_ns, evt))
    }

    /// Bookkeeping after a signal timer's map event popped: drop a one-shot,
    /// rearm a periodic one interval out. Shared by the virtual pop and the
    /// host-clock pop; the host path forwards the host deadline and draws a
    /// fresh sequence separately.
    fn signal_timer_post_pop(&mut self, evt: TimedEvent, time_ns: LogicalTime) {
        if let TimedEvent::SignalEvt(id, _, _) = evt
            && self
                .signal_timers
                .get(&id)
                .is_some_and(|state| state.deadline == time_ns)
        {
            let state = self.signal_timers.get_mut(&id).unwrap();
            if state.interval == LogicalTime::ZERO {
                self.signal_timers.remove(&id);
            } else {
                state.deadline = time_ns + state.interval;
                let next_deadline = state.deadline;
                self.map.entry(next_deadline).or_default().insert(evt);
            }
        }
    }

    /// Pop the next event unconditionally, if available.
    pub fn pop(&mut self) -> Option<(LogicalTime, TimedEvent)> {
        self.pop_if_before(LogicalTime::MAX)
    }

    /// Whether a signal event's timer runs on the host clock: an armed
    /// `ITIMER_REAL` or POSIX timer with a host deadline. Child-exit and
    /// controlled-timer events never do.
    fn signal_event_is_host(&self, id: &SignalTimerId) -> bool {
        self.signal_timers
            .get(id)
            .is_some_and(|state| state.host_deadline.is_some())
    }

    /// The earliest due event that is not a host-clock timer's, if any is
    /// due: group 2 of an expiry pass pops host timers separately, in
    /// canonical order with the waits, so the virtual pop skips them.
    pub fn pop_if_before_skipping_host(
        &mut self,
        current_time: LogicalTime,
    ) -> Option<(LogicalTime, TimedEvent)> {
        // The earliest event may be a host timer's; scan in order for the
        // first due event that is not one. The scan restarts the borrow
        // per entry so the pop below can mutate.
        let found = self
            .map
            .iter()
            .take_while(|(time_ns, _)| **time_ns <= current_time)
            .find_map(|(time_ns, set)| {
                set.iter().find_map(|evt| match evt {
                    TimedEvent::SignalEvt(id, _, _) if self.signal_event_is_host(id) => None,
                    evt => Some((*time_ns, *evt)),
                })
            })?;
        let (time_ns, evt) = found;
        let set = self.map.get_mut(&time_ns).expect("scanned entry");
        assert!(set.remove(&evt), "scanned event");
        if set.is_empty() {
            self.map.remove(&time_ns);
        }
        // A host timer never reaches here (skipped above), so no host
        // deadline is forwarded.
        self.signal_timer_post_pop(evt, time_ns);
        self.drop_child_exit_commit(evt);
        Some((time_ns, evt))
    }

    /// The earliest due event that is neither a host-clock timer's nor a
    /// child-exit SIGCHLD's, if any is due: group 2 of an expiry pass pops
    /// other virtual-only events by today's one-pop rule, while the pass's
    /// committed SIGCHLDs merge with its expiries by host time.
    pub fn pop_if_before_skipping_host_and_sigchld(
        &mut self,
        current_time: LogicalTime,
    ) -> Option<(LogicalTime, TimedEvent)> {
        let found = self
            .map
            .iter()
            .take_while(|(time_ns, _)| **time_ns <= current_time)
            .find_map(|(time_ns, set)| {
                set.iter().find_map(|evt| match evt {
                    TimedEvent::SignalEvt(id, _, _) if self.signal_event_is_host(id) => None,
                    TimedEvent::SignalEvt(SignalTimerId::ChildExit { .. }, _, _) => None,
                    evt => Some((*time_ns, *evt)),
                })
            })?;
        let (time_ns, evt) = found;
        let set = self.map.get_mut(&time_ns).expect("scanned entry");
        assert!(set.remove(&evt), "scanned event");
        if set.is_empty() {
            self.map.remove(&time_ns);
        }
        self.signal_timer_post_pop(evt, time_ns);
        Some((time_ns, evt))
    }

    /// The drain's pop: as above, except a periodic non-host timer forwards
    /// arithmetically to its first grid point past `current_time`, as Linux's
    /// `hrtimer_forward` does. The ordinary pop rearms one interval out, so
    /// draining it would spin one iteration per missed period under the
    /// scheduler lock, and forever at the end of time. Each timer therefore
    /// pops at most once here, and one with no grid point past the current
    /// time is removed rather than reinserted due.
    pub fn pop_if_before_skipping_host_and_sigchld_forwarding_periodic(
        &mut self,
        current_time: LogicalTime,
    ) -> Option<(LogicalTime, TimedEvent)> {
        let (time_ns, evt) = self.pop_if_before_skipping_host_and_sigchld(current_time)?;
        if let TimedEvent::SignalEvt(id, _, _) = evt
            && let Some(state) = self.signal_timers.get(&id)
            && state.host_deadline.is_none()
            && state.interval != LogicalTime::ZERO
        {
            let interval = state.interval;
            let rearmed = state.deadline;
            if let Some(set) = self.map.get_mut(&rearmed) {
                set.remove(&evt);
                if set.is_empty() {
                    self.map.remove(&rearmed);
                }
            }
            let next = grid_after(time_ns, interval, current_time);
            if next <= current_time {
                self.signal_timers.remove(&id);
            } else {
                self.signal_timers
                    .get_mut(&id)
                    .expect("armed timer")
                    .deadline = next;
                self.map.entry(next).or_default().insert(evt);
            }
        }
        Some((time_ns, evt))
    }

    /// The earliest child-exit or finite thread event, if any: under
    /// host-clock record and replay, step2d jumps and deadlock-avoidance
    /// pops target these only. Host-clock timers pop on the host clock
    /// in step2b, and CPU-clock timers are never jumped to ahead of a
    /// host-clock wait; a lone one does not hold off the deadlock
    /// verdict. Indefinite thread events keep today's arms.
    pub fn next_host_jump_target(&self) -> Option<LogicalTime> {
        self.map.iter().find_map(|(time_ns, set)| {
            set.iter()
                .any(|evt| match evt {
                    TimedEvent::ThreadEvt(_) => !time_ns.is_indefinite(),
                    TimedEvent::SignalEvt(SignalTimerId::ChildExit { .. }, _, _) => true,
                    TimedEvent::SignalEvt(_, _, _) => false,
                })
                .then_some(*time_ns)
        })
    }

    /// Pop the earliest child-exit or finite thread event, for the jump
    /// above. Returns the event and its time.
    pub fn pop_host_jump_target(&mut self) -> Option<(LogicalTime, TimedEvent)> {
        let found = self.map.iter().find_map(|(time_ns, set)| {
            set.iter().find_map(|evt| match evt {
                evt @ TimedEvent::ThreadEvt(_) if !time_ns.is_indefinite() => {
                    Some((*time_ns, *evt))
                }
                evt @ TimedEvent::SignalEvt(SignalTimerId::ChildExit { .. }, _, _) => {
                    Some((*time_ns, *evt))
                }
                _ => None,
            })
        })?;
        let (time_ns, evt) = found;
        let set = self.map.get_mut(&time_ns).expect("scanned entry");
        assert!(set.remove(&evt), "scanned event");
        if set.is_empty() {
            self.map.remove(&time_ns);
        }
        self.drop_child_exit_commit(evt);
        Some((time_ns, evt))
    }

    /// Whether any host-clock timer is armed: under host-clock record and
    /// replay, step2d backs off toward it instead of reporting deadlock.
    pub fn has_armed_host_timers(&self) -> bool {
        self.signal_timers
            .values()
            .any(|state| matches!(state.phase, AlarmPhase::Active) && state.host_deadline.is_some())
    }

    /// Whether an indefinite thread event is queued: under host-clock
    /// record and replay, step2d keeps today's indefinite arms for one.
    /// (`next_deadline` cannot answer this: a finite CPU-clock timer
    /// sorts ahead of it.)
    pub fn has_indefinite_thread_event(&self) -> bool {
        self.map.iter().any(|(time_ns, set)| {
            time_ns.is_indefinite()
                && set
                    .iter()
                    .any(|evt| matches!(evt, TimedEvent::ThreadEvt(_)))
        })
    }

    /// The earliest host deadline of any armed host-clock timer, in
    /// nanoseconds, if one is armed.
    pub fn earliest_host_timer_deadline(&self) -> Option<u64> {
        self.signal_timers
            .values()
            .filter(|state| matches!(state.phase, AlarmPhase::Active))
            .filter_map(|state| state.host_deadline)
            .min()
    }

    /// Fire armed host-clock timer `id`: remove its map event, drop a
    /// one-shot, and forward a periodic timer from its previous host
    /// deadline, as `hrtimer_forward` does: in record past the pass's host
    /// read (`TimerForward::PastRead`), with no drift however late the read;
    /// in replay by the step count record logged (`TimerForward::Logged`),
    /// so the timer's host and virtual deadlines after the firing are
    /// record's. The virtual twin advances by the same steps, and the arming
    /// draws fresh `sequence`. Returns what dispatch needs, with the number
    /// of intervals the firing forwarded (0 for a one-shot; the steps past
    /// the first are this delivery's overruns). `None` when the timer is not
    /// armed with a host deadline (due at the read, in record): group 3
    /// collects due timers first, so this fires, and a dispatch side effect
    /// that disarmed it first skips without logging.
    pub fn fire_host_timer(
        &mut self,
        id: SignalTimerId,
        forward: TimerForward,
        sequence: u64,
    ) -> Option<(SignalTarget, TimerSignal, LogicalTime, u64)> {
        let state = self.signal_timers.get(&id)?;
        let due = state.host_deadline?;
        if !matches!(state.phase, AlarmPhase::Active)
            || matches!(forward, TimerForward::PastRead(host_now) if due > host_now)
        {
            return None;
        }
        let (target, sig, deadline, interval) =
            (state.target, state.sig, state.deadline, state.interval);
        let evt = TimedEvent::SignalEvt(id, target, sig);
        if let Some(set) = self.map.get_mut(&deadline) {
            set.remove(&evt);
            if set.is_empty() {
                self.map.remove(&deadline);
            }
        }
        if interval == LogicalTime::ZERO {
            self.signal_timers.remove(&id);
            return Some((target, sig, deadline, 0));
        }
        // A periodic timer forwards from its previous host deadline,
        // computed arithmetically (a loop could spin a billion steps for a
        // tiny interval far overdue): the k-th deadline is exactly D0 + k*I.
        // Record counts the steps past the pass's read; replay takes record's
        // count, never a read of its own. The steps past the first are this
        // delivery's overruns; the virtual twin advances by the same steps,
        // and the arming draws fresh `sequence`.
        let step = interval.as_nanos();
        let steps = match forward {
            TimerForward::PastRead(host_now) => (host_now - due) / step + 1,
            TimerForward::Logged(steps) => steps,
        };
        let advance = steps.saturating_mul(step);
        let state = self.signal_timers.get_mut(&id).expect("armed timer");
        state.host_deadline = Some(due.saturating_add(advance));
        state.deadline = state.deadline + LogicalTime::from_nanos(advance);
        state.sequence = sequence;
        let new_deadline = state.deadline;
        self.map.entry(new_deadline).or_default().insert(evt);
        Some((target, sig, deadline, steps))
    }

    /// The armed host-clock timer keyed `(thread, sequence)`, for replay:
    /// its id, target, signal, virtual deadline and interval. `None` when
    /// no such timer is armed, which ends replay with a named desync.
    pub fn host_timer_by_key(
        &self,
        thread: DetTid,
        sequence: u64,
    ) -> Option<(
        SignalTimerId,
        SignalTarget,
        TimerSignal,
        LogicalTime,
        LogicalTime,
    )> {
        self.signal_timers.iter().find_map(|(id, state)| {
            if !matches!(state.phase, AlarmPhase::Active) || state.host_deadline.is_none() {
                return None;
            }
            let key = match state.target {
                SignalTarget::Thread(thread) => thread,
                SignalTarget::Process(preferred) => preferred,
            };
            (key == thread && state.sequence == sequence).then_some((
                *id,
                state.target,
                state.sig,
                state.deadline,
                state.interval,
            ))
        })
    }

    /// Every armed host-clock timer due at `host_now`: its id, host
    /// deadline, key thread, sequence and interval, in canonical order
    /// (deadline, thread, sequence). The key thread is the arming thread,
    /// or the named thread for `SIGEV_THREAD_ID`; the sequence is drawn
    /// at arm (re-arm draws anew, forwards draw fresh at pop).
    pub fn due_host_timers(
        &self,
        host_now: u64,
    ) -> Vec<(SignalTimerId, u64, DetTid, u64, LogicalTime)> {
        let mut due: Vec<(SignalTimerId, u64, DetTid, u64, LogicalTime)> = self
            .signal_timers
            .iter()
            .filter(|(_, state)| matches!(state.phase, AlarmPhase::Active))
            .filter_map(|(id, state)| {
                let due = state.host_deadline?;
                (due <= host_now).then(|| {
                    let key = match state.target {
                        SignalTarget::Thread(thread) => thread,
                        SignalTarget::Process(preferred) => preferred,
                    };
                    (*id, due, key, state.sequence, state.interval)
                })
            })
            .collect();
        due.sort_by_key(|(_, due, key, seq, _)| (*due, *key, *seq));
        due
    }

    /// The target time of the earliest pending event, without removing it.
    ///
    /// Callers that decide whether virtual time may be fast-forwarded need to
    /// inspect the deadline *before* committing to popping it; a
    /// [`LogicalTime::is_indefinite`] deadline is not a real deadline.
    /// The period of signal timer `id`, if it is armed and periodic.
    pub(crate) fn signal_timer_period(&self, id: SignalTimerId) -> Option<LogicalTime> {
        self.signal_timers
            .get(&id)
            .map(|state| state.interval)
            .filter(|interval| *interval != LogicalTime::ZERO)
    }

    pub fn next_deadline(&self) -> Option<LogicalTime> {
        self.map.first_key_value().map(|(time_ns, _)| *time_ns)
    }

    /// Are there no timed events waiting? A host-clock wait (`insert_host`)
    /// is one.
    pub fn is_empty(&self) -> bool {
        // Here we rely on the invariant that there are no entries with empty sets on the RHS:
        self.map.is_empty() && self.host_waits.is_empty()
    }

    /// No deadline of any kind, and no alarm, interval or POSIX timer in any
    /// phase (an inactive alarm is reconciled at every quiesced boundary):
    /// nothing here can act at a scheduler pass.
    pub fn holds_nothing(&self) -> bool {
        self.map.is_empty()
            && self.host_waits.is_empty()
            && self.signal_timers.is_empty()
            && self.controlled_real_timer_deadlines.is_empty()
    }

    /// Remove a specific thread from the set of those waiting on time to elapse.
    pub fn remove(&mut self, dettid: DetTid) {
        self.promised.remove(&dettid);
        if self.host_waits.remove(&dettid).is_some() {
            return;
        }
        self.remove_thread_event(dettid);
    }

    fn remove_thread_event(&mut self, dettid: DetTid) {
        let mut to_remove: Option<LogicalTime> = None;
        let mut already_removed = false;
        for (time_key, set) in self.map.iter_mut() {
            let removed = set.remove(&TimedEvent::ThreadEvt(dettid));
            if removed {
                if already_removed {
                    panic!(
                        "invariant violation: multiple entries for dtid {} in TimedEvents",
                        dettid
                    );
                } else {
                    already_removed = true;
                }
            }
            // Cannot allow empty sets to remain:
            if set.is_empty() {
                to_remove = Some(*time_key);
            }
        }
        if let Some(time) = to_remove {
            let _ = self.map.remove(&time);
        }
    }

    /// Iterate over the entries in the TimedEvents collection: the virtual
    /// map in deadline order, then each host-clock wait at its virtual
    /// deadline, in thread order.
    pub fn iter(&self) -> impl Iterator<Item = (LogicalTime, TimedEvent)> + '_ {
        self.map
            .iter()
            .flat_map(|(key, set)| set.iter().map(|dtid| (*key, *dtid)))
            .chain(
                self.host_waits
                    .iter()
                    .map(|(dt, wait)| (wait.virtual_deadline, TimedEvent::ThreadEvt(*dt))),
            )
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn pid(n: i32) -> DetPid {
        DetPid::from_raw(n)
    }
    fn tid(n: i32) -> DetTid {
        DetTid::from_raw(n)
    }
    fn at(ns: u64) -> LogicalTime {
        LogicalTime::from_nanos(ns)
    }

    fn host_wait(
        virtual_ns: u64,
        host_ns: Option<u64>,
        sequence: u64,
        kind: super::super::expiry_log::ExpiryKind,
    ) -> HostWait {
        HostWait {
            virtual_deadline: at(virtual_ns),
            host_deadline: host_ns,
            sequence,
            kind,
        }
    }

    /// A host-clock wait never ends on virtual time: no virtual pop, jump
    /// target or peek sees it, while every reader that asks whether a thread
    /// or the run has a timed event pending does.
    #[test]
    fn a_host_wait_never_ends_on_virtual_time_but_counts_as_pending() {
        use super::super::expiry_log::ExpiryKind;
        let mut events = TimedEvents::default();
        events.insert_host(tid(3), host_wait(100, Some(5_000), 1, ExpiryKind::Sleep));
        assert_eq!(events.pop_if_before(LogicalTime::MAX), None);
        assert_eq!(events.pop(), None);
        assert_eq!(events.next_deadline(), None);
        assert!(!events.is_empty());
        assert!(!events.holds_nothing());
        assert_eq!(events.thread_deadline(tid(3)), Some(at(100)));
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![(at(100), TimedEvent::ThreadEvt(tid(3)))]
        );
        assert_eq!(events.earliest_host_deadline(), Some(5_000));
        // A virtual event beside it pops as before, and only it.
        events.insert(at(50), tid(4));
        assert_eq!(events.next_deadline(), Some(at(50)));
        assert_eq!(
            events.pop_if_before(at(1_000)),
            Some((at(50), TimedEvent::ThreadEvt(tid(4))))
        );
        assert_eq!(events.pop(), None);
        // Nothing sets it aside: the parked observation serves no timed
        // membership, so the wait stays queued until its expiry or `remove`.
        assert_eq!(events.thread_deadline(tid(3)), Some(at(100)));
        events.remove(tid(3));
        assert!(events.is_empty());
        assert!(events.holds_nothing());
    }

    /// Record lists host-clock waits once the host clock reaches them,
    /// in canonical order (host deadline, then thread, then sequence),
    /// and takes each listed one to end it.
    #[test]
    fn due_host_waits_list_in_canonical_order() {
        use super::super::expiry_log::ExpiryKind;
        let mut events = TimedEvents::default();
        events.insert_host(tid(3), host_wait(900, Some(10), 4, ExpiryKind::Sleep));
        events.insert_host(tid(2), host_wait(800, Some(10), 9, ExpiryKind::Futex));
        events.insert_host(tid(7), host_wait(700, Some(5), 1, ExpiryKind::Sleep));
        assert!(events.due_host_waits(4).is_empty());
        assert_eq!(
            events.due_host_waits(10),
            vec![
                (tid(7), host_wait(700, Some(5), 1, ExpiryKind::Sleep)),
                (tid(2), host_wait(800, Some(10), 9, ExpiryKind::Futex)),
                (tid(3), host_wait(900, Some(10), 4, ExpiryKind::Sleep)),
            ]
        );
        assert_eq!(events.earliest_host_deadline(), Some(5));
        for (dtid, wait) in events.due_host_waits(10) {
            assert_eq!(
                events.take_host_wait(dtid, wait.sequence, wait.kind),
                Some(wait)
            );
        }
        assert!(events.due_host_waits(u64::MAX).is_empty());
        assert!(events.is_empty());
    }

    /// Replay ends a host-clock wait only where the log names it, by thread,
    /// sequence and kind, and it has no host deadline to pop by.
    #[test]
    fn replay_takes_only_the_host_wait_the_log_names() {
        use super::super::expiry_log::ExpiryKind;
        let mut events = TimedEvents::default();
        events.insert_host(tid(3), host_wait(100, None, 2, ExpiryKind::Sleep));
        assert!(events.due_host_waits(u64::MAX).is_empty());
        assert_eq!(events.earliest_host_deadline(), None);
        assert_eq!(events.take_host_wait(tid(3), 1, ExpiryKind::Sleep), None);
        assert_eq!(events.take_host_wait(tid(3), 2, ExpiryKind::Futex), None);
        assert_eq!(events.take_host_wait(tid(4), 2, ExpiryKind::Sleep), None);
        assert!(!events.is_empty());
        assert_eq!(
            events.take_host_wait(tid(3), 2, ExpiryKind::Sleep),
            Some(host_wait(100, None, 2, ExpiryKind::Sleep))
        );
        assert!(events.is_empty());
    }

    /// One thread has one timed wait: filing a virtual wait for a thread that
    /// waits on the host clock, or the reverse, is a scheduler bug.
    #[test]
    #[should_panic(expected = "waits on the host clock")]
    fn a_host_waiting_thread_cannot_also_wait_on_virtual_time() {
        use super::super::expiry_log::ExpiryKind;
        let mut events = TimedEvents::default();
        events.insert_host(tid(3), host_wait(100, Some(5), 1, ExpiryKind::Sleep));
        events.insert(at(100), tid(3));
    }

    /// `next_deadline` must report the earliest pending deadline without
    /// consuming it: the scheduler inspects it to decide whether fast-forwarding
    /// virtual time is legitimate at all, and an indefinite front entry must stay
    /// parked rather than be popped.
    #[test]
    fn next_deadline_peeks_without_removing() {
        let mut ev = TimedEvents::default();
        assert_eq!(ev.next_deadline(), None);

        ev.insert(LogicalTime::INDEFINITE, tid(101));
        assert_eq!(ev.next_deadline(), Some(LogicalTime::INDEFINITE));
        assert!(ev.next_deadline().expect("nonempty").is_indefinite());

        // A real deadline sorts ahead of the indefinite sentinel.
        ev.insert(at(1000), tid(100));
        assert_eq!(ev.next_deadline(), Some(at(1000)));
        assert!(!ev.next_deadline().expect("nonempty").is_indefinite());

        // Peeking is non-destructive: both entries are still queued.
        assert_eq!(ev.iter().count(), 2);
        assert_eq!(ev.pop(), Some((at(1000), TimedEvent::ThreadEvt(tid(100)))));
        assert_eq!(ev.next_deadline(), Some(LogicalTime::INDEFINITE));
    }

    /// Regression: an alarm that fires (is popped) must clear its timer
    /// bookkeeping so a subsequent alarm for the same process does not panic in
    /// `clear_old_alarm`. This reproduces the openssl-speed crash, where a
    /// SIGALRM fires and then the next timing round arms another alarm.
    #[test]
    fn reregister_after_fire_does_not_panic() {
        let mut ev = TimedEvents::default();
        let p = pid(100);

        assert_eq!(
            ev.insert_alarm(
                at(1000),
                p,
                tid(100),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );

        // The alarm fires: the scheduler pops the due event.
        assert_eq!(
            ev.pop(),
            Some((
                at(1000),
                TimedEvent::SignalEvt(
                    SignalTimerId::Alarm(p),
                    SignalTarget::Process(tid(100)),
                    Signal::SIGALRM.into()
                ),
            ))
        );
        assert!(ev.is_empty());

        // Arming a new alarm must see no stale previous alarm (the old one has
        // already fired) and must not panic.
        assert_eq!(
            ev.insert_alarm(
                at(2000),
                p,
                tid(100),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );
        assert_eq!(ev.len(), 1);
    }

    /// A spread wait queued before its deadline pops at its threshold with
    /// its deadline promised once; one queued at or past its deadline, a
    /// plain insert, a removal and a stale threshold promise nothing. A
    /// suspended wait keeps its promise for its resumption.
    #[test]
    fn a_spread_wait_promises_its_deadline_only_from_its_own_threshold() {
        let mut ev = TimedEvents::default();
        ev.insert_spread(at(100), at(1_000), tid(1));
        assert_eq!(ev.next_deadline(), Some(at(100)));
        assert_eq!(ev.pop(), Some((at(100), TimedEvent::ThreadEvt(tid(1)))));
        assert_eq!(ev.take_promise(tid(1), at(99)), None, "another time");
        assert_eq!(ev.take_promise(tid(1), at(100)), Some(at(1_000)));
        assert_eq!(ev.take_promise(tid(1), at(100)), None, "taken once");

        ev.insert_spread(at(5_000), at(1_000), tid(2));
        assert_eq!(ev.pop(), Some((at(5_000), TimedEvent::ThreadEvt(tid(2)))));
        assert_eq!(
            ev.take_promise(tid(2), at(5_000)),
            None,
            "an overslept wait"
        );

        ev.insert_spread(at(100), at(1_000), tid(3));
        ev.remove(tid(3));
        assert!(ev.is_empty());
        ev.insert(at(100), tid(3));
        assert_eq!(ev.pop(), Some((at(100), TimedEvent::ThreadEvt(tid(3)))));
        assert_eq!(
            ev.take_promise(tid(3), at(100)),
            None,
            "removed with its wait"
        );
    }

    #[test]
    fn removing_alarm_preserves_other_process_at_same_deadline() {
        let mut ev = TimedEvents::default();
        let first_pid = pid(100);
        let second_pid = pid(200);
        let deadline = at(1_000);

        assert_eq!(
            ev.insert_alarm(
                deadline,
                first_pid,
                tid(101),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );
        assert_eq!(
            ev.insert_alarm(
                deadline,
                second_pid,
                tid(201),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );

        assert_eq!(
            ev.remove_alarm(first_pid),
            Some((deadline, LogicalTime::ZERO))
        );
        assert_eq!(
            ev.iter().collect::<Vec<_>>(),
            vec![(
                deadline,
                TimedEvent::SignalEvt(
                    SignalTimerId::Alarm(second_pid),
                    SignalTarget::Process(tid(201)),
                    Signal::SIGALRM.into(),
                )
            )]
        );
        assert_eq!(
            ev.remove_alarm(second_pid),
            Some((deadline, LogicalTime::ZERO))
        );
        assert!(ev.is_empty());
    }

    /// Cancelling (`alarm(0)`) after a fire must be a no-op, not a panic.
    #[test]
    fn cancel_after_fire_does_not_panic() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        ev.insert_alarm(
            at(1000),
            p,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            None,
            0,
        );
        let _ = ev.pop(); // fire
        assert_eq!(ev.remove_alarm(p), None);
        assert!(ev.is_empty());
    }

    /// Replacing a still-pending alarm reports the old target time and must not
    /// leave an empty set behind in `map` (which would break `is_empty()`).
    #[test]
    fn replace_pending_alarm_reports_old_and_leaves_no_empty_sets() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        assert_eq!(
            ev.insert_alarm(
                at(1000),
                p,
                tid(100),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );
        assert_eq!(
            ev.insert_alarm(
                at(2000),
                p,
                tid(100),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            Some((at(1000), LogicalTime::ZERO))
        );
        // Only the replacement remains; the emptied 1000ns slot is gone.
        assert_eq!(ev.len(), 1);
        assert_eq!(
            ev.pop(),
            Some((
                at(2000),
                TimedEvent::SignalEvt(
                    SignalTimerId::Alarm(p),
                    SignalTarget::Process(tid(100)),
                    Signal::SIGALRM.into()
                ),
            ))
        );
        assert!(ev.is_empty());
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    #[test]
    fn periodic_alarm_rearms_at_its_interval() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        let event = TimedEvent::SignalEvt(
            SignalTimerId::Alarm(p),
            SignalTarget::Process(tid(100)),
            Signal::SIGALRM.into(),
        );
        ev.insert_alarm(at(1000), p, tid(100), Signal::SIGALRM, at(250), None, 0);

        assert_eq!(ev.pop_if_before(at(1000)), Some((at(1000), event)));
        assert_eq!(ev.pop_if_before(at(1249)), None);
        assert_eq!(ev.pop_if_before(at(1250)), Some((at(1250), event)));
        assert_eq!(ev.remove_alarm(p), Some((at(1500), at(250))));
        assert!(ev.is_empty());
    }

    /// A periodic host-clock timer forwards from its previous host
    /// deadline: the k-th deadline is exactly D0 + k*I, whatever the pass
    /// reads, and a pass that reads past it counts the steps past the first
    /// as overruns. The virtual twin advances by the same steps. Mutant:
    /// re-arming from the pass's read plus I (drift).
    #[test]
    fn periodic_host_timer_forwards_from_its_previous_deadline() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        let id = SignalTimerId::Alarm(p);
        ev.insert_alarm(
            at(1_000),
            p,
            tid(100),
            Signal::SIGALRM,
            at(250),
            Some(10_000),
            1,
        );
        // On-time firings: one step each (no overruns), exact deadlines.
        for (seq, now) in [(2, 10_000), (3, 10_250), (4, 10_500)] {
            let (_, _, _, steps) = ev
                .fire_host_timer(id, TimerForward::PastRead(now), seq)
                .expect("due");
            assert_eq!(steps, 1, "firing at {now}");
        }
        // A pass reading D0 + 5*I + 10 with the timer at D0 + 3*I: three
        // steps, two overruns, next deadline exactly D0 + 6*I.
        let (_, _, _, steps) = ev
            .fire_host_timer(id, TimerForward::PastRead(11_260), 5)
            .expect("due");
        assert_eq!(steps, 3);
        assert!(ev.due_host_timers(11_499).is_empty());
        let due = ev.due_host_timers(11_500);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, 11_500);
        let state = ev.signal_timers.get(&id).expect("still armed");
        assert_eq!(state.deadline, at(2_500));
        assert_eq!(state.sequence, 5);
    }

    /// A host-clock timer's remaining time at a host read: to its deadline
    /// while it is armed, at least 1 ns once it is due; while it waits for
    /// the dequeue of its signal, to the first point of its grid after the
    /// read. Mutant: the virtual clock's answer.
    #[test]
    fn a_host_timer_reading_gives_the_remaining_time_on_the_host_clock() {
        let armed = HostTimerReading {
            host_deadline: 10_000,
            interval_ns: 250,
            active: true,
        };
        assert_eq!(armed.remaining_at(9_000), 1_000);
        assert_eq!(armed.remaining_at(10_000), 1);
        assert_eq!(armed.remaining_at(12_000), 1);
        let waiting = HostTimerReading {
            active: false,
            ..armed
        };
        assert_eq!(waiting.remaining_at(9_900), 100);
        assert_eq!(waiting.remaining_at(10_000), 250);
        assert_eq!(waiting.remaining_at(10_260), 240);
        let one_shot = HostTimerReading {
            interval_ns: 0,
            active: false,
            ..armed
        };
        assert_eq!(one_shot.remaining_at(9_000), 1_000);
    }

    /// Replay forwards a periodic host-clock timer by the step count record
    /// logged, never by a read of its own: after the same firings, the
    /// timer's host and virtual deadlines are record's.
    /// Mutant: replay forwarding past `u64::MAX`, which moved the virtual
    /// deadline by about 2^64 ns, so `timer_gettime` in replay read another
    /// remaining time than record's.
    #[test]
    fn replay_forwards_a_periodic_host_timer_by_the_logged_steps() {
        let armed = || {
            let mut ev = TimedEvents::default();
            ev.insert_alarm(
                at(1_000),
                pid(100),
                tid(100),
                Signal::SIGALRM,
                at(250),
                Some(10_000),
                1,
            );
            ev
        };
        let id = SignalTimerId::Alarm(pid(100));
        let mut recorded = armed();
        let mut replayed = armed();
        for (seq, now) in [(2, 10_000), (3, 10_260), (4, 11_270)] {
            let (_, _, deadline, steps) = recorded
                .fire_host_timer(id, TimerForward::PastRead(now), seq)
                .expect("due");
            let (_, _, replayed_deadline, replayed_steps) = replayed
                .fire_host_timer(id, TimerForward::Logged(steps), seq)
                .expect("armed");
            assert_eq!((replayed_deadline, replayed_steps), (deadline, steps));
            let (record_state, replay_state) = (
                recorded.signal_timers.get(&id).expect("armed"),
                replayed.signal_timers.get(&id).expect("armed"),
            );
            assert_eq!(replay_state.deadline, record_state.deadline);
            assert_eq!(replay_state.host_deadline, record_state.host_deadline);
        }
        let state = replayed.signal_timers.get(&id).expect("armed");
        assert_eq!(state.host_deadline, Some(11_500));
        assert_eq!(state.deadline, at(2_500));
    }

    /// A deterministic child-exit `SIGCHLD` must coexist with an `alarm(2)` on the
    /// *same* process at the *same* deadline without hitting the
    /// `insert_signal_timer` "already in set" panic (the collision that motivated
    /// the distinct `ChildExit` key), and must be delivered to the parent.
    #[test]
    fn child_exit_coexists_with_process_alarm_at_same_deadline() {
        let mut ev = TimedEvents::default();
        let parent = pid(100);
        let child = pid(200);
        let deadline = at(1_000);

        // Parent has an armed alarm...
        ev.insert_alarm(
            deadline,
            parent,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            None,
            0,
        );
        // ...and simultaneously reaps a child at the same logical time.
        ev.insert_child_exit(deadline, child, parent, tid(100));

        // Both are queued (no panic); popping yields the SIGALRM and the SIGCHLD.
        let first = ev.pop().expect("first event");
        let second = ev.pop().expect("second event");
        let popped = [first.1, second.1];
        assert!(popped.contains(&TimedEvent::SignalEvt(
            SignalTimerId::Alarm(parent),
            SignalTarget::Process(tid(100)),
            Signal::SIGALRM.into()
        )));
        assert!(popped.contains(&TimedEvent::SignalEvt(
            SignalTimerId::ChildExit { child, parent },
            SignalTarget::Process(tid(100)),
            Signal::SIGCHLD.into()
        )));
        assert!(ev.is_empty());

        // The alarm bookkeeping is untouched by the child-exit event: re-arming
        // sees no stale state (the fired alarm cleared itself) and does not panic.
        assert_eq!(
            ev.insert_alarm(
                at(2_000),
                parent,
                tid(100),
                Signal::SIGALRM,
                LogicalTime::ZERO,
                None,
                0
            ),
            None
        );
    }

    /// Two reports of the same child exit at the same deadline coalesce to a
    /// single `SIGCHLD`, matching Linux non-RT signal semantics; distinct
    /// children produce distinct events.
    #[test]
    fn child_exit_coalesces_duplicate_and_keeps_distinct_children() {
        let mut ev = TimedEvents::default();
        let parent = pid(100);
        let deadline = at(1_000);

        ev.insert_child_exit(deadline, pid(200), parent, tid(100));
        ev.insert_child_exit(deadline, pid(200), parent, tid(100)); // duplicate: coalesced
        ev.insert_child_exit(deadline, pid(201), parent, tid(100)); // distinct child

        assert_eq!(ev.iter().count(), 2);
        assert!(ev.iter().any(|(_, e)| e
            == TimedEvent::SignalEvt(
                SignalTimerId::ChildExit {
                    child: pid(200),
                    parent
                },
                SignalTarget::Process(tid(100)),
                Signal::SIGCHLD.into()
            )));
        assert!(ev.iter().any(|(_, e)| e
            == TimedEvent::SignalEvt(
                SignalTimerId::ChildExit {
                    child: pid(201),
                    parent
                },
                SignalTarget::Process(tid(100)),
                Signal::SIGCHLD.into()
            )));
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    #[test]
    fn posix_timer_does_not_replace_process_alarm() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        ev.insert_alarm(
            at(1000),
            p,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            None,
            0,
        );
        ev.insert_posix_timer(
            at(500),
            p,
            SignalTarget::Process(tid(100)),
            7,
            Signal::SIGUSR1.into(),
            LogicalTime::ZERO,
            None,
            0,
        );

        assert_eq!(
            ev.pop(),
            Some((
                at(500),
                TimedEvent::SignalEvt(
                    SignalTimerId::Posix(p, 7),
                    SignalTarget::Process(tid(100)),
                    Signal::SIGUSR1.into(),
                ),
            ))
        );
        assert_eq!(ev.remove_alarm(p), Some((at(1000), LogicalTime::ZERO)));
        assert!(ev.is_empty());
    }

    #[test]
    fn exec_deletes_only_its_process_posix_timers() {
        for kvm in [false, true] {
            let mut ev = TimedEvents::default();
            let p = pid(100);
            let deadline = at(1000);
            if kvm {
                ev.insert_controlled_real_timer_deadline(deadline, p);
            } else {
                ev.insert_alarm(deadline, p, tid(100), Signal::SIGALRM, at(250), None, 0);
            }
            ev.insert(deadline, tid(101));
            ev.insert_child_exit(deadline, pid(200), p, tid(100));
            ev.insert_posix_timer(
                deadline,
                pid(200),
                SignalTarget::Process(tid(200)),
                7,
                Signal::SIGUSR2.into(),
                LogicalTime::ZERO,
                None,
                0,
            );
            let preserved: Vec<_> = ev.iter().collect();
            let alarm = ev.alarm_state(p);
            let kvm_deadlines = ev.controlled_real_timer_deadlines.clone();

            // Two same-deadline timers, one armed by a sibling, and a timer
            // with its own bucket exercise both map cleanup paths.
            ev.insert_posix_timer(
                deadline,
                p,
                SignalTarget::Process(tid(100)),
                7,
                Signal::SIGUSR2.into(),
                at(50),
                None,
                0,
            );
            ev.insert_posix_timer(
                deadline,
                p,
                SignalTarget::Process(tid(101)),
                8,
                Signal::SIGUSR1.into(),
                at(70),
                None,
                0,
            );
            ev.insert_posix_timer(
                at(900),
                p,
                SignalTarget::Process(tid(100)),
                9,
                Signal::SIGUSR2.into(),
                LogicalTime::ZERO,
                None,
                0,
            );
            ev.remove_posix_timers(p);
            ev.remove_posix_timers(p); // Empty/repeated exec is harmless.

            assert_eq!(ev.iter().collect::<Vec<_>>(), preserved);
            assert_eq!(ev.next_deadline(), Some(deadline));
            assert_eq!(ev.alarm_state(p), alarm);
            assert_eq!(ev.controlled_real_timer_deadlines, kvm_deadlines);
            assert!(
                !ev.signal_timers
                    .keys()
                    .any(|id| matches!(id, SignalTimerId::Posix(owner, _) if *owner == p))
            );
        }
    }

    #[test]
    fn exec_cancels_periodic_rearm_after_an_expiration() {
        let mut ev = TimedEvents::default();
        let p = pid(100);
        ev.insert_posix_timer(
            at(100),
            p,
            SignalTarget::Process(tid(101)),
            7,
            Signal::SIGUSR2.into(),
            at(50),
            None,
            0,
        );
        assert_eq!(
            ev.pop_if_before(at(100)),
            Some((
                at(100),
                TimedEvent::SignalEvt(
                    SignalTimerId::Posix(p, 7),
                    SignalTarget::Process(tid(101)),
                    Signal::SIGUSR2.into()
                ),
            ))
        );
        assert_eq!(ev.next_deadline(), Some(at(150)));
        ev.remove_posix_timers(p);
        assert!(ev.is_empty());
        assert!(ev.signal_timers.is_empty());
        assert_eq!(ev.pop(), None);

        ev.insert_posix_timer(
            at(300),
            p,
            SignalTarget::Process(tid(100)),
            8,
            Signal::SIGUSR1.into(),
            LogicalTime::ZERO,
            None,
            0,
        );
        assert_eq!(ev.pop_if_before(at(299)), None);
        assert_eq!(
            ev.pop_if_before(at(300)),
            Some((
                at(300),
                TimedEvent::SignalEvt(
                    SignalTimerId::Posix(p, 8),
                    SignalTarget::Process(tid(100)),
                    Signal::SIGUSR1.into()
                ),
            ))
        );
        assert!(ev.is_empty());
    }

    /// The re-arm grid of https://github.com/rrnewton/hermit/issues/4139: the
    /// first point after `t` on `last + k * interval`, k at least 1, so missed
    /// periods are dropped and the phase is kept.
    #[test]
    fn grid_after_is_the_first_grid_point_after_t() {
        let i = at(1_000);
        assert_eq!(grid_after(at(5_000), i, at(5_000)), at(6_000));
        assert_eq!(grid_after(at(5_000), i, at(5_400)), at(6_000));
        assert_eq!(grid_after(at(5_000), i, at(11_999)), at(12_000));
        assert_eq!(grid_after(at(5_000), i, at(12_000)), at(13_000));
        // A t before the last expiry still gives the next grid point.
        assert_eq!(grid_after(at(5_000), i, at(4_000)), at(6_000));
    }

    /// After a periodic alarm's pop, `alarm_after_fire` replaces the legacy
    /// re-arm at `deadline + interval`: `Some(copy)` leaves it `Inactive` with
    /// no queued deadline, `None` forwards it past `now` on the grid.
    #[test]
    fn alarm_after_fire_goes_inactive_or_forwards() {
        let p = pid(100);
        let mut ev = TimedEvents::default();
        ev.insert_alarm(at(1_000), p, tid(100), Signal::SIGALRM, at(1_000), None, 0);
        assert_eq!(ev.pop_if_before(at(5_500)).map(|(t, _)| t), Some(at(1_000)));
        ev.alarm_after_fire(p, at(1_000), Some(true), at(5_500));
        assert_eq!(ev.alarm_phase(p), Some(AlarmPhase::Inactive { copy: true }));
        assert_eq!(ev.alarm_time(p), None);
        assert_eq!(ev.alarm_state(p), Some((at(1_000), at(1_000))));
        assert!(ev.is_empty(), "an Inactive timer queues no deadline");
        assert_eq!(ev.inactive_alarm_processes(), vec![p]);
        assert_eq!(ev.alarm_rearm_after(p, at(5_500)), Some(at(6_000)));
        assert_eq!(ev.alarm_phase(p), Some(AlarmPhase::Active));
        assert_eq!(ev.next_deadline(), Some(at(6_000)));
        assert_eq!(
            ev.alarm_rearm_after(p, at(9_000)),
            None,
            "only an Inactive timer re-arms"
        );

        let mut ev = TimedEvents::default();
        ev.insert_alarm(at(1_000), p, tid(100), Signal::SIGALRM, at(1_000), None, 0);
        ev.pop_if_before(at(5_500));
        ev.alarm_after_fire(p, at(1_000), None, at(5_500));
        assert_eq!(ev.alarm_phase(p), Some(AlarmPhase::Active));
        assert_eq!(
            ev.next_deadline(),
            Some(at(6_000)),
            "missed periods are dropped"
        );
        assert_eq!(ev.iter().count(), 1);
    }

    /// An `Inactive` periodic timer queues no deadline (`is_empty`) yet a
    /// quiesced boundary still reconciles it: `holds_nothing` counts it.
    #[test]
    fn an_inactive_alarm_is_not_nothing() {
        let p = pid(100);
        let mut ev = TimedEvents::default();
        assert!(ev.holds_nothing());
        ev.insert_alarm(at(1_000), p, tid(100), Signal::SIGALRM, at(1_000), None, 0);
        assert!(!ev.holds_nothing());
        ev.pop_if_before(at(5_500));
        ev.alarm_after_fire(p, at(1_000), Some(true), at(5_500));
        assert!(ev.is_empty());
        assert!(!ev.holds_nothing());
        let mut ev = TimedEvents::default();
        ev.insert(at(1_000), tid(101));
        assert!(!ev.holds_nothing());
    }

    /// Replacing or cancelling an `Inactive` alarm, which has no queued
    /// deadline, neither panics nor leaves a stray event.
    #[test]
    fn an_inactive_alarm_is_replaced_and_cancelled_cleanly() {
        let p = pid(100);
        let mut ev = TimedEvents::default();
        ev.insert_alarm(at(1_000), p, tid(100), Signal::SIGALRM, at(1_000), None, 0);
        ev.pop_if_before(at(1_000));
        ev.alarm_after_fire(p, at(1_000), Some(false), at(1_000));
        ev.alarm_set_copy(p, true);
        assert_eq!(ev.alarm_phase(p), Some(AlarmPhase::Inactive { copy: true }));
        ev.insert_alarm(
            at(9_000),
            p,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            None,
            0,
        );
        assert_eq!(ev.alarm_phase(p), Some(AlarmPhase::Active));
        assert_eq!(ev.iter().count(), 1);
        ev.remove_alarm(p);
        assert!(ev.is_empty());
        assert_eq!(ev.alarm_phase(p), None);
    }

    /// A POSIX timer keeps the legacy recurrence; only ITIMER_REAL coalesces.
    #[test]
    fn a_posix_timer_keeps_its_recurrence() {
        let p = pid(100);
        let mut ev = TimedEvents::default();
        ev.insert_posix_timer(
            at(1_000),
            p,
            SignalTarget::Process(tid(100)),
            7,
            Signal::SIGUSR1.into(),
            at(1_000),
            None,
            0,
        );
        ev.pop_if_before(at(5_500));
        assert_eq!(ev.next_deadline(), Some(at(2_000)));
    }

    /// An armed timer carries its host deadline beside its virtual one;
    /// a timer armed without one (every mode but record with real time)
    /// keeps none.
    #[test]
    fn inserted_timers_carry_their_host_deadline() {
        let p = pid(100);
        let mut ev = TimedEvents::default();
        ev.insert_alarm(
            at(1_000),
            p,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            None,
            0,
        );
        assert_eq!(ev.signal_timer_host_deadline(SignalTimerId::Alarm(p)), None);
        ev.insert_alarm(
            at(2_000),
            p,
            tid(100),
            Signal::SIGALRM,
            LogicalTime::ZERO,
            Some(9_000),
            0,
        );
        assert_eq!(
            ev.signal_timer_host_deadline(SignalTimerId::Alarm(p)),
            Some(9_000)
        );
        ev.insert_posix_timer(
            at(3_000),
            p,
            SignalTarget::Process(tid(100)),
            7,
            Signal::SIGUSR1.into(),
            LogicalTime::ZERO,
            Some(8_000),
            0,
        );
        assert_eq!(
            ev.signal_timer_host_deadline(SignalTimerId::Posix(p, 7)),
            Some(8_000)
        );
    }
}
