/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Authority for the first owned-file logical profile: fresh, unaliased regular
//! files, bounded native writes, and publication only after an ordered child join.
//!
//! This registry does not establish stopped-task custody, private memory/files
//! tables, a syscall's backend receipt, or stable external filesystem contents.
//! Its caller must establish those facts and refuse every unclassified alias or
//! observation before its effect while a lease is outstanding. In particular,
//! close and exit do NOT publish a file. No pathname or numeric fd is authority.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use reverie::Guest;
use reverie::syscalls::Openat;
use serde::Deserialize;
use serde::Serialize;

use crate::Detcore;
use crate::ThreadState;
use crate::fd::FdType;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;
use crate::types::DetInode;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::FdSlot;
use crate::types::FilesId;
use crate::types::MmId;
use crate::types::OpenFileId;
use crate::types::RawInode;

/// Named failures are run refusals, not guest errno substitutions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OwnedFileError {
    OwnerUnavailable,
    CreateFlags,
    StatUnavailable,
    NotFreshRegular,
    DescriptorUnavailable,
    DescriptorAliased,
    WrongOwner,
    WrongDescriptor,
    IdentityReused,
    PhysicalAlias,
    NotLeased,
    NotOpen,
    WriteLength,
    WritePending,
    WrongCompletion,
    NativeWriteFailed,
    SequenceExhausted,
    TaskIdentityExhausted,
    ObserverBeforeJoin,
    OwnerRetired,
    WrongParent,
    JoinBeforeExit,
    Revoked,
}

impl std::fmt::Display for OwnedFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OwnerUnavailable => "logical-owned-file-owner-unavailable",
            Self::CreateFlags => "logical-owned-file-create-flags",
            Self::StatUnavailable => "logical-owned-file-stat-unavailable",
            Self::NotFreshRegular => "logical-owned-file-not-fresh-regular",
            Self::DescriptorUnavailable => "logical-owned-file-descriptor-unavailable",
            Self::DescriptorAliased => "logical-owned-file-descriptor-aliased",
            Self::WrongOwner => "logical-owned-file-wrong-owner-incarnation",
            Self::WrongDescriptor => "logical-owned-file-wrong-descriptor",
            Self::IdentityReused => "logical-owned-file-identity-reused",
            Self::PhysicalAlias => "logical-owned-file-physical-alias",
            Self::NotLeased => "logical-owned-file-not-leased",
            Self::NotOpen => "logical-owned-file-not-open",
            Self::WriteLength => "logical-owned-file-write-length",
            Self::WritePending => "logical-owned-file-write-pending",
            Self::WrongCompletion => "logical-owned-file-wrong-completion",
            Self::NativeWriteFailed => "logical-owned-file-native-write-failed",
            Self::SequenceExhausted => "logical-owned-file-sequence-exhausted",
            Self::TaskIdentityExhausted => "logical-owned-file-task-incarnation-exhausted",
            Self::ObserverBeforeJoin => "logical-owned-file-observer-before-join",
            Self::OwnerRetired => "logical-owned-file-owner-retired",
            Self::WrongParent => "logical-owned-file-wrong-parent",
            Self::JoinBeforeExit => "logical-owned-file-join-before-exit",
            Self::Revoked => "logical-owned-file-revoked",
        })
    }
}

impl std::error::Error for OwnedFileError {}

impl From<OwnedFileError> for reverie::Error {
    fn from(error: OwnedFileError) -> Self {
        anyhow::Error::new(error).into()
    }
}

/// Run-local task incarnation issued only at an authenticated scheduler start.
/// This equality binding grants neither native execution nor stopped custody.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OwnedTaskId(u64);

/// Live registrations plus a monotonic allocator which survives retirement.
/// Numeric TID reuse therefore cannot reproduce an earlier task incarnation.
#[derive(Debug, Default)]
pub(crate) struct TaskRegistrations {
    sequence: u64,
    current: BTreeMap<DetTid, (DetPid, OwnedTaskId)>,
}

impl TaskRegistrations {
    pub(crate) fn is_empty(&self) -> bool {
        self.current.is_empty()
    }

    pub(crate) fn register(
        &mut self,
        thread: DetTid,
        process: DetPid,
    ) -> Result<OwnedTaskId, OwnedFileError> {
        if self.current.contains_key(&thread) {
            return Err(OwnedFileError::IdentityReused);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(OwnedFileError::TaskIdentityExhausted)?;
        let identity = OwnedTaskId(sequence);
        self.current.insert(thread, (process, identity));
        self.sequence = sequence;
        Ok(identity)
    }

    pub(crate) fn current(&self, thread: DetTid) -> Option<(DetPid, OwnedTaskId)> {
        self.current.get(&thread).copied()
    }

    pub(crate) fn matches(&self, thread: DetTid, identity: Option<OwnedTaskId>) -> bool {
        self.current(thread).map(|(_, current)| current) == identity
    }

    pub(crate) fn retire(
        &mut self,
        thread: DetTid,
        identity: Option<OwnedTaskId>,
    ) -> Result<(), OwnedFileError> {
        if !self.matches(thread, identity) {
            return Err(OwnedFileError::WrongOwner);
        }
        self.current.remove(&thread);
        Ok(())
    }
}

/// Equality bindings from actual retained task state. These are not a caller's
/// assertion that the MM/files table is private; custody must prove that too.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeaseOwner {
    pub(crate) thread: DetTid,
    pub(crate) process: DetPid,
    pub(crate) mm: MmId,
    pub(crate) files: FilesId,
    pub(crate) lifetime: OwnedTaskId,
}

impl LeaseOwner {
    pub(crate) fn from_thread_state<T>(state: &ThreadState<T>) -> Result<Self, OwnedFileError> {
        let process = state.detpid.ok_or(OwnedFileError::OwnerUnavailable)?;
        let lifetime = state
            .parallel_owned_task
            .ok_or(OwnedFileError::OwnerUnavailable)?;
        // Initial profile has one thread per process, with no exec or aliases
        // while owning a lease. Unknown/nonleader ownership does not qualify.
        if process != state.dettid {
            return Err(OwnedFileError::OwnerUnavailable);
        }
        Ok(Self {
            thread: state.dettid,
            process,
            mm: state.mm_id,
            files: state.files_id(),
            lifetime,
        })
    }
}

/// Retained descriptor identity, re-read at admission and native completion.
/// Cached stat is useful only after mint proved this exact OFD with real fstat,
/// and the global pre-effect guard has prevented subsequent aliases/rebinding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DescriptorBinding {
    pub(crate) owner: LeaseOwner,
    pub(crate) slot: FdSlot,
    pub(crate) open_file: OpenFileId,
    pub(crate) inode: RawInode,
}

impl DescriptorBinding {
    pub(crate) fn from_thread_state<T>(
        state: &ThreadState<T>,
        fd: i32,
    ) -> Result<Self, OwnedFileError> {
        let owner = LeaseOwner::from_thread_state(state)?;
        let tracked = state
            .tracked_open_file_id(fd)
            .ok_or(OwnedFileError::DescriptorUnavailable)?;
        let (open_file, kind, stat, flags) = state
            .with_detfd(fd, |entry| {
                (
                    entry.open_file_id(),
                    entry.ty(),
                    entry.stat(),
                    entry.status_flags(),
                )
            })
            .map_err(|_| OwnedFileError::DescriptorUnavailable)?;
        let stat = stat.ok_or(OwnedFileError::StatUnavailable)?;
        if open_file != tracked || open_file.is_socket() {
            return Err(OwnedFileError::WrongDescriptor);
        }
        if kind != FdType::Regular
            || stat.mode & libc::S_IFMT != libc::S_IFREG
            || stat.nlink != 1
            || !supported_access_mode(flags)
            || flags & (libc::O_APPEND | libc::O_NONBLOCK | libc::O_DIRECT) != 0
        {
            return Err(OwnedFileError::NotFreshRegular);
        }
        if state.slots_naming(open_file) != 1 {
            return Err(OwnedFileError::DescriptorAliased);
        }
        Ok(Self {
            owner,
            slot: FdSlot {
                files: owner.files,
                fd,
            },
            open_file,
            inode: stat.raw_inode(),
        })
    }
}

/// Produced only by the successful real-open handler helper below. The caller
/// must not invoke it for emulated/replayed/replaced descriptors or a failed
/// open. O_EXCL's successful kernel operation, not fstat alone, proves creation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshFileProof {
    binding: DescriptorBinding,
    inode: DetInode,
    permission: Option<Box<crate::parallel_access::PermissionWitness>>,
}

impl FreshFileProof {
    pub(crate) fn binding(&self) -> DescriptorBinding {
        self.binding
    }
}

fn supported_access_mode(flags: i32) -> bool {
    matches!(
        flags & libc::O_ACCMODE,
        libc::O_RDONLY | libc::O_WRONLY | libc::O_RDWR
    )
}

/// Exclusive creation proves freshness independently of descriptor access mode.
/// This does not grant reads or mappings of the new file. O_TMPFILE has different
/// O_EXCL semantics and remains outside this named-file creation profile.
pub(crate) fn fresh_create_flags(flags: i32) -> bool {
    let required = libc::O_CREAT | libc::O_EXCL;
    let optional = libc::O_ACCMODE | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_LARGEFILE;
    supported_access_mode(flags)
        && flags & required == required
        && flags & !(required | optional) == 0
}

fn check_created_stat(binding: DescriptorBinding, stat: DetStat) -> Result<(), OwnedFileError> {
    if stat.mode & libc::S_IFMT != libc::S_IFREG || stat.nlink != 1 || stat.size != 0 {
        return Err(OwnedFileError::NotFreshRegular);
    }
    if stat.raw_inode() != binding.inode {
        return Err(OwnedFileError::WrongDescriptor);
    }
    Ok(())
}

/// Call at the end of the successful *real* normal openat path, with its actual
/// call and returned fd, after all descriptor replacement/classification. This
/// performs a fresh kernel fstat and rechecks retained identities after awaits.
/// All injections and inode numbering here remain globally ordered.
pub(crate) async fn capture_created_file<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Openat,
    fd: i32,
) -> Result<FreshFileProof, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !fresh_create_flags(call.flags().bits()) {
        return Err(OwnedFileError::CreateFlags.into());
    }
    let binding = DescriptorBinding::from_thread_state(guest.thread_state(), fd)?;
    let stat = tool
        .inject_fstat(guest, fd)
        .await
        .map_err(|_| OwnedFileError::StatUnavailable)?;
    check_created_stat(binding, DetStat::from(stat))?;
    if DescriptorBinding::from_thread_state(guest.thread_state(), fd)? != binding {
        return Err(OwnedFileError::WrongDescriptor.into());
    }
    let inode = crate::tool_global::determinize_inode(guest, binding.inode)
        .await
        .0;
    if DescriptorBinding::from_thread_state(guest.thread_state(), fd)? != binding {
        return Err(OwnedFileError::WrongDescriptor.into());
    }
    let permission = Box::pin(crate::parallel_access::capture(
        tool, guest, call, binding, stat,
    ))
    .await?;
    if DescriptorBinding::from_thread_state(guest.thread_state(), fd)? != binding {
        return Err(OwnedFileError::WrongDescriptor.into());
    }
    Ok(FreshFileProof {
        binding,
        inode,
        permission: Some(Box::new(permission)),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Life {
    Open,
    Closed,
    Exited,
    Revoked,
}

/// An explicit profile bound, not a Linux write limit. Counts beyond it refuse
/// before injection; zero still executes the original native write.
pub(crate) const MAX_OWNED_WRITE_LENGTH: usize = 64 * 1024;

/// A ticket binds one write, not compute permission or a backend continuation.
/// The controller additionally binds its authenticated stopped-syscall receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileWriteTicket {
    pub(crate) binding: DescriptorBinding,
    pub(crate) inode: DetInode,
    pub(crate) sequence: u64,
    pub(crate) length: usize,
}

impl FileWriteTicket {
    pub(crate) fn result_is_complete(self, raw_result: i64) -> bool {
        self.length <= MAX_OWNED_WRITE_LENGTH && i64::try_from(self.length).ok() == Some(raw_result)
    }
}

#[derive(Debug)]
struct Lease {
    proof: FreshFileProof,
    parent: DetPid,
    life: Life,
    next_write: u64,
    pending: Option<FileWriteTicket>,
}

#[derive(Debug, Default)]
pub(crate) struct OwnedFileRegistry {
    leases: BTreeMap<OpenFileId, Lease>,
    seen_open_files: BTreeSet<OpenFileId>,
    retired: BTreeSet<DetPid>,
}

impl OwnedFileRegistry {
    pub(crate) fn has_outstanding(&self) -> bool {
        !self.leases.is_empty()
    }

    pub(crate) fn owns_process(&self, process: DetPid) -> bool {
        self.leases
            .values()
            .any(|lease| lease.proof.binding.owner.process == process)
    }

    pub(crate) fn creation(&self, owner: LeaseOwner) -> Result<(), String> {
        for lease in self
            .leases
            .values()
            .filter(|lease| lease.proof.binding.owner.process == owner.process)
        {
            if lease.proof.binding.owner != owner {
                return Err("parallel-process-creation-stale-lease-owner".into());
            }
            if lease.life != Life::Closed || lease.pending.is_some() {
                return Err("parallel-process-open-lease-inheritance".into());
            }
        }
        Ok(())
    }

    pub(crate) fn contains_open_file(&self, open_file: OpenFileId) -> bool {
        self.leases.contains_key(&open_file)
    }

    /// This is a permission fact, never an input/read or aliasing lease. The
    /// scheduler authenticates query.owner against its current sender first.
    pub(crate) fn access(
        &self,
        query: &crate::parallel_access::Query,
    ) -> crate::parallel_access::Decision {
        use crate::parallel_access::Decision;
        if let Some(errno) = query.call.args_error() {
            return Decision::Answer(errno);
        }
        for lease in self.leases.values() {
            if lease.proof.binding.owner != query.owner {
                continue;
            }
            if matches!(lease.life, Life::Revoked | Life::Exited) {
                continue;
            }
            let Some(permission) = &lease.proof.permission else {
                continue;
            };
            let live_descriptor =
                lease.life == Life::Open && query.descriptor == Some(lease.proof.binding);
            if let Some(answer) = permission.answer(query, live_descriptor) {
                return answer;
            }
        }
        if self.has_outstanding() {
            Decision::Refuse(if query.path.is_empty() {
                "descriptor-unproven".to_owned()
            } else {
                "outside-logical-set".to_owned()
            })
        } else {
            Decision::CurrentPath
        }
    }

    /// Called only after the scheduler authenticates exclusive ordered custody
    /// and confirms every native write reached Ready. Closed/exited leases still
    /// participate; a different path, fd, OFD or mount is not disjointness.
    pub(crate) fn metadata(&self, query: &crate::parallel_metadata::Query) -> Result<(), String> {
        for lease in self.leases.values() {
            let binding = lease.proof.binding;
            let original_path = binding.owner == query.owner
                && lease
                    .proof
                    .permission
                    .as_ref()
                    .is_some_and(|p| p.metadata_lookup(&query.path, query.base.as_ref()));
            if original_path && binding.inode != query.inode {
                return Err("logical-owned-file-metadata-original-lookup-replaced".into());
            }
            if binding.inode != query.inode {
                continue;
            }
            if binding.owner != query.owner {
                return Err("logical-owned-file-metadata-foreign-or-aliased-object".into());
            }
            if lease.life != Life::Open || lease.pending.is_some() {
                return Err("logical-owned-file-metadata-owner-not-settled-open".into());
            }
            if query.descriptor != Some(binding) && !original_path {
                return Err("logical-owned-file-metadata-ungranted-alias".into());
            }
        }
        Ok(())
    }

    /// A permission grant for an outside file confers no creator/alias rights.
    /// Check every retained lease, including closed and unjoined exited owners.
    pub(crate) fn permission(&self, query: &crate::parallel_metadata::Query) -> Result<(), String> {
        crate::parallel_permission::validate_query_shape(query)?;
        self.strict_observation(query)
    }

    pub(crate) fn metadata_failure(
        &self,
        query: &crate::parallel_owned::MetadataFailureQuery,
    ) -> Result<(), String> {
        crate::parallel_missing_metadata::validate_query(query)?;
        self.strict_observation(&query.lookup)
    }

    // Deliberately no creator exception: even a closed, unjoined output fences
    // failure-only observations. Keep original-lookup replacement precedence.
    fn strict_observation(&self, query: &crate::parallel_metadata::Query) -> Result<(), String> {
        for lease in self.leases.values() {
            let binding = lease.proof.binding;
            let original_path = binding.owner == query.owner
                && lease
                    .proof
                    .permission
                    .as_ref()
                    .is_some_and(|p| p.metadata_lookup(&query.path, query.base.as_ref()));
            if original_path && binding.inode != query.inode {
                return Err("logical-owned-file-access-original-lookup-replaced".into());
            }
            if binding.inode == query.inode {
                return Err("logical-owned-file-access-object-not-disjoint".into());
            }
        }
        Ok(())
    }

    /// Read-only input authority never grants access to any unjoined output,
    /// even to its own creator or through a hard link, closed fd or exited owner.
    pub(crate) fn input(&self, inode: RawInode) -> Result<(), String> {
        if self
            .leases
            .values()
            .any(|lease| lease.proof.binding.inode == inode)
        {
            return Err("logical-owned-input-object-not-disjoint".into());
        }
        Ok(())
    }

    /// Exec may read only distinct retained regular ELF inputs; closed output
    /// leases still fence the same object, including hard-link aliases.
    pub(crate) fn exec_inputs(&self, objects: &[RawInode]) -> Result<(), String> {
        if objects.iter().any(|object| {
            self.leases
                .values()
                .any(|lease| lease.proof.binding.inode == *object)
        }) {
            return Err("parallel-process-exec-input-alias-or-changed".into());
        }
        Ok(())
    }

    /// Apply to every unclassified observer/aliasing operation before effects.
    /// This does not classify syscalls; that total policy belongs at dispatch.
    pub(crate) fn guard_observer(&self) -> Result<(), OwnedFileError> {
        if self.has_outstanding() {
            Err(OwnedFileError::ObserverBeforeJoin)
        } else {
            Ok(())
        }
    }

    /// Parent comes from the scheduler's real process tree, not guest arguments.
    pub(crate) fn mint(
        &mut self,
        proof: FreshFileProof,
        parent: DetPid,
    ) -> Result<(), OwnedFileError> {
        let binding = proof.binding;
        if parent == binding.owner.process {
            return Err(OwnedFileError::WrongParent);
        }
        if self.retired.contains(&binding.owner.process) {
            return Err(OwnedFileError::OwnerRetired);
        }
        if self.seen_open_files.contains(&binding.open_file) {
            return Err(OwnedFileError::IdentityReused);
        }
        for lease in self.leases.values() {
            let old = lease.proof.binding;
            if old.inode == binding.inode || lease.proof.inode == proof.inode {
                return Err(OwnedFileError::PhysicalAlias);
            }
            if old.owner.process == binding.owner.process && old.owner != binding.owner {
                return Err(OwnedFileError::WrongOwner);
            }
            if old.owner.process == binding.owner.process && lease.parent != parent {
                return Err(OwnedFileError::WrongParent);
            }
            if old.owner.process == binding.owner.process && lease.life == Life::Revoked {
                return Err(OwnedFileError::Revoked);
            }
            // A closed numeric slot can be reused by a genuinely new open.
            // Its old OFD/tickets remain closed tombstones, never authority
            // for the replacement descriptor.
            if old.slot == binding.slot && lease.life != Life::Closed {
                return Err(OwnedFileError::WrongDescriptor);
            }
        }
        self.seen_open_files.insert(binding.open_file);
        self.leases.insert(
            binding.open_file,
            Lease {
                proof,
                parent,
                life: Life::Open,
                next_write: 0,
                pending: None,
            },
        );
        Ok(())
    }

    fn lease(&mut self, binding: DescriptorBinding) -> Result<&mut Lease, OwnedFileError> {
        let lease = self
            .leases
            .get_mut(&binding.open_file)
            .ok_or(OwnedFileError::NotLeased)?;
        if lease.proof.binding.owner != binding.owner {
            return Err(OwnedFileError::WrongOwner);
        }
        if lease.proof.binding != binding {
            return Err(OwnedFileError::WrongDescriptor);
        }
        if lease.life == Life::Revoked {
            return Err(OwnedFileError::Revoked);
        }
        Ok(lease)
    }

    pub(crate) fn begin_write(
        &mut self,
        binding: DescriptorBinding,
        length: usize,
    ) -> Result<FileWriteTicket, OwnedFileError> {
        if length > MAX_OWNED_WRITE_LENGTH {
            return Err(OwnedFileError::WriteLength);
        }
        let lease = self.lease(binding)?;
        if lease.life != Life::Open {
            return Err(OwnedFileError::NotOpen);
        }
        if lease.pending.is_some() {
            return Err(OwnedFileError::WritePending);
        }
        let sequence = lease
            .next_write
            .checked_add(1)
            .ok_or(OwnedFileError::SequenceExhausted)?;
        let ticket = FileWriteTicket {
            binding,
            inode: lease.proof.inode,
            sequence,
            length,
        };
        lease.next_write = sequence;
        lease.pending = Some(ticket);
        Ok(ticket)
    }

    /// Use the actual returning native write result, after backend completion.
    /// Only the exact requested count completes. A native short write is not
    /// retried or reported as full success, even though it may have changed the
    /// file. Failure quarantines all leases of this owner and retains every pending
    /// ticket. No lease can be retried, closed, or joined as if it succeeded.
    pub(crate) fn complete_write(
        &mut self,
        ticket: FileWriteTicket,
        binding: DescriptorBinding,
        raw_result: i64,
    ) -> Result<(), OwnedFileError> {
        {
            let lease = self.lease(binding)?;
            if lease.pending != Some(ticket) || ticket.binding != binding {
                return Err(OwnedFileError::WrongCompletion);
            }
            if ticket.result_is_complete(raw_result) {
                lease.pending = None;
                return Ok(());
            }
        }
        // A malformed completion has returned above without changing any
        // authority. An authenticated native failure quarantines this owner,
        // including other open files, without losing a pending ticket.
        self.revoke(binding.owner)?;
        Err(OwnedFileError::NativeWriteFailed)
    }

    /// Snapshot the binding before the ordinary close removes its fd metadata;
    /// call this only after the real globally ordered close succeeded.
    pub(crate) fn close(&mut self, binding: DescriptorBinding) -> Result<(), OwnedFileError> {
        let lease = self.lease(binding)?;
        if lease.pending.is_some() {
            return Err(OwnedFileError::WritePending);
        }
        if lease.life != Life::Open {
            return Err(OwnedFileError::NotOpen);
        }
        lease.life = Life::Closed;
        Ok(())
    }

    /// Ordered actual owner exit. Linux closes any remaining descriptor then;
    /// those leases still remain unpublished until the committed parent wait.
    pub(crate) fn exit(&mut self, owner: LeaseOwner) -> Result<(), OwnedFileError> {
        for lease in self
            .leases
            .values()
            .filter(|lease| lease.proof.binding.owner.process == owner.process)
        {
            if lease.proof.binding.owner != owner {
                return Err(OwnedFileError::WrongOwner);
            }
            if lease.life == Life::Revoked {
                return Err(OwnedFileError::Revoked);
            }
            if lease.pending.is_some() {
                return Err(OwnedFileError::WritePending);
            }
        }
        if !self.retired.insert(owner.process) {
            return Err(OwnedFileError::OwnerRetired);
        }
        for lease in self
            .leases
            .values_mut()
            .filter(|lease| lease.proof.binding.owner.process == owner.process)
        {
            lease.life = Life::Exited;
        }
        Ok(())
    }

    /// Invoke only after scheduler.consume_child_wait committed a successful
    /// parent/child join. Empty membership is valid for a child with no leases.
    pub(crate) fn join(&mut self, parent: DetPid, child: DetPid) -> Result<(), OwnedFileError> {
        for lease in self
            .leases
            .values()
            .filter(|lease| lease.proof.binding.owner.process == child)
        {
            if lease.parent != parent {
                return Err(OwnedFileError::WrongParent);
            }
            if lease.life == Life::Revoked {
                return Err(OwnedFileError::Revoked);
            }
            if lease.life != Life::Exited || lease.pending.is_some() {
                return Err(OwnedFileError::JoinBeforeExit);
            }
        }
        self.leases
            .retain(|_, lease| lease.proof.binding.owner.process != child);
        Ok(())
    }

    /// Terminal quarantine, not publication. Even a dropped controller ticket
    /// must leave this authority outstanding; only ending the run clears it.
    pub(crate) fn revoke(&mut self, owner: LeaseOwner) -> Result<(), OwnedFileError> {
        if self.leases.values().any(|lease| {
            lease.proof.binding.owner.process == owner.process && lease.proof.binding.owner != owner
        }) {
            return Err(OwnedFileError::WrongOwner);
        }
        for lease in self
            .leases
            .values_mut()
            .filter(|lease| lease.proof.binding.owner == owner)
        {
            lease.life = Life::Revoked;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // These construct registry inputs to test transitions, not real creation
    // proofs. The syscall fixture and production helper establish Linux facts.
    pub(crate) fn proof(process: i32, sequence: u64, ino: u64) -> FreshFileProof {
        let id = DetPid::from_raw(process);
        let files = FilesId::initial(id);
        let lifetime = TaskRegistrations::default().register(id, id).unwrap();
        FreshFileProof {
            binding: DescriptorBinding {
                owner: LeaseOwner {
                    thread: id,
                    process: id,
                    mm: MmId::initial(id),
                    files,
                    lifetime,
                },
                slot: FdSlot { files, fd: 3 },
                open_file: OpenFileId::new(id, sequence),
                inode: RawInode::new(8, ino),
            },
            inode: DetInode::mint(ino),
            permission: None,
        }
    }

    pub(crate) fn metadata_proof(process: i32, sequence: u64, inode: RawInode) -> FreshFileProof {
        let mut p = proof(process, sequence, 500 + sequence);
        p.binding.inode = inode;
        p
    }

    fn parent() -> DetPid {
        DetPid::from_raw(1)
    }

    #[test]
    fn inputs_fence_real_hardlinks_through_close_and_unjoined_exit() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        let held = std::fs::File::create(&path).unwrap();
        let inode = RawInode::new(
            held.metadata().unwrap().dev(),
            held.metadata().unwrap().ino(),
        );
        let alias = dir.path().join("alias");
        std::fs::hard_link(&path, &alias).unwrap();
        let alias_file = std::fs::File::open(alias).unwrap();
        let aliased = RawInode::new(
            alias_file.metadata().unwrap().dev(),
            alias_file.metadata().unwrap().ino(),
        );
        assert_eq!(aliased, inode, "authentic hardlink control");
        let other = std::fs::File::create(dir.path().join("input")).unwrap();
        let disjoint = RawInode::new(
            other.metadata().unwrap().dev(),
            other.metadata().unwrap().ino(),
        );
        assert_ne!(disjoint, inode);
        let proof = metadata_proof(5, 1, inode);
        let binding = proof.binding();
        let mut registry = OwnedFileRegistry::default();
        registry.mint(proof, parent()).unwrap();
        for life in 0..3 {
            if life == 1 {
                registry.close(binding).unwrap();
            }
            if life == 2 {
                registry.exit(binding.owner).unwrap();
            }
            assert_eq!(
                registry.input(aliased).err().as_deref(),
                Some("logical-owned-input-object-not-disjoint"),
                "input aliases stay fenced through close and unjoined exit"
            );
            assert_eq!(
                registry.input(disjoint),
                Ok(()),
                "independent input stays usable"
            );
        }
    }

    #[test]
    fn task_registrations_never_reuse_retired_or_sibling_incarnations() {
        let mut tasks = TaskRegistrations::default();
        let first = DetTid::from_raw(2);
        let sibling = DetTid::from_raw(3);
        assert!(tasks.matches(first, None));
        tasks.retire(first, None).unwrap();
        let old = tasks.register(first, first).unwrap();
        assert_ne!(old.0, 0);
        assert!(!tasks.matches(first, None));
        assert_eq!(tasks.current(first), Some((first, old)));
        assert_eq!(
            tasks.register(first, first),
            Err(OwnedFileError::IdentityReused)
        );
        let other = tasks.register(sibling, first).unwrap();
        assert_ne!(old, other);
        assert_eq!(tasks.current(sibling), Some((first, other)));
        tasks.retire(first, Some(old)).unwrap();
        assert!(!tasks.matches(first, Some(old)));
        let replacement = tasks.register(first, first).unwrap();
        assert_ne!(replacement, old);
        assert_ne!(replacement, other);
        assert!(tasks.matches(first, Some(replacement)));
    }

    #[test]
    fn stale_or_missing_task_retirement_cannot_remove_the_replacement() {
        let mut tasks = TaskRegistrations::default();
        let thread = DetTid::from_raw(2);
        let old = tasks.register(thread, thread).unwrap();
        tasks.retire(thread, Some(old)).unwrap();
        let replacement = tasks.register(thread, thread).unwrap();
        for stale in [Some(old), None] {
            assert_eq!(tasks.retire(thread, stale), Err(OwnedFileError::WrongOwner));
            assert_eq!(tasks.current(thread), Some((thread, replacement)));
        }
        tasks.retire(thread, Some(replacement)).unwrap();
        assert_eq!(
            tasks.retire(thread, Some(old)),
            Err(OwnedFileError::WrongOwner)
        );
        assert_eq!(
            tasks.retire(thread, Some(replacement)),
            Err(OwnedFileError::WrongOwner)
        );
        tasks.retire(thread, None).unwrap();
    }

    #[test]
    fn task_incarnation_exhaustion_refuses_without_partial_registration() {
        let mut tasks = TaskRegistrations {
            sequence: u64::MAX - 1,
            current: BTreeMap::new(),
        };
        let first = DetTid::from_raw(2);
        let next = DetTid::from_raw(3);
        let last = tasks.register(first, first).unwrap();
        assert_eq!(last.0, u64::MAX);
        tasks.retire(first, Some(last)).unwrap();
        assert_eq!(
            tasks.register(next, next),
            Err(OwnedFileError::TaskIdentityExhausted)
        );
        assert_eq!(tasks.current(next), None);
        assert_eq!(tasks.sequence, u64::MAX);
    }

    #[test]
    fn close_and_exit_do_not_publish_before_join() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        registry.close(binding).unwrap();
        assert_eq!(
            registry.guard_observer(),
            Err(OwnedFileError::ObserverBeforeJoin)
        );
        assert_eq!(
            registry.join(parent(), binding.owner.process),
            Err(OwnedFileError::JoinBeforeExit)
        );
        registry.exit(binding.owner).unwrap();
        assert_eq!(
            registry.guard_observer(),
            Err(OwnedFileError::ObserverBeforeJoin)
        );
        assert_eq!(
            registry.join(DetPid::from_raw(8), binding.owner.process),
            Err(OwnedFileError::WrongParent)
        );
        registry.join(parent(), binding.owner.process).unwrap();
        registry.guard_observer().unwrap();
        assert!(!registry.contains_open_file(binding.open_file));
    }

    #[test]
    fn distinct_files_can_hold_writes_simultaneously() {
        let mut registry = OwnedFileRegistry::default();
        let a = proof(2, 0, 10);
        let b = proof(3, 0, 11);
        let (a_binding, b_binding) = (a.binding, b.binding);
        registry.mint(a, parent()).unwrap();
        registry.mint(b, parent()).unwrap();
        let a = registry.begin_write(a_binding, 1).unwrap();
        let b = registry.begin_write(b_binding, 1).unwrap();
        assert_eq!((a.sequence, b.sequence), (1, 1));
        registry.complete_write(b, b_binding, 1).unwrap();
        registry.complete_write(a, a_binding, 1).unwrap();
        assert!(registry.owns_process(a_binding.owner.process));
        assert!(registry.has_outstanding());
    }

    #[test]
    fn owner_mm_lifetime_table_slot_and_ofd_are_all_bound() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        let mut changed = binding;
        changed.owner.thread = DetTid::from_raw(9);
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongOwner)
        );
        changed = binding;
        changed.owner.mm = binding.owner.mm.for_exec(binding.owner.thread);
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongOwner)
        );
        changed = binding;
        changed.owner.lifetime.0 += 1;
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongOwner)
        );
        changed = binding;
        changed.owner.files = binding.owner.files.for_exec(binding.owner.thread);
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongOwner)
        );
        changed = binding;
        changed.slot.fd += 1;
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongDescriptor)
        );
        changed = binding;
        changed.open_file = OpenFileId::new(binding.owner.thread, 1);
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::NotLeased)
        );
        changed = binding;
        changed.inode.dev += 1;
        assert_eq!(
            registry.begin_write(changed, 1),
            Err(OwnedFileError::WrongDescriptor)
        );
        registry.begin_write(binding, 1).unwrap();
    }

    #[test]
    fn bounded_counts_bind_the_exact_native_result() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        for (index, length) in [0, 1, 2, 4096, MAX_OWNED_WRITE_LENGTH]
            .into_iter()
            .enumerate()
        {
            let ticket = registry.begin_write(binding, length).unwrap();
            assert_eq!(ticket.length, length);
            assert_eq!(ticket.sequence, index as u64 + 1);
            assert_eq!(registry.leases[&binding.open_file].pending, Some(ticket));
            registry
                .complete_write(ticket, binding, length as i64)
                .unwrap();
            assert_eq!(registry.leases[&binding.open_file].pending, None);
        }
    }

    #[test]
    fn altered_count_cannot_complete_the_original_ticket() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        let ticket = registry.begin_write(binding, 4096).unwrap();
        for length in [0, 1, 4095, 4097, MAX_OWNED_WRITE_LENGTH + 1] {
            let mut changed = ticket;
            changed.length = length;
            assert_eq!(
                registry.complete_write(changed, binding, length as i64),
                Err(OwnedFileError::WrongCompletion)
            );
            assert_eq!(registry.leases[&binding.open_file].pending, Some(ticket));
        }
        registry.complete_write(ticket, binding, 4096).unwrap();
    }

    #[test]
    fn short_failed_and_overreported_writes_quarantine_without_retry() {
        for (length, results) in [
            (0, vec![-i64::from(libc::ENOSPC), 1]),
            (1, vec![-i64::from(libc::ENOSPC), 0, 2]),
            (4096, vec![-i64::from(libc::ENOSPC), 0, 1, 4095, 4097]),
            (MAX_OWNED_WRITE_LENGTH, vec![65535, 65537]),
        ] {
            for raw_result in results {
                let mut registry = OwnedFileRegistry::default();
                let file = proof(2, 0, 10);
                let binding = file.binding;
                registry.mint(file, parent()).unwrap();
                let ticket = registry.begin_write(binding, length).unwrap();
                assert_eq!(
                    registry.complete_write(ticket, binding, raw_result),
                    Err(OwnedFileError::NativeWriteFailed),
                    "count={length} result={raw_result}"
                );
                assert_eq!(registry.leases[&binding.open_file].pending, Some(ticket));
                assert_eq!(
                    registry.begin_write(binding, length),
                    Err(OwnedFileError::Revoked)
                );
                assert_eq!(
                    registry.complete_write(ticket, binding, length as i64),
                    Err(OwnedFileError::Revoked)
                );
                assert_eq!(registry.close(binding), Err(OwnedFileError::Revoked));
                assert_eq!(
                    registry.join(parent(), binding.owner.process),
                    Err(OwnedFileError::Revoked)
                );
                assert!(registry.has_outstanding());
            }
        }
    }

    #[test]
    fn tickets_are_single_use_and_native_failure_quarantines() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        assert_eq!(
            registry.begin_write(binding, MAX_OWNED_WRITE_LENGTH + 1),
            Err(OwnedFileError::WriteLength)
        );
        assert_eq!(
            registry.begin_write(binding, usize::MAX),
            Err(OwnedFileError::WriteLength)
        );
        let ticket = registry.begin_write(binding, 1).unwrap();
        assert_eq!(
            registry.begin_write(binding, 1),
            Err(OwnedFileError::WritePending)
        );
        assert_eq!(registry.close(binding), Err(OwnedFileError::WritePending));
        assert_eq!(
            registry.exit(binding.owner),
            Err(OwnedFileError::WritePending)
        );
        let mut forged = ticket;
        forged.sequence += 1;
        assert_eq!(
            registry.complete_write(forged, binding, 1),
            Err(OwnedFileError::WrongCompletion)
        );
        registry.complete_write(ticket, binding, 1).unwrap();
        assert_eq!(
            registry.complete_write(ticket, binding, 1),
            Err(OwnedFileError::WrongCompletion)
        );
        let next = registry.begin_write(binding, 1).unwrap();
        assert_eq!(next.sequence, 2);
        assert_eq!(
            registry.complete_write(ticket, binding, 1),
            Err(OwnedFileError::WrongCompletion)
        );
        assert_eq!(
            registry.complete_write(next, binding, -libc::ENOSPC as i64),
            Err(OwnedFileError::NativeWriteFailed)
        );
        assert_eq!(
            registry.begin_write(binding, 1),
            Err(OwnedFileError::Revoked)
        );
        assert_eq!(
            registry.join(parent(), binding.owner.process),
            Err(OwnedFileError::Revoked)
        );
        assert!(registry.has_outstanding());
    }

    #[test]
    fn native_failure_quarantines_a_second_lease_without_losing_pending_tickets() {
        let mut registry = OwnedFileRegistry::default();
        let first = proof(2, 0, 10);
        let mut second = proof(2, 1, 11);
        second.binding.slot.fd = 4;
        let peer = proof(3, 0, 12);
        let (first, second, peer) = (first.binding, second.binding, peer.binding);
        registry.mint(proof(2, 0, 10), parent()).unwrap();
        let mut second_proof = proof(2, 1, 11);
        second_proof.binding = second;
        registry.mint(second_proof, parent()).unwrap();
        registry.mint(proof(3, 0, 12), parent()).unwrap();
        let failed = registry.begin_write(first, 1).unwrap();
        let peer_pending = registry.begin_write(peer, 1).unwrap();

        let mut malformed = failed;
        malformed.sequence += 1;
        let before = format!("{registry:?}");
        assert_eq!(
            registry.complete_write(malformed, first, -i64::from(libc::ENOSPC)),
            Err(OwnedFileError::WrongCompletion)
        );
        assert_eq!(format!("{registry:?}"), before);

        assert_eq!(
            registry.complete_write(failed, first, -i64::from(libc::ENOSPC)),
            Err(OwnedFileError::NativeWriteFailed)
        );
        assert_eq!(
            registry.begin_write(second, 1),
            Err(OwnedFileError::Revoked),
            "native failure must quarantine the owner's other lease"
        );
        assert_eq!(registry.close(second), Err(OwnedFileError::Revoked));
        assert_eq!(registry.leases[&first.open_file].pending, Some(failed));
        assert_eq!(registry.leases[&second.open_file].pending, None);
        assert_eq!(registry.leases[&peer.open_file].pending, Some(peer_pending));
        assert_eq!(
            registry.join(parent(), first.owner.process),
            Err(OwnedFileError::Revoked)
        );
        registry.complete_write(peer_pending, peer, 1).unwrap();
        registry.exit(peer.owner).unwrap();
        registry.join(parent(), peer.owner.process).unwrap();
        assert_eq!(
            registry.guard_observer(),
            Err(OwnedFileError::ObserverBeforeJoin)
        );
    }

    #[test]
    fn revoke_cannot_publish_or_clear_pending_native_work() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        registry.begin_write(binding, 1).unwrap();
        registry.revoke(binding.owner).unwrap();
        assert_eq!(registry.close(binding), Err(OwnedFileError::Revoked));
        assert_eq!(registry.exit(binding.owner), Err(OwnedFileError::Revoked));
        assert_eq!(
            registry.join(parent(), binding.owner.process),
            Err(OwnedFileError::Revoked)
        );
        assert_eq!(
            registry.guard_observer(),
            Err(OwnedFileError::ObserverBeforeJoin)
        );
    }

    #[test]
    fn proofs_cannot_be_reused_but_new_creation_can_reuse_joined_inode() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file.clone(), parent()).unwrap();
        assert_eq!(
            registry.mint(file.clone(), parent()),
            Err(OwnedFileError::IdentityReused)
        );
        assert_eq!(
            registry.mint(proof(3, 0, 10), parent()),
            Err(OwnedFileError::PhysicalAlias)
        );
        registry.close(binding).unwrap();
        registry.exit(binding.owner).unwrap();
        registry.join(parent(), binding.owner.process).unwrap();
        assert_eq!(
            registry.mint(file, parent()),
            Err(OwnedFileError::OwnerRetired)
        );
        // A new successful O_EXCL creation in another process is a different
        // generation even if Linux later reuses the physical device/inode pair.
        registry.mint(proof(3, 0, 10), parent()).unwrap();
    }

    #[test]
    fn reused_numeric_slot_has_new_authority_and_cannot_rebind_parent() {
        let mut registry = OwnedFileRegistry::default();
        let file = proof(2, 0, 10);
        let binding = file.binding;
        registry.mint(file, parent()).unwrap();
        assert_eq!(
            registry.mint(proof(2, 1, 11), parent()),
            Err(OwnedFileError::WrongDescriptor)
        );
        registry.close(binding).unwrap();
        assert_eq!(
            registry.begin_write(binding, 1),
            Err(OwnedFileError::NotOpen)
        );
        let second = proof(2, 1, 11);
        let next_binding = second.binding;
        assert_eq!(
            registry.mint(second.clone(), DetPid::from_raw(9)),
            Err(OwnedFileError::WrongParent)
        );
        registry.mint(second, parent()).unwrap();
        assert_eq!(
            registry.begin_write(binding, 1),
            Err(OwnedFileError::NotOpen)
        );
        let ticket = registry.begin_write(next_binding, 1).unwrap();
        assert_eq!(
            registry.complete_write(ticket, binding, 1),
            Err(OwnedFileError::WrongCompletion)
        );
        registry.complete_write(ticket, next_binding, 1).unwrap();
    }

    #[test]
    fn joining_one_owner_does_not_publish_its_peer() {
        let mut registry = OwnedFileRegistry::default();
        let a = proof(2, 0, 10);
        let b = proof(3, 0, 11);
        let (a_binding, b_binding) = (a.binding, b.binding);
        registry.mint(a, parent()).unwrap();
        registry.mint(b, parent()).unwrap();
        registry.exit(a_binding.owner).unwrap();
        registry.join(parent(), a_binding.owner.process).unwrap();
        assert_eq!(
            registry.guard_observer(),
            Err(OwnedFileError::ObserverBeforeJoin)
        );
        assert!(!registry.owns_process(a_binding.owner.process));
        let ticket = registry.begin_write(b_binding, 1).unwrap();
        registry.complete_write(ticket, b_binding, 1).unwrap();
        registry.exit(b_binding.owner).unwrap();
        registry.join(parent(), b_binding.owner.process).unwrap();
        registry.guard_observer().unwrap();
    }

    #[test]
    fn fresh_exclusive_creation_accepts_read_only_access() {
        assert!(fresh_create_flags(
            libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL
        ));
    }

    #[test]
    fn fresh_exclusive_creation_accepts_write_only_access() {
        assert!(fresh_create_flags(
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL
        ));
    }

    #[test]
    fn fresh_exclusive_creation_accepts_read_write_access() {
        assert!(fresh_create_flags(
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL
        ));
    }

    #[test]
    fn every_access_mode_requires_named_exclusive_creation() {
        for mode in [libc::O_RDONLY, libc::O_WRONLY, libc::O_RDWR] {
            assert!(!fresh_create_flags(mode | libc::O_CREAT));
            assert!(!fresh_create_flags(mode | libc::O_EXCL));
            assert!(!fresh_create_flags(mode | libc::O_TMPFILE));
            assert!(!fresh_create_flags(mode | libc::O_TMPFILE | libc::O_EXCL));
            assert!(!fresh_create_flags(
                mode | libc::O_TMPFILE | libc::O_CREAT | libc::O_EXCL
            ));
        }
        assert!(!fresh_create_flags(
            libc::O_ACCMODE | libc::O_CREAT | libc::O_EXCL
        ));
    }

    #[test]
    fn create_checks_reject_alias_flags_and_nonfresh_stat() {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        assert!(fresh_create_flags(flags));
        assert!(fresh_create_flags(
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW
        ));
        for changed in [
            flags & !libc::O_EXCL,
            flags | libc::O_TRUNC,
            flags | libc::O_APPEND,
            flags | libc::O_RDWR,
            flags | libc::O_PATH,
        ] {
            assert!(!fresh_create_flags(changed));
        }
        let binding = proof(2, 0, 10).binding;
        let stat = DetStat {
            dev: 8,
            inode: 10,
            mode: libc::S_IFREG | 0o600,
            ..DetStat::default()
        };
        check_created_stat(binding, stat).unwrap();
        for changed in [
            DetStat {
                mode: libc::S_IFCHR,
                ..stat
            },
            DetStat { nlink: 2, ..stat },
            DetStat { size: 1, ..stat },
        ] {
            assert_eq!(
                check_created_stat(binding, changed),
                Err(OwnedFileError::NotFreshRegular)
            );
        }
        assert_eq!(
            check_created_stat(binding, DetStat { dev: 9, ..stat }),
            Err(OwnedFileError::WrongDescriptor)
        );
    }
    #[test]
    fn permission_answers_require_the_creator_incarnation() {
        use crate::parallel_access::AccessBase;
        use crate::parallel_access::AccessCall;
        use crate::parallel_access::Decision;
        use crate::parallel_access::Query;
        let mut registry = OwnedFileRegistry::default();
        let mut proof = proof(2, 1, 10);
        proof.permission = Some(Box::new(crate::parallel_access::registry_test_witness()));
        let binding = proof.binding;
        registry.mint(proof, parent()).unwrap();
        let mut q = Query {
            owner: binding.owner,
            call: AccessCall {
                dirfd: -100,
                path_address: 1,
                mode: 4,
                flags: 0,
            },
            path: b"/created".to_vec(),
            base: Some(AccessBase::Absolute),
            descriptor: None,
        };
        assert_eq!(registry.access(&q), Decision::Answer(0));
        q.owner.mm = MmId::initial(DetPid::from_raw(99));
        assert_eq!(
            registry.access(&q),
            Decision::Refuse("outside-logical-set".into())
        );
        q.owner = binding.owner;
        q.path = b"/untracked".to_vec();
        assert_eq!(
            registry.access(&q),
            Decision::Refuse("outside-logical-set".into())
        );
    }

    #[test]
    fn closed_or_reused_descriptor_does_not_authenticate_empty_path() {
        use crate::parallel_access::AccessCall;
        use crate::parallel_access::Decision;
        use crate::parallel_access::Query;
        let mut registry = OwnedFileRegistry::default();
        let mut proof = proof(2, 1, 10);
        proof.permission = Some(Box::new(crate::parallel_access::registry_test_witness()));
        let binding = proof.binding;
        registry.mint(proof, parent()).unwrap();
        let q = Query {
            owner: binding.owner,
            call: AccessCall {
                dirfd: binding.slot.fd,
                path_address: 1,
                mode: 0,
                flags: libc::AT_EMPTY_PATH as u32,
            },
            path: vec![],
            base: None,
            descriptor: Some(binding),
        };
        assert_eq!(registry.access(&q), Decision::Answer(0));
        registry.close(binding).unwrap();
        assert_eq!(
            registry.access(&q),
            Decision::Refuse("descriptor-unproven".into())
        );
        let mut q = q;
        q.descriptor.as_mut().unwrap().open_file = OpenFileId::new(binding.owner.thread, 999);
        assert_eq!(
            registry.access(&q),
            Decision::Refuse("descriptor-unproven".into())
        );
    }
}
