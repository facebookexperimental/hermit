/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! The live controller's logical-prefix state. Physical reports retain their
//! complete counter, but only a frozen round can expose a prefix to selection.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use detcore_model::summary::TimesliceStats;
use reverie::MemoryMap;
use serde::Deserialize;
use serde::Serialize;

use super::Config;
use super::DetPid;
use super::DetTid;
use super::DetTime;
use super::Ivar;
use super::LogicalTime;
use super::MmId;
use crate::parallel_info::CanonicalJournal;
use crate::parallel_info::InfoKey;
use crate::parallel_info::PendingInfo;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalReady {
    pub process: DetPid,
    pub mm: MmId,
    pub memory_map: Option<MemoryMap>,
    pub time: DetTime,
    pub accounted_counter: u64,
    pub actual_counter: u64,
}

impl PartialEq for LogicalReady {
    fn eq(&self, other: &Self) -> bool {
        self.process == other.process
            && self.mm == other.mm
            && self.memory_map == other.memory_map
            && self.time.same_history(&other.time)
            && self.accounted_counter == other.accounted_counter
            && self.actual_counter == other.actual_counter
    }
}
impl Eq for LogicalReady {}

/// The clock/counter are complete histories; the remaining fields are deltas
/// since this owner's previous local settlement, never cumulative recharges.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalSettlement {
    pub time: DetTime,
    pub accounted_counter: u64,
    pub checkpoint_count: u64,
    pub checkpoint_charge_ns: u64,
    pub timeslice_stats: TimesliceStats,
}

impl PartialEq for LogicalSettlement {
    fn eq(&self, other: &Self) -> bool {
        self.time.same_history(&other.time)
            && self.accounted_counter == other.accounted_counter
            && self.checkpoint_count == other.checkpoint_count
            && self.checkpoint_charge_ns == other.checkpoint_charge_ns
            && self.timeslice_stats == other.timeslice_stats
    }
}
impl Eq for LogicalSettlement {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalComputeGrant {
    pub region: u64,
    pub poll_after_rcbs: u64,
    pub settlement: Option<LogicalSettlement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalEffectGrant {
    pub region: u64,
    pub sequence: u64,
    pub join_floor: LogicalTime,
    pub settlement: LogicalSettlement,
}

/// A syscall entry admitted by the real exclusive file lease registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct LogicalLocalGrant {
    pub region: u64,
    pub boundary: u64,
    pub sequence: u64,
    pub settlement: LogicalSettlement,
}

/// Exact stopped post-handler history, before any guest continuation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct LogicalLocalReady {
    pub region: u64,
    pub boundary: u64,
    pub sequence: u64,
    pub time: DetTime,
    pub accounted: u64,
    pub actual: u64,
    pub records: Vec<Vec<u8>>,
}
impl PartialEq for LogicalLocalReady {
    fn eq(&self, other: &Self) -> bool {
        self.region == other.region
            && self.boundary == other.boundary
            && self.sequence == other.sequence
            && self.time.same_history(&other.time)
            && self.accounted == other.accounted
            && self.actual == other.actual
            && self.records == other.records
    }
}
impl Eq for LogicalLocalReady {}

type ComputeReply = Ivar<Result<LogicalComputeGrant, String>>;
type EffectReply = Ivar<Result<LogicalEffectGrant, String>>;

fn clock(time: &DetTime) -> Result<LogicalTime, String> {
    time.checked_as_nanos()
        .ok_or_else(|| "logical-frontier-clock-exhausted".into())
}

fn advance(time: &mut DetTime, nanos: u64) -> Result<(), String> {
    let now = clock(time)?.as_nanos();
    let end = now
        .checked_add(nanos)
        .ok_or("logical-frontier-clock-exhausted")?;
    time.advance_to(LogicalTime::from_nanos(end));
    Ok(())
}

fn add_stats(stats: &mut TimesliceStats, nanos: u64) -> Result<(), String> {
    let count = stats
        .count
        .checked_add(1)
        .ok_or("logical-checkpoint-count-exhausted")?;
    let sum = stats
        .sum_ns
        .checked_add(nanos)
        .ok_or("logical-checkpoint-duration-exhausted")?;
    if stats.count == 0 {
        stats.min_ns = nanos;
        stats.max_ns = nanos;
    } else {
        stats.min_ns = stats.min_ns.min(nanos);
        stats.max_ns = stats.max_ns.max(nanos);
    }
    stats.count = count;
    stats.sum_ns = sum;
    Ok(())
}

/// The count phase survives Ready, syscall and exec. Only own RCB work
/// determines its boundaries; non-RCB costs remain in the full local clock.
#[derive(Debug)]
struct Phase {
    origin: DetTime,
    quantum_ns: u64,
    settled: u64,
    last_end: LogicalTime,
}

impl Phase {
    fn new(time: &DetTime, quantum_ns: u64) -> Result<Self, String> {
        if quantum_ns == 0 {
            return Err("logical-frontier-zero-quantum".into());
        }
        let phase = Self {
            origin: time.clone(),
            quantum_ns,
            settled: 0,
            last_end: clock(time)?,
        };
        // Establish a representable, positive first boundary before compute.
        phase.boundary(1)?;
        Ok(phase)
    }

    fn work_at(&self, rcbs: u64) -> Result<u64, String> {
        let delta = rcbs
            .checked_sub(self.origin.rcbs())
            .ok_or("logical-frontier-rcb-history-regressed")?;
        let mut projected = self.origin.clone();
        projected
            .checked_add_rcbs(delta)
            .ok_or("logical-frontier-counter-exhausted")?;
        clock(&projected)?
            .as_nanos()
            .checked_sub(clock(&self.origin)?.as_nanos())
            .ok_or_else(|| "logical-frontier-clock-regressed".into())
    }

    fn count_at(&self, rcbs: u64) -> Result<u64, String> {
        Ok(self.work_at(rcbs)? / self.quantum_ns)
    }

    fn boundary(&self, sequence: u64) -> Result<u64, String> {
        let target = sequence
            .checked_mul(self.quantum_ns)
            .ok_or("logical-frontier-quantum-exhausted")?;
        let origin = self.origin.rcbs();
        let mut high = origin
            .checked_add(1)
            .ok_or("logical-frontier-counter-exhausted")?;
        while self.work_at(high)? < target {
            let delta = high - origin;
            high = origin
                .checked_add(
                    delta
                        .checked_mul(2)
                        .ok_or("logical-frontier-quantum-unrepresentable")?,
                )
                .ok_or("logical-frontier-quantum-unrepresentable")?;
        }
        let mut low = origin;
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if self.work_at(middle)? < target {
                low = middle;
            } else {
                high = middle;
            }
        }
        if self.work_at(high)? < target || self.work_at(high - 1)? >= target {
            return Err("logical-frontier-invalid-quantum-inverse".into());
        }
        Ok(high)
    }

    fn next_boundary(&self) -> Result<u64, String> {
        let next = self
            .settled
            .checked_add(1)
            .ok_or("logical-checkpoint-count-exhausted")?;
        let boundary = self.boundary(next)?;
        if self.settled > 0 && boundary <= self.boundary(self.settled)? {
            return Err("logical-frontier-quantum-smaller-than-one-branch".into());
        }
        Ok(boundary)
    }
}

#[derive(Debug)]
enum Stage {
    Ready(ComputeReply),
    Waiting {
        reply: ComputeReply,
        ready: bool,
    },
    Computing,
    LocalEffect {
        boundary: u64,
        sequence: u64,
        info: InfoKey,
    },
    PollHeld(ComputeReply),
    Arrived(EffectReply),
    Effect,
    Parked,
}

#[derive(Debug)]
struct Owner {
    process: DetPid,
    mm: MmId,
    memory_map: MemoryMap,
    region: u64,
    origin: DetTime,
    accounted_counter: u64,
    actual_counter: u64,
    visible_counter: u64,
    origin_checkpoints: u64,
    phase: Phase,
    pending_stats: TimesliceStats,
    pending_charge: u64,
    next_effect: u64,
    last_local_boundary: u64,
    next_info: u64,
    syscall: Option<u64>,
    stage: Stage,
}

impl Owner {
    /// Only a fully exposed original creation stop may wait outside selection.
    /// Its complete compute prefix remains in rounds until exposed; its next
    /// effect joins the current floor after the prior window completely rejoins.
    fn waits_for_creation(&self, tid: DetTid, window: Option<(DetTid, Option<DetTid>)>) -> bool {
        let Some((parent, child)) = window else {
            return false;
        };
        // The endpoint number is retained only for authenticated x86-64 entry.
        // Include unsupported clone3: waiting grants no admission or execution.
        self.exposed_effect()
            && matches!(self.syscall, Some(56 | 57 | 58 | 435))
            && tid != parent
            && child != Some(tid)
    }

    fn guest_rcbs(&self, counter: u64) -> Result<u64, String> {
        self.origin
            .rcbs()
            .checked_add(
                counter
                    .checked_sub(self.accounted_counter)
                    .ok_or("logical-frontier-counter-regressed")?,
            )
            .ok_or_else(|| "logical-frontier-counter-exhausted".into())
    }

    fn backend_counter(&self, guest_rcbs: u64) -> Result<u64, String> {
        self.accounted_counter
            .checked_add(
                guest_rcbs
                    .checked_sub(self.origin.rcbs())
                    .ok_or("logical-frontier-unsettled-ready-history")?,
            )
            .ok_or_else(|| "logical-frontier-counter-exhausted".into())
    }

    fn project_with_count(&self, counter: u64, count: u64, charge: u64) -> Result<DetTime, String> {
        let delta = counter
            .checked_sub(self.accounted_counter)
            .ok_or("logical-frontier-counter-regressed")?;
        let mut result = self.origin.clone();
        result
            .checked_add_rcbs(delta)
            .ok_or("logical-frontier-counter-exhausted")?;
        let added = count
            .checked_sub(self.origin_checkpoints)
            .ok_or("logical-frontier-checkpoint-regressed")?;
        advance(
            &mut result,
            added
                .checked_mul(charge)
                .ok_or("logical-checkpoint-charge-exhausted")?,
        )?;
        Ok(result)
    }

    fn project(&self, counter: u64, charge: u64) -> Result<DetTime, String> {
        self.project_with_count(
            counter,
            self.phase.count_at(self.guest_rcbs(counter)?)?,
            charge,
        )
    }

    fn settle(&mut self, charge: u64) -> Result<LogicalSettlement, String> {
        if self.phase.count_at(self.guest_rcbs(self.actual_counter)?)? != self.phase.settled {
            return Err("logical-frontier-settlement-before-checkpoints".into());
        }
        let time = self.project(self.actual_counter, charge)?;
        let timeslice_stats = std::mem::take(&mut self.pending_stats);
        let checkpoint_charge_ns = std::mem::take(&mut self.pending_charge);
        Ok(LogicalSettlement {
            time,
            accounted_counter: self.actual_counter,
            checkpoint_count: timeslice_stats.count,
            checkpoint_charge_ns,
            timeslice_stats,
        })
    }

    fn held(&self) -> bool {
        matches!(
            self.stage,
            Stage::Ready(_) | Stage::Waiting { .. } | Stage::PollHeld(_) | Stage::Arrived(_)
        )
    }

    fn exposed_effect(&self) -> bool {
        matches!(self.stage, Stage::Arrived(_)) && self.visible_counter == self.actual_counter
    }

    fn settle_checkpoints(
        &mut self,
        tid: DetTid,
        cut: u64,
        charge: u64,
        round: u64,
        mut journal: Option<&mut CanonicalJournal>,
    ) -> Result<(), String> {
        if cut < self.visible_counter {
            return Err("logical-frontier-visible-prefix-regressed".into());
        }
        self.visible_counter = cut;
        let count = self.phase.count_at(self.guest_rcbs(cut)?)?;
        while self.phase.settled < count {
            let sequence = self
                .phase
                .settled
                .checked_add(1)
                .ok_or("logical-checkpoint-count-exhausted")?;
            let boundary = self.phase.boundary(sequence)?;
            let counter = self.backend_counter(boundary)?;
            let before_charge = self.project_with_count(counter, sequence - 1, charge)?;
            let at = clock(&before_charge)?;
            let duration = at
                .as_nanos()
                .checked_sub(self.phase.last_end.as_nanos())
                .ok_or("logical-checkpoint-time-regressed")?;
            add_stats(&mut self.pending_stats, duration)?;
            self.pending_charge = self
                .pending_charge
                .checked_add(charge)
                .ok_or("logical-checkpoint-charge-exhausted")?;
            self.phase.last_end = at;
            self.phase.settled = sequence;
            if let Some(journal) = journal.as_deref_mut() {
                let key = (at.as_nanos(), tid.as_raw(), self.next_info);
                self.next_info = self
                    .next_info
                    .checked_add(1)
                    .ok_or("parallel-info-sequence-exhausted")?;
                let capture = PendingInfo::new().map_err(|e| e.to_string())?;
                capture.during(|| tracing::info!(
                    "[logical-checkpoint] dtid={} sequence={} rcbs={} absolute_ns={} scheduler_charge_ns={}",
                    tid, sequence, boundary, at.as_nanos(), charge
                ));
                let records = capture.seal().map_err(|e| e.to_string())?;
                capture.check_sealed().map_err(|e| e.to_string())?;
                journal.completed(key, records)?;
            } else {
                tracing::info!(
                    "[logical-checkpoint] round={} dtid={} sequence={} rcbs={} absolute_ns={} scheduler_charge_ns={}",
                    round,
                    tid,
                    sequence,
                    boundary,
                    at.as_nanos(),
                    charge
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Round {
    sequence: u64,
    targets: BTreeMap<DetTid, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Waiting,
    Effect(DetTid),
    Empty,
}

#[derive(Debug)]
pub(super) struct LogicalProgress {
    width: usize,
    owned_files: bool,
    quantum_ns: u64,
    checkpoint_charge: u64,
    owners: BTreeMap<DetTid, Owner>,
    region_sequence: u64,
    round_sequence: u64,
    round: Option<Round>,
    effect_owner: Option<DetTid>,
    journal: CanonicalJournal,
}

impl LogicalProgress {
    /// Changes physical dispatch capacity only; never membership, targets,
    /// branch accounting, the logical floor or a task's continuous clock.
    pub(super) fn set_dispatch_width(&mut self, width: usize) {
        self.width = width.max(1);
    }

    /// Diagnostic identity only: physical transport must not advance rounds.
    pub(super) fn round_sequence(&self) -> u64 {
        self.round_sequence
    }

    pub(super) fn new(cfg: &Config) -> Self {
        Self {
            width: usize::from(cfg.experimental_parallel_processes).max(1),
            owned_files: cfg.parallel_owned_files(),
            quantum_ns: cfg
                .max_timeslice
                .expect("logical policy requires a quantum")
                .get(),
            checkpoint_charge: cfg
                .scheduler_turn_charge()
                .expect("validated scheduler charge"),
            owners: BTreeMap::new(),
            region_sequence: 0,
            round_sequence: 0,
            round: None,
            effect_owner: None,
            journal: CanonicalJournal::default(),
        }
    }

    pub(super) fn fail(&self, reason: &str) {
        for owner in self.owners.values() {
            match &owner.stage {
                Stage::Ready(reply) | Stage::PollHeld(reply) | Stage::Waiting { reply, .. } => {
                    reply.try_put(Err(reason.to_owned()));
                }
                Stage::Arrived(reply) => {
                    reply.try_put(Err(reason.to_owned()));
                }
                Stage::Computing | Stage::LocalEffect { .. } | Stage::Effect | Stage::Parked => {}
            }
        }
    }

    #[cfg(test)]
    fn ready(
        &mut self,
        tid: DetTid,
        input: LogicalReady,
        bootstrap: bool,
    ) -> Result<ComputeReply, String> {
        self.ready_with_suspension(tid, input, bootstrap, None)
    }

    pub(super) fn ready_with_suspension(
        &mut self,
        tid: DetTid,
        input: LogicalReady,
        bootstrap: bool,
        suspended: Option<&super::SuspendedVforkWitness>,
    ) -> Result<ComputeReply, String> {
        if self.computing() || self.round.is_some() {
            return Err("logical-ready-during-compute-round".into());
        }
        if input.actual_counter < input.accounted_counter {
            return Err("logical-ready-counter-before-accounting".into());
        }
        let map = input
            .memory_map
            .ok_or("logical-frontier-mapping-census-unavailable")?;
        if !map.complete
            || map.validate().is_err()
            || map.mappings.is_empty()
            || map
                .mappings
                .iter()
                .any(|mapping| mapping.shared && mapping.prot & libc::PROT_WRITE as u32 != 0)
        {
            return Err("logical-frontier-private-mappings-unproven".into());
        }
        let previous = self.owners.get(&tid);
        if let Some(previous) = previous {
            if self.effect_owner != Some(tid) || !matches!(previous.stage, Stage::Effect) {
                return Err("logical-ready-without-effect-owner".into());
            }
            if input.time.rcbs() < previous.origin.rcbs()
                || input.accounted_counter < previous.actual_counter
                || clock(&input.time)?
                    < clock(&previous.project(previous.actual_counter, self.checkpoint_charge)?)?
            {
                return Err("logical-ready-history-regressed".into());
            }
            if previous.guest_rcbs(input.accounted_counter)? != input.time.rcbs() {
                return Err("logical-ready-counter-history-mismatch".into());
            }
        } else if !bootstrap {
            return Err("logical-ready-without-bootstrap-grant".into());
        }
        if self.owners.iter().any(|(other, owner)| {
            *other != tid
                && (owner.process == input.process
                    || (owner.mm == input.mm
                        && !self.permits_suspended_mm(suspended, tid, *other, input.mm)))
        }) {
            return Err("logical-frontier-shared-process-or-mm".into());
        }
        let region = self
            .region_sequence
            .checked_add(1)
            .ok_or("logical-region-sequence-exhausted")?;
        let last_local_boundary = previous.map_or(0, |owner| owner.last_local_boundary);
        let mut next_info = previous.map_or(0, |owner| owner.next_info);
        let (phase, next_effect, origin_checkpoints, pending_stats, pending_charge) =
            match self.owners.remove(&tid) {
                Some(mut previous) => {
                    let origin_checkpoints = previous.phase.settled;
                    // The ordinary adapter may already have accounted a backend
                    // tail during this exclusive effect. Preserve that full input
                    // history. For checkpoint placement this policy orders the
                    // effect's non-RCB costs before its accounted tail; no RCB is
                    // added to that history a second time.
                    let prior_projection = previous.project_with_count(
                        input.accounted_counter,
                        origin_checkpoints,
                        self.checkpoint_charge,
                    )?;
                    let effect_cost = clock(&input.time)?
                        .as_nanos()
                        .checked_sub(clock(&prior_projection)?.as_nanos())
                        .ok_or("logical-ready-effect-clock-regressed")?;
                    advance(&mut previous.origin, effect_cost)?;
                    previous.settle_checkpoints(
                        tid,
                        input.accounted_counter,
                        self.checkpoint_charge,
                        self.round_sequence,
                        self.owned_files.then_some(&mut self.journal),
                    )?;
                    next_info = previous.next_info;
                    (
                        previous.phase,
                        previous.next_effect,
                        origin_checkpoints,
                        previous.pending_stats,
                        previous.pending_charge,
                    )
                }
                None => (
                    Phase::new(&input.time, self.quantum_ns)?,
                    0,
                    0,
                    TimesliceStats::default(),
                    0,
                ),
            };
        let reply = Ivar::new();
        self.owners.insert(
            tid,
            Owner {
                process: input.process,
                mm: input.mm,
                memory_map: map,
                region,
                origin: input.time,
                accounted_counter: input.accounted_counter,
                actual_counter: input.actual_counter,
                visible_counter: input.accounted_counter,
                origin_checkpoints,
                phase,
                pending_stats,
                pending_charge,
                next_effect,
                last_local_boundary,
                next_info,
                syscall: None,
                stage: Stage::Ready(reply.clone()),
            },
        );
        self.region_sequence = region;
        self.effect_owner = None;
        Ok(reply)
    }

    fn stopped(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual: u64,
    ) -> Result<&mut Owner, String> {
        let owner = self
            .owners
            .get_mut(&tid)
            .ok_or("logical-progress-unknown-owner")?;
        if owner.mm != mm
            || owner.region != region
            || !matches!(owner.stage, Stage::Computing)
            || actual < owner.actual_counter
        {
            return Err("logical-progress-stale-or-regressed".into());
        }
        owner.actual_counter = actual;
        Ok(owner)
    }

    pub(super) fn progress(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual: u64,
    ) -> Result<ComputeReply, String> {
        let reply = Ivar::new();
        self.stopped(tid, mm, region, actual)?.stage = Stage::PollHeld(reply.clone());
        self.dispatch()?;
        Ok(reply)
    }

    #[cfg(test)]
    pub(super) fn arrived(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual: u64,
    ) -> Result<EffectReply, String> {
        self.arrived_at_syscall(tid, mm, region, actual, None)
    }

    pub(super) fn arrived_at_syscall(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        actual: u64,
        syscall: Option<u64>,
    ) -> Result<EffectReply, String> {
        let reply = Ivar::new();
        let owner = self.stopped(tid, mm, region, actual)?;
        owner.stage = Stage::Arrived(reply.clone());
        owner.syscall = syscall;
        self.dispatch()?;
        Ok(reply)
    }

    /// The lease registry must authorize the exact original syscall before
    /// calling this transition. Physical execution custody remains live until
    /// local_ready receives the actual post-handler stop.
    pub(super) fn local_arrived(
        &mut self,
        tid: DetTid,
        mm: MmId,
        region: u64,
        boundary: u64,
        actual: u64,
    ) -> Result<LogicalLocalGrant, String> {
        if !self.owned_files || self.effect_owner.is_some() {
            return Err("logical-owned-file-local-policy-or-custody".into());
        }
        let charge = self.checkpoint_charge;
        let round = self.round_sequence;
        self.stopped(tid, mm, region, actual)?;
        let owner = self.owners.get_mut(&tid).expect("stopped owner exists");
        if boundary <= owner.last_local_boundary {
            return Err("logical-owned-file-stale-syscall-boundary".into());
        }
        owner.settle_checkpoints(tid, actual, charge, round, Some(&mut self.journal))?;
        let settlement = owner.settle(charge)?;
        let info = (
            clock(&settlement.time)?.as_nanos(),
            tid.as_raw(),
            owner.next_info,
        );
        owner.next_info = owner
            .next_info
            .checked_add(1)
            .ok_or("parallel-info-sequence-exhausted")?;
        self.journal.reserve(info)?;
        let sequence = owner.next_effect;
        owner.next_effect = sequence
            .checked_add(1)
            .ok_or("logical-effect-sequence-exhausted")?;
        owner.last_local_boundary = boundary;
        owner.stage = Stage::LocalEffect {
            boundary,
            sequence,
            info,
        };
        Ok(LogicalLocalGrant {
            region,
            boundary,
            sequence,
            settlement,
        })
    }

    /// A real native completion alone does not release custody: the Tool may
    /// still be accounting its tail. Ready supplies that stopped tail, keeping
    /// the original MM census because the admitted write cannot change maps.
    pub(super) fn local_ready(
        &mut self,
        tid: DetTid,
        mm: MmId,
        ready: LogicalLocalReady,
    ) -> Result<ComputeReply, String> {
        let LogicalLocalReady {
            region,
            boundary,
            sequence,
            time,
            accounted,
            actual,
            records,
        } = ready;
        if !self.owned_files || self.effect_owner.is_some() {
            return Err("logical-owned-file-local-policy-or-custody".into());
        }
        let owner = self
            .owners
            .get_mut(&tid)
            .ok_or("logical-progress-unknown-owner")?;
        if owner.mm != mm
            || owner.region != region
            || !matches!(owner.stage, Stage::LocalEffect { boundary: b, sequence: s, .. } if b == boundary && s == sequence)
        {
            return Err("logical-owned-file-wrong-local-completion".into());
        }
        if actual < accounted
            || accounted < owner.actual_counter
            || owner.guest_rcbs(accounted)? != time.rcbs()
            || clock(&time)? < clock(&owner.project(owner.actual_counter, self.checkpoint_charge)?)?
        {
            return Err("logical-owned-file-local-history-regressed".into());
        }
        let Stage::LocalEffect { info, .. } = owner.stage else {
            unreachable!()
        };
        self.journal.complete(info, records)?;
        let origin_checkpoints = owner.phase.settled;
        let before =
            owner.project_with_count(accounted, origin_checkpoints, self.checkpoint_charge)?;
        let cost = clock(&time)?
            .as_nanos()
            .checked_sub(clock(&before)?.as_nanos())
            .ok_or("logical-owned-file-effect-clock-regressed")?;
        advance(&mut owner.origin, cost)?;
        owner.settle_checkpoints(
            tid,
            accounted,
            self.checkpoint_charge,
            self.round_sequence,
            Some(&mut self.journal),
        )?;
        owner.origin = time;
        owner.accounted_counter = accounted;
        owner.actual_counter = actual;
        owner.visible_counter = accounted;
        owner.origin_checkpoints = origin_checkpoints;
        let reply = Ivar::new();
        owner.stage = Stage::Ready(reply.clone());
        self.dispatch()?;
        Ok(reply)
    }

    pub(super) fn holds_stop(&self, tid: DetTid) -> bool {
        self.owners.get(&tid).is_some_and(Owner::held)
    }

    /// A physical signal-delivery stop inside an existing region is not a
    /// progress report. Authenticate its permission without sampling, settling
    /// or changing any counter, round, checkpoint or effect sequence.
    pub(super) fn check_compute_transport(
        &self,
        tid: DetTid,
        mm: MmId,
        region: u64,
    ) -> Result<(), String> {
        if self.owners.get(&tid).is_some_and(|owner| {
            owner.mm == mm && owner.region == region && matches!(owner.stage, Stage::Computing)
        }) {
            Ok(())
        } else {
            Err("logical-signal-transport-stale-region".into())
        }
    }

    pub(super) fn computing(&self) -> bool {
        self.owners.values().any(|owner| {
            matches!(
                owner.stage,
                Stage::Computing | Stage::LocalEffect { .. } | Stage::Waiting { .. }
            )
        })
    }

    pub(super) fn effect_owner(&self) -> Option<DetTid> {
        self.effect_owner
    }

    pub(super) fn rendezvous_complete(&self) -> bool {
        !self.computing() && self.round.is_none()
    }

    pub(super) fn has_owner(&self, tid: DetTid) -> bool {
        self.owners.contains_key(&tid)
    }

    pub(super) fn owns_files(&self) -> bool {
        self.owned_files
    }

    pub(super) fn live_tids(&self) -> impl Iterator<Item = DetTid> + '_ {
        self.owners.keys().copied()
    }

    pub(super) fn is_parked(&self, tid: DetTid) -> bool {
        self.owners
            .get(&tid)
            .is_some_and(|owner| matches!(owner.stage, Stage::Parked))
    }

    pub(super) fn retire_or_park(&mut self, tid: DetTid, retired: bool) -> Result<(), String> {
        if self.effect_owner != Some(tid) {
            return Err("logical-frontier-retirement-without-effect".into());
        }
        if retired {
            self.owners.remove(&tid);
        } else {
            self.owners
                .get_mut(&tid)
                .ok_or("logical-frontier-park-unknown-owner")?
                .stage = Stage::Parked;
        }
        self.effect_owner = None;
        Ok(())
    }

    /// Called only after the scheduler has proved every task retired. The last
    /// ordered exit may remain here because the empty-queue path returns before
    /// another controller step. No other retained phase may silently disappear.
    pub(super) fn finish_owned(&mut self) -> Result<(), String> {
        if !self.owned_files {
            return Err("logical-owned-file-policy-not-enabled".into());
        }
        let residual_exit = self.owners.is_empty() && self.effect_owner.is_none()
            || self.owners.len() == 1
                && self.effect_owner.is_some_and(|tid| {
                    self.owners
                        .get(&tid)
                        .is_some_and(|owner| matches!(owner.stage, Stage::Effect))
                });
        if self.round.is_some() || !residual_exit {
            return Err("logical-owned-file-unsettled-controller-at-exit".into());
        }
        self.journal.seal_empty()
    }

    /// An ordinary blocked Tool request resumes in exclusive custody. It
    /// has executed no guest computation while parked and joins the effect
    /// floor through the ordinary RPC reply, not through a fabricated poll.
    pub(super) fn resume_parked(&mut self, tid: DetTid) -> Result<(), String> {
        if self.effect_owner.is_some() || self.computing() || self.round.is_some() {
            return Err("logical-frontier-resume-parked-before-rendezvous".into());
        }
        let owner = self
            .owners
            .get_mut(&tid)
            .ok_or("logical-frontier-resume-unknown-owner")?;
        if !matches!(owner.stage, Stage::Parked) {
            return Err("logical-frontier-resume-owner-not-parked".into());
        }
        owner.stage = Stage::Effect;
        self.effect_owner = Some(tid);
        Ok(())
    }

    fn freeze_round(&mut self, window: Option<(DetTid, Option<DetTid>)>) -> Result<bool, String> {
        let mut targets = BTreeMap::new();
        for (&tid, owner) in &self.owners {
            if owner.held() && !owner.waits_for_creation(tid, window) {
                targets.insert(tid, owner.backend_counter(owner.phase.next_boundary()?)?);
            }
        }
        if targets.is_empty() {
            return Ok(false);
        }
        self.round_sequence = self
            .round_sequence
            .checked_add(1)
            .ok_or("logical-round-sequence-exhausted")?;
        self.round = Some(Round {
            sequence: self.round_sequence,
            targets,
        });
        self.dispatch()?;
        Ok(true)
    }

    fn dispatch(&mut self) -> Result<(), String> {
        let Some(round) = &self.round else {
            return Ok(());
        };
        let mut slots = self.width.saturating_sub(
            self.owners
                .values()
                .filter(|owner| matches!(owner.stage, Stage::Computing | Stage::LocalEffect { .. }))
                .count(),
        );
        for (&tid, &target) in &round.targets {
            let owner = self
                .owners
                .get_mut(&tid)
                .ok_or("logical-round-member-disappeared")?;
            if owner.actual_counter >= target || matches!(owner.stage, Stage::Arrived(_)) {
                continue;
            }
            if matches!(owner.stage, Stage::Ready(_) | Stage::PollHeld(_)) {
                let ready = matches!(owner.stage, Stage::Ready(_));
                let stage = std::mem::replace(&mut owner.stage, Stage::Computing);
                let (Stage::Ready(reply) | Stage::PollHeld(reply)) = stage else {
                    unreachable!()
                };
                owner.stage = Stage::Waiting { reply, ready };
            }
            if slots == 0 {
                continue;
            }
            if matches!(owner.stage, Stage::Waiting { .. }) {
                let stage = std::mem::replace(&mut owner.stage, Stage::Computing);
                let Stage::Waiting { reply, ready } = stage else {
                    unreachable!()
                };
                let settlement = if ready {
                    Some(owner.settle(self.checkpoint_charge)?)
                } else {
                    None
                };
                reply.put(Ok(LogicalComputeGrant {
                    region: owner.region,
                    poll_after_rcbs: target - owner.actual_counter,
                    settlement,
                }));
                slots -= 1;
            }
        }
        Ok(())
    }

    fn round_complete(&self) -> bool {
        self.round.as_ref().is_some_and(|round| {
            round.targets.iter().all(|(tid, target)| {
                self.owners.get(tid).is_some_and(|owner| {
                    owner.held()
                        && !matches!(owner.stage, Stage::Waiting { .. })
                        && (owner.actual_counter >= *target
                            || matches!(owner.stage, Stage::Arrived(_)))
                })
            })
        })
    }

    fn settle_round(&mut self) -> Result<(), String> {
        let round = self.round.take().ok_or("logical-frontier-missing-round")?;
        for (tid, target) in round.targets {
            let owner = self
                .owners
                .get_mut(&tid)
                .ok_or("logical-round-member-disappeared")?;
            // An authenticated local effect can expose its own complete
            // prefix beyond this round's frozen target. Never rewind it when
            // the other participants finish the old round.
            let cut = target.min(owner.actual_counter).max(owner.visible_counter);
            owner.settle_checkpoints(
                tid,
                cut,
                self.checkpoint_charge,
                round.sequence,
                self.owned_files.then_some(&mut self.journal),
            )?;
        }
        Ok(())
    }

    fn select_effect(
        &self,
        floor: LogicalTime,
        runnable_parked: &BTreeSet<DetTid>,
        window: Option<(DetTid, Option<DetTid>)>,
    ) -> Result<Option<DetTid>, String> {
        let mut proposals = BTreeMap::new();
        let mut bounds = BTreeMap::new();
        for (&tid, owner) in &self.owners {
            if owner.waits_for_creation(tid, window) {
                continue;
            }
            if matches!(owner.stage, Stage::Parked) {
                if runnable_parked.contains(&tid) {
                    let key = (floor, tid, owner.next_effect);
                    proposals.insert(key, tid);
                    bounds.insert(tid, key);
                }
                continue;
            }
            let projected = owner.project(owner.visible_counter, self.checkpoint_charge)?;
            let local = clock(&projected)?;
            let key = (local.max(floor), tid, owner.next_effect);
            // An ordinary effect joins the committed floor, but a compute
            // peer's future checkpoint or owned-file write does not. Keep
            // that continuous prefix below the publication cut until it has
            // actually advanced. Clamping this bound to the floor permits an
            // effect to flush INFO ahead of a later, lower-key peer record.
            let bound = if self.owned_files && !owner.exposed_effect() {
                (local, tid, owner.next_effect)
            } else {
                key
            };
            bounds.insert(tid, bound);
            if owner.exposed_effect() {
                proposals.insert(key, tid);
            }
        }
        let Some((&key, &tid)) = proposals.first_key_value() else {
            return Ok(None);
        };
        Ok(bounds
            .iter()
            .all(|(other, bound)| *other == tid || key < *bound)
            .then_some(tid))
    }

    #[cfg(test)]
    pub(super) fn step(
        &mut self,
        floor: LogicalTime,
        runnable_parked: &BTreeSet<DetTid>,
    ) -> Result<Step, String> {
        self.step_with_creation_window(floor, runnable_parked, None)
    }

    pub(super) fn step_with_creation_window(
        &mut self,
        floor: LogicalTime,
        runnable_parked: &BTreeSet<DetTid>,
        window: Option<(DetTid, Option<DetTid>)>,
    ) -> Result<Step, String> {
        if let Some(owner) = self.effect_owner {
            return Ok(Step::Effect(owner));
        }
        loop {
            if self.round.is_none()
                && let Some(tid) = self.select_effect(floor, runnable_parked, window)?
            {
                self.grant_effect(tid, floor)?;
                return Ok(Step::Effect(tid));
            }
            if self.round.is_none() && !self.freeze_round(window)? {
                return Ok(Step::Empty);
            }
            if !self.round_complete() {
                return Ok(Step::Waiting);
            }
            self.settle_round()?;
        }
    }

    fn grant_effect(&mut self, tid: DetTid, floor: LogicalTime) -> Result<(), String> {
        if self.is_parked(tid) {
            if self.owned_files {
                let owner = self.owners.get_mut(&tid).expect("parked owner exists");
                let key = (floor.as_nanos(), tid.as_raw(), owner.next_info);
                owner.next_info = owner
                    .next_info
                    .checked_add(1)
                    .ok_or("parallel-info-sequence-exhausted")?;
                self.journal.flush_before(key)?;
            }
            return self.resume_parked(tid);
        }
        let owner = self
            .owners
            .get_mut(&tid)
            .ok_or("logical-effect-unknown-owner")?;
        let settlement = owner.settle(self.checkpoint_charge)?;
        if self.owned_files {
            let key = (
                clock(&settlement.time)?.max(floor).as_nanos(),
                tid.as_raw(),
                owner.next_info,
            );
            owner.next_info = owner
                .next_info
                .checked_add(1)
                .ok_or("parallel-info-sequence-exhausted")?;
            // Every native/compute owner is stopped, and select_effect checked
            // all future effect bounds. Completed independent operations above
            // this cut remain retained for a later deterministic publication.
            self.journal.flush_before(key)?;
        }
        let sequence = owner.next_effect;
        owner.next_effect = sequence
            .checked_add(1)
            .ok_or("logical-effect-sequence-exhausted")?;
        let stage = std::mem::replace(&mut owner.stage, Stage::Effect);
        let Stage::Arrived(reply) = stage else {
            return Err("logical-effect-owner-not-arrived".into());
        };
        self.effect_owner = Some(tid);
        reply.put(Ok(LogicalEffectGrant {
            region: owner.region,
            sequence,
            join_floor: floor,
            settlement,
        }));
        Ok(())
    }

    pub(super) fn retains_suspended_parent(&self, parent: DetTid, mm: MmId) -> bool {
        self.width == 1
            && self.owners.get(&parent).is_some_and(|owner| {
                owner.process == parent && owner.mm == mm && matches!(owner.stage, Stage::Parked)
            })
    }

    fn permits_suspended_mm(
        &self,
        suspended: Option<&super::SuspendedVforkWitness>,
        tid: DetTid,
        other: DetTid,
        mm: MmId,
    ) -> bool {
        suspended.is_some_and(|witness| {
            self.retains_suspended_parent(witness.parent, witness.mm)
                && mm == witness.mm
                && ((tid == witness.parent && other == witness.child)
                    || (tid == witness.child && other == witness.parent))
        })
    }

    pub(super) fn private_inventory(
        &self,
        suspended: Option<&super::SuspendedVforkWitness>,
    ) -> Result<(), String> {
        if let Some(witness) = suspended {
            if !self.retains_suspended_parent(witness.parent, witness.mm)
                || witness.parent == witness.child
            {
                return Err("parallel-process-parent-not-suspended".into());
            }
        }
        let mut processes = BTreeSet::new();
        let mut mms = Vec::new();
        for (&tid, owner) in &self.owners {
            let duplicate = mms
                .iter()
                .find_map(|&(mm, other)| (mm == owner.mm).then_some(other));
            mms.push((owner.mm, tid));
            let admitted_shared = duplicate
                .is_some_and(|other| self.permits_suspended_mm(suspended, tid, other, owner.mm));
            if !processes.insert(owner.process)
                || (duplicate.is_some() && !admitted_shared)
                || !owner.memory_map.complete
                || owner.memory_map.validate().is_err()
            {
                return Err("logical-frontier-private-inventory-unproven".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;

    fn tid(value: i32) -> DetTid {
        DetTid::from_raw(value)
    }

    fn controller(width: u16) -> LogicalProgress {
        LogicalProgress::new(&Config {
            experimental_parallel_processes: width,
            max_timeslice: NonZeroU64::new(100),
            scheduler_turn_cost: NonZeroU64::new(7),
            ..Config::default()
        })
    }

    fn input(thread: DetTid, time: DetTime, accounted: u64, actual: u64) -> LogicalReady {
        LogicalReady {
            process: thread,
            mm: MmId::initial(thread),
            memory_map: Some(
                MemoryMap::from_maps(b"00001000-00002000 rw-p 00000000 00:00 0 \n").unwrap(),
            ),
            time,
            accounted_counter: accounted,
            actual_counter: actual,
        }
    }

    #[test]
    fn effect_publication_cannot_overtake_a_peers_next_continuous_checkpoint() {
        crate::parallel_info::install_capture_for_tests();
        for width in [1, 2] {
            for skid in [0, 7, 70] {
                for reverse in [false, true] {
                    let mut runtime = controller(width);
                    runtime.owned_files = true;
                    let finite = tid(3);
                    let computing = tid(5);
                    let floor = LogicalTime::from_nanos(1000);
                    let mut replies = BTreeMap::new();
                    for thread in [finite, computing] {
                        replies.insert(
                            thread,
                            runtime
                                .ready(thread, input(thread, DetTime::zero(), 0, 0), true)
                                .unwrap(),
                        );
                    }
                    let mut effect: Option<EffectReply> = None;
                    let mut finished = false;
                    for _ in 0..64 {
                        match runtime.step(floor, &BTreeSet::new()).unwrap() {
                            Step::Effect(owner) => {
                                assert_eq!(owner, finite);
                                let peer = &runtime.owners[&computing];
                                let sequence = peer.phase.settled + 1;
                                let counter = peer
                                    .backend_counter(peer.phase.boundary(sequence).unwrap())
                                    .unwrap();
                                let next = peer
                                    .project_with_count(
                                        counter,
                                        sequence - 1,
                                        runtime.checkpoint_charge,
                                    )
                                    .unwrap();
                                assert!(
                                    clock(&next).unwrap() >= floor,
                                    "an effect must wait for the peer's continuous log frontier: width={width} skid={skid} reverse={reverse} next={:?} floor={floor:?}",
                                    clock(&next).unwrap()
                                );
                                let grant: LogicalEffectGrant =
                                    effect.take().unwrap().try_read().unwrap().unwrap();
                                assert_eq!(grant.join_floor, floor);
                                assert_eq!(
                                    grant.settlement.time.rcbs(),
                                    1,
                                    "publication backpressure must not change the selected owner's computation"
                                );
                                finished = true;
                                break;
                            }
                            Step::Empty => panic!("a runnable compute peer must make progress"),
                            Step::Waiting => {}
                        }
                        let mut available: Vec<_> = replies
                            .iter()
                            .filter_map(|(&thread, reply)| {
                                reply.try_read().map(|grant| (thread, grant.unwrap()))
                            })
                            .collect();
                        if reverse {
                            available.reverse();
                        }
                        let (thread, grant) = available
                            .into_iter()
                            .next()
                            .expect("waiting must resume an owner");
                        replies.remove(&thread);
                        if thread == finite {
                            effect = Some(
                                runtime
                                    .arrived(thread, MmId::initial(thread), grant.region, 1)
                                    .unwrap(),
                            );
                        } else {
                            let actual = runtime.owners[&thread].actual_counter
                                + grant.poll_after_rcbs
                                + skid;
                            replies.insert(
                                thread,
                                runtime
                                    .progress(thread, MmId::initial(thread), grant.region, actual)
                                    .unwrap(),
                            );
                        }
                    }
                    assert!(
                        finished,
                        "the journal frontier cannot starve the finite effect"
                    );
                }
            }
        }
    }

    #[test]
    fn queued_creation_waits_for_complete_rejoin_without_losing_its_clock() {
        for width in [1, 2] {
            for number in [56, 57, 58, 435] {
                let mut runtime = controller(width);
                let peer = tid(3);
                let child = tid(5);
                let window = Some((tid(9), Some(child)));
                let p = runtime
                    .ready(peer, input(peer, DetTime::zero(), 0, 0), true)
                    .unwrap();
                let c = runtime
                    .ready(child, input(child, DetTime::zero(), 0, 0), true)
                    .unwrap();
                assert_eq!(
                    runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
                    Step::Waiting
                );
                let pg = p.try_read().unwrap().unwrap();
                let pr = runtime
                    .arrived_at_syscall(peer, MmId::initial(peer), pg.region, 1, Some(number))
                    .unwrap();
                let cg = c.try_read().unwrap().unwrap();
                let cr = runtime
                    .arrived_at_syscall(child, MmId::initial(child), cg.region, 20, Some(59))
                    .unwrap();
                assert_eq!(
                    runtime
                        .step_with_creation_window(LogicalTime::ZERO, &BTreeSet::new(), window)
                        .unwrap(),
                    Step::Effect(child),
                    "the queued peer creation must not take the active child's turn"
                );
                assert!(
                    pr.try_read().is_none(),
                    "a queued creation must retain its original stopped callback"
                );
                assert!(cr.try_read().is_some());
                runtime.retire_or_park(child, true).unwrap();
                let floor = LogicalTime::from_nanos(1000);
                assert_eq!(
                    runtime
                        .step_with_creation_window(floor, &BTreeSet::new(), window)
                        .unwrap(),
                    Step::Empty,
                    "child retirement alone must not release a peer before the parent rejoins"
                );
                assert!(
                    pr.try_read().is_none(),
                    "only complete rejoin opens the creation queue"
                );
                assert_eq!(
                    runtime
                        .step_with_creation_window(floor, &BTreeSet::new(), None)
                        .unwrap(),
                    Step::Effect(peer)
                );
                let grant = pr.try_read().unwrap().unwrap();
                assert_eq!(
                    grant.join_floor, floor,
                    "queued creation must join the completed dependency"
                );
                assert_eq!(
                    grant.settlement.time.rcbs(),
                    1,
                    "waiting must not invent computation"
                );
                assert_eq!(grant.settlement.accounted_counter, 1);
            }
        }
    }

    #[test]
    fn creation_hold_excludes_neither_ordinary_effects_nor_its_own_child() {
        for (number, active_child) in [(None, false), (Some(0), false), (Some(58), true)] {
            let mut runtime = controller(1);
            let task = tid(3);
            let ready = runtime
                .ready(task, input(task, DetTime::zero(), 0, 0), true)
                .unwrap();
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap();
            let grant = ready.try_read().unwrap().unwrap();
            let effect = runtime
                .arrived_at_syscall(task, MmId::initial(task), grant.region, 1, number)
                .unwrap();
            let window = Some((tid(9), Some(if active_child { task } else { tid(5) })));
            assert_eq!(
                runtime
                    .step_with_creation_window(LogicalTime::ZERO, &BTreeSet::new(), window)
                    .unwrap(),
                Step::Effect(task)
            );
            assert!(
                effect.try_read().is_some(),
                "ordinary effects proceed; nested creation reaches the unchanged admission refusal"
            );
        }
    }

    #[test]
    fn creation_hold_preserves_every_unexposed_compute_prefix() {
        let mut runtime = controller(1);
        let task = tid(3);
        let ready = runtime
            .ready(task, input(task, DetTime::zero(), 0, 0), true)
            .unwrap();
        runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap();
        let grant = ready.try_read().unwrap().unwrap();
        let effect = runtime
            .arrived_at_syscall(task, MmId::initial(task), grant.region, 100, Some(58))
            .unwrap();
        assert_eq!(
            runtime
                .step_with_creation_window(
                    LogicalTime::ZERO,
                    &BTreeSet::new(),
                    Some((tid(9), Some(tid(5))))
                )
                .unwrap(),
            Step::Empty
        );
        let owner = &runtime.owners[&task];
        assert_eq!(
            owner.visible_counter, 100,
            "a blocked creation cannot discard unexposed computation"
        );
        assert_eq!(owner.actual_counter, 100);
        assert!(
            owner.phase.settled > 1,
            "all crossed continuous checkpoints remain accounted"
        );
        assert!(effect.try_read().is_none());
    }

    /// Drive the real controller interfaces, including held RPC replies. The
    /// lower-ID owner never reaches a syscall; its finite peer must perform
    /// two effects, re-entering compute between them. Skid changes only when
    /// a backend reports progress, not either owner's instruction stream.
    type EffectObservation = (LogicalEffectGrant, u64, Vec<(DetTid, u64, LogicalTime)>);

    fn finite_peer(width: u16, skid: u64, reverse_reports: bool) -> Vec<EffectObservation> {
        let mut runtime = controller(width);
        let forever = tid(3);
        let finite = tid(5);
        let mut replies = BTreeMap::new();
        for thread in [forever, finite] {
            replies.insert(
                thread,
                runtime
                    .ready(thread, input(thread, DetTime::zero(), 0, 0), true)
                    .unwrap(),
            );
        }
        let mut effects: BTreeMap<DetTid, EffectReply> = BTreeMap::new();
        let endpoints = [17, 44];
        let mut result = Vec::new();
        let mut floor = LogicalTime::ZERO;
        for _ in 0..200 {
            match runtime.step(floor, &BTreeSet::new()).unwrap() {
                Step::Effect(owner) => {
                    assert_eq!(
                        owner, finite,
                        "the infinite loop cannot manufacture an effect"
                    );
                    assert!(
                        !runtime.computing(),
                        "an effect requires every physical owner stopped"
                    );
                    let grant = effects.remove(&owner).unwrap().try_read().unwrap().unwrap();
                    assert_eq!(grant.settlement.time.rcbs(), endpoints[result.len()]);
                    let prefixes = runtime
                        .owners
                        .iter()
                        .map(|(&thread, state)| (thread, state.phase.settled, state.phase.last_end))
                        .collect();
                    result.push((grant.clone(), runtime.round_sequence, prefixes));
                    if result.len() == endpoints.len() {
                        return result;
                    }
                    let mut local = grant.settlement.time;
                    local.advance_to(clock(&local).unwrap().max(grant.join_floor));
                    local.add_syscall_with_cost(13);
                    floor = clock(&local).unwrap() + LogicalTime::from_nanos(11);
                    let counter = grant.settlement.accounted_counter;
                    replies.insert(
                        owner,
                        runtime
                            .ready(owner, input(owner, local, counter, counter), false)
                            .unwrap(),
                    );
                    continue;
                }
                Step::Empty => panic!("finite owner starved beside an open infinite region"),
                Step::Waiting => {}
            }
            let mut available: Vec<_> = replies
                .iter()
                .filter_map(|(&thread, reply)| {
                    reply.try_read().map(|grant| (thread, grant.unwrap()))
                })
                .collect();
            if reverse_reports {
                available.reverse();
            }
            let (thread, grant) = available
                .into_iter()
                .next()
                .expect("a waiting round must have a resumed owner");
            replies.remove(&thread);
            let current = runtime.owners[&thread].actual_counter;
            let poll = current + grant.poll_after_rcbs + skid;
            if thread == finite && endpoints[result.len()] <= poll {
                effects.insert(
                    thread,
                    runtime
                        .arrived(
                            thread,
                            MmId::initial(thread),
                            grant.region,
                            endpoints[result.len()],
                        )
                        .unwrap(),
                );
            } else {
                replies.insert(
                    thread,
                    runtime
                        .progress(thread, MmId::initial(thread), grant.region, poll)
                        .unwrap(),
                );
            }
        }
        panic!("the finite peer did not receive its second effect");
    }

    #[test]
    fn late_reports_and_width_do_not_change_prefixes_or_starve_a_finite_peer() {
        let reference = finite_peer(1, 0, false);
        assert_eq!(reference.len(), 2);
        assert!(
            reference[1].0.settlement.time.as_nanos() > reference[0].0.settlement.time.as_nanos()
        );
        for width in [1, 2] {
            for skid in [0, 3, 37, 99] {
                for reverse in [false, true] {
                    assert_eq!(
                        finite_peer(width, skid, reverse),
                        reference,
                        "width={width}, physical skid={skid}, reverse={reverse}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_accounted_effect_tail_settles_crossed_checkpoints_without_readding_branches() {
        let mut runtime = controller(1);
        let thread = tid(3);
        let ready = runtime
            .ready(thread, input(thread, DetTime::zero(), 0, 0), true)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        let grant = ready.try_read().unwrap().unwrap();
        let arrived = runtime
            .arrived(thread, MmId::initial(thread), grant.region, 8)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(thread)
        );
        let effect = arrived.try_read().unwrap().unwrap();
        let mut local = effect.settlement.time;
        local.add_syscall_with_cost(23);
        local.add_rcbs(17);
        let ready = runtime
            .ready(thread, input(thread, local.clone(), 25, 25), false)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        let next = ready.try_read().unwrap().unwrap();
        let settlement = next.settlement.unwrap();
        assert_eq!(settlement.accounted_counter, 25);
        assert_eq!(settlement.time.rcbs(), 25);
        assert_eq!(settlement.checkpoint_count, 2);
        assert_eq!(settlement.checkpoint_charge_ns, 14);
        advance(&mut local, 14).unwrap();
        assert!(settlement.time.same_history(&local));
        assert_eq!(next.poll_after_rcbs, 5);

        let arrived = runtime
            .arrived(thread, MmId::initial(thread), next.region, 26)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(thread)
        );
        let effect = arrived.try_read().unwrap().unwrap();
        local.add_rcbs(1);
        assert!(effect.settlement.time.same_history(&local));
        assert_eq!(
            effect.settlement.checkpoint_count, 0,
            "settlement deltas must not be replayed"
        );
        assert_eq!(effect.settlement.checkpoint_charge_ns, 0);
    }

    #[test]
    fn fractional_history_and_non_checkpoint_branches_survive_settlement() {
        let mut runtime = controller(1);
        let thread = tid(3);
        let mut original = DetTime::zero().with_multiplier(0.37);
        original
            .add_rcbs_with_multiplier(3, detcore_model::time::RcbTimeMultiplier::from_f64(0.41));
        original.add_syscall_with_cost(19);
        original.add_cpuid();
        let reply = runtime
            .ready(thread, input(thread, original.clone(), 301, 301), true)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        let grant = reply.try_read().unwrap().unwrap();
        let first_target = grant.poll_after_rcbs;
        let arrived = runtime
            .arrived(
                thread,
                MmId::initial(thread),
                grant.region,
                301 + first_target + 5,
            )
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(thread)
        );
        let settled = arrived.try_read().unwrap().unwrap().settlement;
        original.add_rcbs(first_target + 5);
        advance(&mut original, settled.checkpoint_charge_ns).unwrap();
        assert!(settled.time.same_history(&original));
        assert_eq!(settled.time.rcbs(), 3 + first_target + 5);
        assert_eq!(settled.checkpoint_count, 1);
    }

    #[test]
    fn compute_only_round_clamp_is_inert_after_effect_tails_and_skid() {
        let mut runtime = controller(1);
        assert!(!runtime.owned_files);
        let thread = tid(3);
        let ready = runtime
            .ready(thread, input(thread, DetTime::zero(), 0, 0), true)
            .unwrap();
        runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap();
        let first = ready.try_read().unwrap().unwrap();
        let arrived = runtime
            .arrived(thread, MmId::initial(thread), first.region, 8)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(thread)
        );

        // A real ordinary effect tail crosses two checkpoints before Ready.
        // Ready must settle them before freezing another round, rather than
        // relying on settle_round's local-effect clamp to conceal an old cut.
        let mut expected = arrived.try_read().unwrap().unwrap().settlement.time;
        expected.add_syscall_with_cost(23);
        expected.add_rcbs(17);
        let ready = runtime
            .ready(thread, input(thread, expected.clone(), 25, 25), false)
            .unwrap();
        assert_eq!(runtime.owners[&thread].phase.settled, 2);
        assert_eq!(runtime.owners[&thread].visible_counter, 25);
        assert!(runtime.freeze_round(None).unwrap());
        let grant = ready.try_read().unwrap().unwrap();
        assert_eq!(grant.poll_after_rcbs, 5);
        let settled = grant.settlement.unwrap();
        advance(&mut expected, 14).unwrap();
        assert!(settled.time.same_history(&expected));
        assert_eq!(settled.checkpoint_count, 2);
        assert_eq!(settled.checkpoint_charge_ns, 14);

        // Physical delivery is late. Only the frozen prefix becomes visible;
        // neither the actual stop nor a stale pre-effect target may replace it.
        let progress = runtime
            .progress(thread, MmId::initial(thread), grant.region, 35)
            .unwrap();
        assert!(runtime.round_complete());
        let target = runtime.round.as_ref().unwrap().targets[&thread];
        let owner = &runtime.owners[&thread];
        assert_eq!(
            (target, owner.actual_counter, owner.visible_counter),
            (30, 35, 25)
        );
        assert!(target.min(owner.actual_counter) >= owner.visible_counter);
        runtime.settle_round().unwrap();
        expected.add_rcbs(5);
        advance(&mut expected, 7).unwrap();
        let owner = &runtime.owners[&thread];
        assert_eq!(owner.visible_counter, 30);
        assert_eq!(owner.actual_counter, 35);
        assert_eq!(owner.phase.settled, 3);
        assert!(owner.project(30, 7).unwrap().same_history(&expected));

        // The next syscall arrives before its target. This takes the other
        // min branch, without any local write or synthetic owner-state edit.
        assert!(runtime.freeze_round(None).unwrap());
        let grant = progress.try_read().unwrap().unwrap();
        assert_eq!(grant.poll_after_rcbs, 5);
        let arrived = runtime
            .arrived(thread, MmId::initial(thread), grant.region, 37)
            .unwrap();
        assert!(runtime.round_complete());
        let target = runtime.round.as_ref().unwrap().targets[&thread];
        let owner = &runtime.owners[&thread];
        assert_eq!(
            (target, owner.actual_counter, owner.visible_counter),
            (40, 37, 30)
        );
        assert!(target.min(owner.actual_counter) >= owner.visible_counter);
        runtime.settle_round().unwrap();
        expected.add_rcbs(7);
        let owner = runtime.owners.get_mut(&thread).unwrap();
        assert_eq!(owner.visible_counter, 37);
        assert_eq!(owner.phase.settled, 3);
        assert!(owner.project(37, 7).unwrap().same_history(&expected));
        assert_eq!(
            owner
                .settle_checkpoints(thread, 36, 7, 0, None)
                .unwrap_err(),
            "logical-frontier-visible-prefix-regressed"
        );
        assert_eq!(owner.visible_counter, 37);
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(thread)
        );
        let final_settlement = arrived.try_read().unwrap().unwrap().settlement;
        assert!(final_settlement.time.same_history(&expected));
        assert_eq!(final_settlement.accounted_counter, 37);
        assert_eq!(final_settlement.checkpoint_count, 1);
        assert_eq!(final_settlement.checkpoint_charge_ns, 7);
    }

    #[test]
    fn shared_or_missing_mapping_evidence_and_stale_reports_refuse() {
        let mut runtime = controller(2);
        let thread = tid(3);
        let mut ready = input(thread, DetTime::zero(), 0, 0);
        ready.memory_map.as_mut().unwrap().mappings[0].shared = true;
        assert_eq!(
            runtime.ready(thread, ready, true).unwrap_err(),
            "logical-frontier-private-mappings-unproven"
        );
        let mut ready = input(thread, DetTime::zero(), 0, 0);
        ready.memory_map.as_mut().unwrap().complete = false;
        assert_eq!(
            runtime.ready(thread, ready, true).unwrap_err(),
            "logical-frontier-private-mappings-unproven"
        );
        let reply = runtime
            .ready(thread, input(thread, DetTime::zero(), 0, 0), true)
            .unwrap();
        runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap();
        let grant = reply.try_read().unwrap().unwrap();
        assert_eq!(
            runtime
                .progress(thread, MmId::initial(thread), grant.region + 1, 12)
                .unwrap_err(),
            "logical-progress-stale-or-regressed"
        );
        assert!(runtime.computing());
        assert_eq!(runtime.owners[&thread].actual_counter, 0);
    }
    fn owned_controller(width: u16) -> LogicalProgress {
        crate::parallel_info::install_capture_for_tests();
        LogicalProgress::new(&Config {
            experimental_parallel_processes: width,
            experimental_parallel_policy:
                detcore_model::config::ExperimentalParallelPolicy::LogicalOwnedFiles,
            max_timeslice: NonZeroU64::new(100),
            scheduler_turn_cost: NonZeroU64::new(7),
            ..Config::default()
        })
    }

    #[test]
    fn local_native_custody_prevents_shared_effect_until_the_actual_ready() {
        let mut runtime = owned_controller(2);
        let a = tid(3);
        let b = tid(5);
        let ra = runtime
            .ready(a, input(a, DetTime::zero(), 0, 0), true)
            .unwrap();
        let rb = runtime
            .ready(b, input(b, DetTime::zero(), 0, 0), true)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        let ga = ra.try_read().unwrap().unwrap();
        let gb = rb.try_read().unwrap().unwrap();
        let local = runtime
            .local_arrived(a, MmId::initial(a), ga.region, 1, 4)
            .unwrap();
        let shared = runtime.arrived(b, MmId::initial(b), gb.region, 5).unwrap();
        assert!(
            runtime.computing(),
            "a native attempt retains physical custody"
        );
        assert!(
            !runtime.holds_stop(a),
            "a native operation is not a retained compute stop"
        );
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        assert!(
            shared.try_read().is_none(),
            "no shared effect may overlap the native write"
        );
        let mut time = local.settlement.time.clone();
        time.add_syscall_with_cost(13);
        time.add_rcbs(3);
        let bad = LogicalLocalReady {
            region: ga.region,
            boundary: 2,
            sequence: local.sequence,
            time: time.clone(),
            accounted: 7,
            actual: 7,
            records: vec![],
        };
        assert_eq!(
            runtime.local_ready(a, MmId::initial(a), bad).unwrap_err(),
            "logical-owned-file-wrong-local-completion"
        );
        assert!(runtime.computing());
        let ready = runtime
            .local_ready(
                a,
                MmId::initial(a),
                LogicalLocalReady {
                    region: ga.region,
                    boundary: 1,
                    sequence: local.sequence,
                    time,
                    accounted: 7,
                    actual: 7,
                    records: vec![],
                },
            )
            .unwrap();
        let resumed = ready.try_read().unwrap().unwrap();
        assert_eq!(
            resumed.region, ga.region,
            "local continuation cannot allocate a host-order region identity"
        );
        assert_eq!(resumed.poll_after_rcbs, 3);
        runtime
            .progress(a, MmId::initial(a), ga.region, 12)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Effect(b)
        );
        assert!(shared.try_read().unwrap().is_ok());
    }

    #[test]
    fn a_local_entry_beyond_the_old_round_promotes_only_its_own_exact_history() {
        let mut runtime = owned_controller(2);
        let a = tid(3);
        let b = tid(5);
        let ra = runtime
            .ready(a, input(a, DetTime::zero(), 0, 0), true)
            .unwrap();
        let rb = runtime
            .ready(b, input(b, DetTime::zero(), 0, 0), true)
            .unwrap();
        runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap();
        let ga = ra.try_read().unwrap().unwrap();
        let gb = rb.try_read().unwrap().unwrap();
        let local = runtime
            .local_arrived(a, MmId::initial(a), ga.region, 8, 27)
            .unwrap();
        assert_eq!(local.settlement.time.rcbs(), 27);
        assert_eq!(local.settlement.checkpoint_count, 2);
        assert_eq!(local.settlement.checkpoint_charge_ns, 14);
        assert_eq!(local.settlement.time.as_nanos().as_nanos(), 284);
        assert_eq!(
            runtime.owners[&b].visible_counter, 0,
            "an unrelated local write cannot advance its peer"
        );
        let mut time = local.settlement.time;
        time.add_syscall_with_cost(13);
        let ready = runtime
            .local_ready(
                a,
                MmId::initial(a),
                LogicalLocalReady {
                    region: ga.region,
                    boundary: 8,
                    sequence: local.sequence,
                    time,
                    accounted: 27,
                    actual: 27,
                    records: vec![],
                },
            )
            .unwrap();
        assert!(
            ready.try_read().is_none(),
            "old round must catch up before another continuation"
        );
        runtime
            .progress(b, MmId::initial(b), gb.region, 29)
            .unwrap();
        assert_eq!(
            runtime.step(LogicalTime::ZERO, &BTreeSet::new()).unwrap(),
            Step::Waiting
        );
        assert!(runtime.owners[&a].visible_counter >= 27);
        assert_eq!(
            runtime.owners[&a].phase.settled, 2,
            "checkpoint charge is never repeated at the old cut"
        );
    }
}
