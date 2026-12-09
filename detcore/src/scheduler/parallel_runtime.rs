/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Experimental physical compute cohorts. A compute reply never grants Tool
//! effects. Precise policy admits stopped callbacks in logical identity order.
//! Logical-frontier policy instead retains independent compute owners and
//! exposes fixed count prefixes before selecting an effect. Both require every
//! physical owner stopped before the exclusive effect grant.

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

#[path = "logical_progress.rs"]
mod logical_progress;

pub(crate) use logical_progress::LogicalComputeGrant;
pub(crate) use logical_progress::LogicalEffectGrant;
pub(crate) use logical_progress::LogicalLocalGrant;
pub(crate) use logical_progress::LogicalLocalReady;
pub(crate) use logical_progress::LogicalReady;
pub(crate) use logical_progress::LogicalSettlement;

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

/// A default-ignored notification proved at its child's ordered exit. Standard
/// SIGCHLD may coalesce: an unconsumed witness is not a missing delivery and
/// never causes a synthetic send. Keep it until the parent retires.
#[derive(Debug)]
struct LogicalIgnoredChild {
    child: DetPid,
    code: i32,
    status: i32,
    published: bool,
    consumed: bool,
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
    logical: Option<logical_progress::LogicalProgress>,
    logical_ignored_children: BTreeMap<(DetPid, i32), LogicalIgnoredChild>,
    owned_file_tasks: crate::parallel_files::TaskRegistrations,
    pub(crate) owned_files: crate::parallel_files::OwnedFileRegistry,
    local_native: BTreeMap<DetTid, (crate::parallel_files::FileWriteTicket, bool)>,
    pub(super) changed: Arc<ControllerWake>,
}

impl ParallelRuntime {
    fn metadata_native_ready(&self) -> Result<(), String> {
        if self.local_native.is_empty() {
            Ok(())
        } else {
            Err("logical-owned-file-metadata-native-not-ready".into())
        }
    }

    pub(super) fn owns_files(&self) -> bool {
        self.logical
            .as_ref()
            .is_some_and(|logical| logical.owns_files())
    }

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
            logical: None,
            logical_ignored_children: BTreeMap::new(),
            owned_file_tasks: crate::parallel_files::TaskRegistrations::default(),
            owned_files: crate::parallel_files::OwnedFileRegistry::default(),
            local_native: BTreeMap::new(),
            changed: Arc::new(ControllerWake::default()),
        }
    }

    pub(super) fn from_config(cfg: &Config) -> Self {
        let mut runtime = Self::new(
            usize::from(cfg.experimental_parallel_processes),
            cfg.experimental_parallel_spawn_burst,
        );
        if cfg.logical_parallel_frontiers() {
            runtime.logical = Some(logical_progress::LogicalProgress::new(cfg));
        }
        runtime
    }

    pub(crate) fn logical_ready(
        &mut self,
        tid: DetTid,
        ready: LogicalReady,
    ) -> Result<Ivar<Result<LogicalComputeGrant, String>>, String> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        let bootstrap = self.serial_owner == Some(tid);
        let result = self
            .logical
            .as_mut()
            .ok_or("logical-frontier-policy-not-enabled")?
            .ready(tid, ready, bootstrap)?;
        self.serial_owner = None;
        // Only a completed ordered effect can make a failed internal poll
        // worth retrying. Physical progress reports never clear this set.
        self.parked_pollers.clear();
        self.changed.notify_one();
        Ok(result)
    }

    pub(crate) fn logical_progress(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual_counter: u64,
    ) -> Result<Ivar<Result<LogicalComputeGrant, String>>, String> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        let result = self
            .logical
            .as_mut()
            .ok_or("logical-frontier-policy-not-enabled")?
            .progress(tid, mm, region, actual_counter)?;
        self.changed.notify_one();
        Ok(result)
    }

    pub(crate) fn logical_arrived(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual_counter: u64,
    ) -> Result<Ivar<Result<LogicalEffectGrant, String>>, String> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        let result = self
            .logical
            .as_mut()
            .ok_or("logical-frontier-policy-not-enabled")?
            .arrived(tid, mm, region, actual_counter)?;
        self.changed.notify_one();
        Ok(result)
    }

    pub(crate) fn logical_local_begin(
        &mut self,
        tid: DetTid,
        region: u64,
        boundary: u64,
        actual: u64,
        binding: crate::parallel_files::DescriptorBinding,
        length: usize,
    ) -> Result<crate::parallel_owned::Response, String> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        if binding.owner.thread != tid {
            return Err("logical-owned-file-wrong-task".into());
        }
        if self.local_native.contains_key(&tid) {
            return Err("logical-owned-file-native-already-pending".into());
        }
        let ticket = self
            .owned_files
            .begin_write(binding, length)
            .map_err(|e| e.to_string())?;
        // Once the registry reserves a write, retain its custody even when
        // the following controller transition fails. This is terminal
        // quarantine, not rollback: no normal continuation may retry it.
        self.local_native.insert(tid, (ticket, false));
        let transition = self
            .logical
            .as_mut()
            .ok_or_else(|| "logical-frontier-policy-not-enabled".to_owned())
            .and_then(|logical| {
                logical.local_arrived(tid, binding.owner.mm, region, boundary, actual)
            });
        let grant = match transition {
            Ok(grant) => grant,
            Err(reason) => {
                let reason = format!("logical-owned-file-begin-transition-failed: {reason}");
                self.fail(&reason);
                return Err(reason);
            }
        };
        self.changed.notify_one();
        Ok(crate::parallel_owned::Response::Begin {
            grant: Box::new(grant),
            ticket,
        })
    }

    pub(crate) fn logical_local_ready(
        &mut self,
        tid: DetTid,
        mm: MmId,
        ready: LogicalLocalReady,
    ) -> Result<Ivar<Result<LogicalComputeGrant, String>>, String> {
        if let Some(reason) = &self.failed {
            return Err(reason.clone());
        }
        if !self
            .local_native
            .get(&tid)
            .is_some_and(|(_, complete)| *complete)
        {
            return Err("logical-owned-file-ready-before-native-completion".into());
        }
        let reply = self
            .logical
            .as_mut()
            .ok_or("logical-frontier-policy-not-enabled")?
            .local_ready(tid, mm, ready)?;
        self.local_native.remove(&tid);
        self.changed.notify_one();
        Ok(reply)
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
        if let Some(logical) = &self.logical {
            logical.fail(reason);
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
        self.logical
            .as_ref()
            .is_some_and(|logical| logical.holds_stop(tid))
            || self.ready.contains_key(&tid)
            || self.wave.as_ref().is_some_and(|wave| {
                wave.members.iter().any(|member| {
                    member.tid == tid && matches!(member.stage, Stage::Waiting | Stage::Arrived(_))
                })
            })
    }

    fn effect_owner(&self) -> Option<DetTid> {
        self.logical
            .as_ref()
            .and_then(|logical| logical.effect_owner())
            .or_else(|| {
                self.wave
                    .as_ref()
                    .and_then(|wave| {
                        wave.members
                            .iter()
                            .find(|m| matches!(m.stage, Stage::Effect))
                            .map(|m| m.tid)
                    })
                    .or(self.serial_owner)
            })
    }

    fn computing(&self) -> bool {
        self.logical
            .as_ref()
            .is_some_and(|logical| logical.computing())
            || self.wave.as_ref().is_some_and(|wave| {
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
    /// Normal owned-file completion requires actual scheduler retirement and
    /// an already drained journal. Do not turn shutdown into an effect or read
    /// a clock here: all successful publication cuts preceded the final exit.
    pub(super) fn finish_parallel_owned(&mut self) -> Result<(), String> {
        if self.backend_failed() || self.terminal_outcome().is_some() {
            return Err("logical-owned-file-failed-run-at-exit".into());
        }
        if !self.next_turns.is_empty()
            || !self.run_queue.is_empty()
            || !self.blocked.is_empty()
            || self
                .happens_before
                .as_ref()
                .is_some_and(|hb| !hb.parked.is_empty())
            || !self.pending_physical_process_exits.is_empty()
            || !self.pending_run_queue_admissions.is_empty()
            || !self.pending_run_queue_removals.is_empty()
            || self.control_barrier()
        {
            return Err("logical-owned-file-live-scheduler-at-exit".into());
        }
        let runtime = self
            .parallel_runtime
            .as_mut()
            .ok_or("logical-owned-file-controller-missing-at-exit")?;
        if let Some(reason) = &runtime.failed {
            return Err(reason.clone());
        }
        if !runtime.owned_file_tasks.is_empty() {
            return Err("logical-owned-file-live-task-registration-at-exit".into());
        }
        if !runtime.local_native.is_empty() || runtime.owned_files.has_outstanding() {
            return Err("logical-owned-file-unsettled-lease-at-exit".into());
        }
        if !runtime.ready.is_empty() || runtime.wave.is_some() {
            return Err("logical-owned-file-unsettled-wave-at-exit".into());
        }
        runtime
            .logical
            .as_mut()
            .ok_or("logical-owned-file-policy-missing-at-exit")?
            .finish_owned()
    }

    /// Extend the stable-mask classification only to backend stops actually
    /// retained by this controller during the child's exclusive effect.
    pub(super) fn logical_parent_held_for_child_exit(&self, parent: DetTid, child: DetTid) -> bool {
        self.parallel_runtime.as_ref().is_some_and(|runtime| {
            runtime.logical.is_some()
                && runtime.holds_compute_stop(parent)
                && self.logical_effect_is_exclusive(child).is_ok()
        })
    }

    /// No new notification may interrupt speculative computation unless its
    /// default-ignored meaning and publication barrier are established first.
    /// A root with no live guest parent has no such notification obligation.
    pub(super) fn logical_child_exit_admission(
        &self,
        thread: DetTid,
        process: DetPid,
    ) -> Result<(), String> {
        if !self
            .parallel_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.logical.is_some())
        {
            return Ok(());
        }
        self.logical_effect_is_exclusive(thread)?;
        let Some(parent) = self.thread_tree.parent_process(&process) else {
            return Ok(());
        };
        if !self.next_turns.contains_key(&parent) {
            return Ok(());
        }
        if !self.backend.reports_child_exit_publication
            || self.thread_tree.my_thread_group(&parent).len() != 1
            || self.thread_tree.reaps_children_automatically(parent)
            || self.classify_child_exit_notification(process, parent)
                != ChildExitNotification::Discard
        {
            return Err("logical-frontier-child-exit-notification-unproven".into());
        }
        // Raw exit reports per-thread status; the existing Exit arm promotes
        // it to the process ledger at settle_exit_grant before recording the
        // witness. Group exit already populated the process entry.
        if !self.child_exit_sigchld.exit_status.contains_key(&process)
            && !self
                .child_exit_sigchld
                .raw_exit_status
                .contains_key(&thread)
        {
            return Err("logical-frontier-child-exit-status-unproven".into());
        }
        Ok(())
    }

    /// Called from the existing Discard arm before its publication hold is
    /// installed. Ownership feeds the ordinary duplicate-copy ledger; this
    /// policy creates no ChildExit timer and sends no extra SIGCHLD.
    pub(super) fn logical_remember_discarded_child(
        &mut self,
        parent: DetPid,
        child: DetPid,
    ) -> Result<(), String> {
        if !self
            .parallel_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.logical.is_some())
        {
            return Ok(());
        }
        let info = *self
            .child_exit_sigchld
            .exit_status
            .get(&child)
            .ok_or("logical-frontier-child-exit-status-unproven")?;
        let visible = match self.thread_tree.pid_namespaces.namespace_of(parent) {
            Some(namespace) => self
                .thread_tree
                .pid_namespaces
                .localize(Some(namespace), child)
                .ok_or("logical-frontier-child-pid-unproven")?,
            None => child.as_raw(),
        };
        let key = (parent, visible);
        if self
            .parallel_runtime
            .as_ref()
            .unwrap()
            .logical_ignored_children
            .contains_key(&key)
        {
            return Err("logical-frontier-child-notification-reused".into());
        }
        if !self.child_exit_sigchld.own(parent, child) {
            return Err("logical-frontier-child-exit-status-unproven".into());
        }
        let published = self.child_exit_publications_completed.contains(&child);
        self.parallel_runtime
            .as_mut()
            .unwrap()
            .logical_ignored_children
            .insert(
                key,
                LogicalIgnoredChild {
                    child,
                    code: info.code,
                    status: info.status,
                    published,
                    consumed: false,
                },
            );
        Ok(())
    }

    pub(super) fn logical_note_child_publication(&mut self, child: DetPid) {
        if let Some(runtime) = &mut self.parallel_runtime {
            for notice in runtime
                .logical_ignored_children
                .values_mut()
                .filter(|notice| notice.child == child)
            {
                notice.published = true;
            }
        }
    }

    /// Authenticate a committed, published, default-ignored notification.
    /// This is read-only: failed proofs never consume a witness or dequeue.
    fn logical_ignored_child_witness(
        &self,
        thread: DetTid,
        code: i32,
        child: i32,
        status: i32,
    ) -> Result<DetPid, String> {
        let runtime = self
            .parallel_runtime
            .as_ref()
            .ok_or("logical-child-signal-controller-unavailable")?;
        if let Some(reason) = &runtime.failed {
            return Err(reason.clone());
        }
        let parent = self
            .registered_process(thread)
            .ok_or("logical-frontier-sigchld-parent-unregistered")?;
        let bit = kernel_signal_bit(libc::SIGCHLD);
        let blocked = self
            .saved_guest_sigmasks
            .get(&thread)
            .copied()
            .or_else(|| self.signal_mask_field(parent, Some(thread), "SigBlk"));
        if self.thread_tree.my_thread_group(&parent).len() != 1
            || self.thread_tree.reaps_children_automatically(parent)
            || self
                .signal_mask_field(parent, None, "SigIgn")
                .is_none_or(|mask| mask & bit != 0)
            || self
                .signal_mask_field(parent, None, "SigCgt")
                .is_none_or(|mask| mask & bit != 0)
            || blocked.is_none_or(|mask| mask & bit != 0)
        {
            return Err("logical-frontier-sigchld-disposition-unproven".into());
        }
        let notice = runtime
            .logical_ignored_children
            .get(&(parent, child))
            .ok_or("logical-frontier-sigchld-without-committed-exit")?;
        if !crate::scheduler::child_exit_sigchld::is_child_exit_code(code)
            || notice.code != code
            || notice.status != status
        {
            return Err("logical-frontier-sigchld-siginfo-mismatch".into());
        }
        if !notice.published || self.child_exit_publications_pending.contains(&notice.child) {
            return Err("logical-frontier-sigchld-before-publication".into());
        }
        if notice.consumed {
            return Err("logical-frontier-sigchld-witness-already-consumed".into());
        }
        Ok(parent)
    }

    /// Consume a proved notification after the ordinary dequeue ledger.
    /// Ordinary signal callbacks require exclusive effect custody. Only the
    /// separate authenticated transport may run inside a compute region.
    pub(crate) fn logical_discard_child_signal(
        &mut self,
        thread: DetTid,
        code: i32,
        child: i32,
        status: i32,
    ) -> Result<(), String> {
        self.logical_effect_is_exclusive(thread)?;
        let parent = self.logical_ignored_child_witness(thread, code, child, status)?;
        self.logical_consume_child_signal(thread, parent, child)
    }

    fn logical_consume_child_signal(
        &mut self,
        thread: DetTid,
        parent: DetPid,
        child: i32,
    ) -> Result<(), String> {
        if !self.child_exit_sigchld.attributed.contains(&thread) {
            return Err("logical-frontier-sigchld-dequeue-not-attributed".into());
        }
        self.parallel_runtime
            .as_mut()
            .unwrap()
            .logical_ignored_children
            .get_mut(&(parent, child))
            .unwrap()
            .consumed = true;
        self.child_exit_sigchld.attributed.remove(&thread);
        self.blocked.sigchld_fenced.remove(&parent);
        self.blocked.sigchld_ready.remove(&thread);
        Ok(())
    }

    /// An ignored kernel notification is transport, not an ordered effect.
    /// The caller holds the scheduler lock for validation, dequeue and witness
    /// consumption. Do not route through ordinary RPC/time publication or
    /// signal admission: either would expose the host-timed delivery counter.
    pub(crate) fn logical_discard_child_signal_transport(
        &mut self,
        thread: DetTid,
        mm: MmId,
        region: u64,
        code: i32,
        child: i32,
        status: i32,
    ) -> Result<(), String> {
        self.parallel_runtime
            .as_ref()
            .and_then(|runtime| runtime.logical.as_ref())
            .ok_or("logical-child-signal-controller-unavailable")?
            .check_compute_transport(thread, mm, region)?;
        let parent = self.logical_ignored_child_witness(thread, code, child, status)?;
        let answer = self.child_exit_sigchld_control_for_receiver(
            thread,
            child_exit_sigchld::ChildExitSigchldControl::Taken {
                code,
                pid: child,
                value: 0,
                admits: true,
            },
        );
        if answer != child_exit_sigchld::ChildExitSigchldAnswer::Claimed(false) {
            return Err("logical-frontier-sigchld-unexpected-ledger-answer".into());
        }
        self.logical_consume_child_signal(thread, parent, child)?;
        debug!(
            "Logical ignored child transport parent={} child={} status={} region={} round={}",
            thread,
            child,
            status,
            region,
            self.parallel_runtime
                .as_ref()
                .unwrap()
                .logical
                .as_ref()
                .unwrap()
                .round_sequence(),
        );
        Ok(())
    }

    /// Mint a lifetime only after this task's authenticated startup grant.
    /// Its MM is checked now, not retained as its lifetime: same-thread exec
    /// changes the MM while preserving the registered task incarnation.
    pub(crate) fn register_owned_file_task(
        &mut self,
        tid: DetTid,
        process: DetPid,
        mm: MmId,
    ) -> Result<crate::parallel_files::OwnedTaskId, String> {
        if self.backend_failed()
            || self.thread_is_logically_killed(tid)
            || self.registered_process(tid) != Some(process)
            || self.thread_mm(tid) != Some(mm)
            || !self.rpc_incarnation_matches(tid, mm)
        {
            return Err("logical-owned-file-task-registration-stale".into());
        }
        self.logical_effect_is_exclusive(tid)?;
        let runtime = self
            .parallel_runtime
            .as_mut()
            .ok_or("logical-owned-file-controller-unavailable")?;
        if !runtime.owns_files() {
            return Err("logical-owned-file-policy-disabled".into());
        }
        runtime
            .owned_file_tasks
            .register(tid, process)
            .map_err(|error| error.to_string())
    }

    /// A consuming owner must name the exact live registration. Both absent
    /// is permitted only for cleanup before a successful startup grant.
    pub(crate) fn owned_file_task_matches(
        &self,
        tid: DetTid,
        identity: Option<crate::parallel_files::OwnedTaskId>,
    ) -> bool {
        self.parallel_runtime.as_ref().map_or_else(
            || identity.is_none(),
            |runtime| runtime.owned_file_tasks.matches(tid, identity),
        )
    }

    pub(crate) fn has_pending_local_native(&self, tid: DetTid) -> bool {
        self.parallel_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.local_native.contains_key(&tid))
    }

    /// Derive scheduler creator eligibility before open can mutate the
    /// namespace. The frontend checks the actual local descriptor table on
    /// both sides of this RPC; its Arc never crosses the transport. Mint
    /// repeats the scheduler check after open, without a reusable permit.
    fn owned_file_create_eligibility(
        &self,
        tid: DetTid,
        mm: MmId,
        owner: crate::parallel_files::LeaseOwner,
    ) -> Result<DetPid, String> {
        self.logical_effect_is_exclusive(tid)?;
        let process = self
            .registered_process(tid)
            .ok_or("logical-owned-file-owner-unregistered")?;
        let runtime = self
            .parallel_runtime
            .as_ref()
            .ok_or("logical-owned-file-controller-unavailable")?;
        if !runtime.owns_files()
            || owner.thread != tid
            || owner.process != process
            || owner.mm != mm
            || runtime.owned_file_tasks.current(tid) != Some((process, owner.lifetime))
        {
            return Err("logical-owned-file-wrong-owner".into());
        }
        if process != tid
            || self.backend_failed()
            || self.thread_is_logically_killed(tid)
            || !self.next_turns.contains_key(&tid)
            || self.thread_tree.my_thread_group(&process).len() != 1
            || self.thread_mm(tid) != Some(mm)
            || !self.rpc_incarnation_matches(tid, mm)
            || mm.creator() != tid
            || self
                .thread_mms
                .iter()
                .any(|(other, current)| *other != tid && *current == mm)
        {
            return Err("logical-owned-file-owner-not-private-process".into());
        }
        if !self.thread_tree.get_children(&tid).is_empty() {
            return Err("logical-owned-file-child-notification-obligation".into());
        }
        let parent = self
            .thread_tree
            .parent_process(&process)
            .ok_or("logical-owned-file-root-owner")?;
        if !self.next_turns.contains_key(&parent)
            || self.registered_process(parent) != Some(parent)
            || self.thread_is_logically_killed(parent)
        {
            return Err("logical-owned-file-parent-not-live".into());
        }
        if owner.files.creator() != tid {
            return Err("logical-owned-file-shared-or-stale-files".into());
        }
        Ok(parent)
    }

    /// Called after existing incarnation and once-only deregistration checks.
    /// Stale cleanup cannot retire a later task which reused the numeric TID.
    pub(crate) fn retire_owned_file_task(
        &mut self,
        tid: DetTid,
        identity: Option<crate::parallel_files::OwnedTaskId>,
    ) -> Result<(), String> {
        match self.parallel_runtime.as_mut() {
            Some(runtime) => runtime
                .owned_file_tasks
                .retire(tid, identity)
                .map_err(|error| error.to_string()),
            None if identity.is_none() => Ok(()),
            None => Err("logical-owned-file-owner-unavailable".into()),
        }
    }

    /// Authenticate an effect prehook against the controller's actual custody.
    /// Held peer callbacks remain allowed: they cannot resume until this owner
    /// returns Ready or parks. Bootstrap uses the same exclusive serial grant.
    pub(crate) fn owned_file_request(
        &mut self,
        tid: DetTid,
        mm: MmId,
        request: crate::parallel_owned::Request,
    ) -> Result<crate::parallel_owned::Response, String> {
        use crate::parallel_owned::Request;
        use crate::parallel_owned::Response;
        let process = self
            .registered_process(tid)
            .ok_or("logical-owned-file-owner-unregistered")?;
        if process != tid || self.thread_tree.my_thread_group(&process).len() != 1 {
            return Err("logical-owned-file-owner-not-private-process".into());
        }
        if !matches!(request, Request::Begin { .. } | Request::Complete { .. }) {
            self.logical_effect_is_exclusive(tid)?;
        }
        let create_parent = match &request {
            Request::PrepareCreate { owner } => {
                Some(self.owned_file_create_eligibility(tid, mm, *owner)?)
            }
            Request::Mint { proof } => {
                Some(self.owned_file_create_eligibility(tid, mm, proof.binding().owner)?)
            }
            _ => None,
        };
        let childless = self.thread_tree.get_children(&tid).is_empty();
        let runtime = self
            .parallel_runtime
            .as_mut()
            .ok_or("logical-owned-file-controller-unavailable")?;
        let registered_task = runtime.owned_file_tasks.current(tid);
        let owner_matches = |owner: crate::parallel_files::LeaseOwner| {
            if owner.thread == tid
                && owner.process == process
                && owner.mm == mm
                && registered_task == Some((process, owner.lifetime))
            {
                Ok(())
            } else {
                Err("logical-owned-file-wrong-owner".to_owned())
            }
        };
        match request {
            Request::PrepareCreate { .. } => Ok(Response::Done),
            Request::Mint { proof, .. } => {
                owner_matches(proof.binding().owner)?;
                if !childless {
                    return Err("logical-owned-file-child-notification-obligation".into());
                }
                runtime
                    .owned_files
                    .mint(
                        proof,
                        create_parent.expect("Mint passed creator eligibility"),
                    )
                    .map_err(|e| e.to_string())?;
                Ok(Response::Done)
            }
            Request::Access(query) => {
                owner_matches(query.owner)?;
                Ok(Response::Access(runtime.owned_files.access(&query)))
            }
            Request::Metadata(query) => {
                owner_matches(query.owner)?;
                // Complete only records the actual result. Ready removes the
                // native custody entry; a stopped or completed owner is not enough.
                runtime.metadata_native_ready()?;
                runtime.owned_files.metadata(&query)?;
                Ok(Response::Done)
            }
            Request::Permission(query) => {
                owner_matches(query.owner)?;
                runtime.metadata_native_ready()?;
                runtime.owned_files.permission(&query)?;
                Ok(Response::Done)
            }
            Request::Status(open_file) => Ok(Response::Status {
                outstanding: runtime.owned_files.guard_observer().is_err(),
                owns: runtime.owned_files.owns_process(process),
                leased: open_file.is_some_and(|id| runtime.owned_files.contains_open_file(id)),
            }),
            Request::Begin {
                region,
                boundary,
                actual,
                binding,
                length,
            } => {
                owner_matches(binding.owner)?;
                if !childless {
                    return Err("logical-owned-file-child-notification-obligation".into());
                }
                runtime.logical_local_begin(tid, region, boundary, actual, binding, length)
            }
            Request::Complete {
                ticket,
                binding,
                result,
            } => {
                owner_matches(binding.owner)?;
                // Exact matching pending ticket is retained through the actual
                // result. Ready, not completion RPC arrival, releases custody.
                let Some((expected, completed)) = runtime.local_native.get_mut(&tid) else {
                    return Err("logical-owned-file-completion-without-native-custody".into());
                };
                if *expected != ticket || *completed {
                    return Err("logical-owned-file-wrong-or-repeated-native-completion".into());
                }
                runtime
                    .owned_files
                    .complete_write(ticket, binding, result)
                    .map_err(|e| e.to_string())?;
                *completed = true;
                Ok(Response::Done)
            }
            Request::Close(binding) => {
                owner_matches(binding.owner)?;
                runtime
                    .owned_files
                    .close(binding)
                    .map_err(|e| e.to_string())?;
                Ok(Response::Done)
            }
            Request::Exit(owner) => {
                owner_matches(owner)?;
                runtime.owned_files.exit(owner).map_err(|e| e.to_string())?;
                Ok(Response::Done)
            }
            Request::Ready(_) => Err("logical-owned-file-ready-wrong-dispatch".into()),
        }
    }

    pub(crate) fn logical_effect_is_exclusive(&self, tid: DetTid) -> Result<(), String> {
        let runtime = self
            .parallel_runtime
            .as_ref()
            .ok_or("logical-effect-controller-unavailable")?;
        let logical = runtime
            .logical
            .as_ref()
            .ok_or("logical-effect-policy-not-enabled")?;
        if let Some(reason) = &runtime.failed {
            return Err(reason.clone());
        }
        if runtime.effect_owner() != Some(tid) || !logical.rendezvous_complete() {
            return Err("logical-effect-without-exclusive-custody".into());
        }
        Ok(())
    }

    /// Exclusive custody plus the complete registered/controller inventory.
    /// A parked or held peer still counts. This is only the scheduler's half
    /// of sole-task admission: the caller must also consult LiveTasks, which
    /// retains unregistered clones and exits until their consuming boundaries.
    pub(crate) fn logical_effect_has_sole_task(&self, tid: DetTid) -> Result<bool, String> {
        self.logical_effect_is_exclusive(tid)?;
        let process = self
            .registered_process(tid)
            .ok_or("logical-effect-owner-unregistered")?;
        let logical = self
            .parallel_runtime
            .as_ref()
            .unwrap()
            .logical
            .as_ref()
            .unwrap();
        Ok(self.next_turns.len() == 1
            && self.next_turns.contains_key(&tid)
            && self.thread_tree.my_thread_group(&process).len() == 1
            && logical.live_tids().all(|owner| owner == tid))
    }

    /// Derive the first logical policy's exclusions from this scheduler's
    /// actual inventory. A fresh Ready is not an assertion of eligibility.
    fn logical_frontier_admission(
        &self,
        logical: &logical_progress::LogicalProgress,
    ) -> Result<(), String> {
        logical.private_inventory()?;
        if !self.blocked.timed_waiters.holds_nothing()
            || !self.poll_deadlines.is_empty()
            || self.virtual_timeout.is_some()
        {
            return Err("logical-frontier-deadline-obligation".into());
        }
        for (present, reason) in [
            (
                !self.blocked.external_io_blockers.is_empty(),
                "logical-frontier-external-io-obligation",
            ),
            (
                !self.blocked.rt_sigsuspend_blockers.is_empty(),
                "logical-frontier-sigsuspend-obligation",
            ),
            (
                !self.blocked.physical_child_waiters.is_empty(),
                "logical-frontier-physical-child-wait-obligation",
            ),
            (
                !self.blocked.physical_child_ready.is_empty(),
                "logical-frontier-physical-child-ready-obligation",
            ),
            (
                !self.blocked.sigchld_deferred.is_empty(),
                "logical-frontier-deferred-sigchld-obligation",
            ),
            (
                self.host_timed_signals_everywhere != 0,
                "logical-frontier-container-host-signal-obligation",
            ),
            (
                self.host_timed_signals
                    .values()
                    .any(|signals| *signals != 0),
                "logical-frontier-process-host-signal-obligation",
            ),
            (
                self.happens_before.is_some(),
                "logical-frontier-happens-before-obligation",
            ),
        ] {
            if present {
                return Err(reason.into());
            }
        }
        if !self.blocked.futex_waiters.is_empty() || !self.blocked.pi_futex_owners.is_empty() {
            return Err("logical-frontier-futex-obligation".into());
        }
        for tid in logical.live_tids() {
            let process = self
                .registered_process(tid)
                .ok_or("logical-frontier-owner-unregistered")?;
            if self.thread_tree.my_thread_group(&process).len() != 1 {
                return Err("logical-frontier-process-not-single-threaded".into());
            }
            if !self.inbound_signals(tid).is_empty() {
                return Err("logical-frontier-pending-signal".into());
            }
        }
        Ok(())
    }

    fn logical_parallel_action(
        &mut self,
        global_time: &Arc<Mutex<GlobalTime>>,
        last: &Result<Resources, SkipTurn>,
        prepared: &mut bool,
    ) -> Action {
        let mut detached = self.parallel_runtime.take();
        let result = (|| {
            let runtime = detached.as_mut().unwrap();
            if let Some(reason) = &runtime.failed {
                return Action::Failed(reason.clone());
            }
            let owner = runtime.effect_owner();
            let logical = runtime.logical.as_ref().unwrap();
            if logical
                .live_tids()
                .any(|tid| !self.next_turns.contains_key(&tid) && Some(tid) != owner)
            {
                return Action::Failed("logical-frontier-owner-disappeared".into());
            }
            if logical.computing() || !self.parallel_requests_quiesced(runtime) {
                return Action::Wait(runtime.changed.clone());
            }
            // Refuse before maintenance can consume a due deadline and hide
            // the obligation from the fresh pre-compute inventory below.
            if !self.blocked.timed_waiters.holds_nothing()
                || !self.poll_deadlines.is_empty()
                || self.virtual_timeout.is_some()
            {
                return Action::Failed("logical-frontier-deadline-obligation".into());
            }
            if let Some(owner) = owner {
                let retired = !self.next_turns.contains_key(&owner);
                let parked = !self.run_queue.contains_tid(owner);
                if retired || parked {
                    if runtime.logical.as_ref().unwrap().has_owner(owner)
                        && let Err(reason) = runtime
                            .logical
                            .as_mut()
                            .unwrap()
                            .retire_or_park(owner, retired)
                    {
                        return Action::Failed(reason);
                    }
                    runtime.serial_owner = None;
                    if retired {
                        runtime
                            .logical_ignored_children
                            .retain(|(parent, _), _| *parent != owner);
                    }
                    // Retirement or a committed blocking effect can change
                    // an internal pipe/wait predicate. Physical polls cannot.
                    runtime.parked_pollers.clear();
                    if retired && *prepared {
                        return Action::Skipped;
                    }
                } else if self.next_turns[&owner].req.is_empty() {
                    return Action::Wait(runtime.changed.clone());
                } else {
                    let yielded_poll = self.next_turns[&owner]
                        .req
                        .try_read_with(|request| {
                            request.as_ref().is_ok_and(|resources| {
                                Self::is_polling_turn(resources)
                                    && resources.poll_attempt > 0
                                    && Self::waits_after_a_failed_attempt(resources)
                            })
                        })
                        .unwrap_or(false);
                    if yielded_poll && self.run_queue.tids().any(|tid| *tid != owner) {
                        let internal = self.next_turns[&owner]
                            .req
                            .try_read_with(|request| {
                                request.as_ref().is_ok_and(|resources| {
                                    resources.polls_guest_state_only
                                        && !resources.polls_a_named_fifo
                                })
                            })
                            .unwrap_or(false);
                        if !internal {
                            return Action::Failed("logical-frontier-host-poll-obligation".into());
                        }
                        if runtime.logical.as_ref().unwrap().has_owner(owner)
                            && let Err(reason) = runtime
                                .logical
                                .as_mut()
                                .unwrap()
                                .retire_or_park(owner, false)
                        {
                            return Action::Failed(reason);
                        }
                        runtime.serial_owner = None;
                        runtime.parked_pollers.insert(owner);
                    }
                }
            }

            // The prior ordinary grant is charged once, independently of the
            // number of physical Progress reports or logical prefix rounds.
            // Reattach custody while lifecycle maintenance consults it.
            self.parallel_runtime = detached.take();
            let maintenance = if !*prepared {
                self.bump_global_time(global_time, last);
                *prepared = true;
                if self.virtual_clock_ends_run() {
                    Ok(())
                } else {
                    self.step2_process_blocked(global_time)
                }
            } else {
                Ok(())
            };
            detached = self.parallel_runtime.take();
            let runtime = detached.as_mut().unwrap();
            if maintenance.is_err() {
                return Action::Skipped;
            }
            if let Some(reason) = &runtime.failed {
                return Action::Failed(reason.clone());
            }
            if self.virtual_clock_ends_run() {
                return Action::Wait(runtime.changed.clone());
            }
            if !self.parallel_requests_quiesced(runtime) {
                return Action::Wait(runtime.changed.clone());
            }
            if let Some(owner) = runtime.effect_owner() {
                if let Some(turn) = self.next_turns.get(&owner).cloned()
                    && !turn.req.is_empty()
                    && self.run_queue.tentative_pop_tid(owner).is_some()
                {
                    return Action::Selected(owner, turn.req, turn.resp);
                }
                return Action::Wait(runtime.changed.clone());
            }

            // A child/root whose backend has not reached Ready cannot be
            // omitted from the frontier. Drain its existing startup requests
            // under serial custody before releasing any new compute round.
            let mut queued: Vec<_> = self.run_queue.tids().copied().collect();
            queued.sort();
            if let Some(tid) = queued
                .iter()
                .find(|tid| {
                    !runtime.logical.as_ref().unwrap().has_owner(**tid)
                        && !runtime.parked_pollers.contains(tid)
                })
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
            // Prefix-drain work can arrive after an empty ordinary turn.
            // Return a SkipTurn to run its next causal drain without charging
            // the same old grant again. No timer obligation is admitted.
            if self.pass_has_pending_work() {
                return Action::Skipped;
            }
            if let Err(reason) = self.logical_frontier_admission(runtime.logical.as_ref().unwrap())
            {
                return Action::Failed(reason);
            }
            let runnable_parked = queued
                .iter()
                .copied()
                .filter(|tid| {
                    runtime.logical.as_ref().unwrap().is_parked(*tid)
                        && !runtime.parked_pollers.contains(tid)
                        && self
                            .next_turns
                            .get(tid)
                            .is_some_and(|turn| !turn.req.is_empty())
                })
                .collect();
            // One snapshot is used for every proposal and every bound.
            let floor = global_time.lock().unwrap().as_nanos();
            match runtime
                .logical
                .as_mut()
                .unwrap()
                .step(floor, &runnable_parked)
            {
                Err(reason) => Action::Failed(reason),
                Ok(logical_progress::Step::Waiting) => Action::Wait(runtime.changed.clone()),
                Ok(logical_progress::Step::Empty) if !runtime.parked_pollers.is_empty() => {
                    Action::Failed("logical-frontier-internal-pollers-without-producer".into())
                }
                Ok(logical_progress::Step::Empty) => Action::Skipped,
                Ok(logical_progress::Step::Effect(owner)) => {
                    if let Some(turn) = self.next_turns.get(&owner).cloned()
                        && !turn.req.is_empty()
                        && self.run_queue.tentative_pop_tid(owner).is_some()
                    {
                        Action::Selected(owner, turn.req, turn.resp)
                    } else {
                        Action::Wait(runtime.changed.clone())
                    }
                }
            }
        })();
        self.parallel_runtime = detached;
        result
    }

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
        if self
            .parallel_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.logical.is_some())
        {
            return self.logical_parallel_action(global_time, last, prepared);
        }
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

#[cfg(test)]
pub(crate) mod owned_file_test_support {
    use super::*;
    use crate::parallel_files::DescriptorBinding;
    use crate::parallel_files::FreshFileProof;
    use crate::parallel_files::LeaseOwner;

    /// Model inputs, not Linux file-creation evidence. Custody and registry
    /// transitions below use the production methods; real guest tests must
    /// independently establish the successful O_EXCL/open facts.
    pub(crate) fn creator() -> (Config, Scheduler, FreshFileProof) {
        let config = Config {
            sequentialize_threads: true,
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalOwnedFiles,
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        let parent = DetTid::from_raw(1);
        let child = DetTid::from_raw(3);
        scheduler.thread_tree.add_child(parent, parent, true);
        scheduler.thread_tree.add_child(parent, child, true);
        for thread in [parent, child] {
            scheduler.next_turns.insert(
                thread,
                ThreadNextTurn {
                    dettid: thread,
                    child_tid_addr: 0,
                    req: Ivar::new(),
                    resp: Ivar::new(),
                    protocol: Default::default(),
                },
            );
            scheduler.record_thread_mm(thread, MmId::initial(thread));
        }
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(child);
        let lifetime = scheduler
            .register_owned_file_task(child, child, MmId::initial(child))
            .unwrap();
        let metadata = crate::tool_local::FileMetadata::new(child);
        let files = metadata.native_exec_files_id();
        let binding = DescriptorBinding {
            owner: LeaseOwner {
                thread: child,
                process: child,
                mm: MmId::initial(child),
                files,
                lifetime,
            },
            slot: crate::types::FdSlot { files, fd: 3 },
            open_file: crate::types::OpenFileId::new(child, 1),
            inode: crate::types::RawInode::new(8, 41),
        };
        let proof = serde_json::from_value(serde_json::json!({
            "binding": binding, "inode": crate::types::DetInode::mint(41),
        }))
        .unwrap();
        (config, scheduler, proof)
    }

    pub(crate) fn computing(
        config: &Config,
        scheduler: &mut Scheduler,
        proof: FreshFileProof,
    ) -> (DescriptorBinding, u64) {
        let binding = proof.binding();
        let tid = binding.owner.thread;
        scheduler
            .owned_file_request(
                tid,
                binding.owner.mm,
                crate::parallel_owned::Request::Mint { proof },
            )
            .unwrap();
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        let ready = runtime
            .logical_ready(
                tid,
                LogicalReady {
                    process: tid,
                    mm: binding.owner.mm,
                    memory_map: Some(
                        MemoryMap::from_maps(b"00001000-00002000 rw-p 00000000 00:00 0 \n")
                            .unwrap(),
                    ),
                    time: DetTime::new(config),
                    accounted_counter: 0,
                    actual_counter: 0,
                },
            )
            .unwrap();
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(DetTime::new(config).as_nanos(), &BTreeSet::new())
            .unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        (binding, grant.region)
    }

    pub(crate) fn native() -> (Config, Scheduler, DescriptorBinding) {
        let (config, mut scheduler, proof) = creator();
        let (binding, region) = computing(&config, &mut scheduler, proof);
        scheduler
            .owned_file_request(
                binding.owner.thread,
                binding.owner.mm,
                crate::parallel_owned::Request::Begin {
                    region,
                    boundary: 1,
                    actual: 0,
                    binding,
                    length: 1,
                },
            )
            .unwrap();
        (config, scheduler, binding)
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
    fn metadata_requires_ready_after_actual_completion() {
        let mut runtime = ParallelRuntime::new(2, false);
        let proof = crate::parallel_files::tests::proof(5, 1, 100);
        let binding = proof.binding();
        runtime
            .owned_files
            .mint(proof, DetPid::from_raw(3))
            .unwrap();
        let ticket = runtime.owned_files.begin_write(binding, 1).unwrap();
        runtime
            .owned_files
            .complete_write(ticket, binding, 1)
            .unwrap();
        runtime
            .local_native
            .insert(binding.owner.thread, (ticket, true));
        assert_eq!(
            runtime.metadata_native_ready().err().as_deref(),
            Some("logical-owned-file-metadata-native-not-ready"),
            "actual completion without Ready is insufficient"
        );
        runtime.local_native.remove(&binding.owner.thread);
        assert_eq!(runtime.metadata_native_ready(), Ok(()));
    }

    #[test]
    fn metadata_requires_ready_not_just_actual_completion() {
        let mut runtime = ParallelRuntime::new(2, false);
        assert_eq!(runtime.metadata_native_ready(), Ok(()));
        let proof = crate::parallel_files::tests::proof(5, 1, 100);
        let binding = proof.binding();
        runtime
            .owned_files
            .mint(proof, DetPid::from_raw(3))
            .unwrap();
        let ticket = runtime.owned_files.begin_write(binding, 1).unwrap();
        runtime
            .local_native
            .insert(binding.owner.thread, (ticket, false));
        assert_eq!(
            runtime.metadata_native_ready().err().as_deref(),
            Some("logical-owned-file-metadata-native-not-ready"),
            "actual completion is required"
        );
        runtime
            .owned_files
            .complete_write(ticket, binding, 1)
            .unwrap();
        runtime
            .local_native
            .get_mut(&binding.owner.thread)
            .unwrap()
            .1 = true;
        assert_eq!(
            runtime.metadata_native_ready().err().as_deref(),
            Some("logical-owned-file-metadata-native-not-ready"),
            "actual completion without Ready is insufficient"
        );
        runtime.local_native.remove(&binding.owner.thread);
        assert_eq!(runtime.metadata_native_ready(), Ok(()));
    }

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
    fn fresh_create_eligibility_is_derived_and_mint_rechecks_it() {
        use crate::parallel_owned::Request;
        use crate::parallel_owned::Response;

        // Shared/unknown local tables are checked by the production frontend
        // CreatorTable controls; a lost serialized HeldTable is replaced by
        // the full-envelope roundtrip control. No caller boolean replaces it.
        for case in [
            "private",
            "root",
            "no-parent",
            "child",
            "thread",
            "shared-mm",
            "stale-owner",
        ] {
            let (_config, mut scheduler, proof) = owned_file_test_support::creator();
            let mut owner = proof.binding().owner;
            let child = owner.thread;
            let parent = tid(1);
            match case {
                "root" => {
                    scheduler.thread_tree.process_parent.remove(&child);
                }
                "no-parent" => {
                    scheduler.next_turns.remove(&parent);
                }
                "child" => scheduler.thread_tree.add_child(child, tid(5), true),
                "thread" => scheduler.thread_tree.add_child(child, tid(5), false),
                "shared-mm" => {
                    scheduler.record_thread_mm(parent, owner.mm);
                }
                "stale-owner" => {
                    owner.mm = MmId::initial(parent);
                }
                "private" => {}
                _ => unreachable!(),
            }
            let result = scheduler.owned_file_request(
                child,
                proof.binding().owner.mm,
                Request::PrepareCreate { owner },
            );
            if case == "private" {
                assert_eq!(result, Ok(Response::Done));
                // An earlier positive answer is not authority after the
                // actual child inventory changes before Mint.
                scheduler.thread_tree.add_child(child, tid(5), true);
                assert_eq!(
                    scheduler.owned_file_request(child, owner.mm, Request::Mint { proof }),
                    Err("logical-owned-file-child-notification-obligation".into())
                );
            } else {
                assert!(result.is_err(), "{case} must refuse before any open effect");
            }
            assert!(
                scheduler
                    .parallel_runtime
                    .as_ref()
                    .unwrap()
                    .owned_files
                    .guard_observer()
                    .is_ok(),
                "pre-create checks must not mint an output lease: {case}"
            );
        }
    }

    #[test]
    fn failed_local_begin_keeps_ticket_custody_and_cannot_continue() {
        let (config, mut scheduler, proof) = owned_file_test_support::creator();
        let (binding, region) = owned_file_test_support::computing(&config, &mut scheduler, proof);
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        // The boundary is stale only after the real registry reservation and
        // stopped-owner check. This deliberately exercises a partial failure.
        let reason = runtime
            .logical_local_begin(binding.owner.thread, region, 0, 0, binding, 1)
            .unwrap_err();
        assert_eq!(
            reason,
            "logical-owned-file-begin-transition-failed: logical-owned-file-stale-syscall-boundary"
        );
        let pending = *runtime
            .local_native
            .get(&binding.owner.thread)
            .expect("reserved native custody retained");
        assert_eq!(pending.0.binding, binding);
        assert!(!pending.1);
        assert_eq!(runtime.failed.as_deref(), Some(reason.as_str()));
        assert_eq!(
            runtime.logical_local_begin(binding.owner.thread, region, 1, 0, binding, 1),
            Err(reason.clone())
        );
        assert_eq!(
            runtime
                .logical_progress(binding.owner.thread, binding.owner.mm, region, 0)
                .unwrap_err(),
            reason
        );
        assert_eq!(runtime.local_native[&binding.owner.thread], pending);
        assert!(
            runtime.owned_files.guard_observer().is_err(),
            "failure must not release the reserved lease"
        );
    }

    #[test]
    fn owned_task_startup_selection_establishes_exclusive_registration_custody() {
        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalOwnedFiles,
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        let time = Arc::new(Mutex::new(GlobalTime::new(&config)));
        let thread = tid(3);
        let mm = MmId::initial(thread);
        let request = register(&mut scheduler, thread, true);
        scheduler.record_thread_mm(thread, mm);
        let mut resources = Resources::new(thread);
        resources.insert(ResourceID::MemAddrSpace(thread), Permission::RW);
        scheduler.request_put(&request, resources, &time);
        let mut prepared = false;
        assert!(matches!(
            scheduler.parallel_action(&time, &Err(SkipTurn), &mut prepared),
            Action::Selected(selected, _, _) if selected == thread
        ));
        assert!(scheduler.logical_effect_is_exclusive(thread).is_ok());
        // This exercises the controller's genuine startup selection; the
        // Tool RPC caller mints only after the selected start has been granted.
        let identity = scheduler
            .register_owned_file_task(thread, thread, mm)
            .unwrap();
        assert!(scheduler.owned_file_task_matches(thread, Some(identity)));
    }

    #[test]
    fn owned_file_finish_refuses_an_unretired_task_registration() {
        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalOwnedFiles,
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        let thread = tid(3);
        // Fault-injection control: lose the ordinary scheduler entries but
        // retain this registration. Empty queues must not hide the lost exit.
        let identity = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .owned_file_tasks
            .register(thread, thread)
            .unwrap();
        assert_eq!(
            scheduler.finish_parallel_owned(),
            Err("logical-owned-file-live-task-registration-at-exit".into())
        );
        scheduler
            .retire_owned_file_task(thread, Some(identity))
            .unwrap();
        scheduler.finish_parallel_owned().unwrap();
    }

    #[test]
    fn owned_task_registration_requires_start_custody_and_checks_lease_incarnation() {
        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalOwnedFiles,
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        let first = tid(3);
        let other = tid(5);
        let mm = MmId::initial(first);
        assert!(scheduler.owned_file_task_matches(first, None));
        scheduler.retire_owned_file_task(first, None).unwrap();
        assert_eq!(
            scheduler.register_owned_file_task(first, first, mm),
            Err("logical-owned-file-task-registration-stale".into())
        );
        register(&mut scheduler, first, true);
        scheduler.record_thread_mm(first, mm);
        assert_eq!(
            scheduler.register_owned_file_task(first, first, mm),
            Err("logical-effect-without-exclusive-custody".into())
        );
        // The existing startup bootstrap owns the exclusive serial effect.
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(first);
        assert_eq!(
            scheduler.register_owned_file_task(first, other, mm),
            Err("logical-owned-file-task-registration-stale".into())
        );
        assert_eq!(
            scheduler.register_owned_file_task(first, first, mm.for_exec(first)),
            Err("logical-owned-file-task-registration-stale".into())
        );
        let first_id = scheduler
            .register_owned_file_task(first, first, mm)
            .unwrap();
        assert!(scheduler.owned_file_task_matches(first, Some(first_id)));
        assert!(!scheduler.owned_file_task_matches(first, None));
        assert_eq!(
            scheduler.register_owned_file_task(first, first, mm),
            Err("logical-owned-file-identity-reused".into())
        );

        register(&mut scheduler, other, true);
        scheduler.record_thread_mm(other, MmId::initial(other));
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(other);
        let other_id = scheduler
            .register_owned_file_task(other, other, MmId::initial(other))
            .unwrap();
        assert_ne!(first_id, other_id);
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(first);
        let mut owner = crate::parallel_files::LeaseOwner {
            thread: first,
            process: first,
            mm,
            files: crate::types::FilesId::initial(first),
            lifetime: other_id,
        };
        assert_eq!(
            scheduler.owned_file_request(first, mm, crate::parallel_owned::Request::Exit(owner)),
            Err("logical-owned-file-wrong-owner".into())
        );
        assert_eq!(
            scheduler.retire_owned_file_task(first, Some(other_id)),
            Err("logical-owned-file-wrong-owner-incarnation".into())
        );
        assert!(scheduler.owned_file_task_matches(first, Some(first_id)));

        // An MM replacement does not mint a new task lifetime. This checks
        // the registry binding; it does not simulate a native exec handoff.
        let replacement_mm = mm.for_exec(first);
        scheduler.record_thread_mm(first, replacement_mm);
        owner.mm = replacement_mm;
        owner.lifetime = first_id;
        assert_eq!(
            scheduler.owned_file_request(
                first,
                replacement_mm,
                crate::parallel_owned::Request::Exit(owner),
            ),
            Ok(crate::parallel_owned::Response::Done)
        );
        scheduler
            .retire_owned_file_task(first, Some(first_id))
            .unwrap();
        assert!(!scheduler.owned_file_task_matches(first, Some(first_id)));
        assert!(scheduler.owned_file_task_matches(first, None));
    }

    #[test]
    fn logical_progress_keeps_one_turn_charge_and_checks_effect_custody() {
        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalFrontiers,
            max_timeslice: std::num::NonZeroU64::new(100),
            scheduler_turn_cost: std::num::NonZeroU64::new(7),
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        let time = Arc::new(Mutex::new(GlobalTime::new(&config)));
        let thread = tid(3);
        register(&mut scheduler, thread, true);
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(thread);
        assert!(
            scheduler.logical_effect_is_exclusive(thread).is_ok(),
            "bootstrap retains exclusive effect custody"
        );
        assert_eq!(scheduler.logical_effect_has_sole_task(thread), Ok(true));
        let ready = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .logical_ready(
                thread,
                LogicalReady {
                    process: thread,
                    mm: MmId::initial(thread),
                    memory_map: Some(
                        MemoryMap::from_maps(b"00001000-00002000 rw-p 00000000 00:00 0 \n")
                            .unwrap(),
                    ),
                    time: DetTime::new(&config),
                    accounted_counter: 0,
                    actual_counter: 0,
                },
            )
            .unwrap();
        let last = Ok(Resources::new(thread));
        let mut prepared = false;
        assert!(matches!(
            scheduler.parallel_action(&time, &last, &mut prepared),
            Action::Wait(_)
        ));
        let charged = time.lock().unwrap().as_nanos();
        let mut grant = ready.try_read().unwrap().unwrap();
        assert_eq!(
            scheduler.logical_effect_is_exclusive(thread).unwrap_err(),
            "logical-effect-without-exclusive-custody"
        );
        assert_eq!(
            scheduler.logical_effect_has_sole_task(thread).unwrap_err(),
            "logical-effect-without-exclusive-custody"
        );
        let mut counter = 0;
        for _ in 0..2 {
            counter += grant.poll_after_rcbs + 1;
            let progress = scheduler
                .parallel_runtime
                .as_mut()
                .unwrap()
                .logical_progress(thread, MmId::initial(thread), grant.region, counter)
                .unwrap();
            assert!(matches!(
                scheduler.parallel_action(&time, &last, &mut prepared),
                Action::Wait(_)
            ));
            assert_eq!(
                time.lock().unwrap().as_nanos(),
                charged,
                "physical Progress must not charge another scheduler turn"
            );
            grant = progress.try_read().unwrap().unwrap();
            assert!(
                grant.settlement.is_none(),
                "physical progress must not publish a local clock"
            );
        }
        let effect = scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .logical_arrived(thread, MmId::initial(thread), grant.region, counter + 1)
            .unwrap();
        assert!(matches!(
            scheduler.parallel_action(&time, &last, &mut prepared),
            Action::Wait(_)
        ));
        assert!(effect.try_read().unwrap().is_ok());
        assert_eq!(time.lock().unwrap().as_nanos(), charged);
        assert!(scheduler.logical_effect_is_exclusive(thread).is_ok());
        assert_eq!(scheduler.logical_effect_has_sole_task(thread), Ok(true));
        assert_eq!(
            scheduler.logical_effect_is_exclusive(tid(5)).unwrap_err(),
            "logical-effect-without-exclusive-custody"
        );
    }

    type LogicalChildFixture = (
        Scheduler,
        DetTid,
        DetTid,
        Ivar<Result<LogicalComputeGrant, String>>,
    );

    fn logical_child_exit_fixture() -> LogicalChildFixture {
        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalFrontiers,
            max_timeslice: std::num::NonZeroU64::new(100),
            ..Config::default()
        }
        .with_backend(|backend| {
            backend.reports_child_exit_publication = true;
            backend.reports_kernel_child_exit_signals = true;
        });
        let mut scheduler = Scheduler::new(&config);
        let (parent, child) = (tid(3), tid(5));
        register(&mut scheduler, parent, true);
        scheduler.thread_tree.add_child_with_wait_metadata(
            parent,
            child,
            true,
            false,
            libc::SIGCHLD,
        );
        scheduler.next_turns.insert(
            child,
            ThreadNextTurn {
                dettid: child,
                child_tid_addr: 0,
                req: Ivar::new(),
                resp: Ivar::new(),
                protocol: Default::default(),
            },
        );
        for field in ["SigIgn", "SigCgt"] {
            scheduler.test_signal_masks.insert((parent, None, field), 0);
        }
        scheduler
            .test_signal_masks
            .insert((parent, Some(parent), "SigBlk"), 0);
        scheduler.child_exit_sigchld_control(
            child,
            child_exit_sigchld::ChildExitSigchldControl::ExitStatus {
                code: libc::CLD_EXITED,
                status: 17,
                uid: 1000,
            },
        );
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        runtime.serial_owner = Some(parent);
        let ready = runtime
            .logical_ready(
                parent,
                LogicalReady {
                    process: parent,
                    mm: MmId::initial(parent),
                    memory_map: Some(
                        MemoryMap::from_maps(b"00001000-00002000 rw-p 00000000 00:00 0 \n")
                            .unwrap(),
                    ),
                    time: DetTime::new(&config),
                    accounted_counter: 0,
                    actual_counter: 0,
                },
            )
            .unwrap();
        // A newborn's ordinary startup/exit is serialized while the parent's
        // Ready reply remains held, exactly the controller's bootstrap.
        runtime.serial_owner = Some(child);
        (scheduler, parent, child, ready)
    }

    #[test]
    fn sole_effect_inventory_counts_held_peers_and_incomplete_registration() {
        let (mut scheduler, parent, child, _ready) = logical_child_exit_fixture();
        assert!(scheduler.logical_effect_is_exclusive(child).is_ok());
        assert_eq!(
            scheduler.logical_effect_has_sole_task(child),
            Ok(false),
            "the held parent is a peer even though it cannot run"
        );
        // Fault-injection control: losing an ordinary slot cannot hide the
        // peer which the compute controller still retains. This deliberately
        // inconsistent census is not presented as a Linux lifecycle event.
        scheduler.next_turns.remove(&parent);
        assert_eq!(
            scheduler.logical_effect_has_sole_task(child),
            Ok(false),
            "a retained controller owner counts without an ordinary slot"
        );

        let config = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalFrontiers,
            ..Config::default()
        };
        let mut scheduler = Scheduler::new(&config);
        register(&mut scheduler, parent, true);
        scheduler.parallel_runtime.as_mut().unwrap().serial_owner = Some(parent);
        assert_eq!(scheduler.logical_effect_has_sole_task(parent), Ok(true));
        register(&mut scheduler, child, false);
        assert_eq!(
            scheduler.logical_effect_has_sole_task(parent),
            Ok(false),
            "a registered owner outside the runnable queue still counts"
        );
        scheduler.next_turns.remove(&child);
        scheduler.thread_tree.add_child(parent, tid(9), false);
        assert_eq!(
            scheduler.logical_effect_has_sole_task(parent),
            Ok(false),
            "an incompletely registered sibling cannot make a process single-threaded"
        );
    }

    #[test]
    fn ordinary_ignored_child_notification_requires_exclusive_effect_custody() {
        let (mut scheduler, parent, child, ready) = logical_child_exit_fixture();
        scheduler
            .logical_child_exit_admission(child, child)
            .unwrap();
        scheduler
            .logical_remember_discarded_child(parent, child)
            .unwrap();
        scheduler.child_exit_publications_pending.insert(child);
        assert!(scheduler.complete_child_exit_publication(child));
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        runtime.serial_owner = None;
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(LogicalTime::ZERO, &BTreeSet::new())
            .unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        let before = format!("{:?}", runtime.logical);
        // The real delivery stop occurs after Ready/a retained poll released
        // the parent. No Arrived event or counter settlement has occurred.
        assert!(scheduler.logical_effect_is_exclusive(parent).is_err());
        assert_eq!(
            scheduler.child_exit_sigchld_control_for_receiver(
                parent,
                child_exit_sigchld::ChildExitSigchldControl::Taken {
                    code: libc::CLD_EXITED,
                    pid: child.as_raw(),
                    value: 0,
                    admits: true,
                },
            ),
            child_exit_sigchld::ChildExitSigchldAnswer::Claimed(false)
        );
        assert_eq!(
            scheduler.logical_discard_child_signal(parent, libc::CLD_EXITED, child.as_raw(), 17),
            Err("logical-effect-without-exclusive-custody".into()),
            "only the authenticated transport may consume a signal while computing"
        );
        assert_eq!(
            format!("{:?}", scheduler.parallel_runtime.as_ref().unwrap().logical),
            before
        );
        // The same region still accepts its eventual syscall endpoint.
        scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .logical_arrived(parent, MmId::initial(parent), grant.region, 19)
            .unwrap();
    }

    #[test]
    fn ignored_child_transport_authenticates_before_dequeue_and_preserves_region() {
        let (mut scheduler, parent, child, ready) = logical_child_exit_fixture();
        scheduler
            .logical_remember_discarded_child(parent, child)
            .unwrap();
        scheduler.child_exit_publications_pending.insert(child);
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        runtime.serial_owner = None;
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(LogicalTime::ZERO, &BTreeSet::new())
            .unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        let before = format!("{:?}", runtime.logical);
        for (mm, region, code, pid, status, expected) in [
            (
                MmId::initial(child),
                grant.region,
                libc::CLD_EXITED,
                child.as_raw(),
                17,
                "logical-signal-transport-stale-region",
            ),
            (
                MmId::initial(parent),
                grant.region + 1,
                libc::CLD_EXITED,
                child.as_raw(),
                17,
                "logical-signal-transport-stale-region",
            ),
            (
                MmId::initial(parent),
                grant.region,
                libc::SI_USER,
                child.as_raw(),
                17,
                "logical-frontier-sigchld-siginfo-mismatch",
            ),
            (
                MmId::initial(parent),
                grant.region,
                libc::CLD_EXITED,
                child.as_raw(),
                18,
                "logical-frontier-sigchld-siginfo-mismatch",
            ),
            (
                MmId::initial(parent),
                grant.region,
                libc::CLD_EXITED,
                99,
                17,
                "logical-frontier-sigchld-without-committed-exit",
            ),
            (
                MmId::initial(parent),
                grant.region,
                libc::CLD_EXITED,
                child.as_raw(),
                17,
                "logical-frontier-sigchld-before-publication",
            ),
        ] {
            assert_eq!(
                scheduler
                    .logical_discard_child_signal_transport(parent, mm, region, code, pid, status)
                    .unwrap_err(),
                expected
            );
            assert!(scheduler.child_exit_sigchld.attributed.is_empty());
            assert!(
                !scheduler
                    .parallel_runtime
                    .as_ref()
                    .unwrap()
                    .logical_ignored_children[&(parent, child.as_raw())]
                    .consumed
            );
            assert_eq!(
                format!("{:?}", scheduler.parallel_runtime.as_ref().unwrap().logical),
                before
            );
        }
        assert!(scheduler.complete_child_exit_publication(child));
        for (owner, field) in [(None, "SigCgt"), (Some(parent), "SigBlk"), (None, "SigIgn")] {
            scheduler
                .test_signal_masks
                .insert((parent, owner, field), kernel_signal_bit(libc::SIGCHLD));
            assert_eq!(
                scheduler.logical_discard_child_signal_transport(
                    parent,
                    MmId::initial(parent),
                    grant.region,
                    libc::CLD_EXITED,
                    child.as_raw(),
                    17
                ),
                Err("logical-frontier-sigchld-disposition-unproven".into()),
                "caught, blocked and explicitly ignored signals are not the default-ignore transport"
            );
            assert!(scheduler.child_exit_sigchld.attributed.is_empty());
            assert!(
                !scheduler
                    .parallel_runtime
                    .as_ref()
                    .unwrap()
                    .logical_ignored_children[&(parent, child.as_raw())]
                    .consumed
            );
            assert_eq!(
                format!("{:?}", scheduler.parallel_runtime.as_ref().unwrap().logical),
                before
            );
            scheduler
                .test_signal_masks
                .insert((parent, owner, field), 0);
        }
        scheduler
            .logical_discard_child_signal_transport(
                parent,
                MmId::initial(parent),
                grant.region,
                libc::CLD_EXITED,
                child.as_raw(),
                17,
            )
            .unwrap();
        assert!(scheduler.child_exit_sigchld.attributed.is_empty());
        assert!(scheduler.blocked.sigchld_ready.is_empty());
        assert!(scheduler.blocked.sigchld_fenced.is_empty());
        assert_eq!(
            format!("{:?}", scheduler.parallel_runtime.as_ref().unwrap().logical),
            before
        );
        assert_eq!(
            scheduler
                .logical_discard_child_signal_transport(
                    parent,
                    MmId::initial(parent),
                    grant.region,
                    libc::CLD_EXITED,
                    child.as_raw(),
                    17
                )
                .unwrap_err(),
            "logical-frontier-sigchld-witness-already-consumed"
        );
        scheduler
            .parallel_runtime
            .as_mut()
            .unwrap()
            .logical_arrived(parent, MmId::initial(parent), grant.region, 19)
            .unwrap();
        assert_eq!(
            scheduler
                .logical_discard_child_signal_transport(
                    parent,
                    MmId::initial(parent),
                    grant.region,
                    libc::CLD_EXITED,
                    child.as_raw(),
                    17
                )
                .unwrap_err(),
            "logical-signal-transport-stale-region"
        );
    }

    #[test]
    fn ignored_child_transport_refuses_a_substituted_ledger_answer() {
        let (mut scheduler, parent, child, ready) = logical_child_exit_fixture();
        scheduler
            .logical_remember_discarded_child(parent, child)
            .unwrap();
        scheduler.child_exit_publications_pending.insert(child);
        assert!(scheduler.complete_child_exit_publication(child));
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        runtime.serial_owner = None;
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(LogicalTime::ZERO, &BTreeSet::new())
            .unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        let before = format!("{:?}", runtime.logical);

        // Fault injection: another committed send is outside this profile.
        // The real ledger then substitutes a send-window answer. Attribution
        // alone must not silently accept it as our original kernel copy.
        scheduler.models_signal_targets = true;
        scheduler.child_exit_sigchld_control(
            parent,
            child_exit_sigchld::ChildExitSigchldControl::SharedSent { target: parent },
        );
        assert_eq!(
            scheduler.logical_discard_child_signal_transport(
                parent,
                MmId::initial(parent),
                grant.region,
                libc::CLD_EXITED,
                child.as_raw(),
                17
            ),
            Err("logical-frontier-sigchld-unexpected-ledger-answer".into()),
            "transport must authenticate the duplicate ledger's exact answer"
        );
        assert!(
            !scheduler
                .parallel_runtime
                .as_ref()
                .unwrap()
                .logical_ignored_children[&(parent, child.as_raw())]
                .consumed
        );
        assert_eq!(
            format!("{:?}", scheduler.parallel_runtime.as_ref().unwrap().logical),
            before
        );
    }

    #[test]
    fn ignored_child_notification_requires_publication_siginfo_and_ledger_attribution() {
        let (mut scheduler, parent, child, ready) = logical_child_exit_fixture();
        assert_eq!(
            scheduler.classify_child_exit_notification(child, parent),
            ChildExitNotification::Discard
        );
        scheduler
            .logical_child_exit_admission(child, child)
            .unwrap();
        scheduler
            .logical_remember_discarded_child(parent, child)
            .unwrap();
        scheduler.child_exit_publications_pending.insert(child);

        // Return the child bootstrap grant and enter the parent's actual
        // compute/Arrived protocol before asking to suppress its notification.
        let runtime = scheduler.parallel_runtime.as_mut().unwrap();
        runtime.serial_owner = None;
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(LogicalTime::ZERO, &BTreeSet::new())
            .unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        runtime
            .logical_arrived(parent, MmId::initial(parent), grant.region, 1)
            .unwrap();
        runtime
            .logical
            .as_mut()
            .unwrap()
            .step(LogicalTime::ZERO, &BTreeSet::new())
            .unwrap();
        assert_eq!(
            scheduler
                .logical_discard_child_signal(parent, libc::CLD_EXITED, child.as_raw(), 17)
                .unwrap_err(),
            "logical-frontier-sigchld-before-publication"
        );
        assert!(scheduler.complete_child_exit_publication(child));
        for (code, pid, status, refusal) in [
            (
                libc::SI_USER,
                child.as_raw(),
                17,
                "logical-frontier-sigchld-siginfo-mismatch",
            ),
            (
                libc::CLD_EXITED,
                child.as_raw(),
                18,
                "logical-frontier-sigchld-siginfo-mismatch",
            ),
            (
                libc::CLD_EXITED,
                99,
                17,
                "logical-frontier-sigchld-without-committed-exit",
            ),
            (
                libc::CLD_EXITED,
                child.as_raw(),
                17,
                "logical-frontier-sigchld-dequeue-not-attributed",
            ),
        ] {
            assert_eq!(
                scheduler
                    .logical_discard_child_signal(parent, code, pid, status)
                    .unwrap_err(),
                refusal
            );
        }
        let answer = scheduler.child_exit_sigchld_control_for_receiver(
            parent,
            child_exit_sigchld::ChildExitSigchldControl::Taken {
                code: libc::CLD_EXITED,
                pid: child.as_raw(),
                value: 0,
                admits: true,
            },
        );
        assert_eq!(
            answer,
            child_exit_sigchld::ChildExitSigchldAnswer::Claimed(false)
        );
        scheduler
            .logical_discard_child_signal(parent, libc::CLD_EXITED, child.as_raw(), 17)
            .unwrap();
        assert!(scheduler.child_exit_sigchld.attributed.is_empty());
        assert_eq!(
            scheduler
                .logical_discard_child_signal(parent, libc::CLD_EXITED, child.as_raw(), 17)
                .unwrap_err(),
            "logical-frontier-sigchld-witness-already-consumed"
        );
    }

    #[test]
    fn logical_child_exit_refuses_caught_blocked_unknown_or_autoreaping_parent() {
        for field in ["SigCgt", "SigBlk", "unreadable", "autoreap"] {
            let (mut scheduler, parent, child, _) = logical_child_exit_fixture();
            match field {
                "SigCgt" => {
                    scheduler
                        .test_signal_masks
                        .insert((parent, None, "SigCgt"), kernel_signal_bit(libc::SIGCHLD));
                }
                "SigBlk" => {
                    scheduler.test_signal_masks.insert(
                        (parent, Some(parent), "SigBlk"),
                        kernel_signal_bit(libc::SIGCHLD),
                    );
                }
                "autoreap" => scheduler
                    .thread_tree
                    .set_sigchld_disposition(parent, false, true),
                _ => {
                    scheduler
                        .test_signal_masks
                        .remove(&(parent, None, "SigCgt"));
                }
            }
            assert_eq!(
                scheduler
                    .logical_child_exit_admission(child, child)
                    .unwrap_err(),
                "logical-frontier-child-exit-notification-unproven",
                "{field}"
            );
            assert!(
                scheduler
                    .parallel_runtime
                    .as_ref()
                    .unwrap()
                    .logical_ignored_children
                    .is_empty()
            );
        }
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
