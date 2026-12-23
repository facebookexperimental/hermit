/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Cross-task signals that end an emulated `pause` or `nanosleep`
//! (<https://github.com/rrnewton/hermit/issues/3982>).
//!
//! Detcore never runs either call in the kernel. It parks the thread in the
//! scheduler's timed waiters on `SleepUntil(deadline)`, `INDEFINITE` for a
//! `pause`, and the thread stays in its ptrace stop there. A signal another
//! guest thread sends it is queued in the kernel and stays pending, because the
//! thread does not run, and nothing in the scheduler woke it: a child parked in
//! `pause()` that its parent killed with `SIGTERM` slept forever while the
//! parent sat in `wait4`.
//!
//! Only on a backend whose kernel reports the guest's signal state
//! (`models_signal_targets`), as for a precise-mode futex wait:
//!
//! - The sender's turn records the signal (`notify_signal_pending`) when the
//!   target's filed request is one of these sleeps
//!   ([`Scheduler::admits_sleep_signal`]). Not recorded: a `SIGKILL`, which the
//!   kernel acts on for a traced thread without the thread running, as before;
//!   a signal the target's waits hold (`futex_wait_held_signals`: `SIGCHLD` and
//!   host-timed signals), as for a precise futex wait, because the kernel can
//!   also post it at a host-chosen moment, so neither its pending bit nor a
//!   recorded send can say whether a later guest call took it back; and a
//!   signal Linux discards at generation because it is unblocked and ignored
//!   (`KernelSignalState::discarded_at_generation`), read in the sender's turn,
//!   before any later disposition change. Under ptrace the
//!   kernel queues that discarded signal anyway, for the tracer, and delivers
//!   it if a handler is installed before the thread resumes: a ptrace artifact
//!   this module does not change.
//! - The step2 drain, where no guest thread holds the turn, decides whether the
//!   signal still interrupts the sleep ([`Scheduler::sleep_interrupting_signals`]):
//!   it must still be pending for the target, so a stop signal a `SIGCONT`
//!   cancelled, or one that `sigaction(SIG_IGN)` flushed, does not count; and
//!   unblocked by the mask the target stopped with, and caught or acted on by
//!   default under the dispositions the kernel holds now. A disposition changes
//!   only in some thread's turn, and a recorded signal's pending bit only by a
//!   guest's own call, since held signals are never recorded.
//! - An interrupting signal replaces the request with the one-resource signal
//!   set (`WaitidSignals`) and queues the thread at the front of its band, so it
//!   is the next thread to resume and dequeue the signal. Its turn answers
//!   `Signaled`.
//! - A state that cannot be read leaves the sleep parked: when the thread is
//!   gone, its retirement removes it; otherwise the run ends with a diagnostic
//!   rather than a guest interruption invented from a failed read.
//!
//! Membership in the drain is fixed by the sender's committed turn, and the
//! decision reads only scheduler-ordered state, so where the wake falls in the
//! schedule does not depend on host timing.
//!
//! The woken thread decides again in its own turn (`syscalls::signal::sleep_signal`),
//! and also checks before it parks, so a signal sent while it was stopped short
//! of filing its request is not lost. `pause` returns `ERESTARTNOHAND` for a
//! woken signal still pending for it, so the kernel runs a handler and returns
//! `EINTR`, kills the process, or stops it and restarts the call; `EINTR` for a
//! held one the scheduler sent (a child-exit `SIGCHLD`); and with none it waits
//! again (`Detcore::handle_pause`). A
//! `nanosleep` returns `EINTR` with the remaining time, or sleeps again until
//! its original deadline. Its restart after a stop would have to keep the deadline, which
//! Detcore does not model for it, so a stop signal does not end a `nanosleep`;
//! the stop takes effect when the sleep ends, as before. Nor does a signal that
//! arrives once the sleep is over ([`Scheduler::sleep_is_over`]: on virtual
//! time once its deadline has passed, on the host clock once its host wait has
//! ended): the sleep completes normally and the signal is delivered as the
//! call returns.

use super::Scheduler;
use super::expiry_log::ExpiryKind;
use super::kernel_signal_bit;
use crate::resources::NANOSLEEP_FYI;
use crate::resources::PAUSE_FYI;
use crate::resources::Permission;
use crate::resources::RT_SIGSUSPEND_FYI;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::syscalls::KernelSignalState;
use crate::types::DetTid;
use crate::types::LogicalTime;
use crate::types::SigWrapper;

/// An emulated sleep that a cross-task signal can end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SignalSleep {
    /// `pause`: `SleepUntil(INDEFINITE)` tagged [`PAUSE_FYI`].
    Pause,
    /// `nanosleep` or `clock_nanosleep`: `SleepUntil(deadline)` tagged [`NANOSLEEP_FYI`].
    Nanosleep { deadline: LogicalTime },
}

/// Why a sleeper's kernel signal state could not be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SleeperStateUnreadable {
    /// The thread no longer exists.
    Gone,
    /// The thread exists, but its `/proc` status could not be read or parsed.
    Unreadable(reverie::Errno),
}

impl Scheduler {
    /// The deadline of the `nanosleep` `dettid`'s filed request is, on any
    /// backend: unlike `signal_sleep`, it needs none of the guest's signal
    /// state, only the request.
    pub(super) fn filed_nanosleep_deadline(&self, dettid: DetTid) -> Option<LogicalTime> {
        let resources = self.next_turns.get(&dettid)?.req.try_read()?.ok()?;
        match resources.resources.iter().next() {
            Some((ResourceID::SleepUntil(deadline), _))
                if resources.resources.len() == 1 && resources.fyi.as_str() == NANOSLEEP_FYI =>
            {
                Some(*deadline)
            }
            _ => None,
        }
    }

    /// Whether `sleep`, the sleep `dettid`'s filed request is, is over for a
    /// signal sent at `sent_at`: the signal then does not end it, and is
    /// delivered as the call returns. This is the one rule for every place a
    /// signal can end a sleep: the drain of a cross-task signal
    /// (`drain_sleep_signals`), the scheduler's own send to a queued or a
    /// parked sleep (`wake_signaled_guest_as`), and whether such a sleep takes
    /// the scheduler's `SIGCHLD` (`scheduler_sigchld_ends_sleep`). A timed
    /// signal, a timer's included, reaches them at its due time
    /// (`signal_sent_at`).
    ///
    /// - A `pause` is never over.
    /// - A sleep on the host clock (`sleeps_on_host_clock`) is over exactly
    ///   when its host wait has ended (`host_sleep_ended`), which is when its
    ///   admission grants it (`block_for_one_resource`). Until then it runs:
    ///   queued before its wait is filed, or parked while its wait is filed
    ///   and current. Neither its virtual deadline nor `sent_at` decides.
    ///   Each is a virtual twin, taken from virtual time, which runs ahead of
    ///   the host clock across branchy work and behind it across work that
    ///   blocks on the host, so the twins need not follow the host order of
    ///   the sleep's end and the signal. Record ends the wait at the pass
    ///   whose host read found it due; replay files the same wait with no
    ///   host deadline and ends it only at its logged line, so record and
    ///   replay decide alike.
    /// - A sleep on virtual time is over once its deadline is at or before
    ///   `sent_at`: it completes at its timed pop, or at its admission if it
    ///   never blocked.
    ///
    /// Either way an over sleep returns 0, as Linux's `do_nanosleep` does
    /// once its timer has fired (`if (!t->task) return 0`).
    pub(super) fn sleep_is_over(
        &self,
        dettid: DetTid,
        sleep: SignalSleep,
        sent_at: LogicalTime,
    ) -> bool {
        let SignalSleep::Nanosleep { deadline } = sleep else {
            return false;
        };
        if self.sleep_runs_on_host_clock(dettid, sleep) {
            self.host_sleep_ended(dettid, deadline)
        } else {
            deadline <= sent_at
        }
    }

    /// Whether `dettid`'s filed `sleep` runs on the host clock: a
    /// `nanosleep` whose request carries a host deadline, under record with
    /// real time or its replay (`sleeps_on_host_clock`).
    pub(super) fn sleep_runs_on_host_clock(&self, dettid: DetTid, sleep: SignalSleep) -> bool {
        matches!(sleep, SignalSleep::Nanosleep { .. })
            && self.request_satisfies(dettid, |request| {
                request.resources.keys().any(|resource| {
                    matches!(resource, ResourceID::SleepUntil(target)
                        if self.sleeps_on_host_clock(*target, request.host_deadline))
                })
            })
    }

    /// File every queued host-clock sleep, before step2b reads the clock.
    /// A timer or child-exit `SIGCHLD` in the merged pass can only be
    /// ordered against a sleep the pass can see, so an unfiled sleep would
    /// lose to both however early its deadline was. Filing here parks a
    /// sleep no signal reached too, and drops the skip turn its admission
    /// would have taken; that's the trade a total ordering costs, it's the
    /// same in record and replay, and the version bump covers it. An
    /// already-ended sleep never files again (`host_sleep_ended`).
    pub(super) fn file_queued_host_sleeps(&mut self) {
        if !self.host_clock_record && !self.host_clock_replay {
            return;
        }
        let queued: Vec<(DetTid, SignalSleep)> = self
            .run_queue
            .tids()
            .filter_map(|tid| {
                let sleep = self.filed_signal_sleep(*tid)?;
                self.sleep_runs_on_host_clock(*tid, sleep)
                    .then_some((*tid, sleep))
            })
            .collect();
        for (tid, sleep) in queued {
            self.file_queued_host_sleep(tid, sleep);
        }
    }

    fn file_queued_host_sleep(&mut self, dettid: DetTid, sleep: SignalSleep) {
        let SignalSleep::Nanosleep { deadline } = sleep else {
            return;
        };
        if self.host_sleep_ended(dettid, deadline)
            || self.blocked.timed_waiters.thread_deadline(dettid).is_some()
            || self.blocked.timed_waiters.host_wait(dettid).is_some()
            || !self.run_queue.contains_tid(dettid)
        {
            return;
        }
        let Some(host_deadline) = self
            .next_turns
            .get(&dettid)
            .and_then(|turn| turn.req.try_read())
            .and_then(Result::ok)
            .and_then(|request| request.host_deadline)
        else {
            return;
        };
        self.file_timed_wait(dettid, deadline, Some((host_deadline, ExpiryKind::Sleep)));
        assert!(self.run_queue.remove_tid(dettid));
    }

    /// Whether a sleep until virtual `target` whose request carries
    /// `host_deadline` lasts on the host clock: a finite sleep with a host
    /// deadline, under `hermit record` with real time or its replay. Its wait
    /// is filed on the host clock (`file_host_wait`), whatever virtual time
    /// says, and it is over only once that wait has ended
    /// (`host_sleep_ended`).
    pub(super) fn sleeps_on_host_clock(
        &self,
        target: LogicalTime,
        host_deadline: Option<u64>,
    ) -> bool {
        (self.host_clock_record || self.host_clock_replay)
            && host_deadline.is_some()
            && !target.is_indefinite()
    }

    /// Whether `dettid`'s host-clock sleep until virtual `target` has ended:
    /// its host wait was taken and ended (`end_host_wait`), in record at the
    /// pass whose host read found it due, in replay at its logged line.
    pub(super) fn host_sleep_ended(&self, dettid: DetTid, target: LogicalTime) -> bool {
        self.host_waits_ended.get(&dettid) == Some(&target)
    }

    /// When the signal being sent now was sent: a timed signal's own due time
    /// while it is dispatched (`dispatch_timed_signal`), else the commit
    /// point's `committed_time`.
    pub(super) fn signal_sent_at(&self) -> LogicalTime {
        self.signal_sent_at.unwrap_or(self.committed_time)
    }

    /// When the timed signal being sent was due, if `dettid`'s filed request
    /// is a `nanosleep` it is about to wake: the instant the sleep is
    /// interrupted. Read before the wake replaces the request. A send at a
    /// commit point gives `None`, which leaves the remaining time to the
    /// sleep's own reading.
    pub(super) fn timed_sleep_interruption(&self, dettid: DetTid) -> Option<LogicalTime> {
        self.signal_sent_at
            .filter(|_| self.filed_nanosleep_deadline(dettid).is_some())
    }

    /// Note, once `dettid`'s sleep is woken, when it was interrupted
    /// (`timed_sleep_interruption`, `BlockedPool::sleep_interruptions`). The
    /// wake has already cleared any earlier note (`remove_blocking_entries`).
    pub(super) fn note_sleep_interruption(&mut self, dettid: DetTid, due: Option<LogicalTime>) {
        if let Some(due) = due {
            self.blocked.sleep_interruptions.insert(dettid, due);
        }
    }

    /// When the timed signal that last woke `dettid`'s `nanosleep` was due, if
    /// one did, taken so a later sleep cannot read it.
    pub(crate) fn take_sleep_interruption(&mut self, dettid: DetTid) -> Option<LogicalTime> {
        self.blocked.sleep_interruptions.remove(&dettid)
    }

    /// The sleep `dettid`'s filed request is, if it is one a cross-task signal
    /// can end on this backend.
    pub(super) fn signal_sleep(&self, dettid: DetTid) -> Option<SignalSleep> {
        // D50 reader 8 under the in-guest delivery gate (A5 step 3c.1c).
        if !self.models_signal_targets && !self.in_guest_signal_delivery {
            return None;
        }
        // Where the backend owns signal delivery (KVM), a parked sleep is
        // ended by the selection pass instead (`select_parked_alarm`, through
        // `end_parked_sleep_for_signal`): requeued at the front of its band,
        // in its own turn, for the copy the pass chose the thread for, which
        // the thread takes at the call's return boundary; a sleep is never
        // observed. A drain wake here as well would take the thread out of
        // the park first, and a process signal published in the same pass
        // would then be chosen for another thread.
        if self.signal_control_installed() {
            return None;
        }
        self.filed_signal_sleep(dettid)
    }

    /// The sleep `dettid`'s filed request is, on any backend: an emulated
    /// `pause` or `nanosleep`, or the gate's parked `rt_sigsuspend`.
    pub(super) fn filed_signal_sleep(&self, dettid: DetTid) -> Option<SignalSleep> {
        let resources = self.next_turns.get(&dettid)?.req.try_read()?.ok()?;
        if resources.resources.len() != 1 {
            return None;
        }
        let Some((ResourceID::SleepUntil(deadline), _)) = resources.resources.iter().next() else {
            return None;
        };
        match resources.fyi.as_str() {
            PAUSE_FYI if deadline.is_indefinite() => Some(SignalSleep::Pause),
            // The gate's parked `rt_sigsuspend` (A5 step 3c.1d) ends as a
            // `pause` does, under the temporary mask it published.
            RT_SIGSUSPEND_FYI if deadline.is_indefinite() && self.in_guest_signal_delivery => {
                Some(SignalSleep::Pause)
            }
            NANOSLEEP_FYI => Some(SignalSleep::Nanosleep {
                deadline: *deadline,
            }),
            _ => None,
        }
    }

    /// `SIGCHLD`, if a guest's thread-directed copy of it, recorded in the
    /// sender's committed turn, is in `dettid`'s private queue
    /// (`ChildExitSigchldLedger::private_sent`) and no host-timed source can
    /// post `SIGCHLD` to it. Such a copy is not held: it is recorded for a
    /// sleep and decides like any other signal, from the record, not from
    /// `/proc` (<https://github.com/rrnewton/hermit/issues/4132>).
    pub(super) fn private_sigchld(&self, dettid: DetTid) -> u64 {
        // A copy Linux discarded when it was sent is not counted
        // (<https://github.com/rrnewton/hermit/issues/4293>).
        if self.child_exit_sigchld.private_sent.contains(&dettid)
            && !self.discarded_at_send.is_discarded(
                super::discarded_at_send::QueueId::Thread(dettid),
                libc::SIGCHLD,
            )
        {
            kernel_signal_bit(libc::SIGCHLD) & !self.host_timed_signals(dettid)
        } else {
            0
        }
    }

    /// Whether a cross-task `signal`, just sent to `dettid` in the sender's
    /// turn, is recorded for the drain because it may end the sleep its request
    /// is. A state that cannot be read here is recorded, and the drain decides.
    pub(super) fn admits_sleep_signal(&self, dettid: DetTid, signal: SigWrapper) -> bool {
        let bit = kernel_signal_bit(signal.raw());
        if signal.raw() == libc::SIGKILL || self.signal_sleep(dettid).is_none() {
            return false;
        }
        // Under the in-guest delivery gate every other signal is recorded,
        // and the drain decides by the design's deliverable set
        // (`sleep_interrupting_signals`), which needs it still pending.
        if self.in_guest_signal_delivery {
            return true;
        }
        if self.futex_wait_held_signals(dettid) & !self.private_sigchld(dettid) & bit != 0 {
            return false;
        }
        match self.read_sleeper_signal_state(dettid) {
            Ok(state) => state.discarded_at_generation() & bit == 0,
            Err(_) => true,
        }
    }

    /// The signals that end `dettid`'s `sleep` now: pending for it and not held
    /// by its waits (`futex_wait_held_signals`), unblocked by its mask, and
    /// caught or acted on by default under the dispositions the kernel holds
    /// now. A default stop ends a `pause` but not a `nanosleep`.
    ///
    /// ⚠️ CALL THIS ONLY AT THE STEP2 DRAIN, where no guest thread holds the
    /// turn; see `parked_futex_interrupting_signals` for why the kernel's
    /// dispositions are then a function of the schedule, and for the threads
    /// outside the scheduler that are the exception.
    pub(super) fn sleep_interrupting_signals(
        &self,
        dettid: DetTid,
        sleep: SignalSleep,
    ) -> Result<u64, SleeperStateUnreadable> {
        // Under the in-guest delivery gate (A5 step 3c.1c): the design's
        // deliverable set under the sleep's published mask, for `pause` and
        // `nanosleep` alike, since a default stop is never deliverable there.
        if self.in_guest_signal_delivery {
            return self.gated_deliverable(dettid);
        }
        let state = self.read_sleeper_signal_state(dettid)?;
        let interrupting = (state.pending & !self.futex_wait_held_signals(dettid)
            | self.private_sigchld(dettid))
            & state.interrupting(state.blocked);
        Ok(match sleep {
            SignalSleep::Pause => interrupting,
            SignalSleep::Nanosleep { .. } => {
                interrupting
                    & !(state.default_job_control_stops() | kernel_signal_bit(libc::SIGSTOP))
            }
        })
    }

    pub(super) fn read_sleeper_signal_state(
        &self,
        dettid: DetTid,
    ) -> Result<KernelSignalState, SleeperStateUnreadable> {
        #[cfg(test)]
        if let Some(state) = self.test_kernel_signal_states.get(&dettid) {
            return Ok(*state);
        }
        #[cfg(test)]
        if let Some(failure) = self.test_sleeper_read_failures.get(&dettid) {
            return Err(*failure);
        }
        let process = self.sigchld_process(dettid).as_raw();
        let thread = dettid.as_raw();
        self.guest_thread_signal_state(dettid, process, thread)
            .map_err(|errno| {
                if self.guest_thread_is_gone(dettid, process, thread) {
                    SleeperStateUnreadable::Gone
                } else {
                    SleeperStateUnreadable::Unreadable(errno)
                }
            })
    }

    /// Applies cross-task `signals` drained for `dettid`, whose request is
    /// `sleep`: ends the sleep for those that interrupt it, and otherwise leaves
    /// it as it is.
    pub(super) fn drain_sleep_signals(
        &mut self,
        dettid: DetTid,
        sleep: SignalSleep,
        mut signals: Vec<SigWrapper>,
    ) {
        if self.sleep_is_over(dettid, sleep, self.committed_time) {
            // The sleep completes at its timed pop, or at its admission, and
            // the signal is delivered as the call returns, as Linux does after
            // the timer has fired. Dropped from this batch, it stays pending in
            // the kernel. A sleep still running, on the host clock whatever
            // virtual time says, is decided below.
            return;
        }
        let interrupting = match self.sleep_interrupting_signals(dettid, sleep) {
            Ok(interrupting) => interrupting,
            Err(SleeperStateUnreadable::Gone) => {
                // Its retirement takes it out of the timed waiters.
                tracing::debug!(
                    "[dtid {}] is gone; its {:?} is left to its retirement.",
                    dettid,
                    sleep
                );
                return;
            }
            Err(SleeperStateUnreadable::Unreadable(errno)) => {
                self.terminal_deadlock.get_or_insert_with(|| {
                    format!(
                        "HERMIT_DEADLOCK: cannot read the signal state of dettid {} ({}) to decide whether cross-task signals {:?} end its {:?}",
                        dettid, errno, signals, sleep
                    )
                });
                return;
            }
        };
        signals.retain(|signal| interrupting & kernel_signal_bit(signal.raw()) != 0);
        signals.sort_by_key(SigWrapper::raw);
        signals.dedup();
        if signals.is_empty() {
            tracing::debug!(
                "[dtid {}] no drained signal interrupts its {:?}; leaving it parked.",
                dettid,
                sleep
            );
            return;
        }
        tracing::info!(
            "[dtid {}] cross-task signals {:?} end its {:?}.",
            dettid,
            signals,
            sleep
        );
        // A sleep filed but not yet admitted is still queued; one admitted is in
        // the timed waiters, which `force_unblock_thread_at` clears.
        if self.run_queue.contains_tid(dettid) {
            let removed = self.run_queue.remove_tid(dettid);
            debug_assert!(
                removed,
                "run_queue.contains_tid disagreed with remove_tid for {dettid}"
            );
        }
        let mut resources = Resources::new(dettid);
        resources.insert(ResourceID::WaitidSignals(signals), Permission::W);
        self.force_unblock_thread_at(dettid, resources, true);
    }
}
