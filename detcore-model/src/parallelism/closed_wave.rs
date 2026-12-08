/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A closed wave's compute and effect leases, independent of its executor.
//!
//! Production construction consumes the opaque admission permit owned by
//! [`super::run_protocol::RunProtocol`], which retains the wave and excludes
//! its serial effects. This module enforces the resulting wave protocol; it
//! does not discover sharing, stop a guest, intercept instructions, or certify
//! a backend. Distinct domain numbers alone are not evidence of independence.
//!
//! Physical width limits only how many of the frozen members can run at once.
//! Endpoints retain their exact new-work samples until every member is stopped.
//! Only then can the caller publish the whole sum and grant effects, one at a
//! time in the original member order. No method reads host time or CPU count.
//! Legacy scheduling does not use this state machine.

use std::fmt;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;

use crate::futex::MmId;
use crate::pid::DetTid;
use crate::time::DetTime;
use crate::time::LogicalTime;
use crate::time::RcbAccounting;
use crate::time::RcbAdvance;
use crate::time::RcbProgressError;

/// A run-owned, monotonically allocated logical wave identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaveId(pub u64);

/// A sharing component established by admission, not a process number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DomainId(pub u64);

/// Exact task lifetime and address space. A reused TID needs a new generation;
/// an exec needs the replacement `MmId`, even when the TID stays the same.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskIncarnation {
    pub tid: DetTid,
    pub generation: u64,
    pub mm: MmId,
}

/// A compute segment within one exact task lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentId {
    pub task: TaskIncarnation,
    pub sequence: u64,
}

/// A member and its precise branch budget, fixed before any member resumes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Member {
    pub segment: SegmentId,
    pub domain: DomainId,
    pub rcb_budget: NonZeroU64,
}

/// New compute work derived from the frozen clock's cumulative projections.
/// No caller can supply nanoseconds independently of branch progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComputeProgress {
    rcbs: u64,
    nanos: u64,
}

impl ComputeProgress {
    pub fn rcbs(self) -> u64 {
        self.rcbs
    }
    pub fn nanos(self) -> u64 {
        self.nanos
    }
}

/// A backend counter sample at a pre-effect stop. This is the backend's
/// absolute counter, not DetTime's cumulative (possibly inherited) RCB count.
/// The future adapter must authenticate that the sample is precise and belongs
/// to the lease. This model binds the supplied number to the retained origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EndpointObservation {
    pub kind: EndpointKind,
    pub backend_counter: u64,
}

/// Immutable model input captured under the census epoch. Its caller-supplied
/// provenance remains an admission obligation, not a physical stop receipt.
#[derive(Clone, Debug)]
pub(super) struct FrozenClock {
    pub clock: DetTime,
    pub accounting: RcbAccounting,
    pub backend_counter_origin: u64,
}

impl PartialEq for FrozenClock {
    fn eq(&self, other: &Self) -> bool {
        self.clock.same_history(&other.clock)
            && self.accounting == other.accounting
            && self.backend_counter_origin == other.backend_counter_origin
    }
}
impl Eq for FrozenClock {}

/// Why a member stopped before it could perform another observable effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointKind {
    Syscall,
    Instruction,
    Signal,
    Quantum,
    /// Stopped before terminal cleanup; cleanup is an ordered effect, not
    /// permission to resume an exit while other members still compute.
    Terminal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Endpoint {
    pub kind: EndpointKind,
    pub progress: ComputeProgress,
}

/// Permission for exactly one frozen member to compute to its next endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComputeLease {
    authority: Authority,
    wave: WaveId,
    ordinal: usize,
    member: Member,
}

impl ComputeLease {
    pub fn wave(&self) -> WaveId {
        self.wave
    }

    pub fn member(&self) -> Member {
        self.member
    }
}

/// Exclusive permission for one staged endpoint's effect. The caller must
/// return it after the effect's completion, not merely after its injection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectLease {
    compute: ComputeLease,
    endpoint: EndpointKind,
}

impl EffectLease {
    pub fn segment(&self) -> SegmentId {
        self.compute.member.segment
    }

    pub fn endpoint(&self) -> EndpointKind {
        self.endpoint
    }
}

/// Outstanding work which must finish before another effect or compute phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObligationKind {
    NativeOperation,
    ChildRegistration,
    TerminalCleanup,
    BackgroundReadmission,
    /// Cleanup of a staged effect's owner, cancelled by the active effect.
    CancelledEffect(Cancellation),
}

/// The owner and operation identity are retained; a count cannot distinguish
/// the expected completion from a duplicate or a stale completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExternalObligation {
    pub owner: SegmentId,
    pub sequence: u64,
    pub kind: ObligationKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cancellation {
    FatalSignal,
    ExecSibling,
    RetiredIncarnation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Compute,
    Effects,
    Complete,
}

/// The one publication returned by a complete compute barrier. Contributions
/// are in frozen member order, including work of a subsequently cancelled task.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComputeCommit {
    pub wave: WaveId,
    pub time: LogicalTime,
    pub contributions: Vec<(SegmentId, ComputeProgress)>,
    /// Exact after-clocks corresponding to the charges. The physical adapter
    /// must publish these and global/CPU component baselines once, atomically;
    /// returning this model transaction does not perform that publication.
    pub clocks: Vec<(SegmentId, RcbAdvance)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    EmptyWave,
    DuplicateTask(DetTid),
    SharedDomain(DomainId),
    SharedAddressSpace(MmId),
    OutstandingObligations(Vec<ExternalObligation>),
    WrongPhase {
        expected: Phase,
        actual: Phase,
    },
    WrongWave {
        expected: WaveId,
        actual: WaveId,
    },
    ForeignLease,
    UnknownMember(SegmentId),
    StaleLease(SegmentId),
    SegmentNotRunning(SegmentId),
    DuplicateEndpoint(SegmentId),
    BudgetExceeded {
        segment: SegmentId,
        rcbs: u64,
        budget: u64,
    },
    InexactQuantum {
        segment: SegmentId,
        rcbs: u64,
        budget: u64,
    },
    TerminalCleanupNotPending(SegmentId),
    TerminalCleanupPending(SegmentId),
    TerminalCannotBeCancelled(SegmentId),
    IncompleteBarrier(Vec<SegmentId>),
    ClockOverflow,
    MissingClock(SegmentId),
    DuplicateClock(SegmentId),
    CounterRegression {
        segment: SegmentId,
        origin: u64,
        observed: u64,
    },
    ClockProgress {
        segment: SegmentId,
        error: RcbProgressError,
    },
    EffectAlreadyRunning(SegmentId),
    NoEffectReady,
    WrongEffectOwner {
        expected: DetTid,
        actual: DetTid,
    },
    StaleIncarnation {
        expected: TaskIncarnation,
        actual: TaskIncarnation,
    },
    WrongEffectLease,
    EffectAlreadyResolved(SegmentId),
    DuplicateObligation(ExternalObligation),
    UnknownObligation(ExternalObligation),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "closed-wave protocol refusal: {self:?}")
    }
}

impl std::error::Error for Refusal {}

/// Host-only authority belonging to one interpreter instance. Its address is
/// never a schedule input, recording field, or diagnostic. A lease retains the
/// allocation, so a later wave cannot alias it through allocator address reuse.
#[derive(Clone)]
struct Authority(Arc<()>);

impl PartialEq for Authority {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Authority {}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Authority")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Waiting,
    Computing,
    Arrived(Endpoint),
    Cancelled(Endpoint, Cancellation),
    Committed(Endpoint),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    member: Member,
    state: State,
    clock: FrozenClock,
    staged: Option<RcbAdvance>,
}

/// One frozen wave. This value owns all its leases; it is not `Clone` because
/// copying an active interpreter would duplicate permission to execute effects.
#[derive(Debug, Eq, PartialEq)]
pub struct ClosedWave {
    authority: Authority,
    id: WaveId,
    entries: Vec<Entry>,
    phase: Phase,
    committed_time: LogicalTime,
    effect: Option<EffectLease>,
    terminal_cleanup_complete: bool,
    obligations: Vec<ExternalObligation>,
    // Keep completed identities for this wave's lifetime. Otherwise a delayed
    // duplicate acknowledgement could retire a replacement with the same ID.
    retired_obligations: Vec<ExternalObligation>,
}

impl ClosedWave {
    /// Only the owning run protocol can consume an admitted membership.
    pub(super) fn from_admission(
        permit: super::run_protocol::AdmissionPermit,
        id: WaveId,
        committed_time: LogicalTime,
    ) -> Result<Self, Refusal> {
        let (members, clocks, outstanding) = permit.into_parts();
        Self::build(id, members, clocks, committed_time, &outstanding)
    }

    /// Explicit synthetic fixture for this module's protocol tests only.
    #[cfg(test)]
    fn new(
        id: WaveId,
        members: Vec<Member>,
        committed_time: LogicalTime,
        outstanding: &[ExternalObligation],
    ) -> Result<Self, Refusal> {
        let clocks = members
            .iter()
            .map(|member| {
                (
                    member.segment,
                    FrozenClock {
                        clock: DetTime::zero().with_multiplier(1.25),
                        accounting: RcbAccounting::Uniform,
                        backend_counter_origin: 0,
                    },
                )
            })
            .collect();
        Self::build(id, members, clocks, committed_time, outstanding)
    }

    /// `members` is already in scheduler order. Neither callback readiness nor
    /// physical width participates in this constructor's membership decision.
    /// Controller admission checked the owned external-work inventory before
    /// issuing the permit. Recheck it here without discarding that evidence.
    /// Completeness of the physical inventory remains an admission obligation.
    fn build(
        id: WaveId,
        members: Vec<Member>,
        clocks: Vec<(SegmentId, FrozenClock)>,
        committed_time: LogicalTime,
        outstanding: &[ExternalObligation],
    ) -> Result<Self, Refusal> {
        if !outstanding.is_empty() {
            return Err(Refusal::OutstandingObligations(outstanding.to_vec()));
        }
        if members.is_empty() {
            return Err(Refusal::EmptyWave);
        }
        for (index, member) in members.iter().enumerate() {
            for earlier in &members[..index] {
                if earlier.segment.task.tid == member.segment.task.tid {
                    return Err(Refusal::DuplicateTask(member.segment.task.tid));
                }
                if earlier.domain == member.domain {
                    return Err(Refusal::SharedDomain(member.domain));
                }
                // Catch a contradictory admission even if it assigned two
                // different domain IDs to threads with the same address space.
                if earlier.segment.task.mm == member.segment.task.mm {
                    return Err(Refusal::SharedAddressSpace(member.segment.task.mm));
                }
            }
        }
        let mut entries = Vec::with_capacity(members.len());
        for member in members {
            let mut matching = clocks
                .iter()
                .filter(|(segment, _)| *segment == member.segment);
            let (_, clock) = matching
                .next()
                .ok_or(Refusal::MissingClock(member.segment))?;
            if matching.next().is_some() {
                return Err(Refusal::DuplicateClock(member.segment));
            }
            clock
                .clock
                .checked_rcb_advance(0, clock.accounting)
                .map_err(|error| Refusal::ClockProgress {
                    segment: member.segment,
                    error,
                })?;
            entries.push(Entry {
                member,
                clock: clock.clone(),
                state: State::Waiting,
                staged: None,
            });
        }
        Ok(Self {
            authority: Authority(Arc::new(())),
            id,
            entries,
            phase: Phase::Compute,
            committed_time,
            effect: None,
            terminal_cleanup_complete: false,
            obligations: Vec::new(),
            retired_obligations: Vec::new(),
        })
    }

    pub fn id(&self) -> WaveId {
        self.id
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// This stays at the pre-wave value until `publish_compute`, even when an
    /// arbitrary proper subset of endpoints has already arrived.
    pub fn committed_time(&self) -> LogicalTime {
        self.committed_time
    }

    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.entries.iter().map(|entry| &entry.member)
    }

    /// Validated starting clocks for the owning run's cross-wave floor check.
    /// Construction checked their projections before creating these entries.
    pub(super) fn initial_clocks(&self) -> impl Iterator<Item = (SegmentId, LogicalTime)> + '_ {
        self.entries
            .iter()
            .map(|entry| (entry.member.segment, entry.clock.clock.as_nanos()))
    }

    fn require_phase(&self, expected: Phase) -> Result<(), Refusal> {
        if self.phase != expected {
            return Err(Refusal::WrongPhase {
                expected,
                actual: self.phase,
            });
        }
        Ok(())
    }

    fn lease(&self, ordinal: usize) -> ComputeLease {
        ComputeLease {
            authority: self.authority.clone(),
            wave: self.id,
            ordinal,
            member: self.entries[ordinal].member,
        }
    }

    fn validate_compute_lease(&self, lease: &ComputeLease) -> Result<usize, Refusal> {
        if lease.authority != self.authority {
            return Err(Refusal::ForeignLease);
        }
        if lease.wave != self.id {
            return Err(Refusal::WrongWave {
                expected: self.id,
                actual: lease.wave,
            });
        }
        let Some(entry) = self.entries.get(lease.ordinal) else {
            return Err(Refusal::UnknownMember(lease.member.segment));
        };
        if entry.member != lease.member {
            return Err(Refusal::StaleLease(lease.member.segment));
        }
        Ok(lease.ordinal)
    }

    /// Fill available physical slots with the next unstarted frozen members.
    /// An early finisher never receives another segment in the same wave.
    pub fn grant_compute(&mut self, width: NonZeroUsize) -> Result<Vec<ComputeLease>, Refusal> {
        self.require_phase(Phase::Compute)?;
        let running = self
            .entries
            .iter()
            .filter(|entry| entry.state == State::Computing)
            .count();
        let mut capacity = width.get().saturating_sub(running);
        let mut leases = Vec::new();
        for ordinal in 0..self.entries.len() {
            if capacity == 0 {
                break;
            }
            if self.entries[ordinal].state == State::Waiting {
                self.entries[ordinal].state = State::Computing;
                leases.push(self.lease(ordinal));
                capacity -= 1;
            }
        }
        Ok(leases)
    }

    /// Record an endpoint without publishing its clock or authorizing effects.
    /// A terminal endpoint must be stopped before physical cleanup starts. A
    /// backend unable to provide that stop cannot participate in the protocol.
    /// Its cleanup receives an exclusive effect lease after this whole barrier.
    pub fn arrive(
        &mut self,
        lease: &ComputeLease,
        observation: EndpointObservation,
    ) -> Result<(), Refusal> {
        self.require_phase(Phase::Compute)?;
        let ordinal = self.validate_compute_lease(lease)?;
        match self.entries[ordinal].state {
            State::Computing => {}
            State::Waiting => return Err(Refusal::SegmentNotRunning(lease.member.segment)),
            _ => return Err(Refusal::DuplicateEndpoint(lease.member.segment)),
        }
        let clock = &self.entries[ordinal].clock;
        let rcbs = observation
            .backend_counter
            .checked_sub(clock.backend_counter_origin)
            .ok_or(Refusal::CounterRegression {
                segment: lease.member.segment,
                origin: clock.backend_counter_origin,
                observed: observation.backend_counter,
            })?;
        let budget = lease.member.rcb_budget.get();
        if rcbs > budget {
            return Err(Refusal::BudgetExceeded {
                segment: lease.member.segment,
                rcbs,
                budget,
            });
        }
        if observation.kind == EndpointKind::Quantum && rcbs != budget {
            return Err(Refusal::InexactQuantum {
                segment: lease.member.segment,
                rcbs,
                budget,
            });
        }
        let staged = clock
            .clock
            .checked_rcb_advance(rcbs, clock.accounting)
            .map_err(|error| Refusal::ClockProgress {
                segment: lease.member.segment,
                error,
            })?;
        let endpoint = Endpoint {
            kind: observation.kind,
            progress: ComputeProgress {
                rcbs: staged.rcbs(),
                nanos: staged.nanos(),
            },
        };
        self.entries[ordinal].staged = Some(staged);
        self.entries[ordinal].state = State::Arrived(endpoint);
        Ok(())
    }

    /// Acknowledge physical terminal cleanup under its canonical effect lease.
    /// The lease is not released until `commit_effect`, after all other retained
    /// obligations (including child-exit publication) have also completed.
    pub fn complete_terminal(&mut self, lease: &EffectLease) -> Result<(), Refusal> {
        self.validate_effect(lease)?;
        if lease.endpoint != EndpointKind::Terminal || self.terminal_cleanup_complete {
            return Err(Refusal::TerminalCleanupNotPending(lease.segment()));
        }
        self.terminal_cleanup_complete = true;
        Ok(())
    }

    /// Atomically publish every member's exact new work. Overflow refuses
    /// without changing phase or exposing a partial sum. Returns only once.
    pub fn publish_compute(&mut self) -> Result<ComputeCommit, Refusal> {
        self.require_phase(Phase::Compute)?;
        let pending: Vec<_> = self
            .entries
            .iter()
            .filter_map(|entry| {
                (!matches!(entry.state, State::Arrived(_))).then_some(entry.member.segment)
            })
            .collect();
        if !pending.is_empty() {
            return Err(Refusal::IncompleteBarrier(pending));
        }
        let mut nanos = self.committed_time.as_nanos();
        let mut contributions = Vec::with_capacity(self.entries.len());
        let mut clocks = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let State::Arrived(endpoint) = entry.state else {
                unreachable!("all named members stopped");
            };
            nanos = nanos
                .checked_add(endpoint.progress.nanos)
                .ok_or(Refusal::ClockOverflow)?;
            contributions.push((entry.member.segment, endpoint.progress));
            clocks.push((
                entry.member.segment,
                entry
                    .staged
                    .clone()
                    .expect("arrived endpoint has checked clock"),
            ));
        }
        self.committed_time = LogicalTime::from_nanos(nanos);
        self.phase = Phase::Effects;
        Ok(ComputeCommit {
            wave: self.id,
            time: self.committed_time,
            contributions,
            clocks,
        })
    }

    /// The next canonical endpoint, available only after the complete barrier.
    /// Callers use this identity to revalidate task liveness before requesting
    /// its effect lease; it is never chosen by the order endpoints arrived.
    pub fn next_effect(&self) -> Option<SegmentId> {
        if self.phase != Phase::Effects {
            return None;
        }
        self.entries.iter().find_map(|entry| {
            matches!(entry.state, State::Arrived(_)).then_some(entry.member.segment)
        })
    }

    pub fn grant_effect(&mut self, current: TaskIncarnation) -> Result<EffectLease, Refusal> {
        self.require_phase(Phase::Effects)?;
        if let Some(effect) = &self.effect {
            return Err(Refusal::EffectAlreadyRunning(effect.segment()));
        }
        let ordinal = self
            .entries
            .iter()
            .position(|entry| matches!(entry.state, State::Arrived(_)))
            .ok_or(Refusal::NoEffectReady)?;
        let expected = self.entries[ordinal].member.segment.task;
        if current.tid != expected.tid {
            return Err(Refusal::WrongEffectOwner {
                expected: expected.tid,
                actual: current.tid,
            });
        }
        if current != expected {
            return Err(Refusal::StaleIncarnation {
                expected,
                actual: current,
            });
        }
        let State::Arrived(endpoint) = self.entries[ordinal].state else {
            unreachable!("selected an arrived endpoint");
        };
        let lease = EffectLease {
            compute: self.lease(ordinal),
            endpoint: endpoint.kind,
        };
        self.effect = Some(lease.clone());
        self.terminal_cleanup_complete = false;
        Ok(lease)
    }

    fn validate_effect(&self, lease: &EffectLease) -> Result<(), Refusal> {
        self.require_phase(Phase::Effects)?;
        if lease.compute.authority != self.authority {
            return Err(Refusal::ForeignLease);
        }
        if self.effect.as_ref() != Some(lease) {
            return Err(Refusal::WrongEffectLease);
        }
        Ok(())
    }

    /// Retain native work initiated under the current exclusive effect lease.
    /// Even a returned-but-not-readmitted operation remains an obligation.
    /// Completed identities cannot be reused within this wave.
    pub fn retain_external(
        &mut self,
        lease: &EffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        self.validate_effect(lease)?;
        if self.obligations.contains(&obligation) || self.retired_obligations.contains(&obligation)
        {
            return Err(Refusal::DuplicateObligation(obligation));
        }
        self.obligations.push(obligation);
        Ok(())
    }

    pub fn complete_external(
        &mut self,
        lease: &EffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        self.validate_effect(lease)?;
        let ordinal = self
            .obligations
            .iter()
            .position(|pending| *pending == obligation)
            .ok_or(Refusal::UnknownObligation(obligation))?;
        self.obligations.remove(ordinal);
        self.retired_obligations.push(obligation);
        Ok(())
    }

    /// Commit the established effect cost once, after all its external work is
    /// acknowledged. Charging overflow leaves the lease and clock unchanged.
    pub fn commit_effect(
        &mut self,
        lease: &EffectLease,
        charge_nanos: u64,
    ) -> Result<LogicalTime, Refusal> {
        self.validate_effect(lease)?;
        if lease.endpoint == EndpointKind::Terminal && !self.terminal_cleanup_complete {
            return Err(Refusal::TerminalCleanupPending(lease.segment()));
        }
        if !self.obligations.is_empty() {
            return Err(Refusal::OutstandingObligations(self.obligations.clone()));
        }
        let nanos = self
            .committed_time
            .as_nanos()
            .checked_add(charge_nanos)
            .ok_or(Refusal::ClockOverflow)?;
        let entry = &mut self.entries[lease.compute.ordinal];
        let State::Arrived(endpoint) = entry.state else {
            unreachable!("active effect owns an unresolved endpoint");
        };
        entry.state = State::Committed(endpoint);
        self.committed_time = LogicalTime::from_nanos(nanos);
        self.effect = None;
        self.finish_if_resolved();
        Ok(self.committed_time)
    }

    /// Cancel a not-yet-granted effect, for example after an earlier effect
    /// kills its owner. Its compute was already published, but its syscall did
    /// not execute and contributes no charge. Cancellation belongs to the active
    /// effect and retains a cleanup obligation for the exact cancelled owner.
    /// That obligation must be acknowledged before the active effect releases.
    /// An in-flight effect cannot be cancelled here: partial effects need their
    /// real completion. A terminal endpoint still needs its own cleanup effect.
    pub fn cancel_effect(
        &mut self,
        cause: &EffectLease,
        segment: SegmentId,
        reason: Cancellation,
    ) -> Result<ExternalObligation, Refusal> {
        self.validate_effect(cause)?;
        if self
            .effect
            .as_ref()
            .is_some_and(|effect| effect.segment() == segment)
        {
            return Err(Refusal::EffectAlreadyRunning(segment));
        }
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.member.segment == segment)
            .ok_or(Refusal::UnknownMember(segment))?;
        let State::Arrived(endpoint) = entry.state else {
            return Err(Refusal::EffectAlreadyResolved(segment));
        };
        if endpoint.kind == EndpointKind::Terminal {
            return Err(Refusal::TerminalCannotBeCancelled(segment));
        }
        let obligation = ExternalObligation {
            owner: segment,
            sequence: 0,
            kind: ObligationKind::CancelledEffect(reason),
        };
        if self.obligations.contains(&obligation) || self.retired_obligations.contains(&obligation)
        {
            return Err(Refusal::DuplicateObligation(obligation));
        }
        self.obligations.push(obligation);
        entry.state = State::Cancelled(endpoint, reason);
        Ok(obligation)
    }

    fn finish_if_resolved(&mut self) {
        if self.effect.is_none()
            && self
                .entries
                .iter()
                .all(|entry| matches!(entry.state, State::Committed(_) | State::Cancelled(..)))
        {
            self.phase = Phase::Complete;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(tid: i32) -> Member {
        let tid = DetTid::from_raw(tid);
        Member {
            segment: SegmentId {
                task: TaskIncarnation {
                    tid,
                    generation: 7,
                    mm: MmId::initial(tid),
                },
                sequence: 13,
            },
            domain: DomainId(tid.as_raw() as u64),
            rcb_budget: NonZeroU64::new(100).unwrap(),
        }
    }

    fn wave(members: Vec<Member>) -> ClosedWave {
        ClosedWave::new(WaveId(9), members, LogicalTime::from_nanos(1_003), &[]).unwrap()
    }

    fn endpoint(lease: &ComputeLease) -> EndpointObservation {
        // Different, non-round contributions expose partial sums and rounding.
        EndpointObservation {
            kind: EndpointKind::Syscall,
            backend_counter: 3 + lease.ordinal as u64,
        }
    }

    fn width(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).unwrap()
    }

    fn permutations(items: &mut [usize], position: usize, out: &mut Vec<Vec<usize>>) {
        if position == items.len() {
            out.push(items.to_vec());
            return;
        }
        for index in position..items.len() {
            items.swap(position, index);
            permutations(items, position + 1, out);
            items.swap(position, index);
        }
    }

    fn refuses_without_change<T: fmt::Debug>(
        wave: &mut ClosedWave,
        expected: Refusal,
        operation: impl FnOnce(&mut ClosedWave) -> Result<T, Refusal>,
    ) {
        let before = format!("{wave:?}");
        assert_eq!(operation(wave).unwrap_err(), expected);
        assert_eq!(format!("{wave:?}"), before);
    }

    #[test]
    fn identical_logical_waves_cannot_exchange_execution_authority() {
        let mut first = wave(vec![member(1)]);
        let mut second = wave(vec![member(1)]);
        let first_compute = first.grant_compute(width(1)).unwrap().remove(0);
        let second_compute = second.grant_compute(width(1)).unwrap().remove(0);
        assert_eq!(first_compute.wave(), second_compute.wave());
        assert_eq!(first_compute.member(), second_compute.member());
        assert_ne!(first_compute, second_compute);
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.arrive(&first_compute, endpoint(&first_compute))
        });
        first
            .arrive(&first_compute, endpoint(&first_compute))
            .unwrap();
        second
            .arrive(&second_compute, endpoint(&second_compute))
            .unwrap();
        assert_eq!(
            first.publish_compute().unwrap(),
            second.publish_compute().unwrap()
        );
        let first_effect = first.grant_effect(member(1).segment.task).unwrap();
        let second_effect = second.grant_effect(member(1).segment.task).unwrap();
        let obligation = ExternalObligation {
            owner: member(1).segment,
            sequence: 1,
            kind: ObligationKind::NativeOperation,
        };
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.retain_external(&first_effect, obligation)
        });
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.complete_external(&first_effect, obligation)
        });
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.complete_terminal(&first_effect)
        });
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.cancel_effect(&first_effect, member(1).segment, Cancellation::FatalSignal)
        });
        refuses_without_change(&mut second, Refusal::ForeignLease, |wave| {
            wave.commit_effect(&first_effect, 7)
        });
        assert_eq!(
            first.commit_effect(&first_effect, 7).unwrap(),
            second.commit_effect(&second_effect, 7).unwrap()
        );

        // Dropping an interpreter does not release the allocation a retained
        // lease authenticates, even if logical identities are reused.
        drop(first);
        let mut replacement = wave(vec![member(1)]);
        replacement.grant_compute(width(1)).unwrap();
        refuses_without_change(&mut replacement, Refusal::ForeignLease, |wave| {
            wave.arrive(&first_compute, endpoint(&first_compute))
        });
    }

    #[test]
    fn widths_and_host_arrival_orders_publish_the_same_complete_wave() {
        let members = vec![member(8), member(3), member(12), member(5)];
        let mut orders = Vec::new();
        permutations(&mut [0, 1, 2, 3], 0, &mut orders);
        let mut reference = None;
        for physical_width in [1, 2, 4, 8] {
            for order in &orders {
                let mut wave = wave(members.clone());
                let mut live = Vec::new();
                let mut completed = 0;
                let mut grants = Vec::new();
                while completed < members.len() {
                    let leases = wave.grant_compute(width(physical_width)).unwrap();
                    grants.extend(leases.iter().map(|lease| lease.member.segment));
                    live.extend(leases);
                    assert!(live.len() <= physical_width);
                    assert_eq!(wave.members().copied().collect::<Vec<_>>(), members);
                    assert_eq!(wave.committed_time(), LogicalTime::from_nanos(1_003));
                    assert!(matches!(
                        wave.publish_compute(),
                        Err(Refusal::IncompleteBarrier(_))
                    ));
                    let selected = order
                        .iter()
                        .find_map(|ordinal| live.iter().position(|lease| lease.ordinal == *ordinal))
                        .expect("at least one frozen member has a compute lease");
                    let lease = live.remove(selected);
                    wave.arrive(&lease, endpoint(&lease)).unwrap();
                    completed += 1;
                }
                assert!(
                    wave.grant_compute(width(physical_width))
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    grants,
                    members
                        .iter()
                        .map(|member| member.segment)
                        .collect::<Vec<_>>()
                );
                let publication = wave.publish_compute().unwrap();
                assert_eq!(publication.time, LogicalTime::from_nanos(1_227));
                let mut effects = Vec::new();
                while let Some(segment) = wave.next_effect() {
                    let lease = wave.grant_effect(segment.task).unwrap();
                    effects.push((lease.segment(), wave.commit_effect(&lease, 7).unwrap()));
                }
                assert_eq!(
                    effects
                        .iter()
                        .map(|(segment, _)| *segment)
                        .collect::<Vec<_>>(),
                    members
                        .iter()
                        .map(|member| member.segment)
                        .collect::<Vec<_>>(),
                    "effects follow the original member order, not arrival order"
                );
                assert_eq!(wave.phase(), Phase::Complete);
                let observed = (publication, effects, wave.committed_time());
                if let Some(reference) = &reference {
                    assert_eq!(
                        &observed, reference,
                        "width {physical_width}, order {order:?}"
                    );
                } else {
                    reference = Some(observed);
                }
            }
        }
    }

    #[test]
    fn admission_rejects_aliases_and_outstanding_native_work() {
        let a = member(1);
        assert_eq!(
            ClosedWave::new(WaveId(1), vec![], LogicalTime::ZERO, &[]),
            Err(Refusal::EmptyWave)
        );
        assert!(matches!(
            ClosedWave::new(WaveId(1), vec![a, a], LogicalTime::ZERO, &[]),
            Err(Refusal::DuplicateTask(_))
        ));
        let mut b = member(2);
        b.domain = a.domain;
        assert!(matches!(
            ClosedWave::new(WaveId(1), vec![a, b], LogicalTime::ZERO, &[]),
            Err(Refusal::SharedDomain(_))
        ));
        b.domain = DomainId(2);
        b.segment.task.mm = a.segment.task.mm;
        assert!(matches!(
            ClosedWave::new(WaveId(1), vec![a, b], LogicalTime::ZERO, &[]),
            Err(Refusal::SharedAddressSpace(_))
        ));
        for kind in [
            ObligationKind::NativeOperation,
            ObligationKind::ChildRegistration,
            ObligationKind::TerminalCleanup,
            ObligationKind::BackgroundReadmission,
        ] {
            let outstanding = ExternalObligation {
                owner: a.segment,
                sequence: 1,
                kind,
            };
            assert_eq!(
                ClosedWave::new(WaveId(1), vec![a], LogicalTime::ZERO, &[outstanding]),
                Err(Refusal::OutstandingObligations(vec![outstanding]))
            );
        }
    }

    #[test]
    fn duplicate_stale_and_ungranted_endpoints_cannot_change_a_wave() {
        let mut wave = wave(vec![member(1), member(2)]);
        let lease = wave.grant_compute(width(1)).unwrap()[0].clone();
        let mut stale = lease.clone();
        stale.wave = WaveId(8);
        assert!(matches!(
            wave.arrive(&stale, endpoint(&stale)),
            Err(Refusal::WrongWave { .. })
        ));
        stale = lease.clone();
        stale.member.segment.task.generation += 1;
        assert!(matches!(
            wave.arrive(&stale, endpoint(&stale)),
            Err(Refusal::StaleLease(_))
        ));
        stale = lease.clone();
        stale.member.segment.task.mm = stale
            .member
            .segment
            .task
            .mm
            .for_exec(stale.member.segment.task.tid);
        assert!(matches!(
            wave.arrive(&stale, endpoint(&stale)),
            Err(Refusal::StaleLease(_))
        ));
        stale = lease.clone();
        stale.member.segment.sequence += 1;
        assert!(matches!(
            wave.arrive(&stale, endpoint(&stale)),
            Err(Refusal::StaleLease(_))
        ));
        stale = lease.clone();
        stale.ordinal = 99;
        assert!(matches!(
            wave.arrive(&stale, endpoint(&stale)),
            Err(Refusal::UnknownMember(_))
        ));
        let ungranted = wave.lease(1);
        assert!(matches!(
            wave.arrive(&ungranted, endpoint(&ungranted)),
            Err(Refusal::SegmentNotRunning(_))
        ));
        wave.arrive(&lease, endpoint(&lease)).unwrap();
        assert!(matches!(
            wave.arrive(&lease, endpoint(&lease)),
            Err(Refusal::DuplicateEndpoint(_))
        ));
        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(1_003));
        let second = wave.grant_compute(width(1)).unwrap()[0].clone();
        wave.arrive(&second, endpoint(&second)).unwrap();
        assert_eq!(
            wave.publish_compute().unwrap().time,
            LogicalTime::from_nanos(1_090)
        );
    }

    #[test]
    fn terminal_cleanup_waits_for_every_peer_and_its_canonical_effect_lease() {
        let mut wave = wave(vec![member(1), member(2)]);
        let leases = wave.grant_compute(width(2)).unwrap();
        let terminal = leases[1].clone();
        let premature = EffectLease {
            compute: terminal.clone(),
            endpoint: EndpointKind::Terminal,
        };
        assert!(matches!(
            wave.complete_terminal(&premature),
            Err(Refusal::WrongPhase { .. })
        ));
        wave.arrive(
            &terminal,
            EndpointObservation {
                kind: EndpointKind::Terminal,
                ..endpoint(&terminal)
            },
        )
        .unwrap();
        // The terminal member reached its pre-cleanup stop, while its peer
        // still computes. No cleanup ACK can cross that compute lease.
        assert!(matches!(
            wave.complete_terminal(&premature),
            Err(Refusal::WrongPhase { .. })
        ));
        assert!(matches!(
            wave.publish_compute(),
            Err(Refusal::IncompleteBarrier(_))
        ));
        wave.arrive(&leases[0], endpoint(&leases[0])).unwrap();
        let commit = wave.publish_compute().unwrap();
        assert_eq!(commit.contributions.len(), 2);
        assert_eq!(wave.next_effect(), Some(leases[0].member.segment));
        let first = wave.grant_effect(leases[0].member.segment.task).unwrap();
        assert_eq!(
            wave.complete_terminal(&premature),
            Err(Refusal::WrongEffectLease)
        );
        assert!(matches!(
            wave.cancel_effect(&first, terminal.member.segment, Cancellation::FatalSignal),
            Err(Refusal::TerminalCannotBeCancelled(_))
        ));
        assert!(matches!(
            wave.complete_terminal(&first),
            Err(Refusal::TerminalCleanupNotPending(_))
        ));
        wave.commit_effect(&first, 3).unwrap();
        assert_eq!(wave.next_effect(), Some(terminal.member.segment));
        let effect = wave.grant_effect(terminal.member.segment.task).unwrap();
        assert!(matches!(
            wave.commit_effect(&effect, 7),
            Err(Refusal::TerminalCleanupPending(_))
        ));
        wave.complete_terminal(&effect).unwrap();
        assert!(matches!(
            wave.complete_terminal(&effect),
            Err(Refusal::TerminalCleanupNotPending(_))
        ));
        wave.commit_effect(&effect, 7).unwrap();
        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(1_100));
        assert_eq!(wave.phase(), Phase::Complete);
    }

    #[test]
    fn compute_and_effect_leases_never_overlap_and_effects_are_exclusive() {
        let mut wave = wave(vec![member(1), member(2)]);
        let leases = wave.grant_compute(width(2)).unwrap();
        assert!(matches!(
            wave.grant_effect(leases[0].member.segment.task),
            Err(Refusal::WrongPhase { .. })
        ));
        wave.arrive(&leases[1], endpoint(&leases[1])).unwrap();
        assert!(matches!(
            wave.publish_compute(),
            Err(Refusal::IncompleteBarrier(_))
        ));
        wave.arrive(&leases[0], endpoint(&leases[0])).unwrap();
        wave.publish_compute().unwrap();
        assert!(matches!(
            wave.grant_compute(width(2)),
            Err(Refusal::WrongPhase { .. })
        ));
        assert!(matches!(
            wave.grant_effect(leases[1].member.segment.task),
            Err(Refusal::WrongEffectOwner { .. })
        ));
        let first = wave.grant_effect(leases[0].member.segment.task).unwrap();
        assert!(matches!(
            wave.grant_effect(leases[1].member.segment.task),
            Err(Refusal::EffectAlreadyRunning(_))
        ));
        assert!(matches!(
            wave.cancel_effect(&first, first.segment(), Cancellation::FatalSignal),
            Err(Refusal::EffectAlreadyRunning(_))
        ));
        wave.commit_effect(&first, 11).unwrap();
        assert_eq!(
            wave.commit_effect(&first, 11),
            Err(Refusal::WrongEffectLease)
        );
        let second = wave.grant_effect(leases[1].member.segment.task).unwrap();
        assert_eq!(
            wave.commit_effect(&first, 11),
            Err(Refusal::WrongEffectLease)
        );
        wave.commit_effect(&second, 13).unwrap();
        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(1_114));
    }

    #[test]
    fn cancellation_keeps_compute_but_charges_no_unexecuted_effect() {
        let mut wave = wave(vec![member(1), member(2), member(3)]);
        let leases = wave.grant_compute(width(3)).unwrap();
        for lease in &leases {
            wave.arrive(lease, endpoint(lease)).unwrap();
        }
        let published = wave.publish_compute().unwrap().time;
        let first = wave.grant_effect(leases[0].member.segment.task).unwrap();
        let first_fatal_cleanup = wave
            .cancel_effect(&first, leases[1].member.segment, Cancellation::FatalSignal)
            .unwrap();
        let fatal_cleanup = wave
            .cancel_effect(&first, leases[2].member.segment, Cancellation::FatalSignal)
            .unwrap();
        assert_eq!(wave.committed_time(), published);
        assert!(matches!(
            wave.cancel_effect(
                &first,
                leases[1].member.segment,
                Cancellation::RetiredIncarnation
            ),
            Err(Refusal::EffectAlreadyResolved(_))
        ));
        assert_eq!(
            wave.commit_effect(&first, 1),
            Err(Refusal::OutstandingObligations(vec![
                first_fatal_cleanup,
                fatal_cleanup
            ]))
        );
        wave.complete_external(&first, fatal_cleanup).unwrap();
        assert_eq!(
            wave.commit_effect(&first, 1),
            Err(Refusal::OutstandingObligations(vec![first_fatal_cleanup]))
        );
        assert_eq!(wave.committed_time(), published);
        wave.complete_external(&first, first_fatal_cleanup).unwrap();
        wave.commit_effect(&first, 1).unwrap();
        assert_eq!(wave.committed_time().as_nanos(), published.as_nanos() + 1);
        assert_eq!(wave.phase(), Phase::Complete);
    }

    #[test]
    fn external_completion_must_name_the_retained_obligation() {
        let mut wave = wave(vec![member(1), member(2)]);
        for lease in wave.grant_compute(width(2)).unwrap() {
            wave.arrive(&lease, endpoint(&lease)).unwrap();
        }
        wave.publish_compute().unwrap();
        let first = wave.grant_effect(member(1).segment.task).unwrap();
        let pending = ExternalObligation {
            owner: first.segment(),
            sequence: 5,
            kind: ObligationKind::BackgroundReadmission,
        };
        wave.retain_external(&first, pending).unwrap();
        assert_eq!(
            wave.retain_external(&first, pending),
            Err(Refusal::DuplicateObligation(pending))
        );
        let stale = ExternalObligation {
            sequence: 4,
            ..pending
        };
        assert_eq!(
            wave.complete_external(&first, stale),
            Err(Refusal::UnknownObligation(stale))
        );
        let before = wave.committed_time();
        assert_eq!(
            wave.commit_effect(&first, 7),
            Err(Refusal::OutstandingObligations(vec![pending]))
        );
        assert_eq!(wave.committed_time(), before);
        assert!(matches!(
            wave.grant_effect(member(2).segment.task),
            Err(Refusal::EffectAlreadyRunning(_))
        ));
        wave.complete_external(&first, pending).unwrap();
        // A late duplicate ACK for the completed operation must never acquire
        // meaning again by registering a replacement with the same identity.
        refuses_without_change(&mut wave, Refusal::DuplicateObligation(pending), |wave| {
            wave.retain_external(&first, pending)
        });
        assert_eq!(
            wave.complete_external(&first, pending),
            Err(Refusal::UnknownObligation(pending))
        );
        let next = ExternalObligation {
            sequence: 6,
            ..pending
        };
        wave.retain_external(&first, next).unwrap();
        refuses_without_change(&mut wave, Refusal::UnknownObligation(pending), |wave| {
            wave.complete_external(&first, pending)
        });
        refuses_without_change(
            &mut wave,
            Refusal::OutstandingObligations(vec![next]),
            |wave| wave.commit_effect(&first, 7),
        );
        wave.complete_external(&first, next).unwrap();
        wave.commit_effect(&first, 7).unwrap();
        let second = wave.grant_effect(member(2).segment.task).unwrap();
        assert_eq!(
            wave.complete_external(&first, pending),
            Err(Refusal::WrongEffectLease)
        );
        wave.commit_effect(&second, 3).unwrap();
    }

    #[test]
    fn branch_endpoints_and_clock_overflow_refuse_without_losing_the_lease() {
        let mut wave = ClosedWave::new(
            WaveId(1),
            vec![member(1)],
            LogicalTime::from_nanos(u64::MAX - 1_251),
            &[],
        )
        .unwrap();
        let lease = wave.grant_compute(width(1)).unwrap()[0].clone();
        let too_far = EndpointObservation {
            kind: EndpointKind::Quantum,
            backend_counter: 101,
        };
        refuses_without_change(
            &mut wave,
            Refusal::BudgetExceeded {
                segment: lease.member.segment,
                rcbs: 101,
                budget: 100,
            },
            |wave| wave.arrive(&lease, too_far),
        );
        let too_early = EndpointObservation {
            kind: EndpointKind::Quantum,
            backend_counter: 99,
        };
        refuses_without_change(
            &mut wave,
            Refusal::InexactQuantum {
                segment: lease.member.segment,
                rcbs: 99,
                budget: 100,
            },
            |wave| wave.arrive(&lease, too_early),
        );
        let exact = EndpointObservation {
            kind: EndpointKind::Quantum,
            backend_counter: 100,
        };
        wave.arrive(&lease, exact).unwrap();
        wave.publish_compute().unwrap();
        let effect = wave.grant_effect(lease.member.segment.task).unwrap();
        assert_eq!(wave.commit_effect(&effect, 2), Err(Refusal::ClockOverflow));
        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(u64::MAX - 1));
        wave.commit_effect(&effect, 1).unwrap();
        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(u64::MAX));

        let mut wave = ClosedWave::new(
            WaveId(1),
            vec![member(1), member(2)],
            LogicalTime::from_nanos(u64::MAX - 50),
            &[],
        )
        .unwrap();
        for lease in wave.grant_compute(width(2)).unwrap() {
            wave.arrive(&lease, endpoint(&lease)).unwrap();
        }
        assert_eq!(wave.publish_compute(), Err(Refusal::ClockOverflow));
        assert_eq!(wave.phase(), Phase::Compute);
        assert_eq!(
            wave.committed_time(),
            LogicalTime::from_nanos(u64::MAX - 50)
        );
        assert_eq!(wave.publish_compute(), Err(Refusal::ClockOverflow));
    }

    #[test]
    fn frozen_histories_and_counter_origins_follow_segments_at_every_width() {
        use crate::time::RcbTimeMultiplier;

        let members = vec![member(8), member(3), member(12), member(5)];
        let mut ancestor = DetTime::zero().with_multiplier(0.15);
        ancestor.add_rcbs_with_multiplier(17, RcbTimeMultiplier::from_f64(0.7));
        ancestor.add_syscall_with_cost(71);
        ancestor.add_rdtsc();
        let clocks: Vec<_> = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let mut clock = ancestor.clone_for_child();
                clock.add_rcbs(index as u64);
                (
                    member.segment,
                    FrozenClock {
                        clock,
                        accounting: if index % 2 == 0 {
                            RcbAccounting::Uniform
                        } else {
                            RcbAccounting::Weighted(RcbTimeMultiplier::from_f64(1.3))
                        },
                        // A child's backend starts at zero despite inherited RCBs.
                        backend_counter_origin: index as u64 * 101,
                    },
                )
            })
            .collect();
        let expected: Vec<_> = clocks
            .iter()
            .enumerate()
            .map(|(index, (segment, clock))| {
                (
                    *segment,
                    clock
                        .clock
                        .checked_rcb_advance(1 + index as u64, clock.accounting)
                        .unwrap(),
                )
            })
            .collect();
        for physical_width in [1, 2, 4] {
            for reverse in [false, true] {
                // Clock observation order is deliberately different from the
                // frozen membership; association uses the exact SegmentId.
                let mut reordered = clocks.clone();
                reordered.reverse();
                let mut wave = ClosedWave::build(
                    WaveId(1),
                    members.clone(),
                    reordered,
                    LogicalTime::from_nanos(1_003),
                    &[],
                )
                .unwrap();
                let mut finished = 0;
                while finished < members.len() {
                    let mut grants = wave.grant_compute(width(physical_width)).unwrap();
                    if reverse {
                        grants.reverse();
                    }
                    for lease in grants {
                        let index = lease.ordinal;
                        wave.arrive(
                            &lease,
                            EndpointObservation {
                                kind: EndpointKind::Syscall,
                                backend_counter: clocks[index].1.backend_counter_origin
                                    + 1
                                    + index as u64,
                            },
                        )
                        .unwrap();
                        finished += 1;
                        assert_eq!(wave.committed_time(), LogicalTime::from_nanos(1_003));
                    }
                }
                let commit = wave.publish_compute().unwrap();
                assert_eq!(commit.clocks, expected);
                assert_eq!(
                    commit.time.as_nanos(),
                    1_003
                        + expected
                            .iter()
                            .map(|(_, advance)| advance.nanos())
                            .sum::<u64>()
                );
                assert_eq!(
                    commit
                        .contributions
                        .iter()
                        .map(|(_, progress)| progress.rcbs())
                        .collect::<Vec<_>>(),
                    vec![1, 2, 3, 4]
                );
                assert!(matches!(
                    wave.publish_compute(),
                    Err(Refusal::WrongPhase { .. })
                ));
            }
        }
    }

    #[test]
    fn counter_regression_and_local_clock_exhaustion_preserve_unstaged_custody() {
        let selected = member(1);
        let mut clock = FrozenClock {
            clock: DetTime::zero().with_multiplier(1e18),
            accounting: RcbAccounting::Uniform,
            backend_counter_origin: 31,
        };
        // Capture itself is representable; advancing two RCBs is not.
        let mut wave = ClosedWave::build(
            WaveId(1),
            vec![selected],
            vec![(selected.segment, clock.clone())],
            LogicalTime::ZERO,
            &[],
        )
        .unwrap();
        let lease = wave.grant_compute(width(1)).unwrap().remove(0);
        refuses_without_change(
            &mut wave,
            Refusal::CounterRegression {
                segment: selected.segment,
                origin: 31,
                observed: 30,
            },
            |wave| {
                wave.arrive(
                    &lease,
                    EndpointObservation {
                        kind: EndpointKind::Syscall,
                        backend_counter: 30,
                    },
                )
            },
        );
        refuses_without_change(
            &mut wave,
            Refusal::ClockProgress {
                segment: selected.segment,
                error: RcbProgressError::ProjectionOverflow,
            },
            |wave| {
                wave.arrive(
                    &lease,
                    EndpointObservation {
                        kind: EndpointKind::Syscall,
                        backend_counter: 33,
                    },
                )
            },
        );
        wave.arrive(
            &lease,
            EndpointObservation {
                kind: EndpointKind::Syscall,
                backend_counter: 31,
            },
        )
        .unwrap();
        assert_eq!(
            wave.publish_compute().unwrap().contributions[0].1.nanos(),
            0
        );

        let mut stale = selected.segment;
        stale.sequence += 1;
        assert_eq!(
            ClosedWave::build(
                WaveId(1),
                vec![selected],
                vec![(stale, clock.clone())],
                LogicalTime::ZERO,
                &[]
            ),
            Err(Refusal::MissingClock(selected.segment))
        );
        assert_eq!(
            ClosedWave::build(
                WaveId(1),
                vec![selected],
                vec![
                    (selected.segment, clock.clone()),
                    (selected.segment, clock.clone())
                ],
                LogicalTime::ZERO,
                &[]
            ),
            Err(Refusal::DuplicateClock(selected.segment))
        );
        clock.accounting = RcbAccounting::Disabled;
        assert_eq!(
            ClosedWave::build(
                WaveId(1),
                vec![selected],
                vec![(selected.segment, clock)],
                LogicalTime::ZERO,
                &[]
            ),
            Err(Refusal::ClockProgress {
                segment: selected.segment,
                error: RcbProgressError::DisabledAccounting
            })
        );
        assert_eq!(
            ClosedWave::build(WaveId(1), vec![selected], vec![], LogicalTime::ZERO, &[]),
            Err(Refusal::MissingClock(selected.segment))
        );
    }
}
