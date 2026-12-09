/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Bind backend creation facts to the Detcore operation that caused them.
//!
//! These checks grant no scheduling or shared-MM permission. The controller
//! must separately retain the creation window, custody and release edge.

use reverie::Error;
use reverie::Guest;
use reverie::NativeProcessCreation;
use reverie::ProcessLifecycleEvidence;
use reverie::ProcessLifecycleSnapshot;
use reverie::syscalls::CloneFlags;
use reverie::syscalls::Errno;
use reverie::syscalls::Sysno;
use serde::Deserialize;
use serde::Serialize;

use crate::Detcore;
use crate::parallel_files::LeaseOwner;
use crate::record_or_replay::RecordOrReplay;
use crate::resources::ExternalOpId;
use crate::types::DetTid;
use crate::types::MmId;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct CreationEntry {
    pub(crate) owner: LeaseOwner,
    pub(crate) operation: ExternalOpId,
    pub(crate) before: ProcessLifecycleSnapshot,
    pub(crate) flags: u64,
    expected_sequence: u64,
    chosen_native: bool,
}

/// Native facts cross the existing typed RPC. No boolean creates permission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum CreationRequest {
    Reserve(CreationEntry),
    Join(CreationEntry),
    ChildSignal {
        entry: CreationEntry,
        facts: ProcessLifecycleSnapshot,
        code: i32,
        child: i32,
        status: i32,
    },
    ExecReserve(crate::parallel_exec::Token),
    ExecCancel(crate::parallel_exec::Token),
    ExecAuthenticated {
        token: crate::parallel_exec::Token,
        after: reverie::NativeProcessIdentity,
    },
    Child {
        entry: CreationEntry,
        facts: ProcessLifecycleSnapshot,
    },
    Returned {
        entry: CreationEntry,
        facts: ProcessLifecycleSnapshot,
        result: Result<i64, i32>,
    },
}

/// Lives under the scheduler mutex; its registration and return set is causal,
/// not the arbitrary subset of callbacks which happened to arrive first.
#[derive(Debug)]
pub(crate) struct CreationWindow {
    pub(crate) entry: CreationEntry,
    pub(crate) child: Option<(DetTid, MmId, NativeProcessCreation)>,
    pub(crate) registered: bool,
    pub(crate) returned: bool,
    pub(crate) child_clock: Option<crate::types::LogicalTime>,
    pub(crate) release_clock: Option<crate::types::LogicalTime>,
}

impl CreationEntry {
    pub(crate) fn is_vfork(&self) -> bool {
        self.flags & libc::CLONE_VFORK as u64 != 0
    }

    pub(crate) fn shape(&self) -> Result<(), &'static str> {
        let flags = self.flags & !0xff;
        if self.flags & 0xff != libc::SIGCHLD as u64 {
            return Err("creation-exit-signal-unproven");
        }
        let allowed = if self.is_vfork() {
            if flags != (libc::CLONE_VM | libc::CLONE_VFORK) as u64 {
                return Err("creation-shared-window-shape");
            }
            flags
        } else {
            (libc::CLONE_CHILD_SETTID | libc::CLONE_CHILD_CLEARTID) as u64
        };
        if flags & !allowed != 0 {
            return Err("creation-flags-unproven");
        }
        if self.operation.tid != self.owner.thread
            || self.owner.thread != self.owner.process
            || self.before.owner.tid.as_raw() != self.owner.thread.as_raw()
            || self.owner.mm.creator() != self.owner.thread
            || self.owner.files.creator() != self.owner.thread
        {
            return Err("creation-owner-not-private");
        }
        Ok(())
    }
}

pub(crate) async fn request<G, T>(guest: &mut G, request: CreationRequest) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let state = guest.thread_state();
    let request = (
        state.thread_logical_time.clone(),
        state.mm_id,
        crate::tool_global::GlobalRequest::OwnedFile(crate::parallel_owned::Request::Process(
            request,
        )),
    );
    match guest.send_rpc(request).await {
        (
            None,
            crate::tool_global::GlobalResponse::OwnedFile(Ok(
                crate::parallel_owned::Response::Done,
            )),
        ) => Ok(()),
        (None, crate::tool_global::GlobalResponse::OwnedFile(Err(reason))) => {
            Err(anyhow::anyhow!("{reason}").into())
        }
        _ => Err(refusal("creation-protocol-response")),
    }
}

fn refusal(reason: &str) -> Error {
    anyhow::anyhow!("parallel-process-{reason}").into()
}

pub(crate) fn snapshot<G, T>(guest: &G) -> Result<ProcessLifecycleSnapshot, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().backend.provides_native_process_lifecycle {
        return Err(refusal("backend-evidence-unavailable"));
    }
    match guest.process_lifecycle_snapshot() {
        ProcessLifecycleEvidence::Observed(facts) if facts.owner.tid == guest.tid() => Ok(facts),
        ProcessLifecycleEvidence::Observed(_) => Err(refusal("native-owner-mismatch")),
        ProcessLifecycleEvidence::Unavailable(reason) => {
            Err(refusal(&format!("backend-evidence-unavailable: {reason}")))
        }
        _ => Err(refusal("backend-evidence-unavailable")),
    }
}

impl CreationEntry {
    pub(crate) fn check_event(&self, event: &NativeProcessCreation) -> Result<(), &'static str> {
        if event.parent != self.before.owner
            || event.sequence != self.expected_sequence
            || event.child.owner == event.parent.owner
            || event.child.tid == event.parent.tid
            || event.child.exec_epoch != 0
        {
            return Err("creation-owner-or-operation-mismatch");
        }
        if event.flags != self.flags {
            return Err("creation-sharing-mismatch");
        }
        let shape_matches = if self.chosen_native {
            event.syscall == libc::SYS_clone3
        } else {
            match Sysno::new(event.syscall as usize) {
                Some(Sysno::clone) => true,
                #[cfg(target_arch = "x86_64")]
                Some(Sysno::fork) => event.flags == libc::SIGCHLD as u64,
                #[cfg(target_arch = "x86_64")]
                Some(Sysno::vfork) => {
                    event.flags == (libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD) as u64
                }
                _ => false,
            }
        };
        if !shape_matches {
            return Err("creation-native-shape-unproven");
        }
        Ok(())
    }

    pub(crate) fn check_birth(
        &self,
        facts: &ProcessLifecycleSnapshot,
        child: DetTid,
        mm: MmId,
    ) -> Result<NativeProcessCreation, &'static str> {
        let birth = facts.birth.as_ref().ok_or("creation-birth-unavailable")?;
        self.check_event(birth)?;
        let shared = self.flags & libc::CLONE_VM as u64 != 0;
        if facts.owner != birth.child
            || facts.owner.tid.as_raw() != child.as_raw()
            || mm != MmId::for_clone(self.owner.mm, child, shared)
            || facts.last_creation.is_some()
            || facts.vfork_done.is_some()
        {
            return Err("creation-child-incarnation-mismatch");
        }
        Ok(birth.clone())
    }

    pub(crate) fn check_return(
        &self,
        facts: &ProcessLifecycleSnapshot,
        result: Result<i64, Errno>,
    ) -> Result<(), &'static str> {
        if facts.owner != self.before.owner {
            return Err("creation-return-owner-mismatch");
        }
        match result {
            Err(_) => {
                if facts.last_creation != self.before.last_creation
                    || facts.vfork_done != self.before.vfork_done
                {
                    return Err("creation-failed-with-child");
                }
            }
            Ok(child) => {
                let event = facts
                    .last_creation
                    .as_ref()
                    .ok_or("creation-return-without-birth")?;
                self.check_event(event)?;
                if child <= 0 || i64::from(event.child.tid.as_raw()) != child {
                    return Err("creation-native-return-mismatch");
                }
                let expected_done =
                    (self.flags & libc::CLONE_VFORK as u64 != 0).then_some(event.sequence);
                if facts.vfork_done != expected_done {
                    return Err("vfork-native-release-unproven");
                }
            }
        }
        Ok(())
    }
}

/// Capture before the caller mutates clone state or gives up its effect turn.
/// The stored snapshot comes from the provider; a capability bit is not proof.
pub(crate) async fn entry<G, T>(
    guest: &mut G,
    flags: CloneFlags,
    exit_signal: i32,
) -> Result<Option<CreationEntry>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Ok(None);
    }
    if guest.thread_state().parallel_creation.is_some() {
        return Err(refusal("creation-already-pending"));
    }
    if guest.thread_state().nested_pid_namespace {
        return Err(refusal("nested-pid-namespace"));
    }
    if matches!(
        guest.config().guest_ids,
        detcore_model::pid::GuestIds::Chosen {
            refuse_host_ids: false,
            ..
        }
    ) {
        return Err(refusal("chosen-id-fallback-unproven"));
    }
    if matches!(guest.config().guest_ids, detcore_model::pid::GuestIds::Host) {
        return Err(refusal("host-id-mode"));
    }
    if !crate::parallel_profile::default_child_signal(guest.thread_state()) {
        return Err(refusal("vfork-notification-unproven"));
    }
    let before = snapshot(guest)?;
    let expected_sequence = before
        .last_creation
        .as_ref()
        .map_or(Some(1), |last| last.sequence.checked_add(1))
        .ok_or_else(|| refusal("creation-sequence-exhausted"))?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    let entry = CreationEntry {
        owner,
        operation: ExternalOpId::new(owner.thread, guest.thread_state().stats.syscall_count),
        before,
        flags: (flags.bits() as u64 & !0xff) | (exit_signal as u64 & 0xff),
        expected_sequence,
        chosen_native: matches!(
            guest.config().guest_ids,
            detcore_model::pid::GuestIds::Chosen { .. }
        ),
    };
    entry.shape().map_err(refusal)?;
    {
        let metadata = guest.thread_state().file_metadata.lock().unwrap();
        if !metadata.held_only_by(owner.process) || metadata.native_exec_files_id() != owner.files {
            return Err(refusal("creation-shared-file-table"));
        }
    }
    request(guest, CreationRequest::Reserve(entry.clone())).await?;
    Ok(Some(entry))
}

/// Called before existing child registration can give this child a turn.
pub(crate) async fn birth<G, T>(guest: &mut G) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Ok(());
    }
    let Some(entry) = guest.thread_state().parallel_birth.as_ref() else {
        if guest.is_root_process() {
            return Ok(());
        }
        return Err(refusal("creation-origin-unavailable"));
    };
    let facts = snapshot(guest)?;
    let state = guest.thread_state();
    let birth = entry
        .check_birth(&facts, state.dettid, state.mm_id)
        .map_err(refusal)?;
    let entry = entry.clone();
    request(guest, CreationRequest::Child { entry, facts }).await?;
    guest.thread_state_mut().parallel_native_birth = Some(birth);
    Ok(())
}

/// A vfork return is internal evidence, not permission to rejoin. Its actual
/// return and VFORK_DONE must match before the existing continuation is filed.
pub(crate) async fn returned<G, T>(guest: &mut G, result: Result<i64, Errno>) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().parallel_owned_files() {
        return Ok(());
    }
    let entry = guest
        .thread_state()
        .parallel_creation
        .as_ref()
        .ok_or_else(|| refusal("creation-return-without-entry"))?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != entry.owner
        || guest.thread_state().stats.syscall_count != entry.operation.sequence
    {
        return Err(refusal("creation-logical-owner-mismatch"));
    }
    let facts = snapshot(guest)?;
    entry.check_return(&facts, result).map_err(refusal)?;
    let entry = entry.clone();
    request(
        guest,
        CreationRequest::Returned {
            entry: entry.clone(),
            facts,
            result: result.map_err(Errno::into_raw),
        },
    )
    .await?;
    if !entry.is_vfork() || result.is_err() {
        guest.thread_state_mut().parallel_creation = None;
    }
    Ok(())
}

/// A signal during the parent's retained native vfork return is transport.
/// Both local default disposition and controller/native suspension are checked.
pub(crate) async fn child_signal<G, T>(guest: &mut G) -> Result<bool, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(entry) = guest
        .thread_state()
        .parallel_creation
        .clone()
        .filter(CreationEntry::is_vfork)
    else {
        return Ok(false);
    };
    if !crate::parallel_profile::default_child_signal(guest.thread_state()) {
        return Err(refusal("vfork-notification-disposition-unproven"));
    }
    let info = guest
        .signal_info()
        .ok_or_else(|| refusal("vfork-notification-info-unavailable"))?;
    let (code, child) = crate::scheduler::child_exit_sigchld::siginfo_code_and_pid(&info);
    let status = i32::from_ne_bytes(info[24..28].try_into().unwrap());
    let facts = snapshot(guest)?;
    request(
        guest,
        CreationRequest::ChildSignal {
            entry,
            facts,
            code,
            child,
            status,
        },
    )
    .await?;
    guest.thread_state_mut().claimed_sigchld = false;
    Ok(true)
}

/// Consume the immutable release edge after the existing ordered continuation.
/// No parent callback samples a child's later clock.
pub(crate) async fn joined<G, T>(guest: &mut G) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(entry) = guest.thread_state().parallel_creation.clone() else {
        return Ok(());
    };
    if !entry.is_vfork() {
        return Err(refusal("unexpected-join"));
    }
    let state = guest.thread_state();
    let response = guest
        .send_rpc((
            state.thread_logical_time.clone(),
            state.mm_id,
            crate::tool_global::GlobalRequest::OwnedFile(crate::parallel_owned::Request::Process(
                CreationRequest::Join(entry),
            )),
        ))
        .await;
    match response {
        (
            None,
            crate::tool_global::GlobalResponse::OwnedFile(Ok(
                crate::parallel_owned::Response::ProcessJoin(floor),
            )),
        ) => {
            let state = guest.thread_state_mut();
            let now = state
                .thread_logical_time
                .checked_as_nanos()
                .ok_or_else(|| refusal("join-clock-exhausted"))?;
            state.thread_logical_time.advance_to(now.max(floor));
            state.parallel_creation = None;
            Ok(())
        }
        (None, crate::tool_global::GlobalResponse::OwnedFile(Err(reason))) => {
            Err(anyhow::anyhow!("{reason}").into())
        }
        _ => Err(refusal("join-response")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use reverie::NativeProcessIdentity;
    use reverie::Pid;

    use super::*;
    use crate::parallel_files::TaskRegistrations;
    use crate::types::FilesId;

    // Constructed classifier inputs; the standalone provider tests supply
    // real kernel birth/VFORK_DONE facts. This is not runtime admission.
    pub(crate) fn inputs(
        shared: bool,
    ) -> (
        CreationEntry,
        ProcessLifecycleSnapshot,
        ProcessLifecycleSnapshot,
    ) {
        let parent = DetTid::from_raw(3);
        let mut registrations = TaskRegistrations::default();
        let owner = LeaseOwner {
            thread: parent,
            process: parent,
            mm: MmId::initial(parent),
            files: FilesId::initial(parent),
            lifetime: registrations.register(parent, parent).unwrap(),
        };
        let parent_native = NativeProcessIdentity {
            owner: 11,
            tid: Pid::from_raw(3),
            exec_epoch: 2,
        };
        let child_native = NativeProcessIdentity {
            owner: 12,
            tid: Pid::from_raw(5),
            exec_epoch: 0,
        };
        let flags = libc::SIGCHLD as u64
            | if shared {
                (libc::CLONE_VM | libc::CLONE_VFORK) as u64
            } else {
                (libc::CLONE_CHILD_SETTID | libc::CLONE_CHILD_CLEARTID) as u64
            };
        let before = ProcessLifecycleSnapshot {
            owner: parent_native,
            birth: None,
            last_creation: None,
            vfork_done: None,
        };
        let entry = CreationEntry {
            owner,
            operation: ExternalOpId::new(parent, 7),
            before: before.clone(),
            flags,
            expected_sequence: 1,
            chosen_native: false,
        };
        let event = NativeProcessCreation {
            parent: parent_native,
            child: child_native,
            sequence: 1,
            flags,
            syscall: libc::SYS_clone,
        };
        let born = ProcessLifecycleSnapshot {
            owner: child_native,
            birth: Some(event.clone()),
            last_creation: None,
            vfork_done: None,
        };
        let returned = ProcessLifecycleSnapshot {
            owner: parent_native,
            birth: None,
            last_creation: Some(event),
            vfork_done: shared.then_some(1),
        };
        (entry, born, returned)
    }

    #[test]
    fn creation_binding_keeps_parent_child_operation_and_mm_distinct() {
        for shared in [false, true] {
            let (entry, born, returned) = inputs(shared);
            let child = DetTid::from_raw(5);
            let mm = MmId::for_clone(entry.owner.mm, child, shared);
            assert_eq!(
                entry.check_birth(&born, child, mm),
                Ok(born.birth.clone().unwrap())
            );
            assert_eq!(entry.check_return(&returned, Ok(5)), Ok(()));
            assert_eq!(
                entry.check_return(&entry.before, Err(Errno::ENOMEM)),
                Ok(())
            );
            for (case, expected) in [
                ("parent", "creation-owner-or-operation-mismatch"),
                ("sequence", "creation-owner-or-operation-mismatch"),
                ("child-owner", "creation-owner-or-operation-mismatch"),
                ("child-epoch", "creation-owner-or-operation-mismatch"),
                ("sharing", "creation-sharing-mismatch"),
                ("native-shape", "creation-native-shape-unproven"),
                ("current-owner", "creation-child-incarnation-mismatch"),
                ("already-created", "creation-child-incarnation-mismatch"),
                ("already-released", "creation-child-incarnation-mismatch"),
            ] {
                let mut altered = born.clone();
                let event = altered.birth.as_mut().unwrap();
                match case {
                    "parent" => event.parent.exec_epoch += 1,
                    "sequence" => event.sequence += 1,
                    "child-owner" => event.child.owner = event.parent.owner,
                    "child-epoch" => event.child.exec_epoch += 1,
                    "sharing" => event.flags ^= libc::CLONE_VM as u64,
                    "native-shape" => event.syscall = libc::SYS_getpid,
                    "current-owner" => altered.owner.owner += 1,
                    "already-created" => altered.last_creation = returned.last_creation.clone(),
                    "already-released" => altered.vfork_done = Some(1),
                    _ => unreachable!(),
                }
                assert_eq!(
                    entry.check_birth(&altered, child, mm).err(),
                    Some(expected),
                    "shared={shared}, altered={case}"
                );
            }
            assert_eq!(
                entry.check_birth(&born, child, mm.for_exec(child)).err(),
                Some("creation-child-incarnation-mismatch")
            );
        }
    }

    #[test]
    fn creation_return_requires_actual_child_and_native_release() {
        for shared in [false, true] {
            let (entry, _, returned) = inputs(shared);
            assert_eq!(
                entry.check_return(&returned, Ok(7)),
                Err("creation-native-return-mismatch")
            );
            assert_eq!(
                entry.check_return(&returned, Err(Errno::EINTR)),
                Err("creation-failed-with-child")
            );
            let mut missing = returned.clone();
            missing.last_creation = None;
            assert_eq!(
                entry.check_return(&missing, Ok(5)),
                Err("creation-return-without-birth")
            );
            let mut wrong = returned.clone();
            wrong.owner.owner += 1;
            assert_eq!(
                entry.check_return(&wrong, Ok(5)),
                Err("creation-return-owner-mismatch")
            );
            let mut wrong_release = returned.clone();
            wrong_release.vfork_done = if shared { None } else { Some(1) };
            assert_eq!(
                entry.check_return(&wrong_release, Ok(5)),
                Err("vfork-native-release-unproven")
            );
        }
    }
}
