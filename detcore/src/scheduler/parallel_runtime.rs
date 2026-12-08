/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Experimental physical compute cohorts. A compute reply never grants Tool
//! effects. All members stop before their callbacks are admitted in logical
//! identity order. Raw arrival counters are diagnostic, not precise PMU
//! endpoints: precise alignment and the existing RCB accounting run under the
//! exclusive effect owner, once, in that same order.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;

use reverie::MemoryMap;
use tokio::sync::Notify;

use super::*;
use crate::types::DetTime;
use crate::types::MmId;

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
    pub(super) changed: Arc<Notify>,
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
            changed: Arc::new(Notify::new()),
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
        if let Some(wave) = &mut self.wave {
            if let Some(member) = wave
                .members
                .iter_mut()
                .find(|m| m.tid == tid && matches!(m.stage, Stage::Effect))
            {
                member.stage = Stage::Done;
            }
        }
        if self.serial_owner == Some(tid) {
            self.serial_owner = None;
        }
        self.advance();
    }
}

enum Action {
    Wait(Arc<Notify>),
    Skipped,
    Selected(DetTid, Ivar<SchedRequest>, Ivar<SchedResponse>),
    Failed(String),
}

impl Scheduler {
    fn parallel_action(
        &mut self,
        global_time: &Arc<Mutex<GlobalTime>>,
        last: &Result<Resources, SkipTurn>,
        charged: &mut bool,
    ) -> Action {
        let mut detached = self.parallel_runtime.take();
        let result = (|| {
            let runtime = detached.as_mut().unwrap();
            if let Some(error) = &runtime.failed {
                return Action::Failed(error.clone());
            }
            if let Some(wave) = &runtime.wave {
                if wave.members.iter().any(|member| {
                    !self.next_turns.contains_key(&member.tid)
                        && matches!(
                            member.stage,
                            Stage::Waiting | Stage::Computing | Stage::Arrived(_)
                        )
                }) {
                    return Action::Failed(
                        "parallel-compute-member-disappeared-before-effect".into(),
                    );
                }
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
            if let Some(owner) = runtime.effect_owner() {
                if !self.next_turns.contains_key(&owner) || !self.run_queue.contains_tid(owner) {
                    runtime.retire_or_park_effect(owner);
                } else if self.next_turns[&owner].req.is_empty() {
                    return Action::Wait(runtime.changed.clone());
                } else {
                    let peer = runtime.ready.keys().any(|tid| *tid != owner)
                        || runtime.wave.as_ref().is_some_and(|wave| {
                            wave.members
                                .iter()
                                .any(|m| m.tid != owner && matches!(m.stage, Stage::Arrived(_)))
                        })
                        || self
                            .run_queue
                            .tids()
                            .any(|tid| *tid != owner && !runtime.parked_pollers.contains(tid));
                    let yielded_poll = self.next_turns[&owner]
                        .req
                        .try_read_with(|request| {
                            request.as_ref().is_ok_and(|rs| {
                                Self::is_polling_turn(rs) && Self::waits_after_a_failed_attempt(rs)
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
            if !*charged {
                self.bump_global_time(global_time, last);
                *charged = true;
            }
            let ended = self.virtual_clock_ends_run();
            let maintenance = if ended {
                Ok(())
            } else {
                // Preserve legacy blocked/lifecycle maintenance while all
                // compute members are stopped. Background calls inhibit width>1.
                self.step2_process_blocked(global_time)
            };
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
            runtime.admit_effect();
            if let Some(owner) = runtime.effect_owner() {
                if let Some(turn) = self.next_turns.get(&owner).cloned() {
                    if !turn.req.is_empty() && self.run_queue.tentative_pop_tid(owner).is_some() {
                        return Action::Selected(owner, turn.req, turn.resp);
                    }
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
    let mut charged = false;
    loop {
        let action = {
            let mut state = sched.lock().unwrap();
            if state.backend_failed() {
                return Err(SkipTurn);
            }
            let action = state.parallel_action(&global_time, last, &mut charged);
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
    use super::*;

    fn tid(value: i32) -> DetTid {
        DetTid::from_raw(value)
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
