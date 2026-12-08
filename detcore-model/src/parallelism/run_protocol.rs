/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! One model run's admission, wave and serial-effect custody.
//!
//! A controller retains either one closed wave or one serial effect. Dropping
//! a returned handle never releases that custody. Admission computes its own
//! report and currently always refuses: all execution-mechanism obligations
//! remain unproved. There is no production switch to discharge them.
//!
//! This model is not integrated with the legacy scheduler or a backend. Distinct
//! controllers represent distinct model runs; a future adapter must associate
//! exactly one controller with a physical run and route every resume/effect
//! through it. That adapter must obtain the epoch before its stopped census,
//! retain every task and external writer, report missing endpoints and backend
//! failure, and derive nanoseconds from deterministic guest progress under the
//! run's time policy. Neither an epoch nor a caller-supplied duration proves
//! those physical or time-policy obligations.

use std::fmt;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;

use super::admission;
use super::closed_wave::Cancellation;
use super::closed_wave::ClosedWave;
use super::closed_wave::ComputeCommit;
use super::closed_wave::ComputeLease;
use super::closed_wave::DomainId;
use super::closed_wave::EffectLease;
use super::closed_wave::Endpoint;
use super::closed_wave::ExternalObligation;
use super::closed_wave::Member;
use super::closed_wave::Phase;
use super::closed_wave::Refusal as WaveRefusal;
use super::closed_wave::SegmentId;
use super::closed_wave::TaskIncarnation;
use super::closed_wave::WaveId;
use crate::pid::DetTid;
use crate::time::LogicalTime;

/// Host-only authority. Its address never enters a schedule, log or recording.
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
        f.write_str("RunAuthority")
    }
}

/// Obtain this from the controller before collecting a stopped census.
/// It names a run and an interval with no intervening wave or serial effect;
/// it does not itself establish that the supplied physical census is complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CensusEpoch {
    authority: Authority,
    sequence: u64,
}

impl CensusEpoch {
    /// Logical sequence, never host time. Authority is checked separately.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}

/// A proposed segment and its exact branch budget, in scheduler-selected order.
/// Sharing domains are derived by admission, never supplied by this caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub segment: SegmentId,
    pub rcb_budget: NonZeroU64,
}

/// Physical facts collected while retaining quiescence at the named epoch.
pub struct Census<'a> {
    pub epoch: CensusEpoch,
    pub tasks: &'a [admission::TaskCensus],
}

/// Opaque, single-use admission bound to a run, epoch and exact ordered members.
/// Only `RunProtocol::admit` constructs this in production, and that path
/// currently always refuses. This permit cannot be cloned or reconstructed.
#[derive(Debug)]
pub struct AdmissionPermit {
    epoch: CensusEpoch,
    members: Vec<Member>,
}

impl AdmissionPermit {
    pub(super) fn into_members(self) -> Vec<Member> {
        self.members
    }
}

/// A reference to controller-owned wave custody, not ownership of the wave.
/// Dropping this handle cannot make another wave or serial effect admissible.
#[derive(Debug)]
pub struct WaveHandle {
    authority: Authority,
    id: WaveId,
}

impl WaveHandle {
    pub fn id(&self) -> WaveId {
        self.id
    }
}

/// Permission for one serial effect. The controller retains its identity and
/// external obligations until explicit completion; drop releases nothing.
/// An asynchronous completion must retain this originating lease, never look
/// up and substitute the lease of a later serial effect.
#[derive(Debug)]
pub struct SerialEffectLease {
    authority: Authority,
    epoch: u64,
    owner: TaskIncarnation,
}

impl SerialEffectLease {
    pub fn owner(&self) -> TaskIncarnation {
        self.owner
    }
}

/// Retained custody, including after a permanent abort.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Custody {
    Wave(WaveId),
    Serial { owner: TaskIncarnation, epoch: u64 },
}

/// A permanent failure to complete this protocol faithfully. The first cause
/// wins and no later grant, acknowledgement or commit is accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AbortReason {
    MissingEndpoint(SegmentId),
    StaleIncarnation {
        expected: TaskIncarnation,
        actual: TaskIncarnation,
    },
    BackendFailure,
}

impl AbortReason {
    /// Stable refusal name for the terminal run state.
    pub fn name(&self) -> &'static str {
        match self {
            Self::MissingEndpoint(_) => "parallel-endpoint-missing",
            Self::StaleIncarnation { .. } => "parallel-stale-incarnation",
            Self::BackendFailure => "parallel-backend-failed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    Active(Custody),
    Aborted(AbortReason),
    ForeignEpoch,
    StaleEpoch { expected: u64, actual: u64 },
    EpochExhausted,
    Admission(Vec<admission::Refusal>),
    MissingDomain(DetTid),
    ForeignHandle,
    NoMatchingWave,
    NoMatchingSerialEffect,
    IncompleteWave(Phase),
    Wave(WaveRefusal),
    OutstandingObligations(Vec<ExternalObligation>),
    DuplicateObligation(ExternalObligation),
    UnknownObligation(ExternalObligation),
    ClockOverflow,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::Aborted(reason) = self {
            write!(f, "{}: {reason:?}", reason.name())
        } else {
            write!(f, "parallel run protocol refusal: {self:?}")
        }
    }
}

impl std::error::Error for Refusal {}

#[derive(Debug, Eq, PartialEq)]
struct SerialEffect {
    epoch: u64,
    owner: TaskIncarnation,
    obligations: Vec<ExternalObligation>,
    retired_obligations: Vec<ExternalObligation>,
}

#[derive(Debug, Eq, PartialEq)]
enum Active {
    Wave(ClosedWave),
    Serial(SerialEffect),
}

/// Sole owner of this model run's active wave or serial effect. It is neither
/// cloneable nor a backend integration. There is no mutable wave accessor.
#[derive(Debug, Eq, PartialEq)]
pub struct RunProtocol {
    authority: Authority,
    epoch: u64,
    committed_time: LogicalTime,
    active: Option<Active>,
    aborted: Option<AbortReason>,
}

impl RunProtocol {
    pub fn new(committed_time: LogicalTime) -> Self {
        Self {
            authority: Authority(Arc::new(())),
            epoch: 0,
            committed_time,
            active: None,
            aborted: None,
        }
    }

    pub fn custody(&self) -> Option<Custody> {
        self.active.as_ref().map(|active| match active {
            Active::Wave(wave) => Custody::Wave(wave.id()),
            Active::Serial(serial) => Custody::Serial {
                owner: serial.owner,
                epoch: serial.epoch,
            },
        })
    }

    /// Read-only diagnostics also remain available after abort. The wave cannot
    /// be swapped out, extracted or mutated through this reference.
    pub fn active_wave(&self) -> Option<&ClosedWave> {
        match &self.active {
            Some(Active::Wave(wave)) => Some(wave),
            _ => None,
        }
    }

    pub fn committed_time(&self) -> LogicalTime {
        self.active_wave()
            .map_or(self.committed_time, ClosedWave::committed_time)
    }

    pub fn abort_reason(&self) -> Option<&AbortReason> {
        self.aborted.as_ref()
    }

    /// Permanently refuse the run while preserving its active custody and all
    /// endpoint/obligation diagnostics. The caller must report physical loss;
    /// this pure model neither detects it nor manufactures an endpoint.
    pub fn abort(&mut self, reason: AbortReason) -> AbortReason {
        self.aborted.get_or_insert(reason).clone()
    }

    fn require_live(&self) -> Result<(), Refusal> {
        match &self.aborted {
            Some(reason) => Err(Refusal::Aborted(reason.clone())),
            None => Ok(()),
        }
    }

    fn require_idle(&self) -> Result<(), Refusal> {
        self.require_live()?;
        match self.custody() {
            Some(custody) => Err(Refusal::Active(custody)),
            None => Ok(()),
        }
    }

    fn check_epoch(&self, epoch: &CensusEpoch) -> Result<(), Refusal> {
        if epoch.authority != self.authority {
            return Err(Refusal::ForeignEpoch);
        }
        if epoch.sequence != self.epoch {
            return Err(Refusal::StaleEpoch {
                expected: self.epoch,
                actual: epoch.sequence,
            });
        }
        Ok(())
    }

    fn next_epoch(&self) -> Result<u64, Refusal> {
        self.epoch.checked_add(1).ok_or(Refusal::EpochExhausted)
    }

    /// Obtain before reading a stopped, complete census. Any wave or serial
    /// effect begun afterward invalidates this epoch, even after it completes.
    pub fn census_epoch(&self) -> Result<CensusEpoch, Refusal> {
        self.require_idle()?;
        Ok(CensusEpoch {
            authority: self.authority.clone(),
            sequence: self.epoch,
        })
    }

    /// Compute the report internally and bind its domain assignments to the
    /// exact ordered candidates. All 13 mechanism obligations remain mandatory;
    /// there is currently no successful production admission path.
    pub fn admit(
        &self,
        census: Census<'_>,
        candidates: &[Candidate],
    ) -> Result<AdmissionPermit, Refusal> {
        self.require_idle()?;
        self.check_epoch(&census.epoch)?;
        let selected: Vec<_> = candidates
            .iter()
            .map(|candidate| admission::Member {
                tid: candidate.segment.task.tid,
                mm: candidate.segment.task.mm,
            })
            .collect();
        let report = admission::inspect(census.tasks, &selected);
        if report.require_admission().is_err() {
            return Err(Refusal::Admission(report.refusals().to_vec()));
        }
        let members = candidates
            .iter()
            .map(|candidate| {
                let tid = candidate.segment.task.tid;
                let domain = report.domain(tid).ok_or(Refusal::MissingDomain(tid))?;
                Ok(Member {
                    segment: candidate.segment,
                    domain: DomainId(domain.as_raw() as u64),
                    rcb_budget: candidate.rcb_budget,
                })
            })
            .collect::<Result<_, Refusal>>()?;
        Ok(AdmissionPermit {
            epoch: census.epoch,
            members,
        })
    }

    /// Consume a permit without changing its members, domains or budgets.
    /// Advance the checked epoch before any compute lease can be granted.
    pub fn begin_wave(&mut self, permit: AdmissionPermit) -> Result<WaveHandle, Refusal> {
        self.require_idle()?;
        self.check_epoch(&permit.epoch)?;
        let epoch = self.next_epoch()?;
        let id = WaveId(epoch);
        let wave =
            ClosedWave::from_admission(permit, id, self.committed_time).map_err(Refusal::Wave)?;
        self.epoch = epoch;
        self.active = Some(Active::Wave(wave));
        Ok(WaveHandle {
            authority: self.authority.clone(),
            id,
        })
    }

    /// Retain one serial effect and invalidate every earlier census/permit.
    pub fn begin_serial(&mut self, owner: TaskIncarnation) -> Result<SerialEffectLease, Refusal> {
        self.require_idle()?;
        let epoch = self.next_epoch()?;
        self.active = Some(Active::Serial(SerialEffect {
            epoch,
            owner,
            obligations: Vec::new(),
            retired_obligations: Vec::new(),
        }));
        self.epoch = epoch;
        Ok(SerialEffectLease {
            authority: self.authority.clone(),
            epoch,
            owner,
        })
    }

    fn wave_mut(&mut self, handle: &WaveHandle) -> Result<&mut ClosedWave, Refusal> {
        self.require_live()?;
        if handle.authority != self.authority {
            return Err(Refusal::ForeignHandle);
        }
        match &mut self.active {
            Some(Active::Wave(wave)) if wave.id() == handle.id => Ok(wave),
            _ => Err(Refusal::NoMatchingWave),
        }
    }

    pub fn grant_compute(
        &mut self,
        handle: &WaveHandle,
        width: NonZeroUsize,
    ) -> Result<Vec<ComputeLease>, Refusal> {
        self.wave_mut(handle)?
            .grant_compute(width)
            .map_err(Refusal::Wave)
    }

    pub fn arrive(
        &mut self,
        handle: &WaveHandle,
        lease: &ComputeLease,
        endpoint: Endpoint,
    ) -> Result<(), Refusal> {
        self.wave_mut(handle)?
            .arrive(lease, endpoint)
            .map_err(Refusal::Wave)
    }

    pub fn publish_compute(&mut self, handle: &WaveHandle) -> Result<ComputeCommit, Refusal> {
        self.wave_mut(handle)?
            .publish_compute()
            .map_err(Refusal::Wave)
    }

    /// A stale first effect cannot be cancelled by an earlier effect. Abort
    /// permanently instead of leaving the run in an unnamed no-progress state.
    pub fn grant_effect(
        &mut self,
        handle: &WaveHandle,
        current: TaskIncarnation,
    ) -> Result<EffectLease, Refusal> {
        match self.wave_mut(handle)?.grant_effect(current) {
            Err(WaveRefusal::StaleIncarnation { expected, actual }) => {
                let reason = self.abort(AbortReason::StaleIncarnation { expected, actual });
                Err(Refusal::Aborted(reason))
            }
            result => result.map_err(Refusal::Wave),
        }
    }

    pub fn complete_terminal(
        &mut self,
        handle: &WaveHandle,
        lease: &EffectLease,
    ) -> Result<(), Refusal> {
        self.wave_mut(handle)?
            .complete_terminal(lease)
            .map_err(Refusal::Wave)
    }

    pub fn retain_external(
        &mut self,
        handle: &WaveHandle,
        lease: &EffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        self.wave_mut(handle)?
            .retain_external(lease, obligation)
            .map_err(Refusal::Wave)
    }

    pub fn complete_external(
        &mut self,
        handle: &WaveHandle,
        lease: &EffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        self.wave_mut(handle)?
            .complete_external(lease, obligation)
            .map_err(Refusal::Wave)
    }

    pub fn commit_effect(
        &mut self,
        handle: &WaveHandle,
        lease: &EffectLease,
        charge_nanos: u64,
    ) -> Result<LogicalTime, Refusal> {
        self.wave_mut(handle)?
            .commit_effect(lease, charge_nanos)
            .map_err(Refusal::Wave)
    }

    pub fn cancel_effect(
        &mut self,
        handle: &WaveHandle,
        cause: &EffectLease,
        segment: SegmentId,
        reason: Cancellation,
    ) -> Result<ExternalObligation, Refusal> {
        self.wave_mut(handle)?
            .cancel_effect(cause, segment, reason)
            .map_err(Refusal::Wave)
    }

    /// Release custody only after every exact endpoint and effect has resolved.
    pub fn finish_wave(&mut self, handle: &WaveHandle) -> Result<LogicalTime, Refusal> {
        let wave = self.wave_mut(handle)?;
        if wave.phase() != Phase::Complete {
            return Err(Refusal::IncompleteWave(wave.phase()));
        }
        let time = wave.committed_time();
        self.committed_time = time;
        self.active = None;
        Ok(time)
    }

    fn serial_mut(&mut self, lease: &SerialEffectLease) -> Result<&mut SerialEffect, Refusal> {
        self.require_live()?;
        if lease.authority != self.authority {
            return Err(Refusal::ForeignHandle);
        }
        match &mut self.active {
            Some(Active::Serial(serial))
                if serial.epoch == lease.epoch && serial.owner == lease.owner =>
            {
                Ok(serial)
            }
            _ => Err(Refusal::NoMatchingSerialEffect),
        }
    }

    /// Retain exact external custody, including completion awaiting readmission.
    pub fn retain_serial_external(
        &mut self,
        lease: &SerialEffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        let serial = self.serial_mut(lease)?;
        if serial.obligations.contains(&obligation)
            || serial.retired_obligations.contains(&obligation)
        {
            return Err(Refusal::DuplicateObligation(obligation));
        }
        serial.obligations.push(obligation);
        Ok(())
    }

    pub fn complete_serial_external(
        &mut self,
        lease: &SerialEffectLease,
        obligation: ExternalObligation,
    ) -> Result<(), Refusal> {
        let serial = self.serial_mut(lease)?;
        let index = serial
            .obligations
            .iter()
            .position(|pending| *pending == obligation)
            .ok_or(Refusal::UnknownObligation(obligation))?;
        serial.obligations.remove(index);
        serial.retired_obligations.push(obligation);
        Ok(())
    }

    /// Acknowledge the actual serial effect's completion and exact charge. The
    /// future adapter must retain every external operation before starting it;
    /// an empty vector is not evidence that unreported physical work finished.
    pub fn finish_serial(
        &mut self,
        lease: &SerialEffectLease,
        charge_nanos: u64,
    ) -> Result<LogicalTime, Refusal> {
        let serial = self.serial_mut(lease)?;
        if !serial.obligations.is_empty() {
            return Err(Refusal::OutstandingObligations(serial.obligations.clone()));
        }
        let nanos = self
            .committed_time
            .as_nanos()
            .checked_add(charge_nanos)
            .ok_or(Refusal::ClockOverflow)?;
        self.committed_time = LogicalTime::from_nanos(nanos);
        self.active = None;
        Ok(self.committed_time)
    }
}

#[cfg(test)]
mod tests {
    use reverie::MappingBacking;
    use reverie::MappingFact;
    use reverie::MemoryMap;

    use super::*;
    use crate::futex::MmId;
    use crate::parallelism::admission::UnprovenMechanism;
    use crate::parallelism::closed_wave::ComputeProgress;
    use crate::parallelism::closed_wave::EndpointKind;
    use crate::parallelism::closed_wave::ObligationKind;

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

    fn controller() -> RunProtocol {
        RunProtocol::new(LogicalTime::from_nanos(1_003))
    }

    /// Explicitly synthetic admission for model state-machine tests. This mint
    /// exists only in this private cfg(test) module, never in the public API.
    fn synthetic_permit(run: &RunProtocol, members: Vec<Member>) -> AdmissionPermit {
        AdmissionPermit {
            epoch: run.census_epoch().unwrap(),
            members,
        }
    }

    fn width(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn endpoint(nanos: u64) -> Endpoint {
        Endpoint {
            kind: EndpointKind::Syscall,
            progress: ComputeProgress { rcbs: 11, nanos },
        }
    }

    fn obligation(sequence: u64) -> ExternalObligation {
        ExternalObligation {
            owner: member(1).segment,
            sequence,
            kind: ObligationKind::NativeOperation,
        }
    }

    fn refuses_without_change<T: fmt::Debug>(
        run: &mut RunProtocol,
        expected: Refusal,
        operation: impl FnOnce(&mut RunProtocol) -> Result<T, Refusal>,
    ) {
        let before = format!("{run:?}");
        assert_eq!(operation(run).unwrap_err(), expected);
        assert_eq!(format!("{run:?}"), before);
    }

    fn stage_one_effect(run: &mut RunProtocol) -> (WaveHandle, ComputeLease, EffectLease) {
        let permit = synthetic_permit(run, vec![member(1)]);
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
        run.arrive(&handle, &compute, endpoint(37)).unwrap();
        run.publish_compute(&handle).unwrap();
        let effect = run.grant_effect(&handle, member(1).segment.task).unwrap();
        (handle, compute, effect)
    }

    #[test]
    fn production_admission_computes_and_preserves_every_named_refusal() {
        let mut run = controller();
        let members = [member(8), member(3)];
        let tasks: Vec<_> = members
            .iter()
            .map(|member| admission::TaskCensus {
                owner: admission::Member {
                    tid: member.segment.task.tid,
                    mm: member.segment.task.mm,
                },
                map: MemoryMap::new(
                    vec![
                        MappingFact::new(0x1000, 0x2000, 3, false, 0, MappingBacking::Anonymous)
                            .unwrap(),
                    ],
                    true,
                ),
            })
            .collect();
        let candidates: Vec<_> = members
            .iter()
            .map(|member| Candidate {
                segment: member.segment,
                rcb_budget: member.rcb_budget,
            })
            .collect();
        let epoch = run.census_epoch().unwrap();
        let expected: Vec<_> = [
            UnprovenMechanism::Interception,
            UnprovenMechanism::CpuIdentity,
            UnprovenMechanism::BootstrapReferences,
            UnprovenMechanism::NonMemberCustody,
            UnprovenMechanism::AsyncIo,
            UnprovenMechanism::DeviceWrites,
            UnprovenMechanism::Userfaultfd,
            UnprovenMechanism::ExternalWriters,
            UnprovenMechanism::BackgroundOperations,
            UnprovenMechanism::SerialDeadlinePhase,
            UnprovenMechanism::TerminalCleanup,
            UnprovenMechanism::Rseq,
            UnprovenMechanism::Instrumentation,
        ]
        .into_iter()
        .map(admission::Refusal::Mechanism)
        .collect();
        refuses_without_change(&mut run, Refusal::Admission(expected), |run| {
            run.admit(
                Census {
                    epoch,
                    tasks: &tasks,
                },
                &candidates,
            )
        });
        assert_eq!(run.custody(), None);

        let epoch = run.census_epoch().unwrap();
        let denied = run
            .admit(Census { epoch, tasks: &[] }, &candidates)
            .unwrap_err();
        let Refusal::Admission(refusals) = denied else {
            panic!("named admission refusal")
        };
        assert!(refusals.contains(&admission::Refusal::MissingTask(
            members[0].segment.task.tid
        )));
    }

    #[test]
    fn one_run_excludes_second_waves_and_serial_effects_through_wave_completion() {
        let mut run = controller();
        let members = vec![member(8), member(3)];
        let permit = synthetic_permit(&run, members.clone());
        let second = synthetic_permit(&run, vec![member(1)]);
        let old_epoch = run.census_epoch().unwrap();
        let handle = run.begin_wave(permit).unwrap();
        assert_eq!(run.epoch, old_epoch.sequence() + 1);
        assert_eq!(
            run.active_wave()
                .unwrap()
                .members()
                .copied()
                .collect::<Vec<_>>(),
            members
        );
        let blocked = Refusal::Active(Custody::Wave(handle.id()));
        refuses_without_change(&mut run, blocked.clone(), |run| run.begin_wave(second));
        refuses_without_change(&mut run, blocked.clone(), |run| {
            run.admit(
                Census {
                    epoch: old_epoch,
                    tasks: &[],
                },
                &[],
            )
        });
        refuses_without_change(&mut run, blocked.clone(), |run| run.census_epoch());
        let compute = run.grant_compute(&handle, width(2)).unwrap();
        refuses_without_change(&mut run, blocked.clone(), |run| {
            run.begin_serial(member(9).segment.task)
        });
        run.arrive(&handle, &compute[1], endpoint(48)).unwrap();
        run.arrive(&handle, &compute[0], endpoint(37)).unwrap();
        let published = run.publish_compute(&handle).unwrap();
        assert_eq!(published.time, LogicalTime::from_nanos(1_088));
        assert_eq!(
            published
                .contributions
                .iter()
                .map(|(segment, _)| *segment)
                .collect::<Vec<_>>(),
            members
                .iter()
                .map(|member| member.segment)
                .collect::<Vec<_>>()
        );
        for member in &members {
            assert_eq!(
                run.active_wave().unwrap().next_effect(),
                Some(member.segment)
            );
            let effect = run.grant_effect(&handle, member.segment.task).unwrap();
            refuses_without_change(&mut run, blocked.clone(), |run| {
                run.begin_serial(member.segment.task)
            });
            run.commit_effect(&handle, &effect, 7).unwrap();
        }
        assert_eq!(run.active_wave().unwrap().phase(), Phase::Complete);
        refuses_without_change(&mut run, blocked, |run| {
            run.begin_serial(member(9).segment.task)
        });
        assert_eq!(
            run.finish_wave(&handle).unwrap(),
            LogicalTime::from_nanos(1_102)
        );
        let serial = run.begin_serial(member(9).segment.task).unwrap();
        assert_eq!(
            run.finish_serial(&serial, 11).unwrap(),
            LogicalTime::from_nanos(1_113)
        );
    }

    #[test]
    fn permits_and_censuses_are_run_bound_and_invalidated_by_wave_or_serial_start() {
        let mut run = controller();
        let other = controller();
        let foreign = synthetic_permit(&other, vec![member(1)]);
        refuses_without_change(&mut run, Refusal::ForeignEpoch, |run| {
            run.begin_wave(foreign)
        });
        let foreign_epoch = other.census_epoch().unwrap();
        refuses_without_change(&mut run, Refusal::ForeignEpoch, |run| {
            run.admit(
                Census {
                    epoch: foreign_epoch,
                    tasks: &[],
                },
                &[],
            )
        });
        let stale = synthetic_permit(&run, vec![member(1)]);
        let census = run.census_epoch().unwrap();
        let (handle, old_compute, effect) = stage_one_effect(&mut run);
        run.commit_effect(&handle, &effect, 7).unwrap();
        run.finish_wave(&handle).unwrap();
        let stale_epoch = Refusal::StaleEpoch {
            expected: 1,
            actual: 0,
        };
        refuses_without_change(&mut run, stale_epoch.clone(), |run| run.begin_wave(stale));
        refuses_without_change(&mut run, stale_epoch, |run| {
            run.admit(
                Census {
                    epoch: census,
                    tasks: &[],
                },
                &[],
            )
        });
        let stale = synthetic_permit(&run, vec![member(1)]);
        let serial = run.begin_serial(member(2).segment.task).unwrap();
        assert_eq!(run.epoch, 2);
        let blocked = Refusal::Active(run.custody().unwrap());
        refuses_without_change(&mut run, blocked.clone(), |run| {
            run.begin_serial(member(3).segment.task)
        });
        refuses_without_change(&mut run, Refusal::NoMatchingWave, |run| {
            run.grant_compute(&handle, width(1))
        });
        run.finish_serial(&serial, 3).unwrap();
        refuses_without_change(
            &mut run,
            Refusal::StaleEpoch {
                expected: 2,
                actual: 1,
            },
            |run| run.begin_wave(stale),
        );
        let next = synthetic_permit(&run, vec![member(1)]);
        let next_handle = run.begin_wave(next).unwrap();
        refuses_without_change(&mut run, Refusal::NoMatchingWave, |run| {
            run.grant_compute(&handle, width(1))
        });
        run.grant_compute(&next_handle, width(1)).unwrap();
        refuses_without_change(&mut run, Refusal::Wave(WaveRefusal::ForeignLease), |run| {
            run.arrive(&next_handle, &old_compute, endpoint(37))
        });
    }

    #[test]
    fn dropping_compute_effect_wave_or_serial_handles_never_releases_custody() {
        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1)]);
        let handle = run.begin_wave(permit).unwrap();
        drop(run.grant_compute(&handle, width(1)).unwrap());
        let retained = run.custody().unwrap();
        drop(handle);
        refuses_without_change(&mut run, Refusal::Active(retained), |run| {
            run.begin_serial(member(2).segment.task)
        });
        assert_eq!(run.active_wave().unwrap().phase(), Phase::Compute);

        let mut run = controller();
        let (handle, _, effect) = stage_one_effect(&mut run);
        run.retain_external(&handle, &effect, obligation(1))
            .unwrap();
        drop(effect);
        refuses_without_change(&mut run, Refusal::IncompleteWave(Phase::Effects), |run| {
            run.finish_wave(&handle)
        });
        refuses_without_change(
            &mut run,
            Refusal::Wave(WaveRefusal::EffectAlreadyRunning(member(1).segment)),
            |run| run.grant_effect(&handle, member(1).segment.task),
        );
        let retained = run.custody().unwrap();
        drop(handle);
        refuses_without_change(&mut run, Refusal::Active(retained), |run| {
            run.begin_serial(member(2).segment.task)
        });

        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1)]);
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        run.retain_serial_external(&serial, obligation(1)).unwrap();
        let retained = run.custody().unwrap();
        drop(serial);
        refuses_without_change(&mut run, Refusal::Active(retained), |run| {
            run.begin_wave(permit)
        });
    }

    #[test]
    fn serial_external_custody_rejects_duplicate_stale_and_reused_identities() {
        let mut run = controller();
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        let first = obligation(1);
        run.retain_serial_external(&serial, first).unwrap();
        refuses_without_change(&mut run, Refusal::DuplicateObligation(first), |run| {
            run.retain_serial_external(&serial, first)
        });
        let mut stale = first;
        stale.owner.task.generation += 1;
        refuses_without_change(&mut run, Refusal::UnknownObligation(stale), |run| {
            run.complete_serial_external(&serial, stale)
        });
        refuses_without_change(
            &mut run,
            Refusal::OutstandingObligations(vec![first]),
            |run| run.finish_serial(&serial, 19),
        );
        run.complete_serial_external(&serial, first).unwrap();
        refuses_without_change(&mut run, Refusal::DuplicateObligation(first), |run| {
            run.retain_serial_external(&serial, first)
        });
        let replacement = obligation(2);
        run.retain_serial_external(&serial, replacement).unwrap();
        refuses_without_change(&mut run, Refusal::UnknownObligation(first), |run| {
            run.complete_serial_external(&serial, first)
        });
        refuses_without_change(
            &mut run,
            Refusal::OutstandingObligations(vec![replacement]),
            |run| run.finish_serial(&serial, 19),
        );
        run.complete_serial_external(&serial, replacement).unwrap();
        assert_eq!(
            run.finish_serial(&serial, 19).unwrap(),
            LogicalTime::from_nanos(1_022)
        );

        let current = run.begin_serial(member(1).segment.task).unwrap();
        refuses_without_change(&mut run, Refusal::NoMatchingSerialEffect, |run| {
            run.finish_serial(&serial, 19)
        });
        let mut other = controller();
        let foreign = other.begin_serial(member(1).segment.task).unwrap();
        refuses_without_change(&mut run, Refusal::ForeignHandle, |run| {
            run.finish_serial(&foreign, 19)
        });
        run.finish_serial(&current, 1).unwrap();
    }

    #[test]
    fn missing_endpoint_abort_preserves_active_computation_and_never_manufactures_progress() {
        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1), member(2)]);
        let unused = synthetic_permit(&run, vec![member(3)]);
        let old_epoch = run.census_epoch().unwrap();
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(2)).unwrap();
        run.arrive(&handle, &compute[0], endpoint(37)).unwrap();
        assert_eq!(
            run.publish_compute(&handle),
            Err(Refusal::Wave(WaveRefusal::IncompleteBarrier(vec![
                member(2).segment
            ])))
        );
        let wave_before = format!("{:?}", run.active_wave());
        let reason = AbortReason::MissingEndpoint(member(2).segment);
        assert_eq!(reason.name(), "parallel-endpoint-missing");
        assert_eq!(run.abort(reason.clone()), reason);
        assert_eq!(run.abort(AbortReason::BackendFailure), reason);
        assert_eq!(format!("{:?}", run.active_wave()), wave_before);
        let denied = Refusal::Aborted(reason.clone());
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.arrive(&handle, &compute[1], endpoint(48))
        });
        refuses_without_change(&mut run, denied.clone(), |run| run.publish_compute(&handle));
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.grant_compute(&handle, width(2))
        });
        refuses_without_change(&mut run, denied.clone(), |run| run.finish_wave(&handle));
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.begin_serial(member(3).segment.task)
        });
        refuses_without_change(&mut run, denied.clone(), |run| run.begin_wave(unused));
        refuses_without_change(&mut run, denied, |run| {
            run.admit(
                Census {
                    epoch: old_epoch,
                    tasks: &[],
                },
                &[],
            )
        });
        assert_eq!(run.abort_reason(), Some(&reason));
        assert_eq!(run.committed_time(), LogicalTime::from_nanos(1_003));
    }

    #[test]
    fn stale_first_effect_causes_named_permanent_abort_with_staged_work_retained() {
        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1)]);
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
        run.arrive(&handle, &compute, endpoint(37)).unwrap();
        let time = run.publish_compute(&handle).unwrap().time;
        let mut replacement = member(1).segment.task;
        replacement.generation += 1;
        let reason = AbortReason::StaleIncarnation {
            expected: member(1).segment.task,
            actual: replacement,
        };
        assert_eq!(reason.name(), "parallel-stale-incarnation");
        let wave_before = format!("{:?}", run.active_wave());
        assert_eq!(
            run.grant_effect(&handle, replacement),
            Err(Refusal::Aborted(reason.clone()))
        );
        assert_eq!(format!("{:?}", run.active_wave()), wave_before);
        refuses_without_change(&mut run, Refusal::Aborted(reason.clone()), |run| {
            run.grant_effect(&handle, member(1).segment.task)
        });
        refuses_without_change(&mut run, Refusal::Aborted(reason), |run| {
            run.finish_wave(&handle)
        });
        assert_eq!(
            run.active_wave().unwrap().next_effect(),
            Some(member(1).segment)
        );
        assert_eq!(run.committed_time(), time);
    }

    #[test]
    fn backend_failure_retains_effect_and_serial_obligations_and_refuses_acknowledgements() {
        let mut run = controller();
        let (handle, _, effect) = stage_one_effect(&mut run);
        let pending = obligation(1);
        run.retain_external(&handle, &effect, pending).unwrap();
        let wave_before = format!("{:?}", run.active_wave());
        let reason = AbortReason::BackendFailure;
        assert_eq!(reason.name(), "parallel-backend-failed");
        run.abort(reason.clone());
        let denied = Refusal::Aborted(reason.clone());
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.complete_external(&handle, &effect, pending)
        });
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.commit_effect(&handle, &effect, 9)
        });
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.complete_terminal(&handle, &effect)
        });
        refuses_without_change(&mut run, denied.clone(), |run| run.finish_wave(&handle));
        assert_eq!(format!("{:?}", run.active_wave()), wave_before);

        let mut run = controller();
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        run.retain_serial_external(&serial, pending).unwrap();
        let retained = run.custody();
        run.abort(reason);
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.complete_serial_external(&serial, pending)
        });
        refuses_without_change(&mut run, denied.clone(), |run| {
            run.finish_serial(&serial, 9)
        });
        refuses_without_change(&mut run, denied, |run| {
            run.begin_serial(member(2).segment.task)
        });
        assert_eq!(run.custody(), retained);
        assert_eq!(run.committed_time(), LogicalTime::from_nanos(1_003));
    }

    #[test]
    fn checked_epoch_and_clock_overflow_refuse_without_mutation_or_release() {
        let mut run = controller();
        run.epoch = u64::MAX;
        let permit = synthetic_permit(&run, vec![member(1)]);
        refuses_without_change(&mut run, Refusal::EpochExhausted, |run| {
            run.begin_wave(permit)
        });
        refuses_without_change(&mut run, Refusal::EpochExhausted, |run| {
            run.begin_serial(member(1).segment.task)
        });

        let mut run = RunProtocol::new(LogicalTime::from_nanos(u64::MAX));
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        refuses_without_change(&mut run, Refusal::ClockOverflow, |run| {
            run.finish_serial(&serial, 1)
        });
        assert!(run.custody().is_some());
    }
}
