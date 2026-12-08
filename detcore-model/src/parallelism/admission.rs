/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Fail-closed memory census for a proposed process-parallel wave.
//!
//! A complete `MemoryMap` describes mappings, not absence of kernel writers.
//! This module separates the sharing graph it can derive from those facts
//! from the execution mechanisms still needed to authorize overlap. In
//! particular, no caller-supplied `safe` boolean, executable name, or empty
//! list of hazards can discharge a missing mechanism. At present every report
//! retains [`UNPROVEN_MECHANISMS`], so this module grants no live overlap.
//!
//! The caller must census *every live task*, under retained quiescence, not
//! only the proposed wave members. This checker sees only the supplied slice:
//! it cannot detect an omitted nonmember or establish that any task is stopped.
//! Its diagnostic graph conservatively joins paths through unselected tasks;
//! such a path through a stopped task need not imply actual interference.
//! Re-census after clone, exec, mapping changes, descriptor imports or any
//! newly retained native operation. An `MmId` is a model identity; it is not
//! itself kernel proof.

use std::collections::BTreeMap;

use reverie::FactError;
use reverie::MappingBacking;
use reverie::MappingFact;
use reverie::MemoryMap;

use crate::futex::MmId;
use crate::pid::DetTid;

/// The task and exact address-space incarnation selected by the wave policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    /// Deterministic thread identity.
    pub tid: DetTid,
    /// Address-space lifetime, including its exec generation.
    pub mm: MmId,
}

/// A backend's actual map observation, bound to the model incarnation whose
/// physical task was observed. Missing facts remain missing, never an empty map.
#[derive(Clone, Debug)]
pub struct TaskCensus {
    /// The task whose facts were read. This identity does not prove custody.
    pub owner: Member,
    /// Complete map facts or their explicit read failure.
    pub map: Result<MemoryMap, FactError>,
}

/// Mechanism obligations a mapping census cannot establish. None has a
/// constructor that pretends to supply the missing execution receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnprovenMechanism {
    /// Observers reread current backend facts under physical stopped custody;
    /// binding their invocation to a model epoch cannot exclude cached facts.
    CensusFreshness,
    /// Captured clocks, installed Q32 modes and backend counter origins belong
    /// to the stopped segment and exclude uncommitted earlier serial work.
    ClockProvenance,
    /// The barrier publishes staged local clocks and global/CPU component
    /// baselines exactly once, without an ordinary RPC charging them again.
    ClockPublication,
    /// Every effect/instruction/signal boundary stops before publication.
    Interception,
    /// RDPID and LSL do not expose physical CPU placement. Hiding CPUID's
    /// RDPID bit does not intercept an instruction a guest executes anyway.
    CpuIdentity,
    /// Initial mappings, descriptor imports and native registrations have a
    /// complete provenance census, including references inherited at launch.
    BootstrapReferences,
    /// The live-task census is complete and every nonmember remains stopped;
    /// no serial lane or other controller can resume a domain peer.
    NonMemberCustody,
    /// AIO/io_uring completions cannot mutate even private anonymous buffers.
    AsyncIo,
    /// Device and DMA registrations cannot write guest memory in the wave.
    DeviceWrites,
    /// No userfaultfd owner can resolve/change a member's pages during compute.
    Userfaultfd,
    /// Every readable file backing is stable against writers outside the run.
    ExternalWriters,
    /// Native operations remain owned through completion and deterministic
    /// readmission, including returned operations outside the runnable set.
    BackgroundOperations,
    /// Armed asynchronous timers and finite timeouts force the serial
    /// per-event phase before any compute wave can be granted.
    SerialDeadlinePhase,
    /// Robust-futex and clear-child-tid writes finish under the effect lease.
    TerminalCleanup,
    /// Actual native rseq registrations are absent or their writes mediated.
    Rseq,
    /// Trampolines, patched sites and provider buffers have no concurrent
    /// guest-visible writer. Their mapping names are not an ownership proof.
    Instrumentation,
}

impl UnprovenMechanism {
    /// Stable diagnostic name of this unsatisfied execution obligation.
    pub fn name(self) -> &'static str {
        match self {
            Self::CensusFreshness => "parallel-census-freshness-unproven",
            Self::ClockProvenance => "parallel-clock-provenance-unproven",
            Self::ClockPublication => "parallel-clock-publication-unproven",
            Self::Interception => "parallel-effect-interception-unproven",
            Self::CpuIdentity => "parallel-raw-cpu-identity-unmediated",
            Self::BootstrapReferences => "parallel-bootstrap-references-unclassified",
            Self::NonMemberCustody => "parallel-nonmember-custody-unproven",
            Self::AsyncIo => "parallel-async-io-writers-unproven",
            Self::DeviceWrites => "parallel-device-writers-unproven",
            Self::Userfaultfd => "parallel-userfaultfd-writers-unproven",
            Self::ExternalWriters => "parallel-external-backing-writers-unproven",
            Self::BackgroundOperations => "parallel-background-custody-unproven",
            Self::SerialDeadlinePhase => "parallel-serial-deadline-phase-unproven",
            Self::TerminalCleanup => "parallel-terminal-cleanup-unproven",
            Self::Rseq => "parallel-native-rseq-unproven",
            Self::Instrumentation => "parallel-instrumentation-memory-unproven",
        }
    }
}

/// These remain required even when no mapping conflict was found. Future
/// mechanism work must replace each obligation with actual retained evidence,
/// rather than remove it because a benchmark does not exercise the hazard.
pub const UNPROVEN_MECHANISMS: &[UnprovenMechanism] = &[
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
];

/// An observed mapping/lifecycle conflict or an unsatisfied execution proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A wave names no work.
    EmptyWave,
    /// More than one observation claims to represent the same live task.
    DuplicateCensus(DetTid),
    /// A wave names the same task more than once.
    DuplicateMember(DetTid),
    /// A selected task has no entry in the supplied census.
    MissingTask(DetTid),
    /// The selected address-space incarnation differs from the census.
    StaleMember(Member),
    /// The backend could not provide a map.
    MissingMap(DetTid),
    /// Map fields fail Reverie's validation contract.
    MalformedMap(DetTid),
    /// Some mappings were omitted.
    IncompleteMap(DetTid),
    /// A censused task has no observed mappings.
    EmptyMap(DetTid),
    /// Two observations of one MM disagree; the census was not a snapshot.
    InconsistentAddressSpace(DetTid, DetTid),
    /// A mapping can directly write shared backing; fields are task and start.
    WritableSharedMapping(DetTid, u64),
    /// Shared backing has no complete writer census, even if mapped read-only.
    UnprovenSharedMapping(DetTid, u64),
    /// The model cannot classify a mapping's backing or instrumentation owner.
    UnclassifiedMapping(DetTid, u64),
    /// The mapping names kernel-written data such as vvar.
    KernelWrittenMapping(DetTid, u64),
    /// The mapping's byte range cannot be represented in its backing object.
    BackingRangeOverflow(DetTid, u64),
    /// Two selected tasks belong to one mutable-memory connected component.
    SharedDomain(DetTid, DetTid),
    /// A mapping census cannot establish this execution mechanism.
    Mechanism(UnprovenMechanism),
}

impl Refusal {
    /// Stable diagnostic name; structured variant fields identify affected tasks.
    pub fn name(&self) -> &'static str {
        match self {
            Self::EmptyWave => "parallel-empty-wave",
            Self::DuplicateCensus(_) => "parallel-duplicate-census-task",
            Self::DuplicateMember(_) => "parallel-duplicate-wave-member",
            Self::MissingTask(_) => "parallel-member-not-censused",
            Self::StaleMember(_) => "parallel-stale-address-space",
            Self::MissingMap(_) => "parallel-memory-map-unavailable",
            Self::MalformedMap(_) => "parallel-memory-map-malformed",
            Self::IncompleteMap(_) => "parallel-memory-map-incomplete",
            Self::EmptyMap(_) => "parallel-memory-map-empty",
            Self::InconsistentAddressSpace(_, _) => "parallel-address-space-census-changed",
            Self::WritableSharedMapping(_, _) => "parallel-writable-shared-mapping",
            Self::UnprovenSharedMapping(_, _) => "parallel-shared-backing-unproven",
            Self::UnclassifiedMapping(_, _) => "parallel-mapping-backing-unclassified",
            Self::KernelWrittenMapping(_, _) => "parallel-kernel-written-mapping",
            Self::BackingRangeOverflow(_, _) => "parallel-backing-range-overflow",
            Self::SharedDomain(_, _) => "parallel-multiple-members-in-sharing-domain",
            Self::Mechanism(mechanism) => mechanism.name(),
        }
    }
}

/// Diagnostic domains are conservative connected components of the supplied
/// census, named by their least task ID. They are not execution permits or
/// proof of actual interference: even a singleton can have a kernel writer,
/// and a stopped intermediary can over-join domains. Private COW mappings
/// alone do not join two address spaces.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    domains: BTreeMap<DetTid, DetTid>,
    refusals: Vec<Refusal>,
}

impl Report {
    /// Canonical connected component for a censused task, for diagnostics only.
    pub fn domain(&self, tid: DetTid) -> Option<DetTid> {
        self.domains.get(&tid).copied()
    }

    /// All observed hazards and still-unproven execution mechanisms.
    pub fn refusals(&self) -> &[Refusal] {
        &self.refusals
    }

    /// Return the first diagnostic refusal. This is not a live execution
    /// permit and does not bind a run or census epoch. The first increment
    /// deliberately has no successful path while execution proof obligations
    /// remain, even for a conflict-free mapping graph.
    pub fn require_admission(&self) -> Result<(), &Refusal> {
        self.refusals.first().map_or(Ok(()), Err)
    }
}

/// Inspect the supplied census and policy-selected wave. The caller owes a
/// frozen whole-run census; omitted nonmembers cannot be detected here.
/// Physical width and endpoint-arrival order are not inputs. Census order is
/// normalized by deterministic task ID; wave order is unchanged.
pub fn inspect(census: &[TaskCensus], wave: &[Member]) -> Report {
    let mut report = Report {
        domains: BTreeMap::new(),
        refusals: Vec::new(),
    };
    let mut tasks = BTreeMap::new();
    for task in census {
        if tasks.insert(task.owner.tid, task).is_some() {
            report
                .refusals
                .push(Refusal::DuplicateCensus(task.owner.tid));
        }
    }
    // Never select an arbitrary last snapshot of a duplicated owner.
    if !report.refusals.is_empty() {
        report.refusals.sort_by_key(|reason| match reason {
            Refusal::DuplicateCensus(tid) => *tid,
            _ => unreachable!(),
        });
        report.refusals.dedup();
        return finish(report);
    }
    let tasks: Vec<_> = tasks.into_values().collect();
    let mut components: Vec<_> = (0..tasks.len()).collect();
    let mut maps = Vec::with_capacity(tasks.len());
    for task in &tasks {
        let tid = task.owner.tid;
        let map = match &task.map {
            Err(_) => {
                report.refusals.push(Refusal::MissingMap(tid));
                None
            }
            Ok(map) if map.validate().is_err() => {
                report.refusals.push(Refusal::MalformedMap(tid));
                None
            }
            Ok(map) => {
                if !map.complete {
                    report.refusals.push(Refusal::IncompleteMap(tid));
                }
                if map.mappings.is_empty() {
                    report.refusals.push(Refusal::EmptyMap(tid));
                }
                inspect_mappings(tid, map, &mut report.refusals);
                Some(map)
            }
        };
        maps.push(map);
    }
    for right in 0..tasks.len() {
        for left in 0..right {
            let same_mm = tasks[left].owner.mm == tasks[right].owner.mm;
            if same_mm && maps[left] != maps[right] {
                report.refusals.push(Refusal::InconsistentAddressSpace(
                    tasks[left].owner.tid,
                    tasks[right].owner.tid,
                ));
            }
            let aliases = maps[left].zip(maps[right]).is_some_and(|(a, b)| {
                a.mappings
                    .iter()
                    .any(|a| b.mappings.iter().any(|b| mutable_alias(a, b)))
            });
            if same_mm || aliases {
                join(&mut components, left, right);
            }
        }
    }
    for (index, task) in tasks.iter().enumerate() {
        report
            .domains
            .insert(task.owner.tid, tasks[root(&components, index)].owner.tid);
    }
    let mut selected = BTreeMap::new();
    let mut seen = BTreeMap::new();
    if wave.is_empty() {
        report.refusals.push(Refusal::EmptyWave);
    }
    for member in wave {
        if seen.insert(member.tid, ()).is_some() {
            report.refusals.push(Refusal::DuplicateMember(member.tid));
            continue;
        }
        let Some(task) = tasks.iter().find(|task| task.owner.tid == member.tid) else {
            report.refusals.push(Refusal::MissingTask(member.tid));
            continue;
        };
        if task.owner.mm != member.mm {
            report.refusals.push(Refusal::StaleMember(*member));
            continue;
        }
        let domain = report.domains[&member.tid];
        if let Some(previous) = selected.insert(domain, member.tid) {
            report
                .refusals
                .push(Refusal::SharedDomain(previous, member.tid));
        }
    }
    finish(report)
}

fn finish(mut report: Report) -> Report {
    report
        .refusals
        .extend(UNPROVEN_MECHANISMS.iter().copied().map(Refusal::Mechanism));
    report
}

fn inspect_mappings(tid: DetTid, map: &MemoryMap, reasons: &mut Vec<Refusal>) {
    for mapping in &map.mappings {
        if mapping.shared {
            reasons.push(if writable(mapping) {
                Refusal::WritableSharedMapping(tid, mapping.start)
            } else {
                // Read-only does not exclude another writable alias or an
                // external writer. Initially every shared mapping serializes.
                Refusal::UnprovenSharedMapping(tid, mapping.start)
            });
        }
        match &mapping.backing {
            MappingBacking::Anonymous
            | MappingBacking::Stack
            | MappingBacking::Heap
            | MappingBacking::NamedAnonymous(_) => {}
            MappingBacking::File { .. } | MappingBacking::NamedSharedAnonymous { .. } => {
                if backing_range(mapping).is_none() {
                    reasons.push(Refusal::BackingRangeOverflow(tid, mapping.start));
                }
            }
            MappingBacking::Vvar => {
                reasons.push(Refusal::KernelWrittenMapping(tid, mapping.start));
            }
            MappingBacking::Special(name) if name.starts_with(b"[vvar") => {
                reasons.push(Refusal::KernelWrittenMapping(tid, mapping.start));
            }
            // Even a vDSO mapping needs the backend's retained patch/ownership
            // receipt. A name and read-only protection do not supply one.
            _ => reasons.push(Refusal::UnclassifiedMapping(tid, mapping.start)),
        }
    }
}

fn writable(mapping: &MappingFact) -> bool {
    mapping.prot & libc::PROT_WRITE as u32 != 0
}

fn backing(mapping: &MappingFact) -> Option<(u64, u64)> {
    match &mapping.backing {
        MappingBacking::File {
            raw_device,
            raw_inode,
            ..
        }
        | MappingBacking::NamedSharedAnonymous {
            raw_device,
            raw_inode,
            ..
        } => Some((*raw_device, *raw_inode)),
        _ => None,
    }
}

fn backing_range(mapping: &MappingFact) -> Option<(u64, u64)> {
    Some((
        mapping.offset,
        mapping.offset.checked_add(mapping.end - mapping.start)?,
    ))
}

fn mutable_alias(a: &MappingFact, b: &MappingFact) -> bool {
    if !(a.shared && writable(a) || b.shared && writable(b)) {
        return false;
    }
    let object = backing(a);
    let other = backing(b);
    if (a.shared && object.is_none()) || (b.shared && other.is_none()) {
        // At least one side is a shared writer. Without an identity for a
        // shared mapping on either side, conservatively keep this edge.
        // A read-only shared anonymous mapping alone creates no edge, but
        // inspect_mappings still refuses it.
        return true;
    }
    let (Some(object), Some(other)) = (object, other) else {
        return false;
    };
    if object != other {
        return false;
    }
    match (backing_range(a), backing_range(b)) {
        (Some((a_start, a_end)), Some((b_start, b_end))) => a_start < b_end && b_start < a_end,
        _ => true,
    }
}

fn root(components: &[usize], mut index: usize) -> usize {
    while components[index] != index {
        index = components[index];
    }
    index
}

fn join(components: &mut [usize], a: usize, b: usize) {
    let a = root(components, a);
    let b = root(components, b);
    components[a.max(b)] = a.min(b);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(tid: i32, mappings: Vec<MappingFact>) -> TaskCensus {
        let tid = DetTid::from_raw(tid);
        TaskCensus {
            owner: Member {
                tid,
                mm: MmId::initial(tid),
            },
            map: MemoryMap::new(mappings, true),
        }
    }

    fn private() -> MappingFact {
        MappingFact::new(0x1000, 0x2000, 3, false, 0, MappingBacking::Anonymous).unwrap()
    }

    fn file(start: u64, device: u64, inode: u64, shared: bool, prot: u32) -> MappingFact {
        MappingFact::new(
            start,
            start + 0x1000,
            prot,
            shared,
            0,
            MappingBacking::File {
                raw_device: device,
                raw_inode: inode,
                path: b"/object".to_vec(),
            },
        )
        .unwrap()
    }

    fn report(tasks: &[TaskCensus]) -> Report {
        inspect(
            tasks,
            &tasks.iter().map(|task| task.owner).collect::<Vec<_>>(),
        )
    }

    fn assert_refusals(result: &Report, observed: &[Refusal]) {
        // Spell out the obligations independently of the production inventory:
        // removing an obligation must not silently shrink the expected result.
        let expected: Vec<_> = observed
            .iter()
            .cloned()
            .chain(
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
                .map(Refusal::Mechanism),
            )
            .collect();
        assert_eq!(result.refusals(), expected);
        assert_eq!(result.require_admission(), Err(&expected[0]));
    }

    #[test]
    fn private_cow_domains_are_distinct_but_are_not_execution_proof() {
        let a = task(1, vec![private()]);
        let b = task(2, vec![private()]);
        let result = report(&[a.clone(), b.clone()]);
        assert_ne!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        // No mapping refusal is justified, but private memory does not prove
        // the absence of hidden writers or the remaining execution mechanisms.
        assert_refusals(&result, &[]);
    }

    #[test]
    fn clone_vm_requires_one_member_and_exec_rejects_stale_incarnation() {
        let a = task(1, vec![private()]);
        let mut b = task(2, vec![private()]);
        b.owner.mm = a.owner.mm;
        let result = report(&[a.clone(), b.clone()]);
        assert_refusals(&result, &[Refusal::SharedDomain(a.owner.tid, b.owner.tid)]);
        let old = b.owner;
        b.owner.mm = b.owner.mm.for_exec(b.owner.tid);
        assert_refusals(&inspect(&[a, b], &[old]), &[Refusal::StaleMember(old)]);
    }

    #[test]
    fn selecting_one_mm_peer_does_not_prove_nonmember_custody() {
        let a = task(1, vec![private()]);
        let mut b = task(2, vec![private()]);
        b.owner.mm = a.owner.mm;
        let result = inspect(&[a.clone(), b.clone()], &[a.owner]);
        assert_eq!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        assert_refusals(&result, &[]);

        // Omitting b is not detectable from a slice. The same unsatisfied
        // custody obligation must remain, even with no observed domain peer.
        assert_refusals(&inspect(std::slice::from_ref(&a), &[a.owner]), &[]);
        assert_eq!(
            UnprovenMechanism::NonMemberCustody.name(),
            "parallel-nonmember-custody-unproven"
        );
        assert_eq!(
            UnprovenMechanism::SerialDeadlinePhase.name(),
            "parallel-serial-deadline-phase-unproven"
        );
    }

    #[test]
    fn contradictory_maps_of_one_mm_refuse_even_with_one_selected_member() {
        let a = task(1, vec![private()]);
        let mut changed = private();
        changed.prot = libc::PROT_READ as u32;
        let mut b = task(2, vec![changed]);
        b.owner.mm = a.owner.mm;
        let result = inspect(&[a.clone(), b.clone()], &[a.owner]);
        assert_refusals(
            &result,
            &[Refusal::InconsistentAddressSpace(a.owner.tid, b.owner.tid)],
        );
    }

    #[test]
    fn empty_map_is_a_refusal_even_for_an_unselected_task() {
        let a = task(1, vec![private()]);
        let b = task(2, vec![]);
        assert_refusals(
            &inspect(&[a.clone(), b.clone()], &[a.owner]),
            &[Refusal::EmptyMap(b.owner.tid)],
        );
    }

    #[test]
    fn empty_wave_has_its_own_refusal() {
        let a = task(1, vec![private()]);
        assert_refusals(&inspect(&[a], &[]), &[Refusal::EmptyWave]);
    }

    #[test]
    fn duplicate_wave_member_is_not_treated_as_a_second_domain_member() {
        let a = task(1, vec![private()]);
        assert_refusals(
            &inspect(std::slice::from_ref(&a), &[a.owner, a.owner]),
            &[Refusal::DuplicateMember(a.owner.tid)],
        );
    }

    #[test]
    fn read_only_private_alias_of_shared_writer_joins_at_different_addresses() {
        let a = task(1, vec![file(0x1000, 1, 7, true, 3)]);
        let b = task(2, vec![file(0x9000, 1, 7, false, 1)]);
        let result = report(&[a.clone(), b.clone()]);
        assert_eq!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        assert_refusals(
            &result,
            &[
                Refusal::WritableSharedMapping(a.owner.tid, 0x1000),
                Refusal::SharedDomain(a.owner.tid, b.owner.tid),
            ],
        );
        let other_device = report(&[a.clone(), task(2, vec![file(0x9000, 2, 7, false, 1)])]);
        assert_ne!(
            other_device.domain(a.owner.tid),
            other_device.domain(b.owner.tid)
        );
        assert_refusals(
            &other_device,
            &[Refusal::WritableSharedMapping(a.owner.tid, 0x1000)],
        );
    }

    #[test]
    fn diagnostic_domains_overapproximate_through_unselected_tasks() {
        let a = task(1, vec![file(0x1000, 1, 7, true, 3)]);
        let b = task(
            2,
            vec![file(0x1000, 1, 7, false, 1), file(0x3000, 1, 8, true, 3)],
        );
        let c = task(3, vec![file(0x1000, 1, 8, false, 1)]);
        let result = inspect(&[a.clone(), b.clone(), c.clone()], &[a.owner, c.owner]);
        // If b is stopped, its different mappings need not transmit writes
        // between a and c. This is a conservative diagnostic component, not
        // proof that they interfere or that b is actually stopped.
        assert_eq!(result.domain(a.owner.tid), result.domain(c.owner.tid));
        assert_refusals(
            &result,
            &[
                Refusal::WritableSharedMapping(a.owner.tid, 0x1000),
                Refusal::WritableSharedMapping(b.owner.tid, 0x3000),
                Refusal::SharedDomain(a.owner.tid, c.owner.tid),
            ],
        );
    }

    #[test]
    fn absent_and_partial_census_never_mean_private_memory() {
        let mut a = task(1, vec![private()]);
        a.map.as_mut().unwrap().complete = false;
        assert_refusals(
            &report(std::slice::from_ref(&a)),
            &[Refusal::IncompleteMap(a.owner.tid)],
        );
        a.map = Err(FactError::NotProvided);
        assert_refusals(
            &report(std::slice::from_ref(&a)),
            &[Refusal::MissingMap(a.owner.tid)],
        );
        assert_refusals(
            &inspect(&[], &[a.owner]),
            &[Refusal::MissingTask(a.owner.tid)],
        );
    }

    #[test]
    fn read_only_shared_and_kernel_written_mappings_are_not_immutable_proof() {
        let a = task(
            1,
            vec![
                file(0x1000, 1, 7, true, 1),
                MappingFact::new(0x3000, 0x4000, 1, false, 0, MappingBacking::Vvar).unwrap(),
                MappingFact::new(
                    0x5000,
                    0x6000,
                    1,
                    false,
                    0,
                    MappingBacking::Special(b"[vvar_vclock]".to_vec()),
                )
                .unwrap(),
            ],
        );
        let result = report(std::slice::from_ref(&a));
        assert_refusals(
            &result,
            &[
                Refusal::UnprovenSharedMapping(a.owner.tid, 0x1000),
                Refusal::KernelWrittenMapping(a.owner.tid, 0x3000),
                Refusal::KernelWrittenMapping(a.owner.tid, 0x5000),
            ],
        );
    }

    #[test]
    fn special_mapping_names_do_not_classify_instrumentation_ownership() {
        for backing in [
            MappingBacking::Vdso,
            MappingBacking::Special(b"[vsyscall]".to_vec()),
            MappingBacking::Special(b"[unrecognized]".to_vec()),
        ] {
            let mapping = MappingFact::new(0x1000, 0x2000, 5, false, 0, backing).unwrap();
            let a = task(1, vec![mapping]);
            assert_refusals(
                &report(std::slice::from_ref(&a)),
                &[Refusal::UnclassifiedMapping(a.owner.tid, 0x1000)],
            );
        }
    }

    #[test]
    fn file_backing_range_overflow_is_not_a_disjoint_range() {
        let mut mapping = file(0x1000, 1, 7, false, 1);
        mapping.offset = u64::MAX - 0xfff;
        // The map is structurally valid; the checked backing end overflows.
        mapping.validate().unwrap();
        let a = task(1, vec![mapping]);
        assert_refusals(
            &report(std::slice::from_ref(&a)),
            &[Refusal::BackingRangeOverflow(a.owner.tid, 0x1000)],
        );
    }

    #[test]
    fn named_shared_anonymous_backing_uses_object_identity_not_its_name() {
        let writer = MappingFact::new(
            0x1000,
            0x2000,
            3,
            true,
            0,
            MappingBacking::NamedSharedAnonymous {
                raw_device: 1,
                raw_inode: 7,
                name: b"writer".to_vec(),
            },
        )
        .unwrap();
        let a = task(1, vec![writer]);
        let mut alias = file(0x9000, 1, 7, true, 1);
        alias.backing = MappingBacking::NamedSharedAnonymous {
            raw_device: 1,
            raw_inode: 7,
            name: b"renamed-reader".to_vec(),
        };
        let b = task(2, vec![alias]);
        let result = report(&[a.clone(), b.clone()]);
        assert_eq!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        assert_refusals(
            &result,
            &[
                Refusal::WritableSharedMapping(a.owner.tid, 0x1000),
                Refusal::UnprovenSharedMapping(b.owner.tid, 0x9000),
                Refusal::SharedDomain(a.owner.tid, b.owner.tid),
            ],
        );

        // A file spelling for the same shmem object cannot hide the alias.
        let mut b = task(2, vec![file(0x9000, 1, 7, false, 1)]);
        assert_refusals(
            &report(&[a.clone(), b.clone()]),
            &[
                Refusal::WritableSharedMapping(a.owner.tid, 0x1000),
                Refusal::SharedDomain(a.owner.tid, b.owner.tid),
            ],
        );
        b.map.as_mut().unwrap().mappings[0].offset = 0x1000;
        let disjoint = report(&[a.clone(), b.clone()]);
        assert_ne!(disjoint.domain(a.owner.tid), disjoint.domain(b.owner.tid));
        assert_refusals(
            &disjoint,
            &[Refusal::WritableSharedMapping(a.owner.tid, 0x1000)],
        );
    }

    #[test]
    fn arrival_order_cannot_change_domains_or_refusals() {
        let a = task(1, vec![file(0x1000, 1, 7, true, 3)]);
        let b = task(2, vec![file(0x9000, 1, 7, false, 1)]);
        let wave = [a.owner, b.owner];
        assert_eq!(
            inspect(&[a.clone(), b.clone()], &wave),
            inspect(&[b, a], &wave)
        );
    }

    #[test]
    fn map_mutation_and_duplicate_snapshots_refuse_before_selecting_either() {
        let a = task(1, vec![private()]);
        let mut changed = a.clone();
        changed.map.as_mut().unwrap().mappings[0].end = 0x3000;
        let forward = inspect(&[a.clone(), changed.clone()], &[a.owner]);
        let reversed = inspect(&[changed, a.clone()], &[a.owner]);
        assert_eq!(forward, reversed);
        assert_refusals(&forward, &[Refusal::DuplicateCensus(a.owner.tid)]);
        assert_eq!(forward.domain(a.owner.tid), None);
        let mut malformed = a.clone();
        malformed.map.as_mut().unwrap().mappings[0].start += 1;
        assert_refusals(&report(&[malformed]), &[Refusal::MalformedMap(a.owner.tid)]);
    }

    #[test]
    fn file_names_do_not_hide_aliases_and_nonoverlapping_offsets_do_not_join() {
        let a = task(1, vec![file(0x1000, 1, 7, true, 3)]);
        let alias = MappingFact::new(
            0x9000,
            0xa000,
            1,
            false,
            0,
            MappingBacking::File {
                raw_device: 1,
                raw_inode: 7,
                path: b"/hard-link".to_vec(),
            },
        )
        .unwrap();
        let mut b = task(2, vec![alias]);
        let together = report(&[a.clone(), b.clone()]);
        assert_eq!(together.domain(a.owner.tid), together.domain(b.owner.tid));
        assert_refusals(
            &together,
            &[
                Refusal::WritableSharedMapping(a.owner.tid, 0x1000),
                Refusal::SharedDomain(a.owner.tid, b.owner.tid),
            ],
        );
        b.map.as_mut().unwrap().mappings[0].offset = 0x1000;
        let disjoint = report(&[a.clone(), b.clone()]);
        assert_ne!(disjoint.domain(a.owner.tid), disjoint.domain(b.owner.tid));
        assert_refusals(
            &disjoint,
            &[Refusal::WritableSharedMapping(a.owner.tid, 0x1000)],
        );
    }

    #[test]
    fn unidentified_writable_shared_mapping_conservatively_joins_every_domain() {
        let shared =
            MappingFact::new(0x9000, 0xa000, 3, true, 0, MappingBacking::Anonymous).unwrap();
        let a = task(1, vec![private()]);
        let b = task(2, vec![shared]);
        let result = report(&[a.clone(), b.clone()]);
        assert_eq!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        assert_refusals(
            &result,
            &[
                Refusal::WritableSharedMapping(b.owner.tid, 0x9000),
                Refusal::SharedDomain(a.owner.tid, b.owner.tid),
            ],
        );
    }

    #[test]
    fn unidentified_read_only_shared_mapping_refuses_without_an_alias_edge() {
        let shared =
            MappingFact::new(0x9000, 0xa000, 1, true, 0, MappingBacking::Anonymous).unwrap();
        let a = task(1, vec![private()]);
        let b = task(2, vec![shared]);
        let result = report(&[a.clone(), b.clone()]);
        assert_ne!(result.domain(a.owner.tid), result.domain(b.owner.tid));
        assert_refusals(
            &result,
            &[Refusal::UnprovenSharedMapping(b.owner.tid, 0x9000)],
        );
    }
}
