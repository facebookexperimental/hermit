/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Experimental physical compute cohorts. A compute reply never grants Tool
//! effects. All members stop before their callbacks are admitted in logical
//! identity order. The backend keeps timer transport and precision alignment
//! inside computation and reports only Tool-visible endpoints. Their clock
//! samples are diagnostic here; ordinary RCB accounting still runs under the
//! exclusive effect owner, once, in that same order.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;

use futures::task::AtomicWaker;
use reverie::MemoryMap;

use super::*;
use crate::types::DetTime;
use crate::types::MmId;

/// A coalescing wake permit for the single parallel controller. This never
/// selects a guest: after a wake the controller rechecks scheduler custody.
/// Keep it executor-independent, as required for shared Detcore code.
#[derive(Debug, Default)]
pub(super) struct ControllerWake {
    pending: AtomicBool,
    waiter: AtomicWaker,
}

impl ControllerWake {
    pub(super) fn notify_one(&self) {
        self.pending.store(true, Ordering::Release);
        self.waiter.wake();
    }

    async fn notified(&self) {
        futures::future::poll_fn(|cx| {
            // Register first: a notification racing this poll either wakes
            // this waiter or leaves a permit consumed by the following swap.
            self.waiter.register(cx.waker());
            if self.pending.swap(false, Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

#[derive(Debug)]
struct Ready {
    process: DetPid,
    mm: MmId,
    map: Option<MemoryMap>,
    clock: u64,
    reply: Ivar<Result<u64, String>>,
}

#[derive(Debug)]
enum Stage {
    Waiting,
    Computing,
    Arrived(Ivar<Result<(), String>>),
    Effect,
    Done,
}

#[derive(Debug)]
struct Member {
    tid: DetTid,
    ready: Ready,
    stage: Stage,
}

#[derive(Debug)]
struct Wave {
    id: u64,
    width: usize,
    members: Vec<Member>,
}

/// A successful fork buys its creator one more compute continuation before
/// newborns run. This fixed policy budget is independent of physical width;
/// even an endless fork loop must eventually release the held population.
const MAX_SPAWN_BURST: u32 = 64;

#[derive(Debug)]
struct SpawnBurst {
    creator: DetTid,
    successful_forks: u32,
    fresh_spawn: bool,
}

/// Owned by the same scheduler as all ordinary resource grants. Dropping an
/// RPC future does not remove its member or release a compute/effect turn.
#[derive(Debug)]
pub(crate) struct ParallelRuntime {
    width: usize,
    spawn_burst_enabled: bool,
    spawn_burst: Option<SpawnBurst>,
    sequence: u64,
    ready: BTreeMap<DetTid, Ready>,
    wave: Option<Wave>,
    serial_owner: Option<DetTid>,
    parked_pollers: BTreeSet<DetTid>,
    final_clocks: BTreeMap<(DetTid, DetTid, u64), DetTime>,
    failed: Option<String>,
    pub(super) changed: Arc<ControllerWake>,
}

impl ParallelRuntime {
    pub(super) fn new(width: usize, spawn_burst_enabled: bool) -> Self {
        Self {
            width: width.max(1),
            spawn_burst_enabled,
            spawn_burst: None,
            sequence: 0,
            ready: BTreeMap::new(),
            wave: None,
            serial_owner: None,
            parked_pollers: BTreeSet::new(),
            final_clocks: BTreeMap::new(),
            failed: None,
            changed: Arc::new(ControllerWake::default()),
        }
    }

    /// Called only for a newly registered, successful ordinary fork, from
    /// its authenticated creator's exclusive effect. Registration retries,
    /// root/exec startup, shared-VM clones and vfork do not supply credit.
    pub(crate) fn note_spawn(&mut self, creator: DetTid) {
        if !self.spawn_burst_enabled {
            return;
        }
        // No child is made runnable by this policy while another member is
        // computing. The ordinary fork effect already owns that exclusion.
        if self.computing() {
            self.fail("parallel-spawn-burst-fork-during-compute");
            return;
        }
        match &mut self.spawn_burst {
            Some(burst) if burst.creator == creator => {
                burst.successful_forks += 1;
                if burst.successful_forks >= MAX_SPAWN_BURST {
                    self.spawn_burst = None;
                } else {
                    burst.fresh_spawn = true;
                }
            }
            Some(_) => {
                // Two creators in one frozen effect pass do not inherit each
                // other's credit. Release the existing held population.
                self.spawn_burst = None;
            }
            None => {
                self.spawn_burst = Some(SpawnBurst {
                    creator,
                    successful_forks: 1,
                    fresh_spawn: true,
                });
            }
        }
    }

    fn note_ready_for_spawn_burst(&mut self, tid: DetTid) {
        if let Some(burst) = &mut self.spawn_burst
            && burst.creator == tid
        {
            if burst.fresh_spawn {
                burst.fresh_spawn = false;
            } else {
                // A non-spawning syscall or a precise PMU continuation ends
                // the burst. This is event-driven, not a host-time window.
                self.spawn_burst = None;
            }
        }
    }

    fn end_spawn_burst_for(&mut self, tid: DetTid) {
        if self
            .spawn_burst
            .as_ref()
            .is_some_and(|burst| burst.creator == tid)
        {
            self.spawn_burst = None;
        }
    }

    fn choose_cohort(&mut self, queued: &mut Vec<DetTid>) {
        if let Some(burst) = &self.spawn_burst {
            if queued.contains(&burst.creator) {
                // Every excluded Ready keeps its original callback/Ivar.
                // Newborn setup still gets ordinary serial grants before
                // selection; the child never joins an active compute wave.
                queued.retain(|tid| *tid == burst.creator);
            } else {
                self.spawn_burst = None;
            }
        }
    }

    /// Retain an authenticated consuming owner's snapshot until normal cleanup
    /// can emit it in identity order, independent of physical exit order.
    pub(crate) fn record_final_clock(&mut self, tid: DetTid, mm: MmId, time: &DetTime) {
        self.final_clocks
            .entry((tid, mm.creator(), mm.generation()))
            .or_insert_with(|| time.clone());
    }

    pub(crate) fn take_final_clocks(&mut self) -> BTreeMap<(DetTid, DetTid, u64), DetTime> {
        std::mem::take(&mut self.final_clocks)
    }

    pub(super) fn fail(&mut self, reason: &str) {
        if self.failed.is_none() {
            self.failed = Some(reason.to_owned());
        }
        for ready in self.ready.values() {
            ready.reply.try_put(Err(reason.to_owned()));
        }
        if let Some(wave) = &self.wave {
            for member in &wave.members {
                member.ready.reply.try_put(Err(reason.to_owned()));
                if let Stage::Arrived(reply) = &member.stage {
                    reply.try_put(Err(reason.to_owned()));
                }
            }
        }
        self.changed.notify_one();
    }

    fn advance(&mut self) {
        let Some(wave) = &mut self.wave else { return };
        let computing = wave
            .members
            .iter()
            .filter(|m| matches!(m.stage, Stage::Computing))
            .count();
        let slots = wave.width.saturating_sub(computing);
        for member in wave
            .members
            .iter_mut()
            .filter(|m| matches!(m.stage, Stage::Waiting))
            .take(slots)
        {
            member.stage = Stage::Computing;
            member.ready.reply.put(Ok(wave.id));
        }
        if wave.members.iter().all(|m| matches!(m.stage, Stage::Done)) {
            self.wave = None;
            self.parked_pollers.clear();
        }
    }

    // Only the scheduler calls this, after charging the previous ordinary
    // turn and draining lifecycle maintenance. An RPC arrival never publishes
    // the next member's effects before that accounting boundary.
    fn admit_effect(&mut self) {
        let Some(wave) = &mut self.wave else { return };
        if wave
            .members
            .iter()
            .any(|m| matches!(m.stage, Stage::Waiting | Stage::Computing | Stage::Effect))
        {
            return;
        }
        if let Some(member) = wave
            .members
            .iter_mut()
            .find(|m| !matches!(m.stage, Stage::Done))
        {
            let Stage::Arrived(reply) = &member.stage else {
                unreachable!()
            };
            let reply = reply.clone();
            member.stage = Stage::Effect;
            reply.put(Ok(()));
        }
    }

    /// The backend is stopped in a compute-control callback, not waiting on
    /// a legacy resource request. A signal already sent to this task remains
    /// pending until the controller's existing resume; it grants no new turn.
    pub(super) fn holds_compute_stop(&self, tid: DetTid) -> bool {
        self.ready.contains_key(&tid)
            || self.wave.as_ref().is_some_and(|wave| {
                wave.members.iter().any(|member| {
                    member.tid == tid && matches!(member.stage, Stage::Waiting | Stage::Arrived(_))
                })
            })
    }

    fn effect_owner(&self) -> Option<DetTid> {
        self.wave
            .as_ref()
            .and_then(|wave| {
                wave.members
                    .iter()
                    .find(|m| matches!(m.stage, Stage::Effect))
                    .map(|m| m.tid)
            })
            .or(self.serial_owner)
    }

    fn computing(&self) -> bool {
        self.wave.as_ref().is_some_and(|wave| {
            wave.members
                .iter()
                .any(|m| matches!(m.stage, Stage::Computing | Stage::Waiting))
        })
    }

    pub(crate) fn ready(
        &mut self,
        tid: DetTid,
        process: DetPid,
        mm: MmId,
        map: Option<MemoryMap>,
        clock: u64,
    ) -> Result<Ivar<Result<u64, String>>, String> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        if self.ready.contains_key(&tid) {
            return Err("parallel-compute-duplicate-ready".into());
        }
        if let Some(wave) = &mut self.wave {
            if let Some(member) = wave.members.iter_mut().find(|m| m.tid == tid) {
                if !matches!(member.stage, Stage::Effect) {
                    return Err("parallel-compute-ready-without-effect-owner".into());
                }
                member.stage = Stage::Done;
            } else if self.serial_owner != Some(tid) {
                return Err("parallel-compute-newborn-without-start-grant".into());
            }
        } else if self.serial_owner.is_some_and(|owner| owner != tid) {
            return Err("parallel-compute-ready-during-another-effect".into());
        }
        self.serial_owner = None;
        self.note_ready_for_spawn_burst(tid);
        let reply = Ivar::new();
        self.ready.insert(
            tid,
            Ready {
                process,
                mm,
                map,
                clock,
                reply: reply.clone(),
            },
        );
        self.advance();
        self.changed.notify_one();
        Ok(reply)
    }

    pub(crate) fn arrived(
        &mut self,
        tid: DetTid,
        mm: MmId,
        id: u64,
        clock: u64,
    ) -> Result<Ivar<Result<(), String>>, String> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        let wave = self
            .wave
            .as_mut()
            .ok_or("parallel-compute-arrival-without-wave")?;
        if wave.id != id {
            return Err("parallel-compute-stale-wave".into());
        }
        let member = wave
            .members
            .iter_mut()
            .find(|m| m.tid == tid)
            .ok_or("parallel-compute-unknown-arrival")?;
        if member.ready.mm != mm
            || !matches!(member.stage, Stage::Computing)
            || clock < member.ready.clock
        {
            return Err("parallel-compute-invalid-arrival".into());
        }
        let reply = Ivar::new();
        member.stage = Stage::Arrived(reply.clone());
        self.advance();
        self.changed.notify_one();
        Ok(reply)
    }

    fn start(&mut self, tids: &[DetTid], allow_parallel: bool) -> Result<(), String> {
        let id = self
            .sequence
            .checked_add(1)
            .ok_or("parallel-compute-wave-exhausted")?;
        let mut mms = BTreeSet::new();
        let mut processes = BTreeSet::new();
        let private = tids.iter().all(|tid| {
            let ready = &self.ready[tid];
            mms.insert((ready.mm.creator(), ready.mm.generation()))
                && processes.insert(ready.process)
                && ready.map.as_ref().is_some_and(|map| {
                    map.complete
                        && map.validate().is_ok()
                        && !map.mappings.is_empty()
                        && map.mappings.iter().all(|mapping| {
                            !mapping.shared || mapping.prot & libc::PROT_WRITE as u32 == 0
                        })
                })
        });
        let width = if allow_parallel && private {
            self.width
        } else {
            1
        };
        let members = tids
            .iter()
            .map(|tid| Member {
                tid: *tid,
                ready: self.ready.remove(tid).unwrap(),
                stage: Stage::Waiting,
            })
            .collect();
        self.sequence = id;
        tracing::info!("[parallel-compute] wave {} members {:?}", id, tids);
        tracing::debug!(
            "[parallel-compute] physical width {}",
            width.min(tids.len())
        );
        self.wave = Some(Wave { id, width, members });
        self.advance();
        Ok(())
    }

    fn retire_or_park_effect(&mut self, tid: DetTid) {
        self.end_spawn_burst_for(tid);
        if let Some(wave) = &mut self.wave
            && let Some(member) = wave
                .members
                .iter_mut()
                .find(|m| m.tid == tid && matches!(m.stage, Stage::Effect))
        {
            member.stage = Stage::Done;
        }
        if self.serial_owner == Some(tid) {
            self.serial_owner = None;
        }
        self.advance();
    }
}

enum Action {
    Wait(Arc<ControllerWake>),
    Skipped,
    Selected(DetTid, Ivar<SchedRequest>, Ivar<SchedResponse>),
    Failed(String),
}

impl Scheduler {
    /// Ordinary request quiescence, except for tasks stopped in a compute
    /// callback. Such tasks cannot file their next ordinary request until we
    /// release that callback. A newborn or an effect owner has no such hold:
    /// its clock contribution must be published before the turn is charged.
    fn parallel_requests_quiesced(&self, runtime: &ParallelRuntime) -> bool {
        self.run_queue
            .tids()
            // As in are_all_quiesced, these are the old physical queue slots;
            // step2 must drain them before waiting on any replacement owner.
            .filter(|tid| !self.pending_run_queue_removals.contains_key(tid))
            .filter(|tid| !runtime.holds_compute_stop(**tid))
            .all(|tid| self.check_request(tid).is_none())
    }

    fn parallel_action(
        &mut self,
        global_time: &Arc<Mutex<GlobalTime>>,
        last: &Result<Resources, SkipTurn>,
        prepared: &mut bool,
    ) -> Action {
        let mut detached = self.parallel_runtime.take();
        let result = (|| {
            let runtime = detached.as_mut().unwrap();
            if let Some(error) = &runtime.failed {
                return Action::Failed(error.clone());
            }
            if let Some(wave) = &runtime.wave
                && wave.members.iter().any(|member| {
                    !self.next_turns.contains_key(&member.tid)
                        && matches!(
                            member.stage,
                            Stage::Waiting | Stage::Computing | Stage::Arrived(_)
                        )
                })
            {
                return Action::Failed("parallel-compute-member-disappeared-before-effect".into());
            }
            if runtime.computing() {
                return Action::Wait(runtime.changed.clone());
            }
            if runtime
                .ready
                .keys()
                .any(|tid| !self.next_turns.contains_key(tid))
            {
                return Action::Failed("parallel-compute-ready-owner-disappeared".into());
            }
            if !self.parallel_requests_quiesced(runtime) {
                // request_put and retirement notify under the scheduler lock.
                // The wake retains a permit if either runs before we await it;
                // recheck custody rather than wait forever on a retired Ivar.
                return Action::Wait(runtime.changed.clone());
            }
            if let Some(owner) = runtime.effect_owner() {
                let retired = !self.next_turns.contains_key(&owner);
                if retired || !self.run_queue.contains_tid(owner) {
                    runtime.retire_or_park_effect(owner);
                    if retired && *prepared {
                        // A terminal callback can deregister without filing a
                        // resource request. It ends this empty turn; the next
                        // pass drains its old queue slot. Repeating maintenance
                        // here would pop another timer in the prepared turn,
                        // while waiting on that retired slot would never wake.
                        return Action::Skipped;
                    }
                } else if self.next_turns[&owner].req.is_empty() {
                    return Action::Wait(runtime.changed.clone());
                } else {
                    let peer = runtime.ready.keys().any(|tid| *tid != owner)
                        || runtime.wave.as_ref().is_some_and(|wave| {
                            wave.members
                                .iter()
                                .any(|m| m.tid != owner && matches!(m.stage, Stage::Arrived(_)))
                        })
                        // A parked poller is still a peer: this owner's
                        // intervening effects may have made its request ready.
                        // Otherwise the last unparked owner can keep polling
                        // forever, never reaching the all-parked reset below.
                        || self.run_queue.tids().any(|tid| *tid != owner);
                    // Step 4 backs off a failed poll, then publishes its
                    // runnable retry with poll_attempt == 0. Its retained
                    // upgraded_from_attempt describes the old failure, not a
                    // second kernel attempt: keep custody until that retry
                    // can run. A new failed attempt files poll_attempt > 0.
                    let yielded_poll = self.next_turns[&owner]
                        .req
                        .try_read_with(|request| {
                            request.as_ref().is_ok_and(|rs| {
                                Self::is_polling_turn(rs)
                                    && rs.poll_attempt > 0
                                    && Self::waits_after_a_failed_attempt(rs)
                            })
                        })
                        .unwrap_or(false);
                    if peer && yielded_poll {
                        // A completed nonblocking attempt has no kernel work
                        // outstanding. Park its next request so a peer can
                        // produce the input it needs; keep ordinary step4-6
                        // polling/backoff for every eventual retry grant.
                        runtime.retire_or_park_effect(owner);
                        runtime.parked_pollers.insert(owner);
                    }
                }
            }
            // Maintenance can deliver a signal or register a task. Keep the
            // actual controller attached while those scheduler paths inspect
            // custody; an empty legacy request is not proof a task is running.
            self.parallel_runtime = detached.take();
            let maintenance = if !*prepared {
                self.bump_global_time(global_time, last);
                // Both operations belong to this ordinary turn, not each
                // host-timed callback wake. In particular step2 pops one due
                // timed event; repeating it could let another sleeper overtake
                // the effect whose callback is still filing its request.
                *prepared = true;
                if self.virtual_clock_ends_run() {
                    Ok(())
                } else {
                    self.step2_process_blocked(global_time)
                }
            } else {
                Ok(())
            };
            let ended = self.virtual_clock_ends_run();
            detached = self.parallel_runtime.take();
            let runtime = detached.as_mut().unwrap();
            if ended {
                return Action::Wait(runtime.changed.clone());
            }
            if maintenance.is_err() {
                return Action::Skipped;
            }
            if let Some(error) = &runtime.failed {
                return Action::Failed(error.clone());
            }
            // The drain can have admitted a fresh registration. Wait for its
            // request without repeating this turn's time charge or maintenance.
            if !self.parallel_requests_quiesced(runtime) {
                return Action::Wait(runtime.changed.clone());
            }
            runtime.admit_effect();
            if let Some(owner) = runtime.effect_owner() {
                if let Some(turn) = self.next_turns.get(&owner).cloned()
                    && !turn.req.is_empty()
                    && self.run_queue.tentative_pop_tid(owner).is_some()
                {
                    return Action::Selected(owner, turn.req, turn.resp);
                }
                return Action::Wait(runtime.changed.clone());
            }
            if runtime.wave.is_some() {
                return Action::Wait(runtime.changed.clone());
            }
            // Pending queue mutations were drained above. Logical identity,
            // never host callback arrival, chooses bootstrap/effect order.
            let mut queued: Vec<_> = self
                .run_queue
                .tids()
                .copied()
                .filter(|tid| !runtime.parked_pollers.contains(tid))
                .collect();
            if queued.is_empty() && !runtime.parked_pollers.is_empty() {
                runtime.parked_pollers.clear();
                queued = self.run_queue.tids().copied().collect();
            }
            if let Some(tid) = queued
                .iter()
                .find(|tid| !runtime.ready.contains_key(tid))
                .copied()
            {
                let Some(turn) = self.next_turns.get(&tid).cloned() else {
                    return Action::Wait(runtime.changed.clone());
                };
                if turn.req.is_empty() {
                    return Action::Wait(runtime.changed.clone());
                }
                runtime.serial_owner = Some(tid);
                self.run_queue.tentative_pop_tid(tid).unwrap();
                return Action::Selected(tid, turn.req, turn.resp);
            }
            if !queued.is_empty() {
                runtime.choose_cohort(&mut queued);
                queued.sort();
                let single_threaded = queued.iter().all(|tid| {
                    let process = runtime.ready[tid].process;
                    self.thread_tree.my_thread_group(&process).len() == 1
                });
                let no_background = self.blocked.external_io_blockers.is_empty()
                    && self.blocked.rt_sigsuspend_blockers.is_empty()
                    && self.blocked.signaled_background.is_empty()
                    && !self.pass_has_pending_work();
                if let Err(error) = runtime.start(&queued, single_threaded && no_background) {
                    return Action::Failed(error);
                }
            } else {
                return Action::Skipped;
            }
            Action::Wait(runtime.changed.clone())
        })();
        self.parallel_runtime = detached;
        result
    }
}

pub(super) async fn do_parallel_turn(
    sched: Arc<Mutex<Scheduler>>,
    global_time: Arc<Mutex<GlobalTime>>,
    last: &Result<Resources, SkipTurn>,
) -> Result<Resources, SkipTurn> {
    let mut prepared = false;
    loop {
        let action = {
            let mut state = sched.lock().unwrap();
            if state.backend_failed() {
                return Err(SkipTurn);
            }
            let action = state.parallel_action(&global_time, last, &mut prepared);
            if state.virtual_clock_ends_run() {
                return Err(SkipTurn);
            }
            action
        };
        match action {
            Action::Skipped => return Err(SkipTurn),
            Action::Wait(changed) => {
                until_backend_failure(&sched, changed.notified()).await?;
            }
            Action::Selected(tid, req, resp) => {
                return finish_selected_turn(sched, global_time, tid, req, resp).await;
            }
            Action::Failed(reason) => exit_on_scheduler_refusal(&reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::task::Context;

    use futures::FutureExt;
    use futures::task::ArcWake;

    use super::*;

    #[test]
    fn controller_wake_wakes_a_registered_waiter_and_coalesces_early_notifications() {
        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl ArcWake for WakeCount {
            fn wake_by_ref(this: &Arc<Self>) {
                this.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let changed = ControllerWake::default();
        let count = Arc::new(WakeCount::default());
        let waker = futures::task::waker(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waiting = Box::pin(changed.notified());
        assert!(waiting.poll_unpin(&mut cx).is_pending());
        changed.notify_one();
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert!(waiting.poll_unpin(&mut cx).is_ready());
        drop(waiting);

        changed.notify_one();
        changed.notify_one();
        assert!(changed.notified().now_or_never().is_some());
        assert!(changed.notified().now_or_never().is_none());
        // The pending poll above was dropped. A later notification must still
        // be available to its replacement without an executor or another event.
        changed.notify_one();
        assert!(changed.notified().now_or_never().is_some());
    }

    fn tid(value: i32) -> DetTid {
        DetTid::from_raw(value)
    }

    fn scheduler() -> (Scheduler, Arc<Mutex<GlobalTime>>) {
        let config = Config {
            experimental_parallel_processes: 2,
            scheduler_turn_cost: std::num::NonZeroU64::new(100),
            ..Config::default()
        };
        (
            Scheduler::new(&config),
            Arc::new(Mutex::new(GlobalTime::new(&config))),
        )
    }

    fn register(scheduler: &mut Scheduler, thread: DetTid, queued: bool) -> Ivar<SchedRequest> {
        let request = Ivar::new();
        scheduler.thread_tree.add_child(thread, thread, true);
        scheduler.priorities.insert(thread, DEFAULT_PRIORITY);
        scheduler.next_turns.insert(
            thread,
            ThreadNextTurn {
                dettid: thread,
                child_tid_addr: 0,
                req: request.clone(),
                resp: Ivar::new(),
                protocol: Default::default(),
            },
        );
        if queued {
            scheduler.runqueue_push_back(thread);
        }
        request
    }

    fn sleep(scheduler: &mut Scheduler, thread: DetTid, deadline: LogicalTime) {
        let request = register(scheduler, thread, false);
        let mut resources = Resources::new(thread);
        resources.insert(ResourceID::SleepUntil(deadline), Permission::RW);
        request.put(Ok(resources));
        scheduler.file_timed_wait(thread, deadline);
    }

    #[test]
    fn an_unfiled_newborn_holds_time_and_timers_until_its_request_is_published() {
        let (mut scheduler, time) = scheduler();
        register(&mut scheduler, tid(3), true).put(Ok(Resources::new(tid(3))));
        let newborn = register(&mut scheduler, tid(5), true);
        let before = time.lock().unwrap().as_nanos();
        sleep(&mut scheduler, tid(31), before);
        let committed_before = scheduler.committed_time;
        let last = Ok(Resources::new(tid(3)));
        let mut prepared = false;
        let Action::Wait(changed) = scheduler.parallel_action(&time, &last, &mut prepared) else {
            panic!("a newborn without a request must hold the turn");
        };
        assert_eq!(time.lock().unwrap().as_nanos(), before);
        assert_eq!(scheduler.committed_time, committed_before);
        assert_eq!(scheduler.blocked.timed_waiters.len(), 1);
        assert!(!prepared);
        assert!(changed.notified().now_or_never().is_none());

        // Publish between deciding to wait and registering the waiter. The
        // stored wake permit must wake that later wait without another event.
        scheduler.request_put(&newborn, Resources::new(tid(5)), &time);
        assert!(changed.notified().now_or_never().is_some());
        assert!(matches!(
            scheduler.parallel_action(&time, &last, &mut prepared),
            Action::Selected(_, _, _)
        ));
        assert!(time.lock().unwrap().as_nanos() > before);
        assert_eq!(scheduler.blocked.timed_waiters.len(), 0);
    }

    #[test]
    fn an_arrived_effect_round_trip_pops_only_one_due_timer_in_its_turn() {
        let (mut scheduler, time) = scheduler();
        let owner = tid(3);
        let request = register(&mut scheduler, owner, true);
        let now = time.lock().unwrap().as_nanos();
        for thread in [tid(31), tid(33)] {
            sleep(&mut scheduler, thread, now);
        }
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        let mm = MmId::initial(owner);
        let compute = runtime.ready(owner, owner, mm, None, 0).unwrap();
        runtime.start(&[owner], false).unwrap();
        let wave = compute.try_read().unwrap().unwrap();
        let effect = runtime.arrived(owner, mm, wave, 10).unwrap();
        let last = Ok(Resources::new(owner));
        let mut prepared = false;

        // Arrived holds the real compute stop even though its ordinary request
        // is empty. Maintenance may run, then let the effect file that request.
        assert!(matches!(
            scheduler.parallel_action(&time, &last, &mut prepared),
            Action::Wait(_)
        ));
        assert_eq!(effect.try_read(), Some(Ok(())));
        assert!(prepared);
        assert_eq!(scheduler.blocked.timed_waiters.len(), 1);
        let charged_time = time.lock().unwrap().as_nanos();

        scheduler.request_put(&request, Resources::new(owner), &time);
        assert!(matches!(
            scheduler.parallel_action(&time, &last, &mut prepared),
            Action::Selected(selected, _, _) if selected == owner
        ));
        assert_eq!(time.lock().unwrap().as_nanos(), charged_time);
        assert_eq!(
            scheduler.blocked.timed_waiters.len(),
            1,
            "a callback wake must not pop a second due timer in the same turn"
        );
        assert!(scheduler.run_queue.contains_tid(tid(31)));
        assert!(!scheduler.run_queue.contains_tid(tid(33)));
    }

    #[test]
    fn retired_queue_slots_do_not_hold_ready_callbacks_behind_missing_requests() {
        let (mut scheduler, time) = scheduler();
        let owner = tid(3);
        register(&mut scheduler, owner, true);
        let retired = tid(5);
        let old_request = register(&mut scheduler, retired, true);
        old_request.put(Err(ThreadExited));
        scheduler.next_turns.remove(&retired);
        scheduler.deschedule_or_defer(retired);
        let ready = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .ready(owner, owner, MmId::initial(owner), None, 0)
            .unwrap();
        let mut prepared = false;

        assert!(matches!(
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared),
            Action::Wait(_)
        ));
        assert!(prepared);
        assert!(matches!(ready.try_read(), Some(Ok(_))));
        assert!(!scheduler.run_queue.contains_tid(retired));
        assert!(scheduler.pending_run_queue_removals.is_empty());
    }

    #[test]
    fn terminal_effect_without_a_request_ends_its_prepared_turn_before_the_retirement_drain() {
        let (mut scheduler, time) = scheduler();
        let owner = tid(3);
        let survivor = tid(5);
        let request = register(&mut scheduler, owner, true);
        register(&mut scheduler, survivor, true);
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        let mm = MmId::initial(owner);
        let compute = runtime.ready(owner, owner, mm, None, 0).unwrap();
        let next_compute = runtime
            .ready(survivor, survivor, MmId::initial(survivor), None, 0)
            .unwrap();
        runtime.start(&[owner], false).unwrap();
        let wave = compute.try_read().unwrap().unwrap();
        let effect = runtime.arrived(owner, mm, wave, 10).unwrap();
        let mut prepared = false;
        assert!(matches!(
            scheduler.parallel_action(&time, &Ok(Resources::new(owner)), &mut prepared),
            Action::Wait(_)
        ));
        assert_eq!(effect.try_read(), Some(Ok(())));
        let charged_time = time.lock().unwrap().as_nanos();

        // The terminal hook retires its registration and resolves the old
        // request, but there will be no new request or Ready from this owner.
        request.put(Err(ThreadExited));
        scheduler.next_turns.remove(&owner);
        scheduler.deschedule_or_defer(owner);
        assert!(matches!(
            scheduler.parallel_action(&time, &Ok(Resources::new(owner)), &mut prepared),
            Action::Skipped
        ));
        assert_eq!(time.lock().unwrap().as_nanos(), charged_time);
        assert!(scheduler.pending_run_queue_removals.contains_key(&owner));

        // As in the ordinary scheduler, the skipped terminal turn charges no
        // extra scheduler time. Its next pass drains death and releases work.
        let mut next_prepared = false;
        assert!(matches!(
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut next_prepared),
            Action::Wait(_)
        ));
        assert_eq!(time.lock().unwrap().as_nanos(), charged_time);
        assert!(!scheduler.run_queue.contains_tid(owner));
        assert!(matches!(next_compute.try_read(), Some(Ok(_))));
    }

    #[test]
    fn a_direct_futex_park_wakes_the_effect_observer_and_releases_its_peer() {
        for pi in [false, true] {
            let (mut scheduler, time) = scheduler();
            let owner = tid(3);
            let peer = tid(5);
            let request = register(&mut scheduler, owner, true);
            register(&mut scheduler, peer, true);
            let runtime = scheduler.parallel_runtime.as_mut().unwrap();
            let mm = MmId::initial(owner);
            let compute = runtime.ready(owner, owner, mm, None, 0).unwrap();
            let next_compute = runtime
                .ready(peer, peer, MmId::initial(peer), None, 0)
                .unwrap();
            runtime.start(&[owner], false).unwrap();
            let wave = compute.try_read().unwrap().unwrap();
            let effect = runtime.arrived(owner, mm, wave, 10).unwrap();
            let changed = runtime.changed.clone();
            // Consume the arrival's wake as the daemon does before it admits
            // the effect. Its next wait must be woken by the direct park.
            assert!(changed.notified().now_or_never().is_some());
            let last = Ok(Resources::new(owner));
            let mut prepared = false;
            assert!(matches!(
                scheduler.parallel_action(&time, &last, &mut prepared),
                Action::Wait(_)
            ));
            assert_eq!(effect.try_read(), Some(Ok(())));
            assert!(changed.notified().now_or_never().is_none());
            let charged_time = time.lock().unwrap().as_nanos();

            let futex = FutexID::private(mm, 0x1000);
            if pi {
                scheduler.sleep_pi_futex_waiter(owner, futex, None, None, peer);
            } else {
                scheduler.sleep_futex_waiter(&owner, futex, None, u32::MAX, None);
            }
            // recv_futex_action removes the queue entry in this same locked
            // section, after registering the wait, before awaiting its answer.
            assert!(scheduler.run_queue.remove_tid(owner));
            assert!(!request.is_empty());
            assert!(
                changed.notified().now_or_never().is_some(),
                "the direct futex park must wake the parallel observer (PI={pi})"
            );
            assert!(matches!(
                scheduler.parallel_action(&time, &last, &mut prepared),
                Action::Wait(_)
            ));
            assert!(matches!(next_compute.try_read(), Some(Ok(_))));
            assert_eq!(time.lock().unwrap().as_nanos(), charged_time);
            assert!(scheduler.blocked.futex_waiters.contains_key(&futex));
        }
    }

    #[test]
    fn a_failed_poll_rotates_to_an_already_parked_peer() {
        for wave_owner in [false, true] {
            let (mut scheduler, time) = scheduler();
            let peer = tid(3);
            let owner = tid(5);
            let mut peer_poll = Resources::new(peer);
            peer_poll.insert(ResourceID::InternalIOPolling, Permission::W);
            peer_poll.poll_attempt = 1;
            register(&mut scheduler, peer, true).put(Ok(peer_poll));
            let request = register(&mut scheduler, owner, true);
            let runtime = scheduler.parallel_runtime.as_mut().unwrap();
            if wave_owner {
                let mm = MmId::initial(owner);
                let compute = runtime.ready(owner, owner, mm, None, 0).unwrap();
                runtime.start(&[owner], false).unwrap();
                let wave = compute.try_read().unwrap().unwrap();
                let effect = runtime.arrived(owner, mm, wave, 10).unwrap();
                runtime.admit_effect();
                assert_eq!(effect.try_read(), Some(Ok(())));
            } else {
                runtime.serial_owner = Some(owner);
            }
            runtime.parked_pollers.insert(peer);
            let mut owner_poll = Resources::new(owner);
            owner_poll.insert(ResourceID::InternalIOPolling, Permission::W);
            owner_poll.poll_attempt = 1;
            request.put(Ok(owner_poll));

            // Both reads have failed, but the owner's intervening write may
            // have satisfied the peer's earlier read. This is the READY/GO
            // pipe handshake: revisiting the peer must not need another event.
            let mut prepared = true;
            let Action::Selected(selected, _, _) =
                scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared)
            else {
                panic!("a failed polling owner must yield to its parked peer");
            };
            assert_eq!(
                selected, peer,
                "the last unparked poller must revisit its parked peer (wave_owner={wave_owner})"
            );
            let runtime = scheduler.parallel_runtime.as_ref().unwrap();
            assert_eq!(runtime.effect_owner(), Some(peer));
            assert!(!runtime.parked_pollers.contains(&peer));
            if !wave_owner {
                assert!(
                    runtime.parked_pollers.is_empty(),
                    "the all-parked reset must reopen the deterministic run queue"
                );
            }
        }
    }

    #[test]
    fn a_step4_upgraded_poll_gets_its_retry_before_ready_computation() {
        let (mut scheduler, time) = scheduler();
        let peer = tid(3);
        let owner = tid(5);
        register(&mut scheduler, peer, true);
        let request = register(&mut scheduler, owner, true);
        let ready = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .ready(peer, peer, MmId::initial(peer), None, 0)
            .unwrap();
        let mut failed_poll = Resources::new(owner);
        failed_poll.insert(ResourceID::InternalIOPolling, Permission::W);
        failed_poll.poll_attempt = 1;
        request.put(Ok(failed_poll.clone()));
        let mut prepared = false;
        let Action::Selected(selected, _, response) =
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared)
        else {
            panic!("the pending poll backoff must be selected before a compute cohort");
        };
        assert_eq!(selected, owner);

        // Use the real scheduler transition: backoff grants nothing and
        // replaces the pending request with a runnable, provenance-tagged one.
        assert!(
            scheduler
                .step4_resource_block(owner, &failed_poll, &response)
                .is_err()
        );
        assert!(response.try_read().is_none());
        let upgraded = scheduler.next_turns[&owner]
            .req
            .try_read()
            .unwrap()
            .unwrap();
        assert_eq!(upgraded.poll_attempt, 0);
        assert_eq!(upgraded.upgraded_from_attempt, 1);
        assert!(!upgraded.previous_attempt_made_progress);
        assert!(ready.try_read().is_none());

        let mut prepared = false;
        assert!(
            matches!(
                scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared),
                Action::Selected(selected, _, _) if selected == owner
            ),
            "a step4-upgraded poll must receive its actual retry before Ready computation"
        );
        assert!(
            ready.try_read().is_none(),
            "a pending kernel retry must keep the Ready peer stopped"
        );
    }

    #[test]
    fn a_new_failed_poll_after_a_grant_yields_to_ready_computation() {
        let (mut scheduler, time) = scheduler();
        let peer = tid(3);
        let owner = tid(5);
        register(&mut scheduler, peer, true);
        let request = register(&mut scheduler, owner, true);
        let ready = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .ready(peer, peer, MmId::initial(peer), None, 0)
            .unwrap();
        let mut first_attempt = Resources::new(owner);
        first_attempt.insert(ResourceID::InternalIOPolling, Permission::W);
        request.put(Ok(first_attempt.clone()));
        let mut prepared = false;
        let Action::Selected(selected, _, response) =
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared)
        else {
            panic!("the initial poll attempt must receive an effect turn");
        };
        assert_eq!(selected, owner);
        assert!(
            scheduler
                .step4_resource_block(owner, &first_attempt, &response)
                .is_ok()
        );
        assert!(
            scheduler
                .step5_guest_unblock(owner, &first_attempt, &response)
                .is_ok()
        );
        scheduler.note_granted_turn(&first_attempt, &time);
        let requeue = scheduler.requeue_after(&first_attempt);
        scheduler.step6_reenquue(owner, requeue);
        assert!(matches!(response.try_read(), Some(SchedResponse::Go(_))));
        assert!(ready.try_read().is_none());

        // Model the next Tool request after that granted kernel attempt
        // returns EAGAIN. Its live retry counter, unlike the upgraded request
        // above, reports a new failed attempt and must release the peer.
        let mut failed_poll = Resources::new(owner);
        failed_poll.insert(ResourceID::InternalIOPolling, Permission::W);
        failed_poll.poll_attempt = 1;
        let next_request = scheduler.next_turns[&owner].req.clone();
        scheduler.request_put(&next_request, failed_poll, &time);
        let mut prepared = false;
        assert!(matches!(
            scheduler.parallel_action(&time, &Ok(first_attempt), &mut prepared),
            Action::Wait(_)
        ));
        assert!(
            matches!(ready.try_read(), Some(Ok(_))),
            "a new failed kernel attempt must release Ready computation"
        );
        assert!(
            scheduler
                .parallel_runtime
                .as_ref()
                .unwrap()
                .parked_pollers
                .contains(&owner)
        );
    }

    #[test]
    fn a_failed_singleton_poll_keeps_its_effect_turn() {
        let (mut scheduler, time) = scheduler();
        let owner = tid(3);
        let mut poll = Resources::new(owner);
        poll.insert(ResourceID::InternalIOPolling, Permission::W);
        poll.poll_attempt = 1;
        register(&mut scheduler, owner, true).put(Ok(poll));
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(owner);
        let mut prepared = true;

        assert!(matches!(
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared),
            Action::Selected(selected, _, _) if selected == owner
        ));
        let runtime = scheduler.parallel_runtime.as_ref().unwrap();
        assert_eq!(runtime.effect_owner(), Some(owner));
        assert!(runtime.parked_pollers.is_empty());
    }

    #[test]
    fn spawn_burst_credit_holds_children_then_releases_without_another_spawn() {
        for width in [1, 2, 4, 8] {
            let mut runtime = ParallelRuntime::new(width, true);
            runtime.note_spawn(tid(3));
            runtime.note_ready_for_spawn_burst(tid(3));
            let mut queued = vec![tid(3), tid(5), tid(7)];
            runtime.choose_cohort(&mut queued);
            assert_eq!(queued, [tid(3)]);
            runtime.note_ready_for_spawn_burst(tid(5));
            assert!(
                runtime.spawn_burst.is_some(),
                "newborn Ready spends no creator credit"
            );
            runtime.note_ready_for_spawn_burst(tid(3));
            let mut queued = vec![tid(3), tid(5), tid(7)];
            runtime.choose_cohort(&mut queued);
            assert_eq!(queued, [tid(3), tid(5), tid(7)]);
        }
    }

    #[test]
    fn spawn_burst_fork_budget_is_fixed_across_physical_widths() {
        for width in [1, 2, 4, 8] {
            let mut runtime = ParallelRuntime::new(width, true);
            for _ in 1..MAX_SPAWN_BURST {
                runtime.note_spawn(tid(3));
                runtime.note_ready_for_spawn_burst(tid(3));
                assert!(runtime.spawn_burst.is_some());
            }
            runtime.note_spawn(tid(3));
            assert!(
                runtime.spawn_burst.is_none(),
                "the64th birth releases the held population"
            );
            let mut queued = vec![tid(3), tid(5)];
            runtime.choose_cohort(&mut queued);
            assert_eq!(queued, [tid(3), tid(5)]);
        }
    }

    #[test]
    fn spawn_burst_block_or_exit_releases_and_disabled_policy_keeps_all_members() {
        let mut runtime = ParallelRuntime::new(2, true);
        runtime.note_spawn(tid(3));
        runtime.note_ready_for_spawn_burst(tid(3));
        runtime.retire_or_park_effect(tid(5));
        assert!(
            runtime.spawn_burst.is_some(),
            "another task cannot end creator credit"
        );
        runtime.retire_or_park_effect(tid(3));
        assert!(runtime.spawn_burst.is_none());
        let mut disabled = ParallelRuntime::new(2, false);
        disabled.note_spawn(tid(3));
        disabled.note_ready_for_spawn_burst(tid(3));
        let mut queued = vec![tid(3), tid(5)];
        disabled.choose_cohort(&mut queued);
        assert_eq!(queued, [tid(3), tid(5)]);
    }
}
