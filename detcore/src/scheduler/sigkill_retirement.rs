/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Retiring a SIGKILLed process at the kill turn on ptrace
//! (<https://github.com/rrnewton/hermit/issues/3994>).
//!
//! On a backend whose only report of a thread's death is its own
//! deregistration, a process killed by another guest process used to leave the
//! scheduler whenever that report arrived, at a moment the host chose. Here the
//! scheduler's view changes at one committed point instead, the sending turn:
//!
//! 1. **Reserved.** Before the physical send, the sender reserves the victims:
//!    every live thread of the target process except its own, with the
//!    address-space identity each registered with (`Scheduler::thread_mm`).
//!    A victim's consuming receipt (its deregistration) that arrives now is
//!    accounted but held: it retires nothing ([`Scheduler::route_sigkill_receipt`]).
//! 2. **Committed.** After a successful send, the scheduler retires each victim
//!    in tid order (`logically_kill_thread`). A victim with a filed request is
//!    never answered or granted again: the kernel ends the tracee, and the
//!    backend's exit path ends its task without the tool injecting anything. A
//!    failed send unwinds the reservation: a held receipt then takes the
//!    ordinary path, as if no kill had been prepared.
//! 3. **Physical exit accounted.** Each committed victim's first consuming
//!    receipt is accounted as usual; one held since state 1 already was.
//! 4. **Fence released.** Turn selection waits until every committed victim is
//!    in state 3 ([`Scheduler::sigkill_fence_holds`]), so the physical death is
//!    settled before the next guest instruction; host timing decides only how
//!    long the pause lasts.
//!
//! A thread's own delivery of a signal whose default action ends its process
//! kills the process's other threads the same way, so they are retired as
//! committed victims in that delivery turn
//! ([`Scheduler::retire_fatal_delivery_victims`]).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use tracing::info;

use super::Scheduler;
use crate::syscalls::robust_list::RobustListSnapshot;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::FutexID;
use crate::types::MmId;

/// A victim of a reserved send: a thread, its registered process, and the
/// address-space identity it registered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SigkillVictim {
    pub(crate) tid: DetTid,
    pub(crate) process: DetPid,
    pub(crate) mm: MmId,
}

#[derive(Debug)]
struct Reservation {
    victims: Vec<SigkillVictim>,
    /// The thread that sends it.
    sender: DetTid,
    /// The target's real uid, read by the sender before the send, for the
    /// parent's `CLD_KILLED` siginfo.
    uid: u32,
    /// Whether the victims include the sender's own process: such a send is
    /// committed at the sender's `Exit` grant, before it is sent.
    includes_sender: bool,
    /// Native group intents installed before the reservation reply can let
    /// the sender await or issue its kill. The registry retains late members.
    input_freezes: Vec<reverie::reserved_input::InputFreezeCohort>,
    /// The processes a killed namespace init's exit takes with it
    /// ([`NamespaceInitSigkill::Killed`]), which no guest sent the signal.
    zapped: BTreeSet<DetPid>,
}

/// A reserved send: its token, and whether the victims include the sender's
/// own process, whose send cannot return.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize
)]
pub struct SigkillReservation {
    /// The reservation's token, for the commit.
    pub token: u64,
    /// Whether the victims include the sender's own process.
    pub includes_sender: bool,
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-3994): what a SIGKILL does to a PID
// namespace's init, decided from the record alone.
/// What a SIGKILL does to a PID namespace's init
/// ([`Scheduler::namespace_init_sigkill`]). Decided from Detcore's record
/// alone, so every run, and a replay, decides it alike; the same decision
/// serves every backend, which differ only in who carries the deaths out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NamespaceInitSigkill {
    /// The sender lives in the init's namespace or one below it: Linux
    /// discards the signal. An init is `SIGNAL_UNKILLABLE`, and
    /// `sig_task_ignored` (kernel/signal.c) drops a default-action signal to
    /// it unless `send_signal_locked` forced it, which it does only for a
    /// sender the init's namespace cannot see (`!task_pid_nr_ns(current,
    /// task_active_pid_ns(t))`), one in an ancestor namespace.
    Spared,
    /// The sender lives above: the init dies, and its exit kills every other
    /// live process of its namespace, nested namespaces included
    /// (`zap_pid_ns_processes`, kernel/pid_namespace.c, from the init's
    /// `exit_notify`, kernel/exit.c): these, in DetPid order.
    Killed { members: Vec<DetPid> },
}

/// Why a send is not reserved, so it keeps the ordinary path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SigkillRefusal {
    /// The backend reports deaths some other way, or kills through its own
    /// path (`note_process_sigkill`).
    Backend,
    /// The target is not a live registered process.
    NoTarget,
    /// A victim has no recorded address-space identity.
    UnknownAddressSpace(DetTid),
    /// A victim is already reserved by an open send.
    AlreadyReserved(DetTid),
    /// In record or replay, a victim has a background operation in flight:
    /// its result may never be recorded, so the send keeps the ordinary path.
    BackgroundOperation(DetTid),
    /// A victim process is a PID namespace's init whose namespace's end
    /// would wait for a guest outside it to reap a member, which the run
    /// refuses by name (`Scheduler::refuse_exit_waiting_for_a_reap`).
    NamespaceInit(DetPid),
    /// Every target is a PID namespace's init the sender lives in, or below:
    /// Linux discards the signal, so nothing dies and nothing is retired
    /// ([`NamespaceInitSigkill::Spared`]).
    Spared,
}

/// A SIGKILL fence, or a sender's `kill`, waited past
/// `Scheduler::SIGKILL_FENCE_VALVE` for victims' deaths or exit publications
/// that never arrived. Continuing would let host timing decide the schedule,
/// so the run is refused (<https://github.com/rrnewton/hermit/issues/3994>).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigkillFenceRefusal {
    /// Committed victims whose physical exit was not accounted, in tid order.
    pub unaccounted: Vec<DetTid>,
    /// Processes whose exit publication to the parent had not arrived.
    pub unpublished: Vec<DetPid>,
    /// How long, in host time, the wait had lasted.
    pub waited: std::time::Duration,
}

impl std::fmt::Display for SigkillFenceRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hermit refused to continue the run: a SIGKILL's victims waited {:?} for \
             backend events that never arrived: unaccounted threads {:?}, unpublished \
             exits {:?}",
            self.waited,
            self.unaccounted
                .iter()
                .map(|t| t.as_raw())
                .collect::<Vec<_>>(),
            self.unpublished
                .iter()
                .map(|p| p.as_raw())
                .collect::<Vec<_>>(),
        )
    }
}

/// A guest SIGKILL whose victim the sender cannot be held for on a backend
/// that sends process signals to a named thread (DBT): Hermit refuses the run
/// before answering the sender, rather than let host timing decide when the
/// sender sees the death (<https://github.com/rrnewton/hermit/issues/4362>;
/// Codex design review of its part 2, P2-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfencedSigkill {
    /// The victim process.
    pub process: DetPid,
    /// Why its death could not be awaited.
    pub reason: String,
}

impl std::fmt::Display for UnfencedSigkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hermit refused to continue the run: the sender of a SIGKILL to process {} \
             cannot be held until it is gone: {}",
            self.process.as_raw(),
            self.reason
        )
    }
}

/// Whether a backend lets the scheduler retire a SIGKILL's victims at the
/// kill turn: ptrace, where the scheduler's record decides waits and each
/// victim's death reaches it as a deregistration. Backends that cancel killed
/// threads' RPCs, need thread-directed process signals, or report process
/// exits on their own keep their existing paths.
pub(crate) fn retires_sigkill_at_the_kill_turn(backend: &reverie::BackendCapabilities) -> bool {
    !(backend.needs_killed_thread_rpc_cancellation
        || backend.requires_thread_directed_process_signals
        || backend.process_exits_complete_asynchronously
        || backend.reports_physical_process_exits)
}

/// What a consuming receipt (a deregistration) of `tid` means now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SigkillReceipt {
    /// Not a victim: the ordinary path retires it.
    Ordinary,
    /// A reserved victim, before the commit: account it, retire nothing.
    Held,
    /// A committed victim: already retired; this accounts its physical exit.
    Committed,
}

#[derive(Debug, Default)]
pub(crate) struct SigkillRetirement {
    next_token: u64,
    reservations: BTreeMap<u64, Reservation>,
    /// Reserved victims, before their send commits or unwinds.
    reserved: BTreeMap<DetTid, u64>,
    /// Reserved victims whose consuming receipt arrived before the commit.
    held_receipts: BTreeSet<DetTid>,
    /// Committed victims whose physical exit is not accounted yet.
    unaccounted: BTreeSet<DetTid>,
    /// Owner-death wake batches from victims' cleanup, keyed by (victim, the
    /// batch's position among that victim's batches). They run when the
    /// victims' cohort is complete, in key order
    /// ([`Scheduler::run_retained_sigkill_wakes`]), never at receipt.
    retained_wakes: BTreeMap<(DetTid, u64), Vec<(DetTid, FutexID)>>,
    /// The next batch position of each victim with retained batches.
    wake_batches: BTreeMap<DetTid, u64>,
    /// The robust lists a sender recorded before its send for the threads the
    /// send kills, keyed by thread and address space, with the reservation's
    /// token, until each thread's exit callback takes its own
    /// ([`Scheduler::take_sigkill_robust_list`]).
    robust_lists: HashMap<(DetTid, MmId), (u64, RobustListSnapshot)>,
    /// Victims whose first consuming receipt was counted (held or committed):
    /// a later deregistration of the same thread changes nothing. Forgotten
    /// when a new thread registers on the tid (`forget_committed_exit`).
    accounted: BTreeSet<DetTid>,
    /// Victim processes whose exit publication the commit holds for: the
    /// fence waits for these as well, under the same valve.
    unpublished: BTreeSet<DetPid>,
    /// The processes of the send being committed, while the commit retires
    /// them one by one. A subreaper among them adopts none of the others'
    /// orphans ([`Scheduler::is_dying_sigkill_victim`]).
    dying: BTreeSet<DetPid>,
}

impl Scheduler {
    /// Reserve the victims of a SIGKILL that `sender` is about to send to
    /// `target`, before the physical send. Returns the reservation's token.
    pub(crate) fn reserve_sigkill(
        &mut self,
        sender: DetTid,
        target: DetPid,
        uid: u32,
    ) -> Result<SigkillReservation, SigkillRefusal> {
        self.reserve_sigkill_processes(sender, &[target], uid)
    }

    /// Reserve the victims of a `kill(-pgid, SIGKILL)` that `sender` is about
    /// to send: every live process whose recorded process group is `pgid`.
    /// Every guest process has the same credentials (the credential setters
    /// are deterministic no-ops, and ptrace sets `PR_SET_NO_NEW_PRIVS`), so
    /// Linux signals every member, and so all share `uid`.
    pub(crate) fn reserve_sigkill_group(
        &mut self,
        sender: DetTid,
        pgid: DetPid,
        uid: u32,
    ) -> Result<SigkillReservation, SigkillRefusal> {
        let mut members: Vec<DetPid> = self
            .thread_tree
            .thread_group_leaders
            .iter()
            .copied()
            .filter(|process| self.thread_tree.process_group(*process) == Some(pgid))
            .filter(|process| self.live_process_threads(*process).next().is_some())
            .collect();
        members.sort();
        self.reserve_sigkill_processes(sender, &members, uid)
    }

    fn reserve_sigkill_processes(
        &mut self,
        sender: DetTid,
        targets: &[DetPid],
        uid: u32,
    ) -> Result<SigkillReservation, SigkillRefusal> {
        if !retires_sigkill_at_the_kill_turn(&self.backend) {
            return Err(SigkillRefusal::Backend);
        }
        if targets.is_empty() {
            return Err(SigkillRefusal::NoTarget);
        }
        let mut victims = Vec::new();
        let mut includes_sender = false;
        // A namespace init the sender cannot kill is spared; one it can kill
        // takes its namespace's live processes with it, which follow the
        // targets ([`Self::namespace_init_sigkill`]).
        let mut killed: Vec<DetPid> = Vec::new();
        let mut zapped: Vec<DetPid> = Vec::new();
        for target in targets {
            if !self.thread_tree.thread_group_leaders.contains(target) {
                return Err(SigkillRefusal::NoTarget);
            }
            if self.thread_tree.is_pid_namespace_init(*target) {
                match self.namespace_init_sigkill(sender, *target) {
                    NamespaceInitSigkill::Spared => continue,
                    NamespaceInitSigkill::Killed { members } => {
                        // AUTONOMOUS-BOT-IMPLEMENTED
                        // TODO-HUMAN-REVIEW(nested-containers-init-exit-reapers)
                        // Members whose parents outside the namespace must
                        // reap them are reaped while the publication hold
                        // admits those parents (`hold_turns_until_published`);
                        // only a reaper that is also the init's own parent
                        // is refused, as there.
                        if let Some((member, parent)) = self.init_parent_reaps_a_member(*target) {
                            self.refuse_exit_waiting_for_a_reap(*target, member, parent);
                            return Err(SigkillRefusal::NamespaceInit(*target));
                        }
                        zapped.extend(members);
                    }
                }
            }
            killed.push(*target);
        }
        zapped.sort();
        zapped.dedup();
        zapped.retain(|member| !killed.contains(member));
        if killed.is_empty() {
            return Err(SigkillRefusal::Spared);
        }
        for target in killed.iter().chain(zapped.iter()) {
            // A prior terminal cause stands: a process whose exit was already
            // granted keeps that exit's status and notification.
            if self.thread_tree.granted_exits.contains(target) {
                continue;
            }
            let own = self.registered_process(sender) == Some(*target);
            includes_sender |= own;
            match self.kill_victims(sender, *target) {
                Ok(of_target) => victims.extend(of_target),
                Err(refusal) => {
                    match refusal {
                        // A recording made now could not replay this kill: the
                        // victim's operation may have a recorded result whose
                        // rejoin will never be consumed. Replay refuses it
                        // before starting the guest.
                        SigkillRefusal::BackgroundOperation(tid) => {
                            crate::detlog::record_replay_refusal(&format!(
                                "a SIGKILL victim, thread {tid}, had a background operation in flight during record or replay, so its death is retired at its host-timed deregistration (https://github.com/rrnewton/hermit/issues/3994)"
                            ))
                        }
                        SigkillRefusal::UnknownAddressSpace(tid) => {
                            crate::detlog::write_loss_notice(&format!(
                                "a SIGKILL victim, thread {tid}, has no recorded address-space identity, so its death is retired at its host-timed deregistration (https://github.com/rrnewton/hermit/issues/3994)"
                            ))
                        }
                        _ => {}
                    }
                    return Err(refusal);
                }
            }
        }
        let token = self.sigkill.next_token;
        self.sigkill.next_token += 1;
        let mut input_freezes = Vec::new();
        if let Some(control) = &self.reserved_input_control {
            let mut frozen_processes = BTreeSet::new();
            for victim in &victims {
                if !frozen_processes.insert(victim.process) {
                    continue;
                }
                let own = self.registered_process(sender) == Some(victim.process);
                let owner = if own { sender } else { victim.tid };
                let task = *self.reserved_input_tasks.get(&owner).unwrap_or_else(|| {
                    panic!("reserved-input SIGKILL reservation lacks native binding for {owner}")
                });
                input_freezes.push(control.freeze_group(task, !own).unwrap_or_else(|error| {
                    panic!("reserved-input SIGKILL reservation freeze failed: {error}")
                }));
            }
        }
        for victim in &victims {
            self.sigkill.reserved.insert(victim.tid, token);
        }
        self.sigkill.reservations.insert(
            token,
            Reservation {
                victims,
                sender,
                uid,
                includes_sender,
                input_freezes,
                zapped: zapped.iter().copied().collect(),
            },
        );
        Ok(SigkillReservation {
            token,
            includes_sender,
        })
    }

    /// What a SIGKILL that `sender` sends does to `init`, a PID namespace's
    /// init ([`NamespaceInitSigkill`]): spared where `init`'s namespace is in
    /// the sender's own chain (the sender lives in it or below), killed with
    /// its namespace's live processes otherwise.
    pub(crate) fn namespace_init_sigkill(
        &self,
        sender: DetTid,
        init: DetPid,
    ) -> NamespaceInitSigkill {
        if self
            .thread_tree
            .pid_namespaces
            .chain_of(sender)
            .contains(&init)
        {
            return NamespaceInitSigkill::Spared;
        }
        NamespaceInitSigkill::Killed {
            members: self.namespace_zap_members(init),
        }
    }

    /// The live processes of `init`'s PID namespace other than `init`,
    /// nested namespaces included, in DetPid order: those Linux's
    /// `zap_pid_ns_processes` kills when `init` exits.
    pub(crate) fn namespace_zap_members(&self, init: DetPid) -> Vec<DetPid> {
        let mut live: Vec<DetPid> = self
            .thread_tree
            .pid_namespaces
            .members(init)
            .into_iter()
            .filter_map(|task| self.thread_tree.process_of(task))
            .filter(|process| {
                *process != init && self.live_process_threads(*process).next().is_some()
            })
            .collect();
        live.sort();
        live.dedup();
        live
    }

    /// The live threads of `target` other than `sender` that a kill of
    /// `target` retires, in tid order, each with the address-space identity
    /// it registered with. The sender's own thread is never a victim: a
    /// SIGKILL it sends to its own process does not return, and its death is
    /// covered as an `exit_group` caller's; at a fatal delivery it leaves at
    /// its own exit report. A thread that cannot be retired at the committed
    /// turn refuses the whole kill, which keeps the host-timed path.
    fn kill_victims(
        &self,
        sender: DetTid,
        target: DetPid,
    ) -> Result<Vec<SigkillVictim>, SigkillRefusal> {
        // `live_process_threads`, not the bare thread tree: it names the
        // threads whose recorded leader is `target`, so a thread id that a
        // thread of `target` once had and another process now reuses (its
        // leader is that process) is not retired with `target`.
        let mut threads: Vec<DetTid> = self.live_process_threads(target).collect();
        if threads.is_empty() {
            return Err(SigkillRefusal::NoTarget);
        }
        threads.retain(|tid| *tid != sender);
        let mut victims = Vec::with_capacity(threads.len());
        for tid in threads {
            if self.sigkill.reserved.contains_key(&tid) {
                return Err(SigkillRefusal::AlreadyReserved(tid));
            }
            // A vfork parent whose child has not reached a release edge is
            // still in the kernel's vfork wait: its vfork has not returned, so
            // no result was or will be recorded for it, and the kill replays
            // as it recorded.
            let in_unreturned_vfork = self.vfork_barriers.contains_key(&tid)
                && !self.released_vfork_barriers.contains(&tid);
            if self.recordreplay_modes
                && self.blocked.external_io_blockers.contains_key(&tid)
                && !in_unreturned_vfork
            {
                return Err(SigkillRefusal::BackgroundOperation(tid));
            }
            let Some(mm) = self.thread_mm(tid) else {
                return Err(SigkillRefusal::UnknownAddressSpace(tid));
            };
            victims.push(SigkillVictim {
                tid,
                process: target,
                mm,
            });
        }
        Ok(victims)
    }

    /// Retire, in `sender`'s delivery turn of a signal whose default action
    /// ends its process, the process's other live threads as committed
    /// victims (states 2 to 4 above, with no reservation: the kernel kills
    /// none of them before the delivering thread resumes). Each is retired in
    /// tid order, its late requests are never answered, its deregistration is
    /// only accounted, and turn selection waits until every one is accounted.
    /// The process itself still ends at `sender`'s own exit report, which
    /// keeps the parent's notification on its existing path. Returns the
    /// victims; none where the kill would be refused, which keeps the
    /// host-timed retirement and, when a thread is the reason, names it as a
    /// determinism loss.
    pub(crate) fn retire_fatal_delivery_victims(&mut self, sender: DetTid) -> Vec<SigkillVictim> {
        let Some(process) = self.registered_process(sender) else {
            return Vec::new();
        };
        if !retires_sigkill_at_the_kill_turn(&self.backend) {
            return Vec::new();
        }
        let victims = match self.kill_victims(sender, process) {
            Ok(victims) => victims,
            Err(refusal) => {
                let held = match refusal {
                    SigkillRefusal::BackgroundOperation(tid) => Some((
                        tid,
                        "had a background operation in flight during record or replay",
                    )),
                    SigkillRefusal::UnknownAddressSpace(tid) => {
                        Some((tid, "has no recorded address-space identity"))
                    }
                    _ => None,
                };
                if let Some((tid, why)) = held {
                    crate::detlog::write_loss_notice(&format!(
                        "a fatal signal's delivery ends process {process}, whose thread {tid} {why}, so the process's threads leave at their host-timed exit reports"
                    ));
                }
                return Vec::new();
            }
        };
        for victim in &victims {
            info!(
                "[scheduler] retiring dettid {} of process {} at its fatal signal's delivery",
                victim.tid, victim.process
            );
            self.sigkill.unaccounted.insert(victim.tid);
            self.logically_kill_thread(&victim.tid, &victim.process, victim.mm);
        }
        victims
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-3994): a namespace's end retires its
    // members at the init's exit grant.
    /// `init`, a PID namespace's init, was just granted its exit with other
    /// processes of its namespace still live: Linux's `zap_pid_ns_processes`
    /// (kernel/pid_namespace.c), from the init's `exit_notify`
    /// (kernel/exit.c), sends each SIGKILL. Retire them as committed victims
    /// at this grant, in DetPid order (states 2 to 4 above, with no
    /// reservation: no guest sends the signal); turn selection then waits
    /// until each one's physical exit is accounted. None is notified to a
    /// parent: each one's parent is the init or another member, all dying,
    /// which the dying init reaps inside its exit, unless the parent is
    /// outside the namespace, which the init's exit already refuses by name
    /// where that parent would have to reap it
    /// (`Scheduler::pid_namespace_end_waits_for_a_reap`). Returns false where
    /// one cannot be retired at the grant, which keeps the host-timed path.
    pub(crate) fn retire_namespace_zap_victims(&mut self, init: DetPid) -> bool {
        if !retires_sigkill_at_the_kill_turn(&self.backend) {
            return false;
        }
        // The init's own thread stands for the sender: it is no member, so
        // no victim is excluded for it.
        let init_thread = DetTid::from_raw(init.as_raw());
        let mut victims = Vec::new();
        for member in self.namespace_zap_members(init) {
            if self.thread_tree.granted_exits.contains(&member) {
                continue;
            }
            match self.kill_victims(init_thread, member) {
                Ok(of_member) => victims.extend(of_member),
                Err(_) => return false,
            }
        }
        for victim in &victims {
            self.sigkill.dying.insert(victim.process);
            self.thread_tree.granted_exits.insert(victim.process);
            self.record_committed_sigkill(victim.tid, Some(victim.process));
            self.record_exit_code(victim.process, libc::SIGKILL);
        }
        for victim in &victims {
            info!(
                "[scheduler] retiring dettid {} of process {}, which the end of PID namespace {} kills",
                victim.tid, victim.process, init
            );
            self.sigkill.unaccounted.insert(victim.tid);
            self.logically_kill_thread(&victim.tid, &victim.process, victim.mm);
        }
        self.sigkill.dying.clear();
        true
    }

    /// Route a consuming receipt of `tid` (its deregistration, after its final
    /// accounting): see [`SigkillReceipt`].
    pub(crate) fn route_sigkill_receipt(&mut self, tid: DetTid) -> SigkillReceipt {
        // The thread's exit callback, which takes its recorded robust list,
        // came before this receipt: whatever is left was never wanted.
        self.sigkill
            .robust_lists
            .retain(|(owner, _), _| *owner != tid);
        if self.sigkill.reserved.contains_key(&tid) {
            self.sigkill.held_receipts.insert(tid);
            self.sigkill.accounted.insert(tid);
            SigkillReceipt::Held
        } else if self.sigkill.unaccounted.remove(&tid) {
            self.sigkill.accounted.insert(tid);
            SigkillReceipt::Committed
        } else {
            SigkillReceipt::Ordinary
        }
    }

    /// Whether a SIGKILL victim's consuming receipt for `tid` was already
    /// counted, so this one is a duplicate that must change nothing.
    pub(crate) fn sigkill_receipt_already_counted(&self, tid: DetTid) -> bool {
        self.sigkill.accounted.contains(&tid)
    }

    /// A new thread registers on `tid`: an earlier victim's counted receipt no
    /// longer applies to it.
    pub(crate) fn forget_sigkill_receipt(&mut self, tid: DetTid) {
        self.sigkill.accounted.remove(&tid);
    }

    /// Commit (`sent`) or unwind the reservation `token` at the sending
    /// boundary. Returns the victims retired by the commit.
    pub(crate) fn commit_sigkill(&mut self, token: u64, sent: bool) -> Vec<SigkillVictim> {
        let Some(reservation) = self.sigkill.reservations.remove(&token) else {
            return Vec::new();
        };
        for victim in &reservation.victims {
            self.sigkill.reserved.remove(&victim.tid);
        }
        if !sent {
            if let Some(control) = &self.reserved_input_control {
                for cohort in reservation.input_freezes {
                    // The native send failed and this reservation commits no
                    // logical retirement. Cancel only if the owned registry
                    // also proves no native terminal effect. A death already
                    // observed remains frozen for its ordinary exact fence.
                    if let Err(error) = control.cancel_freeze_before_effect(cohort) {
                        assert_eq!(
                            error.reason(),
                            "input-retirement-has-native-effect",
                            "reserved-input failed-send intent could not be accounted"
                        );
                    }
                }
            }
            // No thread died, so no robust list is walked.
            self.sigkill
                .robust_lists
                .retain(|_, (recorded_for, _)| *recorded_for != token);
            // No kill happened: wakes and a receipt that arrived meanwhile
            // take the ordinary path now.
            let victims: BTreeSet<DetTid> = reservation.victims.iter().map(|v| v.tid).collect();
            self.run_retained_wakes_of(|tid| victims.contains(&tid));
            for victim in &reservation.victims {
                if self.sigkill.held_receipts.remove(&victim.tid) {
                    self.logically_kill_thread(&victim.tid, &victim.process, victim.mm);
                }
            }
            return Vec::new();
        }
        // A victim that died before the commit (its receipt is held) may have
        // had its exit reported published already. Retiring its leader
        // forgets that report, which an Exit grant wants; here the report
        // must still stand, or the notification below installs a hold that
        // nothing can release.
        let published: BTreeSet<DetPid> = reservation
            .victims
            .iter()
            .map(|victim| victim.process)
            .filter(|process| self.child_exit_publications_completed.contains(process))
            .collect();
        // Every victim process is marked dying, and its exit granted, before
        // any is retired: re-parenting an earlier victim's orphans must pass
        // over a subreaper that this same send kills, and an adoption of a
        // victim's orphans happens at this committed turn, not at a
        // host-timed deregistration, so it is no determinism loss.
        // A send that includes the sender commits at the sender's own Exit
        // grant, which already notified the sender's process's parent.
        let already_notified: BTreeSet<DetPid> = reservation
            .victims
            .iter()
            .map(|victim| victim.process)
            .filter(|process| self.thread_tree.granted_exits.contains(process))
            .collect();
        for victim in &reservation.victims {
            self.sigkill.dying.insert(victim.process);
            self.thread_tree.granted_exits.insert(victim.process);
            // A committed SIGKILL dooms its victim for the child-wait
            // deadlock check (https://github.com/rrnewton/hermit/issues/3904):
            // a reserved send does not reach the per-send notification.
            self.record_committed_sigkill(victim.tid, Some(victim.process));
            // The group dies of SIGKILL, which never dumps core: its zombie
            // keeps the signal as its exit code, recorded at this turn,
            // where it is retired, not at its host-timed deregistration.
            self.record_exit_code(victim.process, libc::SIGKILL);
        }
        for victim in &reservation.victims {
            info!(
                "[scheduler] retiring dettid {} of SIGKILLed process {} at the kill turn",
                victim.tid, victim.process
            );
            if !self.sigkill.held_receipts.remove(&victim.tid) {
                self.sigkill.unaccounted.insert(victim.tid);
            }
            self.logically_kill_thread(&victim.tid, &victim.process, victim.mm);
        }
        self.sigkill.dying.clear();
        let mut processes: Vec<DetPid> = reservation
            .victims
            .iter()
            .map(|victim| victim.process)
            .collect();
        processes.dedup();
        self.child_exit_publications_completed
            .extend(published.iter().copied());
        // The processes of one send die together, and the kernel publishes
        // their exits to a shared parent in an order the host chooses: they
        // form one cohort for the child-exit ledger, which decides which of
        // them the kernel's coalesced SIGCHLD names.
        let cohort = (processes.len() > 1).then_some(token);
        for process in processes {
            // A process the zap kills whose parent dies in this same
            // transition is reparented to its namespace's reaper, the dying
            // init, which reaps it inside its own exit
            // (`zap_pid_ns_processes`): no live guest is notified of it.
            let parent_dies_too = reservation.zapped.contains(&process)
                && self
                    .thread_tree
                    .parent_process(&process)
                    .is_some_and(|parent| {
                        reservation
                            .victims
                            .iter()
                            .any(|victim| victim.process == parent)
                    });
            if !already_notified.contains(&process) && !parent_dies_too {
                self.own_killed_child_notification(
                    process,
                    reservation.uid,
                    cohort,
                    reservation.sender,
                );
            }
        }
        // A report the notification did not consume is forgotten, as
        // retiring the leader intended.
        for process in &published {
            self.child_exit_publications_completed.remove(process);
        }
        reservation.victims
    }

    /// The parent's notification of `process`'s death by SIGKILL, owned at the
    /// kill turn as an Exit grant owns it: when Linux would discard the
    /// parent's SIGCHLD, a hold until the kernel's publication; otherwise
    /// Linux's siginfo (`CLD_KILLED`, `SIGKILL`) on the scheduler's copy, and
    /// the child-exit timer. The first copy delivered stands for the exit
    /// (`child_exit_sigchld`). `sender` sent the SIGKILL, in its committed
    /// turn, which fences the parent's copy (`SigchldFence::by`).
    fn own_killed_child_notification(
        &mut self,
        process: DetPid,
        uid: u32,
        cohort: Option<u64>,
        sender: DetTid,
    ) {
        let Some(parent) = self.thread_tree.parent_process(&process) else {
            return;
        };
        if !self.should_synthesize_child_exit_signal(parent) {
            return;
        }
        // A child whose exit signal is not SIGCHLD (a raw clone with exit
        // signal 0 or SIGUSR1) is not notified with SIGCHLD: Linux sends its
        // own exit signal, if any, and the kernel delivers that itself.
        if matches!(
            self.thread_tree.notification_signal(process),
            Some(signal) if signal != libc::SIGCHLD
        ) {
            return;
        }
        let notification = match self.child_exit_publication() {
            Ok(super::ChildExitPublication::Reported) => {
                self.classify_child_exit_notification(process, parent)
            }
            Err(_) => super::ChildExitNotification::Undecided,
        };
        match notification {
            super::ChildExitNotification::None | super::ChildExitNotification::Discard => {
                if !self.child_exit_publications_completed.remove(&process) {
                    self.child_exit_publications_pending.insert(process);
                    self.sigkill.unpublished.insert(process);
                }
                // A discarded copy is pending at a point the schedule fixes;
                // an ignored one is never sent (`fence_child_exit_sigchld`).
                self.fence_child_exit_sigchld(parent, Some(notification), sender);
            }
            super::ChildExitNotification::Deliver | super::ChildExitNotification::Undecided => {
                // The kernel sends the parent its own SIGCHLD too, once the
                // tracer has reaped the victim. The fence waits for that
                // publication, and the sender waits for it before its `kill`
                // returns (`CommitSigkill`), so the kernel's copy is pending at
                // a point the schedule fixes and is delivered first; the
                // scheduler's copy then sends nothing (`child_exit_sigchld`).
                if self.child_exit_publication().is_ok()
                    && !self.child_exit_publications_completed.remove(&process)
                {
                    self.child_exit_publications_pending.insert(process);
                    self.sigkill.unpublished.insert(process);
                }
                if self.child_exit_publication().is_ok() {
                    self.fence_child_exit_sigchld(parent, Some(notification), sender);
                }
                self.child_exit_sigchld.exit_status.insert(
                    process,
                    super::child_exit_sigchld::ChildExitSiginfo {
                        code: libc::CLD_KILLED,
                        pid: process.as_raw(),
                        uid,
                        status: libc::SIGKILL,
                    },
                );
                let deadline = self.committed_time + super::LogicalTime::from_nanos(1);
                let parent_thread = if self.models_signal_targets {
                    self.thread_tree
                        .process_wait
                        .get(&process)
                        .map_or(parent, |metadata| metadata.wait_owner)
                } else {
                    parent
                };
                if self.backend.reports_kernel_child_exit_signals
                    && self.child_exit_sigchld.own(parent, process)
                    && let Some(cohort) = cohort
                {
                    self.child_exit_sigchld.join_cohort(process, cohort);
                }
                self.blocked.timed_waiters.insert_child_exit(
                    deadline,
                    process,
                    parent,
                    parent_thread,
                );
            }
        }
    }

    /// Retire every thread still registered, in DetTid order, as a committed
    /// victim of a kill the scheduler does not send itself: the termination
    /// that unwinds the guest at a terminal outcome (`unwind_terminal_outcome`)
    /// kills every guest thread, and their deaths reach the scheduler as
    /// deregistrations in the order the host reports them. Retired here, each death is then
    /// only accounted ([`Self::route_sigkill_receipt`]), so the log the run
    /// ends with, and the scheduler's state, do not depend on that order. The
    /// scheduler grants no turn after this. As for a committed SIGKILL
    /// ([`Self::commit_sigkill`]), every victim process is marked dying and
    /// its exit granted before any is retired, so re-parenting passes over a
    /// subreaper that dies too, and a parent-death signal is held, not sent,
    /// as at any committed exit (nothing drains it before the guest is gone).
    ///
    /// Not retired here: every thread on a backend that does not retire a
    /// kill's victims at the kill turn, and one with no recorded process or
    /// address-space identity (a named determinism loss), which keep their
    /// host-timed deregistrations, and a thread reserved by a send, whose
    /// deregistration is a held receipt that retires nothing.
    pub(crate) fn retire_threads_at_unwind(&mut self) -> Vec<DetTid> {
        if !retires_sigkill_at_the_kill_turn(&self.backend) {
            return Vec::new();
        }
        let mut victims = Vec::new();
        for &tid in self.next_turns.keys() {
            if self.sigkill.reserved.contains_key(&tid) {
                continue;
            }
            let (Some(process), Some(mm)) = (self.registered_process(tid), self.thread_mm(tid))
            else {
                crate::detlog::write_loss_notice(&format!(
                    "thread {tid}, killed by the unwind of a terminal outcome, has no recorded process or address-space identity, so its death is retired at its host-timed deregistration"
                ));
                continue;
            };
            victims.push(SigkillVictim { tid, process, mm });
        }
        for victim in &victims {
            self.sigkill.dying.insert(victim.process);
            self.thread_tree.granted_exits.insert(victim.process);
        }
        for victim in &victims {
            self.sigkill.unaccounted.insert(victim.tid);
            self.logically_kill_thread(&victim.tid, &victim.process, victim.mm);
        }
        self.sigkill.dying.clear();
        victims.into_iter().map(|victim| victim.tid).collect()
    }

    /// Whether a committed victim's physical exit is still unaccounted, so no
    /// turn may be selected yet. A PID namespace init whose exit waits for
    /// reaps outside its namespace (`exit_waits_for_outside_reaps`) does not
    /// hold the fence: its exit's publication holds every other guest
    /// instead, while the members' parents reap
    /// (`Scheduler::publication_hold_reapers`).
    pub(crate) fn sigkill_fence_holds(&self) -> bool {
        self.sigkill.unaccounted.iter().any(|tid| {
            !self
                .thread_tree
                .process_of(*tid)
                .is_some_and(|process| self.exit_waits_for_outside_reaps(process))
        }) || self.sigkill.unpublished.iter().any(|process| {
            self.child_exit_publications_pending.contains(process)
                && !self.exit_waits_for_outside_reaps(*process)
        })
    }

    /// The kernel published `process`'s exit: a victim's publication no
    /// longer holds the fence.
    pub(crate) fn note_sigkill_publication(&mut self, process: DetPid) {
        self.sigkill.unpublished.remove(&process);
    }

    /// Whether reservation `token` includes the sender's own process, so it is
    /// committed before it is sent and its victims cannot have died yet.
    pub(crate) fn sigkill_reservation_includes_sender(&self, token: u64) -> bool {
        self.sigkill
            .reservations
            .get(&token)
            .is_some_and(|reservation| reservation.includes_sender)
    }

    /// Whether a committed send's `victims` are settled: each one's physical
    /// exit is accounted and each one's exit is published to its parent, so
    /// the sender's `kill` may return. A PID namespace init whose exit waits
    /// for members' parents outside the namespace to reap them
    /// (`exit_waits_for_outside_reaps`) counts as settled: Linux completes
    /// its exit only after those reaps, which the publication hold admits
    /// once the `kill` has returned, and the sender may be one of the
    /// parents.
    pub(crate) fn sigkill_settled(&self, victims: &[SigkillVictim]) -> bool {
        victims.iter().all(|victim| {
            self.exit_waits_for_outside_reaps(victim.process)
                || (!self.sigkill.unaccounted.contains(&victim.tid)
                    && !self
                        .child_exit_publications_pending
                        .contains(&victim.process))
        })
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-init-exit-reapers)
    /// Whether `process` is a PID namespace init whose exit waits for members
    /// of its namespace to be reaped by their parents outside it, none of
    /// them the init's own parent (`Scheduler::pid_namespace_end_waiting_reaps`,
    /// `Scheduler::init_parent_reaps_a_member`): its physical exit and its
    /// publication come only after those reaps, which the publication hold
    /// admits (`Scheduler::publication_hold_reapers`). Neither the fence
    /// (`sigkill_fence_holds`) nor a sender's `kill` (`sigkill_settled`)
    /// waits for them, so those parents can run.
    pub(crate) fn exit_waits_for_outside_reaps(&self, process: DetPid) -> bool {
        !self.pid_namespace_end_waiting_reaps(process).is_empty()
            && self.init_parent_reaps_a_member(process).is_none()
    }

    /// Record that the SIGKILL fence, or a sender's `kill`, waited `waited`
    /// past the valve: the daemon loop refuses the run.
    pub(crate) fn refuse_unsettled_sigkill(&mut self, waited: std::time::Duration) {
        if self.sigkill_fence_refusal.is_none() {
            let refusal = SigkillFenceRefusal {
                unaccounted: self.sigkill.unaccounted.iter().copied().collect(),
                unpublished: self
                    .sigkill
                    .unpublished
                    .iter()
                    .copied()
                    .filter(|process| self.child_exit_publications_pending.contains(process))
                    .collect(),
                waited,
            };
            tracing::error!("[sigkill] {}", refusal);
            self.sigkill_fence_refusal = Some(refusal);
        }
    }

    /// Whether a guest's reserved SIGKILL owns `process`'s deaths: a reserved
    /// send names one of its threads. Such a send retires every thread it
    /// names at its kill turn, so a death it caused, reported before that
    /// turn, is never a signal death to wait for at a deregistration
    /// (`Scheduler::note_signal_killed_group`); after the turn no thread of
    /// the process is left to wait for.
    ///
    /// A committed send's record in `sigkilled_processes` does not count: a
    /// send that could not be reserved (`SigkillRefusal`) is recorded there
    /// after the physical send but retires nothing, and its victims' deaths
    /// arrive at their deregistrations like any other signal death.
    pub(crate) fn sigkill_owns_process(&self, process: DetPid) -> bool {
        self.sigkill.reservations.values().any(|reservation| {
            reservation
                .victims
                .iter()
                .any(|victim| victim.process == process)
        })
    }

    /// Whether `process` is a victim of the SIGKILL being committed right now.
    pub(crate) fn is_dying_sigkill_victim(&self, process: DetPid) -> bool {
        self.sigkill.dying.contains(&process)
    }

    /// Whether `tid` is a committed victim whose physical exit is not
    /// accounted yet. Its ordinary requests are never answered: wherever one
    /// is at the commit (filed, admitted but not completed, or arriving
    /// later, like a background operation's late rejoin), answering it would
    /// resume a callback the kernel is ending. Only its consuming cleanup is
    /// admitted.
    pub(crate) fn is_unaccounted_sigkill_victim(&self, tid: DetTid) -> bool {
        self.sigkill.unaccounted.contains(&tid)
    }

    /// The threads reservation `token`'s send kills, each with the address
    /// space it registered with, in tid order: its victims, and its sender too
    /// when the send ends the sender's own process. Empty for a token that is
    /// not reserved.
    pub(crate) fn sigkill_dying_threads(&self, token: u64) -> Vec<(DetTid, MmId)> {
        let Some(reservation) = self.sigkill.reservations.get(&token) else {
            return Vec::new();
        };
        let mut dying: Vec<(DetTid, MmId)> = reservation
            .victims
            .iter()
            .map(|victim| (victim.tid, victim.mm))
            .collect();
        if reservation.includes_sender
            && let Some(mm) = self.thread_mm(reservation.sender)
        {
            dying.push((reservation.sender, mm));
        }
        dying.sort_by_key(|(tid, _)| *tid);
        dying
    }

    /// Keep the robust lists the sender of reservation `token` recorded before
    /// its send, for the threads it kills (`Self::sigkill_dying_threads`) whose
    /// receipt has not come; a list for any other thread is dropped. They are
    /// kept apart from the reservation, which the commit removes before the
    /// victims' exit callbacks take them.
    pub(crate) fn record_sigkill_robust_lists(
        &mut self,
        token: u64,
        lists: Vec<(DetTid, MmId, RobustListSnapshot)>,
    ) {
        let dying = self.sigkill_dying_threads(token);
        for (tid, mm, list) in lists {
            // A victim whose receipt already came died on its own before the
            // send, and walked its own list then; nothing would take this.
            if dying.contains(&(tid, mm)) && !self.sigkill.accounted.contains(&tid) {
                self.sigkill.robust_lists.insert((tid, mm), (token, list));
            }
        }
    }

    /// The robust list recorded for thread `tid` of address space `mm` before
    /// the SIGKILL that killed it, taken by its exit callback.
    pub(crate) fn take_sigkill_robust_list(
        &mut self,
        tid: DetTid,
        mm: MmId,
    ) -> Option<RobustListSnapshot> {
        self.sigkill
            .robust_lists
            .remove(&(tid, mm))
            .map(|(_token, list)| list)
    }

    /// Retain a victim's non-empty owner-death wake batch instead of running
    /// it at receipt, and say whether it was retained. Selecting waiters,
    /// consuming the fuzz arm's selection randomness and logging the result
    /// all depend on order, and receipts arrive in host order. A retained
    /// batch runs when the cohort is complete; the victim's exit path does
    /// not wait for that.
    pub(crate) fn retain_sigkill_victim_wakes(
        &mut self,
        from: DetTid,
        wakes: &[(DetTid, FutexID)],
    ) -> bool {
        if wakes.is_empty()
            || !(self.sigkill.reserved.contains_key(&from)
                || self.sigkill.unaccounted.contains(&from))
        {
            return false;
        }
        let position = self.sigkill.wake_batches.entry(from).or_default();
        self.sigkill
            .retained_wakes
            .insert((from, *position), wakes.to_vec());
        *position += 1;
        true
    }

    /// Run the retained wake batches of every victim `select` names, in
    /// (victim, position) order, and log each result.
    fn run_retained_wakes_of(&mut self, select: impl Fn(DetTid) -> bool) {
        let keys: Vec<(DetTid, u64)> = self
            .sigkill
            .retained_wakes
            .keys()
            .filter(|(victim, _)| select(*victim))
            .copied()
            .collect();
        for key in keys {
            let wakes = self.sigkill.retained_wakes.remove(&key).unwrap();
            let counts = self.wake_futex_waiters_after_exit(&wakes);
            for ((owner, futex), count) in wakes.into_iter().zip(counts) {
                info!(
                    "[detcore, dtid {}] robust-list owner death woke {} waiter(s) on futex {:?} after physical exit",
                    owner, count, futex,
                );
            }
        }
        let retained = &self.sigkill.retained_wakes;
        self.sigkill
            .wake_batches
            .retain(|victim, _| retained.keys().any(|(tid, _)| tid == victim));
    }

    /// Whether futex wakes a SIGKILL victim's exit left are retained until
    /// the fence lifts (`run_retained_sigkill_wakes`).
    pub(crate) fn has_retained_sigkill_wakes(&self) -> bool {
        !self.sigkill.retained_wakes.is_empty()
    }

    /// Once no committed victim's physical exit is outstanding, run every
    /// retained wake batch, before step2 drains anything.
    pub(crate) fn run_retained_sigkill_wakes(&mut self) {
        if !self.sigkill_fence_holds() {
            let accounted: Vec<_> = self
                .sigkill
                .accounted
                .iter()
                .filter(|tid| !self.sigkill.reserved.contains_key(tid))
                .copied()
                .collect();
            self.settle_reserved_input_fence(&accounted);
        }
        if !self.sigkill_fence_holds() && !self.sigkill.retained_wakes.is_empty() {
            self.run_retained_wakes_of(|_| true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// root 1 with children 2 (the sender) and 3 (the target, two threads: 3
    /// and 4), every thread live and registered with an address space.
    fn family() -> Scheduler {
        let mut scheduler = Scheduler::new(&Config::default());
        let [root, sender, target, worker] = [1, 2, 3, 4].map(DetPid::from_raw);
        scheduler.thread_tree.add_child(root, root, true);
        scheduler.thread_tree.add_child(root, sender, true);
        scheduler.thread_tree.add_child(root, target, true);
        scheduler.thread_tree.add_child(target, worker, false);
        for tid in [root, sender, target, worker] {
            super::super::test::register_known_thread_for(&mut scheduler, tid);
            scheduler.record_thread_mm(tid, MmId::initial(tid));
        }
        scheduler
    }

    fn live(scheduler: &Scheduler, tid: i32) -> bool {
        scheduler.next_turns.contains_key(&DetTid::from_raw(tid))
    }

    /// A sender's recorded robust lists are kept for exactly the threads its
    /// send kills, each taken once by that thread's exit callback.
    #[test]
    fn recorded_robust_lists_are_kept_for_the_threads_the_send_kills() {
        let mut scheduler = family();
        let [sender, target, worker] = [2, 3, 4].map(DetTid::from_raw);
        let mm = |tid: DetTid| MmId::initial(tid);
        let token = scheduler
            .reserve_sigkill(sender, DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        assert_eq!(
            scheduler.sigkill_dying_threads(token),
            vec![(target, mm(target)), (worker, mm(worker))]
        );
        let list = RobustListSnapshot::default;
        scheduler.record_sigkill_robust_lists(
            token,
            vec![
                (sender, mm(sender), list()),
                (target, mm(target), list()),
                (worker, mm(sender), list()),
                (worker, mm(worker), list()),
            ],
        );
        scheduler.commit_sigkill(token, true);
        // The sender survives, and a list under another address space is no
        // thread's this send kills.
        assert!(
            scheduler
                .take_sigkill_robust_list(sender, mm(sender))
                .is_none()
        );
        assert!(
            scheduler
                .take_sigkill_robust_list(worker, mm(sender))
                .is_none()
        );
        assert!(
            scheduler
                .take_sigkill_robust_list(worker, mm(worker))
                .is_some()
        );
        assert!(
            scheduler
                .take_sigkill_robust_list(worker, mm(worker))
                .is_none()
        );
        // A receipt drops a list its thread never took.
        scheduler.route_sigkill_receipt(target);
        assert!(
            scheduler
                .take_sigkill_robust_list(target, mm(target))
                .is_none()
        );
    }

    /// An unwound send kills nobody, so it keeps none of its lists; a victim
    /// that died before the record keeps none either; a send that ends its
    /// sender's own process records the sender's list too.
    #[test]
    fn an_unwound_send_keeps_no_robust_list_and_a_self_send_keeps_the_senders() {
        let mut scheduler = family();
        let [sender, target, worker] = [2, 3, 4].map(DetTid::from_raw);
        let mm = |tid: DetTid| MmId::initial(tid);
        let token = scheduler
            .reserve_sigkill(sender, DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        scheduler.record_sigkill_robust_lists(
            token,
            vec![(target, mm(target), RobustListSnapshot::default())],
        );
        scheduler.commit_sigkill(token, false);
        assert!(
            scheduler
                .take_sigkill_robust_list(target, mm(target))
                .is_none()
        );

        let own = scheduler
            .reserve_sigkill(worker, DetPid::from_raw(3), 0)
            .unwrap();
        assert!(own.includes_sender);
        assert_eq!(
            scheduler.sigkill_dying_threads(own.token),
            vec![(target, mm(target)), (worker, mm(worker))]
        );

        // A victim that died on its own before the record keeps none.
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(sender, DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        assert_eq!(
            scheduler.route_sigkill_receipt(target),
            SigkillReceipt::Held
        );
        scheduler.record_sigkill_robust_lists(
            token,
            vec![
                (target, mm(target), RobustListSnapshot::default()),
                (worker, mm(worker), RobustListSnapshot::default()),
            ],
        );
        scheduler.commit_sigkill(token, true);
        assert!(
            scheduler
                .take_sigkill_robust_list(target, mm(target))
                .is_none()
        );
        assert!(
            scheduler
                .take_sigkill_robust_list(worker, mm(worker))
                .is_some()
        );
        scheduler.route_sigkill_receipt(worker);
    }

    /// The commit retires every thread of the target at the sending turn, and
    /// holds turn selection until each one's deregistration arrives.
    #[test]
    fn a_committed_sigkill_retires_the_whole_target_and_fences_until_accounted() {
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        assert!(live(&scheduler, 3) && live(&scheduler, 4));

        let victims = scheduler.commit_sigkill(token, true);

        assert_eq!(
            victims.iter().map(|v| v.tid.as_raw()).collect::<Vec<_>>(),
            [3, 4]
        );
        assert!(!live(&scheduler, 3) && !live(&scheduler, 4));
        assert!(
            scheduler
                .logically_exited_processes
                .contains(&DetPid::from_raw(3))
        );
        assert!(scheduler.sigkill_fence_holds());
        assert_eq!(
            scheduler.route_sigkill_receipt(DetTid::from_raw(4)),
            SigkillReceipt::Committed
        );
        assert!(scheduler.sigkill_fence_holds());
        assert_eq!(
            scheduler.route_sigkill_receipt(DetTid::from_raw(3)),
            SigkillReceipt::Committed
        );
        assert!(
            scheduler.sigkill_fence_holds(),
            "the victim's exit is not yet published to its parent"
        );
        scheduler.complete_child_exit_publication(DetPid::from_raw(3));
        assert!(!scheduler.sigkill_fence_holds());
        // A duplicate receipt is ordinary, and changes nothing.
        assert_eq!(
            scheduler.route_sigkill_receipt(DetTid::from_raw(3)),
            SigkillReceipt::Ordinary
        );
    }

    /// The fence waits for the victims' publications only: another process's
    /// exit awaiting its publication does not hold turn selection.
    #[test]
    fn the_fence_waits_for_no_publication_but_the_victims() {
        let mut scheduler = family();
        let bystander = DetPid::from_raw(2);
        scheduler.child_exit_publications_pending.insert(bystander);
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        scheduler.commit_sigkill(token, true);
        for tid in [3, 4] {
            scheduler.route_sigkill_receipt(DetTid::from_raw(tid));
        }
        assert!(scheduler.sigkill_fence_holds());
        scheduler.complete_child_exit_publication(DetPid::from_raw(3));
        assert!(!scheduler.sigkill_fence_holds());
        assert!(
            scheduler
                .child_exit_publications_pending
                .contains(&bystander)
        );
    }

    /// A victim's receipt is counted once; a new thread registered on the same
    /// tid is a different thread, whose deregistration counts again.
    #[test]
    fn a_new_thread_on_a_victims_tid_is_accounted_afresh() {
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        scheduler.commit_sigkill(token, true);
        let tid = DetTid::from_raw(4);
        scheduler.route_sigkill_receipt(tid);
        assert!(scheduler.sigkill_receipt_already_counted(tid));
        // As the registration of a new thread does (`GlobalState`'s
        // registration handler).
        scheduler.forget_committed_exit(tid);
        assert!(
            !scheduler.sigkill_receipt_already_counted(tid),
            "the new thread inherits the old one's counted receipt"
        );
    }

    /// A victim's receipt that arrives while the sender is still in its send
    /// is held: it retires nothing, so the retirement still happens at the
    /// commit, and the fence does not wait for it again.
    #[test]
    fn an_early_receipt_is_held_until_the_commit() {
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;

        assert_eq!(
            scheduler.route_sigkill_receipt(DetTid::from_raw(4)),
            SigkillReceipt::Held
        );
        assert!(live(&scheduler, 4), "a held receipt retires nothing");

        scheduler.commit_sigkill(token, true);
        assert!(!live(&scheduler, 4));
        scheduler.route_sigkill_receipt(DetTid::from_raw(3));
        scheduler.complete_child_exit_publication(DetPid::from_raw(3));
        assert!(
            !scheduler.sigkill_fence_holds(),
            "the held receipt was counted"
        );
    }

    /// A failed send retires nothing; a receipt held meanwhile then takes the
    /// ordinary path.
    #[test]
    fn a_failed_send_unwinds_the_reservation() {
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        scheduler.route_sigkill_receipt(DetTid::from_raw(4));

        assert!(scheduler.commit_sigkill(token, false).is_empty());

        assert!(live(&scheduler, 3), "no kill happened");
        assert!(
            !live(&scheduler, 4),
            "the held receipt took the ordinary path"
        );
        assert!(!scheduler.sigkill_fence_holds());
        assert_eq!(
            scheduler.route_sigkill_receipt(DetTid::from_raw(3)),
            SigkillReceipt::Ordinary
        );
    }

    /// An unknown target, a missing address-space identity and a second
    /// reservation of the same victim are refused, and keep the ordinary path.
    /// A send to the sender's own single-threaded process reserves no victim
    /// but says it includes the sender.
    #[test]
    fn sends_the_protocol_cannot_cover_are_refused() {
        let mut scheduler = family();
        let [sender, target] = [2, 3].map(DetPid::from_raw);
        let own = scheduler.reserve_sigkill(sender, sender, 0).unwrap();
        assert!(own.includes_sender);
        scheduler.commit_sigkill(own.token, false);
        assert_eq!(
            scheduler.reserve_sigkill(sender, DetPid::from_raw(99), 0),
            Err(SigkillRefusal::NoTarget)
        );
        scheduler.thread_mms.remove(&DetTid::from_raw(4));
        assert_eq!(
            scheduler.reserve_sigkill(sender, target, 0),
            Err(SigkillRefusal::UnknownAddressSpace(DetTid::from_raw(4)))
        );
        scheduler.record_thread_mm(DetTid::from_raw(4), MmId::initial(DetTid::from_raw(4)));
        let _reserved = scheduler.reserve_sigkill(sender, target, 0).unwrap();
        assert_eq!(
            scheduler.reserve_sigkill(DetPid::from_raw(1), target, 0),
            Err(SigkillRefusal::AlreadyReserved(DetTid::from_raw(3)))
        );
    }

    /// A process-group SIGKILL reserves and retires every live member, in pid
    /// order; a group that contains the sender's own process is refused.
    #[test]
    fn a_process_group_sigkill_retires_every_member() {
        let mut scheduler = family();
        let [root, sender, target] = [1, 2, 3].map(DetPid::from_raw);
        let group = DetPid::from_raw(77);
        assert!(scheduler.thread_tree.set_process_group(target, group));
        assert!(scheduler.thread_tree.set_process_group(root, group));
        let reserved = scheduler.reserve_sigkill_group(sender, group, 0).unwrap();
        assert!(!reserved.includes_sender);
        let victims = scheduler.commit_sigkill(reserved.token, true);
        assert_eq!(
            victims.iter().map(|v| v.tid.as_raw()).collect::<Vec<_>>(),
            [1, 3, 4]
        );
        assert!(!live(&scheduler, 1) && !live(&scheduler, 3) && !live(&scheduler, 4));
        assert!(live(&scheduler, 2));

        // A group containing the sender: its other members are victims, and
        // the sender's own thread is not.
        let mut scheduler = family();
        assert!(scheduler.thread_tree.set_process_group(sender, group));
        assert!(scheduler.thread_tree.set_process_group(target, group));
        let reserved = scheduler.reserve_sigkill_group(sender, group, 0).unwrap();
        assert!(reserved.includes_sender);
        let victims = scheduler.commit_sigkill(reserved.token, true);
        assert_eq!(
            victims.iter().map(|v| v.tid.as_raw()).collect::<Vec<_>>(),
            [3, 4]
        );
        assert!(live(&scheduler, 2));
    }

    /// [`family`], with process 3 the init of a PID namespace of its own
    /// (its thread 4 with it) and process 5, its child, a member of that
    /// namespace.
    fn namespace_family() -> Scheduler {
        let mut scheduler = family();
        let [init, worker, member] = [3, 4, 5].map(DetPid::from_raw);
        scheduler.thread_tree.add_child(init, member, true);
        super::super::test::register_known_thread_for(&mut scheduler, member);
        scheduler.record_thread_mm(member, MmId::initial(member));
        scheduler.thread_tree.mark_pid_namespace_init(init);
        let namespaces = &mut scheduler.thread_tree.pid_namespaces;
        namespaces.record(init, &[init], &[3, 1]).unwrap();
        namespaces.record(worker, &[init], &[4, 2]).unwrap();
        namespaces.record(member, &[init], &[5, 3]).unwrap();
        scheduler
    }

    /// A SIGKILL to a PID namespace's init from a process above its
    /// namespace kills it (`send_signal_locked` forces it), and the init's
    /// exit kills the namespace's other processes (`zap_pid_ns_processes`):
    /// all are victims of the one send, retired at its commit.
    #[test]
    fn a_namespace_init_killed_from_above_takes_its_namespace_with_it() {
        let mut scheduler = namespace_family();
        let [sender, init] = [2, 3].map(DetPid::from_raw);
        assert_eq!(
            scheduler.namespace_init_sigkill(sender, init),
            NamespaceInitSigkill::Killed {
                members: vec![DetPid::from_raw(5)]
            }
        );
        let reserved = scheduler.reserve_sigkill(sender, init, 0).unwrap();
        let victims = scheduler.commit_sigkill(reserved.token, true);
        assert_eq!(
            victims.iter().map(|v| v.tid.as_raw()).collect::<Vec<_>>(),
            [3, 4, 5]
        );
        assert!(!live(&scheduler, 3) && !live(&scheduler, 4) && !live(&scheduler, 5));
        assert!(live(&scheduler, 2));
    }

    /// A SIGKILL to a PID namespace's init from inside its namespace is
    /// discarded (`sig_task_ignored`): nothing is reserved and every process
    /// lives on.
    #[test]
    fn a_namespace_init_is_spared_a_sigkill_from_inside() {
        let mut scheduler = namespace_family();
        let [init, member] = [3, 5].map(DetPid::from_raw);
        assert_eq!(
            scheduler.namespace_init_sigkill(member, init),
            NamespaceInitSigkill::Spared
        );
        assert_eq!(
            scheduler.reserve_sigkill(member, init, 0),
            Err(SigkillRefusal::Spared)
        );
        assert!(live(&scheduler, 3) && live(&scheduler, 5));
    }

    /// An init's exit takes its namespace's live processes with it: they are
    /// retired at the init's grant, and turn selection waits for each one's
    /// physical exit.
    #[test]
    fn a_namespace_inits_exit_retires_its_members_at_the_grant() {
        let mut scheduler = namespace_family();
        let init = DetPid::from_raw(3);
        assert!(scheduler.retire_namespace_zap_victims(init));
        assert!(!live(&scheduler, 5));
        assert!(scheduler.sigkill.unaccounted.contains(&DetTid::from_raw(5)));
        assert!(live(&scheduler, 2));
    }

    /// A backend that reports deaths another way is not covered.
    #[test]
    fn backends_with_their_own_death_reports_are_refused() {
        let config = Config::default().with_backend(|backend| {
            backend.requires_thread_directed_process_signals = true;
        });
        let mut scheduler = Scheduler::new(&config);
        let [root, target] = [1, 3].map(DetPid::from_raw);
        scheduler.thread_tree.add_child(root, root, true);
        scheduler.thread_tree.add_child(root, target, true);
        assert_eq!(
            scheduler.reserve_sigkill(root, target, 0),
            Err(SigkillRefusal::Backend)
        );
    }

    /// Two victims of one send each deliver an owner-death batch, for
    /// different futexes with three surviving waiters each, in either order,
    /// with a step2 between the receipts (design revision 4, R2). The waiters
    /// woken, the run-queue order and the fuzz arm's next draw must not depend
    /// on the order, under FIFO and under the fuzz arm.
    ///
    /// This verifies the retention protocol, not a SIGKILL producer: on
    /// ptrace today a SIGKILL victim stages no owner-death batch (the
    /// fatal-signal case of https://github.com/rrnewton/hermit/issues/2082),
    /// so the batches are handed to the scheduler as
    /// `GlobalState::recv_robust_list_wakes` would hand them.
    #[test]
    fn victims_owner_death_wakes_do_not_depend_on_receipt_order() {
        let mm = MmId::initial(DetTid::from_raw(3));
        let futexes = [0x404100, 0x404200].map(|addr| FutexID::private(mm, addr));
        let run = |fuzz: bool, reverse: bool| {
            let mut scheduler = family();
            scheduler.fuzz_futexes = fuzz;
            for (futex, waiters) in futexes.iter().zip([[11, 12, 13], [14, 15, 16]]) {
                for raw in waiters {
                    let tid = DetTid::from_raw(raw);
                    super::super::test::register_known_thread_for(&mut scheduler, tid);
                    scheduler.sleep_futex_waiter(&tid, *futex, None, u32::MAX, None);
                }
            }
            let token = scheduler
                .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
                .unwrap()
                .token;
            scheduler.commit_sigkill(token, true);
            let mut receipts = [
                (DetTid::from_raw(3), futexes[0]),
                (DetTid::from_raw(4), futexes[1]),
            ];
            if reverse {
                receipts.reverse();
            }
            for (victim, futex) in receipts {
                // As `GlobalState::recv_robust_list_wakes` does.
                if !scheduler.retain_sigkill_victim_wakes(victim, &[(victim, futex)]) {
                    scheduler.wake_futex_waiters_after_exit(&[(victim, futex)]);
                }
                let _ = scheduler.step2_drain_prefix();
                assert_eq!(
                    scheduler.route_sigkill_receipt(victim),
                    SigkillReceipt::Committed
                );
                let _ = scheduler.step2_drain_prefix();
            }
            assert!(scheduler.sigkill_fence_holds(), "the exit is unpublished");
            scheduler.complete_child_exit_publication(DetPid::from_raw(3));
            let _ = scheduler.step2_drain_prefix();
            let still_waiting: Vec<Vec<DetTid>> = futexes
                .iter()
                .map(|futex| {
                    scheduler
                        .blocked
                        .futex_waiters
                        .get(futex)
                        .map(|waiters| waiters.iter().map(|w| w.dettid).collect())
                        .unwrap_or_default()
                })
                .collect();
            let queue: Vec<DetTid> = scheduler.run_queue.tids().copied().collect();
            let next_draw: u64 = rand::RngExt::random(&mut scheduler.fuzz_prng);
            (still_waiting, queue, next_draw)
        };
        for fuzz in [false, true] {
            let forward = run(fuzz, false);
            assert_eq!(forward.0.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2]);
            assert_eq!(forward, run(fuzz, true), "fuzz={fuzz}");
        }
    }

    /// In record and replay, a victim with a background operation in flight
    /// is refused: its result may be recorded with a rejoin that is never
    /// consumed. A vfork parent whose vfork has not returned is the exception:
    /// its child has not reached a release edge, so no result exists. Once the
    /// child releases it, the vfork returns, and the refusal applies again.
    #[test]
    fn record_mode_refuses_a_background_victim_except_an_unreturned_vfork() {
        let victim = DetTid::from_raw(3);
        for (case, refused) in [
            ("background read", true),
            ("vfork not returned", false),
            ("vfork released", true),
        ] {
            let mut scheduler = family();
            scheduler.recordreplay_modes = true;
            scheduler
                .blocked
                .external_io_blockers
                .insert(victim, crate::resources::ExternalOpId::new(victim, 1));
            match case {
                "vfork not returned" => {
                    scheduler.vfork_barriers.insert(victim, None);
                }
                "vfork released" => {
                    scheduler
                        .vfork_barriers
                        .insert(victim, Some(DetTid::from_raw(9)));
                    scheduler.released_vfork_barriers.insert(victim);
                }
                _ => {}
            }
            let reserved = scheduler.reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0);
            assert_eq!(
                matches!(reserved, Err(SigkillRefusal::BackgroundOperation(tid)) if tid == victim),
                refused,
                "{case}: {reserved:?}"
            );
        }
    }

    /// A SIGKILLed raw clone child whose exit signal is SIGUSR1 or 0 gets no
    /// synthetic SIGCHLD and no publication hold: Linux notifies its parent
    /// with its own exit signal, if any, which the kernel delivers.
    #[test]
    fn a_killed_child_with_a_non_sigchld_exit_signal_gets_no_synthetic_sigchld() {
        for exit_signal in [libc::SIGUSR1, 0] {
            let mut scheduler = Scheduler::new(&Config::default());
            let [root, sender, child] = [1, 2, 3].map(DetPid::from_raw);
            scheduler.thread_tree.add_child(root, root, true);
            scheduler.thread_tree.add_child(root, sender, true);
            scheduler.thread_tree.add_child_with_wait_metadata(
                root,
                child,
                true,
                false,
                exit_signal,
            );
            for tid in [root, sender, child] {
                super::super::test::register_known_thread_for(&mut scheduler, tid);
                scheduler.record_thread_mm(tid, MmId::initial(tid));
            }
            let token = scheduler.reserve_sigkill(sender, child, 0).unwrap().token;
            scheduler.commit_sigkill(token, true);
            let timer_armed = scheduler.blocked.timed_waiters.iter().any(|(_, event)| {
                matches!(
                    event,
                    super::super::TimedEvent::SignalEvt(
                        super::super::timed_waiters::SignalTimerId::ChildExit { child: exited, .. },
                        ..
                    ) if exited == child
                )
            });
            assert!(!timer_armed, "exit signal {exit_signal}");
            assert!(
                scheduler.child_exit_publications_pending.is_empty(),
                "exit signal {exit_signal}"
            );
        }
    }

    /// A committed SIGKILL dooms each victim process for the child-wait
    /// deadlock check of https://github.com/rrnewton/hermit/issues/3904, as
    /// the per-send notification does for a send that is not reserved.
    #[test]
    fn a_committed_sigkill_dooms_its_victims_for_the_deadlock_check() {
        let mut scheduler = family();
        let target = DetPid::from_raw(3);
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), target, 0)
            .unwrap()
            .token;
        assert_eq!(scheduler.sigkill_recorded(target), (false, false));
        scheduler.commit_sigkill(token, true);
        assert_eq!(scheduler.sigkill_recorded(target), (true, false));
    }

    /// A fence still waiting for a victim's death past the valve refuses the
    /// run by name instead of hanging.
    #[test]
    fn a_sigkill_fence_past_its_valve_refuses_the_run() {
        let mut scheduler = family();
        let token = scheduler
            .reserve_sigkill(DetTid::from_raw(2), DetPid::from_raw(3), 0)
            .unwrap()
            .token;
        scheduler.commit_sigkill(token, true);
        assert!(scheduler.step2_drain_prefix().is_err());
        assert!(scheduler.sigkill_fence_refusal.is_none());
        scheduler.sigkill_fence_wait_since = std::time::Instant::now()
            .checked_sub(Scheduler::SIGKILL_FENCE_VALVE + std::time::Duration::from_secs(1));
        assert!(scheduler.step2_drain_prefix().is_err());
        let refusal = scheduler
            .sigkill_fence_refusal
            .take()
            .expect("the fence must refuse past its valve");
        assert_eq!(
            refusal.unaccounted,
            [DetTid::from_raw(3), DetTid::from_raw(4)]
        );
        assert!(refusal.waited >= Scheduler::SIGKILL_FENCE_VALVE);
        assert!(
            refusal
                .to_string()
                .starts_with("hermit refused to continue the run")
        );
    }
}
