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
//! through it. Collection binds owned observations before invoking their
//! observers and excludes model grants until collection finishes. Observers
//! can still return cached facts; physical freshness remains unproved. The
//! adapter must retain every task and external writer, report missing endpoints
//! and backend failure. Compute charges are derived from frozen clock histories,
//! but the adapter must supply the actual stopped clock, installed factor and
//! backend counter origin, then publish the entire transaction exactly once.
//! A later clock cannot fall below this model's own published compute clock
//! for that task lifetime. This floor excludes serial/effect clocks the model
//! never receives; its epoch and arithmetic do not prove physical freshness.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use reverie::FactError;
use reverie::MemoryMap;

use super::admission;
use super::closed_wave::Cancellation;
use super::closed_wave::ClosedWave;
use super::closed_wave::ComputeCommit;
use super::closed_wave::ComputeLease;
use super::closed_wave::DomainId;
use super::closed_wave::EffectLease;
use super::closed_wave::EndpointObservation;
use super::closed_wave::ExternalObligation;
use super::closed_wave::FrozenClock;
use super::closed_wave::Member;
use super::closed_wave::Phase;
use super::closed_wave::Refusal as WaveRefusal;
use super::closed_wave::SegmentId;
use super::closed_wave::TaskIncarnation;
use super::closed_wave::WaveId;
use crate::pid::DetTid;
use crate::time::DetTime;
use crate::time::LogicalTime;
use crate::time::RcbAccounting;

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

#[derive(Clone, Debug, Eq, PartialEq)]
struct CensusEpoch {
    authority: Authority,
    sequence: u64,
}

/// A proposed segment and its exact branch budget, in scheduler-selected order.
/// Sharing domains are derived by admission, never supplied by this caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub segment: SegmentId,
    pub rcb_budget: NonZeroU64,
}

/// Owned observations bound before collection. This cannot be cloned,
/// reconstructed or relabeled with a later epoch. It does not prove an
/// observer reread the backend or retained physical stopped custody.
#[derive(Debug)]
pub struct CensusSnapshot {
    epoch: CensusEpoch,
    tasks: Vec<admission::TaskCensus>,
    clocks: Vec<(SegmentId, FrozenClock)>,
    outstanding: Vec<ExternalObligation>,
}

impl CensusSnapshot {
    /// Retain the exact reported external inventory, including after refusal.
    /// An empty inventory does not prove that no physical work was omitted.
    pub fn outstanding(&self) -> &[ExternalObligation] {
        &self.outstanding
    }
}

/// Exclusive model custody while observers collect a census. Completion owns
/// the observations and requires an external-work inventory, including work
/// started before this controller existed. Backend freshness remains open.
pub struct CensusCollector<'run> {
    run: &'run mut RunProtocol,
    epoch: CensusEpoch,
    tasks: Vec<admission::TaskCensus>,
    clocks: Vec<(SegmentId, FrozenClock)>,
}

/// Caller-supplied model observation of a settled serial boundary. The backend
/// counter starts independently of inherited logical history. The observer must
/// supply the installed accounting mode, including Disabled for no_rcb_time.
/// ClockProvenance still refuses physical freshness and settled-cut claims.
#[derive(Clone, Debug)]
pub struct ClockObservation {
    pub clock: DetTime,
    pub accounting: RcbAccounting,
    pub backend_counter: u64,
}

impl CensusCollector<'_> {
    /// Invoke the map observer after binding this collection to its run epoch.
    /// A closure can return cached facts, which CensusFreshness still refuses.
    pub fn observe_task(
        &mut self,
        owner: admission::Member,
        observe: impl FnOnce() -> Result<MemoryMap, FactError>,
    ) {
        self.tasks.push(admission::TaskCensus {
            owner,
            map: observe(),
        });
    }

    /// Capture the clock after binding this collection to the run epoch and
    /// before any compute lease exists. Duplicate segment captures are refused;
    /// neither a later observation nor a different incarnation can replace it.
    pub fn observe_clock(
        &mut self,
        segment: SegmentId,
        observe: impl FnOnce() -> ClockObservation,
    ) -> Result<(), Refusal> {
        if self.clocks.iter().any(|(observed, _)| *observed == segment) {
            return Err(Refusal::Wave(WaveRefusal::DuplicateClock(segment)));
        }
        let observation = observe();
        observation
            .clock
            .checked_rcb_advance(0, observation.accounting)
            .map_err(|error| Refusal::Wave(WaveRefusal::ClockProgress { segment, error }))?;
        self.run
            .check_published_clock(segment, observation.clock.as_nanos())?;
        self.clocks.push((
            segment,
            FrozenClock {
                clock: observation.clock,
                accounting: observation.accounting,
                backend_counter_origin: observation.backend_counter,
            },
        ));
        Ok(())
    }

    /// Invoke the mandatory external-work observer before releasing collection
    /// custody. The resulting snapshot has no public restamping operation.
    pub fn finish(
        self,
        observe_external: impl FnOnce() -> Vec<ExternalObligation>,
    ) -> CensusSnapshot {
        // Keep the exclusive borrow through the final observer invocation.
        let outstanding = observe_external();
        let Self {
            run,
            epoch,
            tasks,
            clocks,
        } = self;
        let _retained_custody = run;
        CensusSnapshot {
            epoch,
            tasks,
            clocks,
            outstanding,
        }
    }
}

/// Diagnostic map refusals and domain derivation from the same inspection used
/// by admission. Missing domains stay missing; this is not an execution permit.
#[derive(Debug)]
pub struct CensusInspection {
    report: admission::Report,
    ordered_domains: Vec<Option<DomainId>>,
}

impl CensusInspection {
    pub fn report(&self) -> &admission::Report {
        &self.report
    }

    /// Domains in candidate order, including None for a missing observation.
    pub fn ordered_domains(&self) -> &[Option<DomainId>] {
        &self.ordered_domains
    }
}

/// Opaque, single-use admission bound to a run, epoch and exact ordered members.
/// Only `RunProtocol::admit` constructs this in production, and that path
/// currently always refuses. This permit cannot be cloned or reconstructed.
#[derive(Debug)]
pub struct AdmissionPermit {
    epoch: CensusEpoch,
    members: Vec<Member>,
    clocks: Vec<(SegmentId, FrozenClock)>,
    outstanding: Vec<ExternalObligation>,
}

impl AdmissionPermit {
    pub(super) fn into_parts(
        self,
    ) -> (
        Vec<Member>,
        Vec<(SegmentId, FrozenClock)>,
        Vec<ExternalObligation>,
    ) {
        (self.members, self.clocks, self.outstanding)
    }
}

/// A handle's drop is permanent evidence of abandonment, never a release.
/// Each grant has its own marker, so dropping a completed handle cannot poison
/// a later grant. The marker is host-only and never enters recordings.
#[derive(Clone)]
struct HandleLifetime(Arc<AtomicBool>);

impl HandleLifetime {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    fn abandon(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn abandoned(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl fmt::Debug for HandleLifetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandleLifetime")
            .field("abandoned", &self.abandoned())
            .finish()
    }
}

impl PartialEq for HandleLifetime {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HandleLifetime {}

/// A reference to controller-owned wave custody, not ownership of the wave.
/// Dropping this handle cannot make another wave or serial effect admissible.
#[derive(Debug)]
pub struct WaveHandle {
    authority: Authority,
    id: WaveId,
    lifetime: HandleLifetime,
}

impl Drop for WaveHandle {
    fn drop(&mut self) {
        self.lifetime.abandon();
    }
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
    lifetime: HandleLifetime,
}

impl Drop for SerialEffectLease {
    fn drop(&mut self) {
        self.lifetime.abandon();
    }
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
    OrphanedHandle(Custody),
}

impl AbortReason {
    /// Stable refusal name for the terminal run state.
    pub fn name(&self) -> &'static str {
        match self {
            Self::MissingEndpoint(_) => "parallel-endpoint-missing",
            Self::StaleIncarnation { .. } => "parallel-stale-incarnation",
            Self::BackendFailure => "parallel-backend-failed",
            Self::OrphanedHandle(_) => "parallel-handle-abandoned",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    Active(Custody),
    Aborted(AbortReason),
    ForeignEpoch,
    StaleEpoch {
        expected: u64,
        actual: u64,
    },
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
    ClockBelowPublished {
        segment: SegmentId,
        observed: LogicalTime,
        published: LogicalTime,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::Aborted(reason) = self {
            write!(f, "{}: {reason:?}", reason.name())
        } else if let Self::ClockBelowPublished { .. } = self {
            write!(f, "parallel-clock-floor-regression: {self:?}")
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
    lifetime: HandleLifetime,
}

#[derive(Debug, Eq, PartialEq)]
enum Active {
    Wave {
        wave: ClosedWave,
        lifetime: HandleLifetime,
    },
    Serial(SerialEffect),
}

/// Sole owner of this model run's active wave or serial effect. It is neither
/// cloneable nor a backend integration. There is no mutable wave accessor.
#[derive(Debug, Eq, PartialEq)]
pub struct RunProtocol {
    authority: Authority,
    epoch: u64,
    committed_time: LogicalTime,
    // Task lifetime, not segment or MM: an exec within the same lifetime must
    // retain its clock, while a reused TID with a new generation is distinct.
    // Authenticating generations and transferring a nonleader exec's identity
    // remain the adapter's ClockProvenance obligation. Retain old lifetimes so
    // a stale identity cannot erase its already published floor.
    published_compute_clocks: BTreeMap<(DetTid, u64), LogicalTime>,
    active: Option<Active>,
    aborted: Option<AbortReason>,
}

impl RunProtocol {
    pub fn new(committed_time: LogicalTime) -> Self {
        Self {
            authority: Authority(Arc::new(())),
            epoch: 0,
            committed_time,
            published_compute_clocks: BTreeMap::new(),
            active: None,
            aborted: None,
        }
    }

    pub fn custody(&self) -> Option<Custody> {
        self.active.as_ref().map(|active| match active {
            Active::Wave { wave, .. } => Custody::Wave(wave.id()),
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
            Some(Active::Wave { wave, .. }) => Some(wave),
            _ => None,
        }
    }

    pub fn committed_time(&self) -> LogicalTime {
        self.active_wave()
            .map_or(self.committed_time, ClosedWave::committed_time)
    }

    pub fn abort_reason(&self) -> Option<AbortReason> {
        self.aborted.clone().or_else(|| {
            let (lifetime, custody) = match self.active.as_ref()? {
                Active::Wave { wave, lifetime } => (lifetime, Custody::Wave(wave.id())),
                Active::Serial(serial) => (
                    &serial.lifetime,
                    Custody::Serial {
                        owner: serial.owner,
                        epoch: serial.epoch,
                    },
                ),
            };
            lifetime
                .abandoned()
                .then_some(AbortReason::OrphanedHandle(custody))
        })
    }

    /// Permanently refuse the run while preserving its active custody and all
    /// endpoint/obligation diagnostics. The caller must report physical loss;
    /// this pure model neither detects it nor manufactures an endpoint.
    pub fn abort(&mut self, reason: AbortReason) -> AbortReason {
        let first = self.abort_reason().unwrap_or(reason);
        self.aborted.get_or_insert(first).clone()
    }

    fn require_live(&self) -> Result<(), Refusal> {
        match self.abort_reason() {
            Some(reason) => Err(Refusal::Aborted(reason)),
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

    fn current_epoch(&self) -> Result<CensusEpoch, Refusal> {
        self.require_idle()?;
        Ok(CensusEpoch {
            authority: self.authority.clone(),
            sequence: self.epoch,
        })
    }

    /// Compare only to clocks returned by successful model compute barriers.
    /// Serial/effect charges are global caller-supplied numbers; they provide
    /// no per-task clock update, so this floor cannot certify those histories.
    fn check_published_clock(
        &self,
        segment: SegmentId,
        observed: LogicalTime,
    ) -> Result<(), Refusal> {
        if let Some(&published) = self
            .published_compute_clocks
            .get(&(segment.task.tid, segment.task.generation))
            && observed < published
        {
            return Err(Refusal::ClockBelowPublished {
                segment,
                observed,
                published,
            });
        }
        Ok(())
    }

    /// Bind collection before any observer is invoked. The collector's exclusive
    /// borrow excludes this controller's grants until collection finishes.
    /// Actual kernel-map freshness and stopped custody remain unproved.
    pub fn begin_census(&mut self) -> Result<CensusCollector<'_>, Refusal> {
        let epoch = self.current_epoch()?;
        Ok(CensusCollector {
            run: self,
            epoch,
            tasks: Vec::new(),
            clocks: Vec::new(),
        })
    }

    /// Inspect supplied map facts and derive domains even when admission is refused.
    /// The snapshot's contents and epoch cannot be replaced by this caller.
    pub fn inspect_census(
        &self,
        census: &CensusSnapshot,
        candidates: &[Candidate],
    ) -> Result<CensusInspection, Refusal> {
        self.require_idle()?;
        self.check_epoch(&census.epoch)?;
        let selected: Vec<_> = candidates
            .iter()
            .map(|candidate| admission::Member {
                tid: candidate.segment.task.tid,
                mm: candidate.segment.task.mm,
            })
            .collect();
        let report = admission::inspect(&census.tasks, &selected);
        let ordered_domains = candidates
            .iter()
            .map(|candidate| {
                report
                    .domain(candidate.segment.task.tid)
                    .map(|domain| DomainId(domain.as_raw() as u64))
            })
            .collect();
        Ok(CensusInspection {
            report,
            ordered_domains,
        })
    }

    /// Check reported external work before map admission, including operations
    /// started before this controller. All mechanism obligations remain required;
    /// an empty inventory does not prove no physical operation was omitted.
    /// Refusal preserves the owned snapshot for diagnostics and inspection.
    pub fn admit(
        &self,
        census: &CensusSnapshot,
        candidates: &[Candidate],
    ) -> Result<AdmissionPermit, Refusal> {
        self.require_idle()?;
        self.check_epoch(&census.epoch)?;
        if !census.outstanding.is_empty() {
            return Err(Refusal::OutstandingObligations(census.outstanding.clone()));
        }
        let inspection = self.inspect_census(census, candidates)?;
        if inspection.report.require_admission().is_err() {
            return Err(Refusal::Admission(inspection.report.refusals().to_vec()));
        }
        let members = candidates
            .iter()
            .zip(inspection.ordered_domains)
            .map(|(candidate, domain)| {
                Ok(Member {
                    segment: candidate.segment,
                    domain: domain.ok_or(Refusal::MissingDomain(candidate.segment.task.tid))?,
                    rcb_budget: candidate.rcb_budget,
                })
            })
            .collect::<Result<_, Refusal>>()?;
        Ok(AdmissionPermit {
            epoch: census.epoch.clone(),
            members,
            clocks: census.clocks.clone(),
            outstanding: census.outstanding.clone(),
        })
    }

    /// Consume a permit without changing its members, domains or budgets.
    /// Reject clocks below this model's prior compute publications before
    /// activation; then advance the epoch before any lease can be granted.
    pub fn begin_wave(&mut self, permit: AdmissionPermit) -> Result<WaveHandle, Refusal> {
        self.require_idle()?;
        self.check_epoch(&permit.epoch)?;
        let epoch = self.next_epoch()?;
        let id = WaveId(epoch);
        let wave =
            ClosedWave::from_admission(permit, id, self.committed_time).map_err(Refusal::Wave)?;
        for (segment, clock) in wave.initial_clocks() {
            self.check_published_clock(segment, clock)?;
        }
        self.epoch = epoch;
        let lifetime = HandleLifetime::new();
        self.active = Some(Active::Wave {
            wave,
            lifetime: lifetime.clone(),
        });
        Ok(WaveHandle {
            authority: self.authority.clone(),
            id,
            lifetime,
        })
    }

    /// Retain one serial effect and invalidate every earlier census/permit.
    pub fn begin_serial(&mut self, owner: TaskIncarnation) -> Result<SerialEffectLease, Refusal> {
        self.require_idle()?;
        let epoch = self.next_epoch()?;
        let lifetime = HandleLifetime::new();
        self.active = Some(Active::Serial(SerialEffect {
            epoch,
            owner,
            obligations: Vec::new(),
            retired_obligations: Vec::new(),
            lifetime: lifetime.clone(),
        }));
        self.epoch = epoch;
        Ok(SerialEffectLease {
            authority: self.authority.clone(),
            epoch,
            owner,
            lifetime,
        })
    }

    fn wave_mut(&mut self, handle: &WaveHandle) -> Result<&mut ClosedWave, Refusal> {
        self.require_live()?;
        if handle.authority != self.authority {
            return Err(Refusal::ForeignHandle);
        }
        match &mut self.active {
            Some(Active::Wave { wave, .. }) if wave.id() == handle.id => Ok(wave),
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
        observation: EndpointObservation,
    ) -> Result<(), Refusal> {
        self.wave_mut(handle)?
            .arrive(lease, observation)
            .map_err(Refusal::Wave)
    }

    pub fn publish_compute(&mut self, handle: &WaveHandle) -> Result<ComputeCommit, Refusal> {
        let commit = self
            .wave_mut(handle)?
            .publish_compute()
            .map_err(Refusal::Wave)?;
        // No floor changes on an incomplete or overflowing barrier. Capture
        // these publications before returning mutable owned output to callers.
        // Cancellation of a later effect does not undo its published compute.
        for (segment, advance) in &commit.clocks {
            self.published_compute_clocks.insert(
                (segment.task.tid, segment.task.generation),
                advance.after().as_nanos(),
            );
        }
        Ok(commit)
    }

    /// A wrong selected TID is a recoverable caller error. A changed physical
    /// incarnation of the expected TID has no known prior cancellation cause;
    /// abort permanently rather than manufacture safe cleanup or progress.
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
            epoch: run.current_epoch().unwrap(),
            clocks: members
                .iter()
                .map(|member| {
                    (
                        member.segment,
                        FrozenClock {
                            clock: DetTime::zero().with_multiplier(0.1),
                            accounting: RcbAccounting::Uniform,
                            backend_counter_origin: 0,
                        },
                    )
                })
                .collect(),
            members,
            outstanding: Vec::new(),
        }
    }

    fn snapshot(
        run: &mut RunProtocol,
        tasks: Vec<admission::TaskCensus>,
        outstanding: Vec<ExternalObligation>,
    ) -> CensusSnapshot {
        let mut collector = run.begin_census().unwrap();
        for task in tasks {
            collector.observe_task(task.owner, || task.map);
        }
        collector.finish(|| outstanding)
    }

    fn anonymous_task(member: Member) -> admission::TaskCensus {
        admission::TaskCensus {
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
        }
    }

    fn mechanisms() -> Vec<admission::Refusal> {
        [
            UnprovenMechanism::CensusFreshness,
            UnprovenMechanism::ClockProvenance,
            UnprovenMechanism::ClockPublication,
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
        .collect()
    }

    fn width(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn endpoint(backend_counter: u64) -> EndpointObservation {
        EndpointObservation {
            kind: EndpointKind::Syscall,
            backend_counter,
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
        stage_effect_from_clock(run, DetTime::zero().with_multiplier(0.1), 0)
    }

    fn stage_effect_from_clock(
        run: &mut RunProtocol,
        clock: DetTime,
        backend_counter_origin: u64,
    ) -> (WaveHandle, ComputeLease, EffectLease) {
        let mut permit = synthetic_permit(run, vec![member(1)]);
        permit.clocks[0].1.clock = clock;
        permit.clocks[0].1.backend_counter_origin = backend_counter_origin;
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
        run.arrive(&handle, &compute, endpoint(backend_counter_origin + 37))
            .unwrap();
        run.publish_compute(&handle).unwrap();
        let effect = run.grant_effect(&handle, member(1).segment.task).unwrap();
        (handle, compute, effect)
    }

    #[test]
    fn a_later_wave_refuses_a_cached_clock_below_its_own_publication() {
        let mut run = controller();
        let (handle, _, effect) = stage_one_effect(&mut run);
        // The first wave published this task's after-clock at 37 ns.
        run.commit_effect(&handle, &effect, 0).unwrap();
        run.finish_wave(&handle).unwrap();
        let mut next = member(1);
        next.segment.sequence += 1;
        // This fixture deliberately reuses the cached zero clock despite the
        // fresh census epoch and fresh segment sequence.
        let mut cached = synthetic_permit(&run, vec![next]);
        cached.clocks[0].1.backend_counter_origin = 37;
        let refusal = Refusal::ClockBelowPublished {
            segment: next.segment,
            observed: LogicalTime::ZERO,
            published: LogicalTime::from_nanos(37),
        };
        assert!(
            refusal
                .to_string()
                .starts_with("parallel-clock-floor-regression:")
        );
        refuses_without_change(&mut run, refusal, |run| run.begin_wave(cached));
        assert_eq!(run.custody(), None);
    }

    #[test]
    fn public_clock_collection_refuses_regression_and_preserves_equal_or_higher_clocks() {
        let mut run = controller();
        let (handle, _, effect) = stage_one_effect(&mut run);
        run.commit_effect(&handle, &effect, 0).unwrap();
        run.finish_wave(&handle).unwrap();
        let mut next = member(1);
        next.segment.sequence += 1;
        let before = format!("{run:?}");
        let mut collector = run.begin_census().unwrap();
        assert_eq!(
            collector.observe_clock(next.segment, || ClockObservation {
                clock: DetTime::zero().with_multiplier(0.1),
                accounting: RcbAccounting::Uniform,
                backend_counter: 0,
            }),
            Err(Refusal::ClockBelowPublished {
                segment: next.segment,
                observed: LogicalTime::ZERO,
                published: LogicalTime::from_nanos(37),
            })
        );
        let empty = collector.finish(Vec::new);
        assert!(
            empty.clocks.is_empty(),
            "a refused observation must not be retained"
        );
        assert_eq!(format!("{run:?}"), before);

        for count in [37, 53] {
            let mut clock = DetTime::zero().with_multiplier(0.1);
            clock.add_rcbs(count);
            let mut collector = run.begin_census().unwrap();
            collector
                .observe_clock(next.segment, || ClockObservation {
                    clock: clock.clone(),
                    accounting: RcbAccounting::Uniform,
                    backend_counter: count,
                })
                .unwrap();
            let census = collector.finish(Vec::new);
            let candidates = [Candidate {
                segment: next.segment,
                rcb_budget: next.rcb_budget,
            }];
            assert!(
                matches!(run.admit(&census, &candidates), Err(Refusal::Admission(_))),
                "an equal or higher scalar floor does not prove fresh physical clocks"
            );
            let permit = AdmissionPermit {
                epoch: census.epoch,
                members: vec![next],
                clocks: census.clocks,
                outstanding: census.outstanding,
            };
            let handle = run.begin_wave(permit).unwrap();
            let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
            run.arrive(&handle, &compute, endpoint(count + 1)).unwrap();
            let commit = run.publish_compute(&handle).unwrap();
            assert_eq!(
                commit.clocks[0].1.after().as_nanos(),
                LogicalTime::from_nanos(count + 1)
            );
            assert_eq!(commit.contributions[0].1.nanos(), 1);
            let effect = run.grant_effect(&handle, next.segment.task).unwrap();
            run.commit_effect(&handle, &effect, 0).unwrap();
            run.finish_wave(&handle).unwrap();
            next.segment.sequence += 1;
        }
    }

    #[test]
    fn clock_floors_follow_task_lifetimes_across_exec_but_not_other_tasks_or_runs() {
        let mut run = controller();
        let (handle, _, effect) = stage_one_effect(&mut run);
        run.commit_effect(&handle, &effect, 0).unwrap();
        run.finish_wave(&handle).unwrap();
        let original = member(1);
        let mut after_exec = original;
        after_exec.segment.task.mm = original.segment.task.mm.for_exec(original.segment.task.tid);
        after_exec.segment.sequence += 1;
        let permit = synthetic_permit(&run, vec![after_exec]);
        refuses_without_change(
            &mut run,
            Refusal::ClockBelowPublished {
                segment: after_exec.segment,
                observed: LogicalTime::ZERO,
                published: LogicalTime::from_nanos(37),
            },
            |run| run.begin_wave(permit),
        );

        // Distinct task lifetimes may inherit smaller clocks. No authority to
        // authenticate a new generation is inferred from these model inputs.
        let mut reused_tid = original;
        reused_tid.segment.task.generation += 1;
        for independent in [member(2), reused_tid] {
            let permit = synthetic_permit(&run, vec![independent]);
            let handle = run.begin_wave(permit).unwrap();
            let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
            run.arrive(&handle, &compute, endpoint(1)).unwrap();
            assert_eq!(
                run.publish_compute(&handle).unwrap().clocks[0]
                    .1
                    .after()
                    .as_nanos(),
                LogicalTime::from_nanos(1)
            );
            let effect = run.grant_effect(&handle, independent.segment.task).unwrap();
            run.commit_effect(&handle, &effect, 0).unwrap();
            run.finish_wave(&handle).unwrap();
        }
        // A new holder does not erase the former holder's retained floor.
        let stale_lifetime = synthetic_permit(&run, vec![original]);
        refuses_without_change(
            &mut run,
            Refusal::ClockBelowPublished {
                segment: original.segment,
                observed: LogicalTime::ZERO,
                published: LogicalTime::from_nanos(37),
            },
            |run| run.begin_wave(stale_lifetime),
        );
        let mut other_run = controller();
        let permit = synthetic_permit(&other_run, vec![original]);
        let handle = other_run.begin_wave(permit).unwrap();
        assert_eq!(other_run.grant_compute(&handle, width(1)).unwrap().len(), 1);
    }

    #[test]
    fn only_successful_whole_compute_publications_advance_floors() {
        let mut run = controller();
        let members = vec![member(1), member(2)];
        let permit = synthetic_permit(&run, members.clone());
        let handle = run.begin_wave(permit).unwrap();
        let leases = run.grant_compute(&handle, width(2)).unwrap();
        run.arrive(&handle, &leases[0], endpoint(37)).unwrap();
        refuses_without_change(
            &mut run,
            Refusal::Wave(WaveRefusal::IncompleteBarrier(vec![members[1].segment])),
            |run| run.publish_compute(&handle),
        );
        assert!(run.published_compute_clocks.is_empty());
        run.arrive(&handle, &leases[1], endpoint(48)).unwrap();
        let mut commit = run.publish_compute(&handle).unwrap();
        let floors = run.published_compute_clocks.clone();
        assert_eq!(
            floors.get(&(members[0].segment.task.tid, 7)),
            Some(&LogicalTime::from_nanos(37))
        );
        assert_eq!(
            floors.get(&(members[1].segment.task.tid, 7)),
            Some(&LogicalTime::from_nanos(48))
        );
        commit.clocks.clear();
        assert_eq!(
            run.published_compute_clocks, floors,
            "caller-owned results cannot erase floors"
        );
        let effect = run.grant_effect(&handle, members[0].segment.task).unwrap();
        let cancelled = run
            .cancel_effect(
                &handle,
                &effect,
                members[1].segment,
                Cancellation::FatalSignal,
            )
            .unwrap();
        run.complete_external(&handle, &effect, cancelled).unwrap();
        run.commit_effect(&handle, &effect, 91).unwrap();
        run.finish_wave(&handle).unwrap();
        let serial = run.begin_serial(members[0].segment.task).unwrap();
        run.finish_serial(&serial, 113).unwrap();
        assert_eq!(
            run.published_compute_clocks, floors,
            "global serial/effect charges neither erase nor invent per-task compute clock updates"
        );

        let mut exhausted = RunProtocol::new(LogicalTime::MAX);
        let permit = synthetic_permit(&exhausted, vec![member(1)]);
        let handle = exhausted.begin_wave(permit).unwrap();
        let compute = exhausted
            .grant_compute(&handle, width(1))
            .unwrap()
            .remove(0);
        exhausted.arrive(&handle, &compute, endpoint(1)).unwrap();
        refuses_without_change(
            &mut exhausted,
            Refusal::Wave(WaveRefusal::ClockOverflow),
            |run| run.publish_compute(&handle),
        );
        assert!(exhausted.published_compute_clocks.is_empty());
    }

    #[test]
    fn captured_clocks_retain_the_census_epoch_segment_and_counter_origin() {
        use crate::time::RcbProgressError;
        use crate::time::RcbTimeMultiplier;

        let mut run = controller();
        let selected = member(8);
        let mut parent = DetTime::zero().with_multiplier(0.15);
        parent.add_rcbs_with_multiplier(127, RcbTimeMultiplier::from_f64(0.7));
        let mut clock = parent.clone_for_child();
        let initial = clock.clone();
        let mut collector = run.begin_census().unwrap();
        let task = anonymous_task(selected);
        collector.observe_task(task.owner, || task.map);
        assert_eq!(
            collector.observe_clock(selected.segment, || ClockObservation {
                clock: initial.clone(),
                accounting: RcbAccounting::Disabled,
                backend_counter: 0,
            }),
            Err(Refusal::Wave(WaveRefusal::ClockProgress {
                segment: selected.segment,
                error: RcbProgressError::DisabledAccounting,
            }))
        );
        collector
            .observe_clock(selected.segment, || ClockObservation {
                clock: clock.clone(),
                accounting: RcbAccounting::Uniform,
                backend_counter: 0,
            })
            .unwrap();
        assert_eq!(
            collector.observe_clock(selected.segment, || panic!(
                "duplicate capture must not invoke observer"
            )),
            Err(Refusal::Wave(WaveRefusal::DuplicateClock(selected.segment)))
        );
        let census = collector.finish(Vec::new);
        // Caller changes after collection cannot replace the owned snapshot.
        clock.add_rcbs(99);
        let candidates = [Candidate {
            segment: selected.segment,
            rcb_budget: selected.rcb_budget,
        }];
        assert!(
            matches!(run.admit(&census, &candidates), Err(Refusal::Admission(_))),
            "collected model clocks do not discharge physical admission obligations"
        );
        // Only the remaining admission evidence is synthetic. Exercise the
        // clock observations captured by the production collector unchanged.
        let permit = AdmissionPermit {
            epoch: census.epoch.clone(),
            members: vec![selected],
            clocks: census.clocks.clone(),
            outstanding: vec![],
        };
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
        run.arrive(&handle, &compute, endpoint(14)).unwrap();
        let commit = run.publish_compute(&handle).unwrap();
        let expected = initial
            .checked_rcb_advance(14, RcbAccounting::Uniform)
            .unwrap();
        assert_eq!(commit.clocks, vec![(selected.segment, expected)]);
        assert_eq!(
            commit.contributions[0].1.rcbs(),
            14,
            "a child's backend origin is unrelated to its inherited logical RCB count"
        );
        let effect = run.grant_effect(&handle, selected.segment.task).unwrap();
        run.commit_effect(&handle, &effect, 0).unwrap();
        run.finish_wave(&handle).unwrap();
        assert_eq!(
            run.inspect_census(&census, &candidates).unwrap_err(),
            Refusal::StaleEpoch {
                expected: 1,
                actual: 0
            }
        );
        let other = controller();
        assert_eq!(
            other.inspect_census(&census, &candidates).unwrap_err(),
            Refusal::ForeignEpoch
        );
    }

    #[test]
    fn production_admission_computes_and_preserves_every_named_refusal() {
        let mut run = controller();
        let members = [member(8), member(3)];
        let mut tasks: Vec<_> = members.into_iter().map(anonymous_task).collect();
        // An unselected address-space peer changes member 8's actual derived
        // domain to 1. Candidate order remains [8, 3], not census/domain order.
        let mut peer = anonymous_task(member(1));
        peer.owner.mm = members[0].segment.task.mm;
        tasks.push(peer);
        let candidates: Vec<_> = members
            .iter()
            .map(|member| Candidate {
                segment: member.segment,
                rcb_budget: member.rcb_budget,
            })
            .collect();
        let census = snapshot(&mut run, tasks, vec![]);
        let inspection = run.inspect_census(&census, &candidates).unwrap();
        assert_eq!(
            inspection.ordered_domains(),
            &[Some(DomainId(1)), Some(DomainId(3))]
        );
        assert_eq!(inspection.report().refusals(), mechanisms());
        refuses_without_change(&mut run, Refusal::Admission(mechanisms()), |run| {
            run.admit(&census, &candidates)
        });
        assert_eq!(run.custody(), None);

        let empty = snapshot(&mut run, vec![], vec![]);
        assert_eq!(
            run.inspect_census(&empty, &candidates)
                .unwrap()
                .ordered_domains(),
            &[None, None]
        );
        let mut expected = vec![
            admission::Refusal::MissingTask(members[0].segment.task.tid),
            admission::Refusal::MissingTask(members[1].segment.task.tid),
        ];
        expected.extend(mechanisms());
        refuses_without_change(&mut run, Refusal::Admission(expected), |run| {
            run.admit(&empty, &candidates)
        });
    }

    #[test]
    fn public_admission_preserves_and_refuses_pre_controller_external_work() {
        let mut run = controller();
        for kind in [
            ObligationKind::NativeOperation,
            ObligationKind::ChildRegistration,
            ObligationKind::TerminalCleanup,
            ObligationKind::BackgroundReadmission,
        ] {
            let pending = ExternalObligation {
                kind,
                ..obligation(91)
            };
            let inventory = vec![pending, obligation(92)];
            let census = snapshot(&mut run, vec![], inventory.clone());
            let before = format!("{census:?}");
            // Even the empty-wave/map failures and permanent mechanisms cannot
            // hide a reported operation that predates controller ownership.
            refuses_without_change(
                &mut run,
                Refusal::OutstandingObligations(inventory.clone()),
                |run| run.admit(&census, &[]),
            );
            assert_eq!(census.outstanding(), inventory);
            assert_eq!(format!("{census:?}"), before);
        }
    }

    #[test]
    fn public_inspection_preserves_mapping_refusals_and_derived_alias_domains() {
        let mut run = controller();
        let members = [member(8), member(3)];
        let tasks = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let mut task = anonymous_task(*member);
                task.map = MemoryMap::new(
                    vec![
                        MappingFact::new(
                            0x1000,
                            0x2000,
                            if index == 0 { 3 } else { 1 },
                            index == 0,
                            0,
                            MappingBacking::File {
                                raw_device: 4,
                                raw_inode: 19,
                                path: b"/aliased".to_vec(),
                            },
                        )
                        .unwrap(),
                    ],
                    true,
                );
                task
            })
            .collect();
        let candidates: Vec<_> = members
            .iter()
            .map(|member| Candidate {
                segment: member.segment,
                rcb_budget: member.rcb_budget,
            })
            .collect();
        let census = snapshot(&mut run, tasks, vec![]);
        let inspection = run.inspect_census(&census, &candidates).unwrap();
        assert_eq!(
            inspection.ordered_domains(),
            &[Some(DomainId(3)), Some(DomainId(3))]
        );
        let mut expected = vec![
            admission::Refusal::WritableSharedMapping(members[0].segment.task.tid, 0x1000),
            admission::Refusal::SharedDomain(
                members[0].segment.task.tid,
                members[1].segment.task.tid,
            ),
        ];
        expected.extend(mechanisms());
        assert_eq!(inspection.report().refusals(), expected);
        refuses_without_change(&mut run, Refusal::Admission(expected), |run| {
            run.admit(&census, &candidates)
        });
    }

    #[test]
    fn one_run_excludes_second_waves_and_serial_effects_through_wave_completion() {
        let mut run = controller();
        let members = vec![member(8), member(3)];
        let permit = synthetic_permit(&run, members.clone());
        let second = synthetic_permit(&run, vec![member(1)]);
        let census = snapshot(&mut run, vec![], vec![]);
        let old_epoch = run.epoch;
        let handle = run.begin_wave(permit).unwrap();
        assert_eq!(run.epoch, old_epoch + 1);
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
        refuses_without_change(&mut run, blocked.clone(), |run| run.admit(&census, &[]));
        refuses_without_change(&mut run, blocked.clone(), |run| {
            run.begin_census()
                .map(|collector| collector.finish(Vec::new))
        });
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
        let mut other = controller();
        let foreign = synthetic_permit(&other, vec![member(1)]);
        refuses_without_change(&mut run, Refusal::ForeignEpoch, |run| {
            run.begin_wave(foreign)
        });
        let foreign_census = snapshot(&mut other, vec![], vec![]);
        refuses_without_change(&mut run, Refusal::ForeignEpoch, |run| {
            run.admit(&foreign_census, &[])
        });
        let stale = synthetic_permit(&run, vec![member(1)]);
        let census = snapshot(&mut run, vec![], vec![]);
        let (handle, old_compute, effect) = stage_one_effect(&mut run);
        run.commit_effect(&handle, &effect, 7).unwrap();
        run.finish_wave(&handle).unwrap();
        let stale_epoch = Refusal::StaleEpoch {
            expected: 1,
            actual: 0,
        };
        refuses_without_change(&mut run, stale_epoch.clone(), |run| run.begin_wave(stale));
        refuses_without_change(&mut run, stale_epoch, |run| run.admit(&census, &[]));
        let stale = synthetic_permit(&run, vec![member(1)]);
        let before_serial = snapshot(&mut run, vec![anonymous_task(member(1))], vec![]);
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
            |run| run.admit(&before_serial, &[]),
        );
        refuses_without_change(
            &mut run,
            Refusal::StaleEpoch {
                expected: 2,
                actual: 1,
            },
            |run| run.begin_wave(stale),
        );
        let mut next = synthetic_permit(&run, vec![member(1)]);
        // Carry the first wave's known 37-RCB history into this fresh fixture.
        next.clocks[0].1.clock.add_rcbs(37);
        next.clocks[0].1.backend_counter_origin = 37;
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
        let reason = AbortReason::OrphanedHandle(retained);
        assert_eq!(run.abort_reason(), Some(reason.clone()));
        assert_eq!(reason.name(), "parallel-handle-abandoned");
        refuses_without_change(&mut run, Refusal::Aborted(reason), |run| {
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
        let reason = AbortReason::OrphanedHandle(retained);
        assert_eq!(run.abort_reason(), Some(reason.clone()));
        refuses_without_change(&mut run, Refusal::Aborted(reason), |run| {
            run.begin_serial(member(2).segment.task)
        });

        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1)]);
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        run.retain_serial_external(&serial, obligation(1)).unwrap();
        let retained = run.custody().unwrap();
        drop(serial);
        let reason = AbortReason::OrphanedHandle(retained);
        assert_eq!(run.abort_reason(), Some(reason.clone()));
        refuses_without_change(&mut run, Refusal::Aborted(reason), |run| {
            run.begin_wave(permit)
        });
    }

    #[test]
    fn completed_stale_and_foreign_handle_drops_cannot_poison_another_grant() {
        let mut run = controller();
        let (completed_wave, _, effect) = stage_one_effect(&mut run);
        run.commit_effect(&completed_wave, &effect, 7).unwrap();
        run.finish_wave(&completed_wave).unwrap();
        let completed_serial = run.begin_serial(member(2).segment.task).unwrap();
        run.finish_serial(&completed_serial, 3).unwrap();

        let mut other = controller();
        let foreign_serial = other.begin_serial(member(9).segment.task).unwrap();
        let mut current_clock = DetTime::zero().with_multiplier(0.1);
        current_clock.add_rcbs(37);
        let (current, _, effect) = stage_effect_from_clock(&mut run, current_clock, 37);
        let before = format!("{run:?}");
        drop(completed_wave);
        drop(completed_serial);
        drop(foreign_serial);
        assert_eq!(format!("{run:?}"), before);
        assert_eq!(run.abort_reason(), None);
        assert_eq!(
            other.abort_reason(),
            Some(AbortReason::OrphanedHandle(other.custody().unwrap()))
        );
        run.commit_effect(&current, &effect, 7).unwrap();
        run.finish_wave(&current).unwrap();
        let mut foreign_wave_run = controller();
        let permit = synthetic_permit(&foreign_wave_run, vec![member(7)]);
        let foreign_wave = foreign_wave_run.begin_wave(permit).unwrap();
        let serial = run.begin_serial(member(3).segment.task).unwrap();
        let before = format!("{run:?}");
        drop(current);
        drop(foreign_wave);
        assert_eq!(format!("{run:?}"), before);
        assert_eq!(run.abort_reason(), None);
        assert_eq!(
            foreign_wave_run.abort_reason(),
            Some(AbortReason::OrphanedHandle(
                foreign_wave_run.custody().unwrap()
            ))
        );
        run.finish_serial(&serial, 1).unwrap();
    }

    #[test]
    fn abandonment_and_explicit_abort_preserve_the_first_observed_cause() {
        let mut run = controller();
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        let orphaned = AbortReason::OrphanedHandle(run.custody().unwrap());
        drop(serial);
        assert_eq!(run.abort(AbortReason::BackendFailure), orphaned);
        assert_eq!(run.abort_reason(), Some(orphaned));

        let mut run = controller();
        let serial = run.begin_serial(member(1).segment.task).unwrap();
        assert_eq!(
            run.abort(AbortReason::BackendFailure),
            AbortReason::BackendFailure
        );
        drop(serial);
        assert_eq!(run.abort_reason(), Some(AbortReason::BackendFailure));
        assert_eq!(
            run.abort(AbortReason::MissingEndpoint(member(1).segment)),
            AbortReason::BackendFailure
        );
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
        let census = snapshot(&mut run, vec![], vec![]);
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
        refuses_without_change(&mut run, denied, |run| run.admit(&census, &[]));
        assert_eq!(run.abort_reason(), Some(reason));
        assert_eq!(run.committed_time(), LogicalTime::from_nanos(1_003));
    }

    #[test]
    fn wrong_effect_tid_is_recoverable_without_changing_custody() {
        let mut run = controller();
        let permit = synthetic_permit(&run, vec![member(1), member(2)]);
        let handle = run.begin_wave(permit).unwrap();
        let compute = run.grant_compute(&handle, width(2)).unwrap();
        for lease in &compute {
            run.arrive(&handle, lease, endpoint(37)).unwrap();
        }
        run.publish_compute(&handle).unwrap();
        refuses_without_change(
            &mut run,
            Refusal::Wave(WaveRefusal::WrongEffectOwner {
                expected: member(1).segment.task.tid,
                actual: member(2).segment.task.tid,
            }),
            |run| run.grant_effect(&handle, member(2).segment.task),
        );
        assert_eq!(run.abort_reason(), None);
        let first = run.grant_effect(&handle, member(1).segment.task).unwrap();
        run.commit_effect(&handle, &first, 7).unwrap();
        let second = run.grant_effect(&handle, member(2).segment.task).unwrap();
        run.commit_effect(&handle, &second, 7).unwrap();
        run.finish_wave(&handle).unwrap();
    }

    #[test]
    fn stale_first_effect_causes_named_permanent_abort_with_staged_work_retained() {
        let original = member(1).segment.task;
        for replacement in [
            TaskIncarnation {
                generation: original.generation + 1,
                ..original
            },
            TaskIncarnation {
                mm: original.mm.for_exec(original.tid),
                ..original
            },
        ] {
            let mut run = controller();
            let permit = synthetic_permit(&run, vec![member(1)]);
            let handle = run.begin_wave(permit).unwrap();
            let compute = run.grant_compute(&handle, width(1)).unwrap().remove(0);
            run.arrive(&handle, &compute, endpoint(37)).unwrap();
            let time = run.publish_compute(&handle).unwrap().time;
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
