/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Which waiting POSIX record lock would close a cycle of waiters, as Linux's
//! `posix_locks_deadlock` (fs/locks.c) decides it for `F_SETLKW`.
//!
//! Before Linux queues a waiting POSIX lock request behind the conflicting
//! lock, it walks a chain of lock owners: the owner of that conflicting lock,
//! then the owner of the lock that owner's own queued request waits behind
//! (`what_owner_is_waiting_for`, which searches the global blocked hash), and
//! so on, for at most `MAX_DEADLK_ITERATIONS` steps past the first. When the
//! chain reaches the caller's own owner, the request fails with `EDEADLK`
//! instead of waiting, so of a cycle's processes the one whose wait would
//! close it gets the error. An OFD request is never checked, and a request
//! queued behind an OFD lock is not entered in the blocked hash
//! (`__locks_insert_block`), so the walk ends there.
//!
//! Where Detcore serializes the guest's threads, a waiting record lock never
//! waits in the kernel (`Detcore::wait_for_record_lock`): it tries the lock
//! without the wait and sleeps on the virtual clock between tries, so the
//! kernel's blocked hash never holds it and the kernel's own walk never sees
//! a cycle. [`RecordLockWaits`] keeps that hash for the guest: each waiting
//! thread's request, as of its last try, with the guest process holding the
//! lock that blocked it (`F_GETLK`'s answer for the same lock, taken in the
//! same turn). Each try that would wait walks it as Linux walks its own.
//!
//! A record is Linux's queued request only while nothing could have released
//! or changed the lock that blocked it since the try that recorded it: Linux
//! wakes a queued request when its blocking lock goes or changes, and the
//! woken request is out of the blocked hash until it runs again. Each guest
//! process's calls that can change its record locks stamp it
//! ([`RecordLockWaits::note_activity`]): a successful `F_SETLK`, `F_SETLK64`
//! or waiting lock, a `close`, `close_range`, `dup2` or `dup3`, an exec, an
//! exit or an `unshare` (`io_uring_enter`, which could close a descriptor,
//! fails with `ENOSYS` in Detcore). A record whose blocker was
//! stamped after it is stale. A walk that would close the cycle through a
//! stale record does not decide ([`Verdict::Undecided`]): the try queues
//! nothing that other walks could see, and decides at its next try, by which
//! time the stale record's own thread has tried again and refreshed it (or
//! ended its wait). Linux's woken request runs again likewise, and only then
//! re-enters the blocked hash. Every record a walk decides on is therefore
//! the request Linux would hold queued, and the waiter whose wait closes the
//! cycle is the one that gets `EDEADLK`, as in Linux.
//!
//! A waiter whose process a committed turn doomed (a granted exit, a
//! committed SIGKILL, a delivered fatal signal, an exec tearing down its
//! other threads) is forgotten before each walk
//! ([`RecordLockWaits::forget_gone`]): Linux's fatal signal wakes it out of
//! the wait, while Detcore learns its death at a deregistration the host
//! times.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Serialize;

use crate::types::DetPid;
use crate::types::DetTid;

/// Linux's bound on the owner chain a deadlock check walks
/// (`MAX_DEADLK_ITERATIONS`, fs/locks.c).
pub const MAX_DEADLK_ITERATIONS: usize = 10;

/// How many tries in a row one wait may leave undecided before Detcore stops
/// the run by name: each refreshes the stale records its walk met, unless
/// their blocker keeps changing its locks while it waits, which no walk can
/// then decide as Linux would.
pub const MAX_UNDECIDED_TRIES: u32 = 64;

/// The holder of the lock a waiting POSIX request's try found conflicting,
/// as `F_GETLK` for the same lock names it in the caller's turn.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordLockHolder {
    /// An OFD lock (`l_pid` -1): Linux's walk ends there.
    Ofd,
    /// The guest process whose pid, in the caller's PID namespace, `F_GETLK`
    /// reported.
    Pid(i32),
    /// No owner the caller's PID namespace can see (`l_pid` 0).
    Unseen,
    /// No conflicting lock left at the query (`l_type` `F_UNLCK`).
    Free,
}

/// A change to the waiting POSIX record-lock requests
/// (`GlobalRequest::RecordLockWait`).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordLockWaitOp {
    /// `waiter`'s try would wait, blocked by `holder`.
    Blocked {
        waiter: DetTid,
        holder: RecordLockHolder,
    },
    /// `waiter`'s wait ended; `took` when it took the lock, which can change
    /// its process's record locks.
    Ended { waiter: DetTid, took: bool },
    /// A call of `thread`'s process that can change its record locks.
    Activity { thread: DetTid },
}

/// What blocks a waiting POSIX request's try, as the global state resolves
/// [`RecordLockHolder`] for the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocker {
    /// A guest process.
    Process(DetPid),
    /// No guest process: an OFD lock, which Linux's walk does not follow
    /// (`__locks_insert_block` enters no request queued behind it in the
    /// blocked hash), or a holder outside the guest.
    Outside,
    /// A holder the caller's PID namespace cannot name, which may be a guest
    /// process of an outer namespace.
    Unknown,
}

/// The answer to a [`RecordLockWaitOp`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The request waits, queued where other walks see it.
    Waits,
    /// The request would close a cycle of waiters: `EDEADLK`.
    Deadlock,
    /// The walk would close a cycle through a record that may be stale; the
    /// request is not queued, and decides at its next try.
    Undecided,
    /// The request's wait left its walk undecided at more than
    /// `MAX_UNDECIDED_TRIES` tries in a row: the caller refuses the call by
    /// name.
    Unsettled,
    /// The chain reaches a holder the caller's PID namespace cannot name
    /// (`Blocker::Unknown`), which may be the caller's own process, so whether
    /// the request closes a cycle cannot be decided: the caller refuses the
    /// call by name.
    Undecidable,
    /// An `Ended` or `Activity` change, applied.
    Noted,
}

/// One waiting thread's request, as of its last try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiter {
    /// The waiting thread's process: the request's owner.
    owner: DetPid,
    /// The process holding the lock that blocked the last try, or `None` for
    /// a holder the waiter's PID namespace cannot name (`Blocker::Unknown`).
    blocker: Option<DetPid>,
    /// The blocker's activity stamp at that try.
    blocker_stamp: u64,
    /// When the request was queued behind that blocker, in queueing order:
    /// Linux's walk takes a process's most recently queued request first
    /// (`hash_add` at the bucket's head).
    queued: u64,
    /// Whether other walks see it (a `Waits` verdict), as opposed to an
    /// undecided try's.
    visible: bool,
    /// Undecided tries in a row.
    undecided: u32,
}

/// The guest's waiting POSIX record-lock requests (module documentation).
#[derive(Debug, Default)]
pub struct RecordLockWaits {
    waiters: BTreeMap<DetTid, Waiter>,
    /// Each process's latest activity stamp, from `clock`.
    stamps: BTreeMap<DetPid, u64>,
    /// The last stamp or queueing number handed out.
    clock: u64,
}

impl RecordLockWaits {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn stamp(&self, process: DetPid) -> u64 {
        self.stamps.get(&process).copied().unwrap_or(0)
    }

    /// A call of `process` that can change its record locks: every record
    /// blocked by it is stale from now on. A process no record names as its
    /// blocker needs no stamp, since a record takes its blocker's stamp when
    /// it is made.
    pub fn note_activity(&mut self, process: DetPid) {
        if self
            .waiters
            .values()
            .any(|waiter| waiter.blocker == Some(process))
        {
            let stamp = self.tick();
            self.stamps.insert(process, stamp);
        }
    }

    /// `waiter`'s wait ended. Taking the lock can change its process's record
    /// locks.
    pub fn ended(&mut self, waiter: DetTid, owner: DetPid, took: bool) {
        self.waiters.remove(&waiter);
        if took {
            self.note_activity(owner);
        }
        self.forget_unused_stamps();
    }

    /// `thread` is gone: its request with it.
    pub fn forget_thread(&mut self, thread: DetTid) {
        if self.waiters.remove(&thread).is_some() {
            self.forget_unused_stamps();
        }
    }

    /// Drop the request of every waiting thread `gone` names other than
    /// `except`: a thread whose process a committed turn doomed (a granted
    /// exit, a committed SIGKILL, a delivered fatal signal, an exec's
    /// teardown of its other threads) is no longer queued in Linux, whose
    /// fatal signal wakes it out of `wait_event_interruptible`, and its
    /// deregistration comes at a moment the host chooses.
    pub fn forget_gone(&mut self, except: DetTid, gone: impl Fn(DetTid) -> bool) {
        let before = self.waiters.len();
        self.waiters
            .retain(|waiter, _| *waiter == except || !gone(*waiter));
        if self.waiters.len() != before {
            self.forget_unused_stamps();
        }
    }

    fn forget_unused_stamps(&mut self) {
        let waiters = &self.waiters;
        self.stamps.retain(|process, _| {
            waiters
                .values()
                .any(|waiter| waiter.blocker == Some(*process))
        });
    }

    /// The request of `process` Linux's `what_owner_is_waiting_for` finds: a
    /// visible one, the most recently queued.
    fn waiting_request_of(&self, process: DetPid) -> Option<Waiter> {
        self.waiters
            .values()
            .filter(|waiter| waiter.visible && waiter.owner == process)
            .max_by_key(|waiter| waiter.queued)
            .copied()
    }

    /// A try of `waiter`'s request, owned by its process `owner`, would wait
    /// behind a lock that `blocker` holds. Walk the chain as
    /// `posix_locks_deadlock` does, and queue the request unless it would
    /// close a cycle.
    pub fn blocked(&mut self, waiter: DetTid, owner: DetPid, blocker: Blocker) -> Verdict {
        // The request is out of the blocked hash during its own check
        // (`__locks_wake_up_blocks` before `posix_locks_deadlock`).
        let previous = self.waiters.remove(&waiter);
        let (first, verdict) = match blocker {
            // Linux enters no request queued behind an OFD lock in the
            // blocked hash, and no guest walk continues through a holder
            // outside the guest: nothing to walk, nothing for walks to see.
            Blocker::Outside => {
                self.forget_unused_stamps();
                return Verdict::Waits;
            }
            // The caller's own walk cannot go on from a holder it cannot
            // name; that holder may be a guest process whose chain leads back
            // to the caller's process.
            Blocker::Unknown => (None, Verdict::Undecidable),
            Blocker::Process(first) => (Some(first), self.walk(owner, first)),
        };
        match verdict {
            Verdict::Waits | Verdict::Undecided | Verdict::Undecidable => {
                let visible = verdict != Verdict::Undecided;
                let queued = match previous {
                    Some(previous) if previous.visible && visible && previous.blocker == first => {
                        previous.queued
                    }
                    _ => self.tick(),
                };
                let undecided = match (verdict, previous) {
                    (Verdict::Undecided, Some(previous)) => previous.undecided + 1,
                    (Verdict::Undecided, None) => 1,
                    _ => 0,
                };
                let blocker_stamp = first.map_or(0, |first| self.stamp(first));
                self.waiters.insert(
                    waiter,
                    Waiter {
                        owner,
                        blocker: first,
                        blocker_stamp,
                        queued,
                        visible,
                        undecided,
                    },
                );
            }
            _ => {}
        }
        self.forget_unused_stamps();
        if self.undecided_tries(waiter) > MAX_UNDECIDED_TRIES {
            return Verdict::Unsettled;
        }
        // A request blocked by a holder its namespace cannot name decides
        // nothing about the caller unless some chain can come back to it:
        // only a request waiting on the caller's process starts one.
        if blocker == Blocker::Unknown && !self.someone_waits_on(owner) {
            return Verdict::Waits;
        }
        verdict
    }

    /// Whether some visible request is blocked by `process`.
    fn someone_waits_on(&self, process: DetPid) -> bool {
        self.waiters
            .values()
            .any(|waiter| waiter.visible && waiter.blocker == Some(process))
    }

    /// `posix_locks_deadlock`'s walk for a request of `owner` blocked by a
    /// lock of `first`.
    fn walk(&self, owner: DetPid, first: DetPid) -> Verdict {
        let mut process = first;
        let mut fresh = true;
        let mut steps = 0;
        loop {
            let Some(request) = self.waiting_request_of(process) else {
                return Verdict::Waits;
            };
            if steps > MAX_DEADLK_ITERATIONS {
                return Verdict::Waits;
            }
            steps += 1;
            let Some(next) = request.blocker else {
                // A holder its waiter's namespace cannot name: it may be
                // the caller's process.
                return Verdict::Undecidable;
            };
            fresh &= self.stamp(next) == request.blocker_stamp;
            process = next;
            if process == owner {
                return if fresh {
                    Verdict::Deadlock
                } else {
                    Verdict::Undecided
                };
            }
        }
    }

    /// How many tries in a row `waiter`'s request has left undecided.
    pub fn undecided_tries(&self, waiter: DetTid) -> u32 {
        self.waiters
            .get(&waiter)
            .map_or(0, |waiter| waiter.undecided)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(raw: i32) -> DetTid {
        DetTid::from_raw(raw)
    }

    fn p(raw: i32) -> DetPid {
        DetPid::from_raw(raw)
    }

    /// `waiter`, of the process with the same number, blocked by a lock of
    /// process `by`.
    fn blocked(waits: &mut RecordLockWaits, waiter: i32, by: i32) -> Verdict {
        waits.blocked(t(waiter), p(waiter), Blocker::Process(p(by)))
    }

    /// Two processes, each waiting on the other's lock: the second waiter
    /// closes the cycle and gets EDEADLK; the first keeps waiting.
    #[test]
    fn the_second_waiter_of_a_two_process_cycle_gets_edeadlk() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 10, 20), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 20, 10), Verdict::Deadlock);
        // The first waiter's later tries still wait: its walk ends at the
        // second process, which queued nothing.
        assert_eq!(blocked(&mut waits, 10, 20), Verdict::Waits);
    }

    /// Three processes in a ring: only the third request closes it.
    #[test]
    fn the_third_waiter_of_a_three_process_cycle_gets_edeadlk() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 2, 3), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 3, 1), Verdict::Deadlock);
    }

    /// A chain that does not come back to the caller waits.
    #[test]
    fn a_chain_that_ends_elsewhere_waits() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 3, 1), Verdict::Waits);
    }

    /// A blocker that released or changed its locks since the record was made
    /// leaves the record stale: a walk closing through it does not decide,
    /// and decides once that record's thread tried again.
    #[test]
    fn a_walk_through_a_stale_record_decides_after_its_refresh() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.note_activity(p(2));
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Undecided);
        assert_eq!(waits.undecided_tries(t(2)), 1);
        // The stale record's thread tries again and is still blocked by 2,
        // whose undecided request no walk sees.
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Deadlock);
    }

    /// A stale record whose thread took its lock on its next try is gone:
    /// the walk ends and the request waits, as Linux's would behind a woken
    /// request that is no longer queued.
    #[test]
    fn a_waiter_that_took_its_lock_ends_the_chain() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.note_activity(p(2));
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Undecided);
        waits.ended(t(1), p(1), true);
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Waits);
    }

    /// Activity of a process no record names leaves every record fresh.
    #[test]
    fn activity_of_an_unrelated_process_leaves_records_fresh() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.note_activity(p(9));
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Deadlock);
    }

    /// A request behind an OFD lock, or a holder outside the guest, is not
    /// queued where walks see it.
    #[test]
    fn a_request_behind_an_ofd_lock_ends_every_walk() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(waits.blocked(t(1), p(1), Blocker::Outside), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Waits);
    }

    /// A holder the caller's namespace cannot name can close a cycle only
    /// when a request waits on the caller's process, and a walk that reaches
    /// such a request cannot decide either.
    #[test]
    fn an_unknown_holder_is_undecidable_only_where_a_chain_can_close() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(waits.blocked(t(2), p(2), Blocker::Unknown), Verdict::Waits);
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Undecidable);
        assert_eq!(
            waits.blocked(t(2), p(2), Blocker::Unknown),
            Verdict::Undecidable
        );
    }

    /// A chain longer than Linux's bound is not followed to its end.
    #[test]
    fn a_chain_past_linuxs_bound_waits() {
        // A ring of 13: closing it takes 12 steps past the first.
        let mut waits = RecordLockWaits::default();
        for raw in 1..13 {
            assert_eq!(blocked(&mut waits, raw, raw + 1), Verdict::Waits);
        }
        assert_eq!(blocked(&mut waits, 13, 1), Verdict::Waits);
        // A ring of 12 is within it.
        let mut ring = RecordLockWaits::default();
        for raw in 1..12 {
            assert_eq!(blocked(&mut ring, raw, raw + 1), Verdict::Waits);
        }
        assert_eq!(blocked(&mut ring, 12, 1), Verdict::Deadlock);
    }

    /// A thread that is gone takes its request with it.
    #[test]
    fn a_gone_thread_takes_its_request_with_it() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.forget_thread(t(1));
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Waits);
    }

    /// A waiter whose process a committed turn doomed is forgotten before a
    /// walk: a chain through it ends, as Linux's ends at a woken request.
    #[test]
    fn a_doomed_waiter_ends_the_chain() {
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.forget_gone(t(2), |waiter| waiter == t(1));
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Waits);
        // The caller itself is never forgotten.
        let mut waits = RecordLockWaits::default();
        assert_eq!(blocked(&mut waits, 1, 2), Verdict::Waits);
        waits.forget_gone(t(1), |_| true);
        assert_eq!(blocked(&mut waits, 2, 1), Verdict::Deadlock);
    }

    /// Two threads of one process waiting: the walk takes the more recently
    /// queued one, as Linux's blocked hash yields it first.
    #[test]
    fn a_walk_takes_a_processs_most_recently_queued_request() {
        let mut waits = RecordLockWaits::default();
        // Threads 31 and 32 of process 30.
        assert_eq!(
            waits.blocked(t(31), p(30), Blocker::Process(p(40))),
            Verdict::Waits
        );
        assert_eq!(
            waits.blocked(t(32), p(30), Blocker::Process(p(50))),
            Verdict::Waits
        );
        // 50 waits on 30: its walk follows thread 32's request back to 50.
        assert_eq!(blocked(&mut waits, 50, 30), Verdict::Deadlock);
        // 40 waits on 30: the walk follows thread 32's request to 50, not
        // thread 31's back to 40.
        assert_eq!(blocked(&mut waits, 40, 30), Verdict::Waits);
    }
}
