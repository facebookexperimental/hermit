/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */
//! Directory observation authority is separate from ordinary input bytes.
use reverie::Error;

use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::LeaseOwner;
use crate::types::RawInode;

fn refuse(reason: &str) -> Error {
    anyhow::anyhow!("logical-directory-{reason}").into()
}

pub(crate) fn open_flags(flags: i32) -> bool {
    flags & !(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_LARGEFILE)
        == libc::O_RDONLY | libc::O_DIRECTORY
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    inode: RawInode,
    mount: u64,
}

/// No content, enumeration, alias or write rights are carried by this proof.
#[derive(Clone, Debug)]
pub(crate) struct DirectoryProof {
    binding: DescriptorBinding,
    mount: u64,
}

fn validate_identity(expected: Identity, actual: Identity) -> Result<(), Error> {
    if expected != actual {
        return Err(refuse("object-or-mount-replaced"));
    }
    Ok(())
}

fn validate_proof(
    proof: Option<&DirectoryProof>,
    binding: DescriptorBinding,
    actual: Identity,
) -> Result<(), Error> {
    let proof = proof.ok_or_else(|| refuse("descriptor-unproven"))?;
    if proof.binding != binding || binding.inode != actual.inode || proof.mount != actual.mount {
        return Err(refuse("descriptor-replaced"));
    }
    Ok(())
}

fn validate_completion(
    owner: LeaseOwner,
    expected: Identity,
    original: Option<i32>,
    installed: Option<DescriptorBinding>,
    fd: i32,
    actual: Identity,
) -> Result<DirectoryProof, Error> {
    validate_identity(expected, actual)?;
    let binding = installed.ok_or_else(|| refuse("open-completion-missing"))?;
    if original != Some(fd)
        || binding.slot.fd != fd
        || binding.owner != owner
        || binding.inode != expected.inode
    {
        return Err(refuse("not-original-installed-open"));
    }
    Ok(DirectoryProof {
        binding,
        mount: expected.mount,
    })
}

use reverie::Guest;
use reverie::syscalls::Close;
use reverie::syscalls::Fcntl;
use reverie::syscalls::FcntlCmd::F_DUPFD_CLOEXEC;
use reverie::syscalls::FcntlCmd::F_GETFD;
use reverie::syscalls::FcntlCmd::F_GETFL;
use reverie::syscalls::Openat;

use crate::Detcore;
use crate::ThreadState;
use crate::parallel_metadata::Query;
use crate::parallel_metadata::Shape;
use crate::parallel_permission::RetainedDirectory;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;
use crate::types::FdSlot;

fn binding<T>(state: &ThreadState<T>, fd: i32) -> Result<DescriptorBinding, Error> {
    let owner = LeaseOwner::from_thread_state(state)?;
    require_private_table(state, owner)?;
    let tracked = state
        .tracked_open_file_id(fd)
        .ok_or_else(|| refuse("fd-untracked"))?;
    let (open_file, kind, stat, flags, rendered) = state.with_detfd(fd, |entry| {
        (
            entry.open_file_id(),
            entry.ty(),
            entry.stat(),
            entry.status_flags(),
            entry.has_procfs_semantics(),
        )
    })?;
    if tracked != open_file
        || open_file.is_socket()
        || kind != crate::fd::FdType::Regular
        || state.slots_naming(open_file) != 1
        || rendered
    {
        return Err(refuse("descriptor-identity"));
    }
    let stat = stat.ok_or_else(|| refuse("stat-unavailable"))?;
    if stat.mode & libc::S_IFMT != libc::S_IFDIR || !actual_flags(flags) {
        return Err(refuse("descriptor-not-read-only-directory"));
    }
    Ok(DescriptorBinding {
        owner,
        slot: FdSlot {
            files: owner.files,
            fd,
        },
        open_file,
        inode: stat.raw_inode(),
    })
}

fn actual_flags(flags: i32) -> bool {
    flags & libc::O_ACCMODE == libc::O_RDONLY
        && flags & libc::O_DIRECTORY != 0
        && flags
            & (libc::O_PATH | libc::O_APPEND | libc::O_NONBLOCK | libc::O_DIRECT | libc::O_ASYNC)
            == 0
}

/// Shared by open, metadata and descriptor observation before host proof reads.
pub(crate) fn require_plain(
    config: &detcore_model::config::Config,
    role: reverie::ToolStreamRole,
) -> Result<(), Error> {
    crate::record_or_replay::require_private_directory_query(config, role)
        .map_err(|reason| anyhow::anyhow!(reason).into())
}

fn stream<G, T>(guest: &G) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_plain(guest.config(), T::stream_role())
}

async fn disjoint<G, T>(guest: &mut G, owner: LeaseOwner, inode: RawInode) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if crate::tool_global::owned_file_status(guest, None).await?.0 {
        crate::tool_global::owned_file_input(guest, owner, inode).await?;
    }
    Ok(())
}

pub(crate) fn require_private_table<T>(
    state: &ThreadState<T>,
    owner: LeaseOwner,
) -> Result<(), Error> {
    let table = state.file_metadata.lock().unwrap();
    if !table.held_only_by(owner.process) || table.native_exec_files_id() != owner.files {
        return Err(refuse("proof-fd-table-shared-or-unknown"));
    }
    Ok(())
}

fn query_current<G, T>(guest: &G, query: &Query) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    crate::parallel_metadata::current(guest, query)?;
    require_private_table(guest.thread_state(), query.owner)?;
    if crate::parallel_access::lookup_base(guest.thread_state(), &query.path, query.args[0] as i32)
        != query.base
    {
        return Err(refuse("lookup-base-changed"));
    }
    if crate::parallel_access::read_path(guest, query.args[1])? != query.path {
        return Err(refuse("open-path-changed"));
    }
    Ok(())
}

pub(crate) struct Opening {
    query: Query,
    pin: i32,
    retained: RetainedDirectory,
    original: Option<i32>,
    original_errno: Option<i32>,
    installed: Option<DescriptorBinding>,
    expected_native_fd: Option<i32>,
}

pub(crate) async fn probe_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Openat,
) -> Result<Box<Opening>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    stream(guest)?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    require_private_table(guest.thread_state(), owner)?;
    if !open_flags(call.flags().bits()) {
        return Err(refuse("open-flags-unsupported"));
    }
    let (number, args) = crate::parallel_metadata::parts(call.into());
    let path = crate::parallel_access::read_path(guest, args[1])?;
    check_lookup_base(tool, guest, call.dirfd(), &path).await?;
    let base = crate::parallel_access::lookup_base(guest.thread_state(), &path, call.dirfd())
        .ok_or_else(|| refuse("lookup-base-unproven"))?;
    let shape = Shape {
        dirfd: call.dirfd(),
        path_address: Some(args[1]),
        flags: 0,
    };
    let pin = crate::parallel_metadata::pin(guest, shape, &path).await?;
    let result: Result<Box<Opening>, Error> = async {
        let before = DetStat::from(tool.inject_fstat(guest, pin).await?);
        if before.mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(refuse("object-not-directory"));
        }
        disjoint(guest, owner, before.raw_inode()).await?;
        let retained = RetainedDirectory::capture(tool, guest, shape, &path, pin, before).await?;
        let query = Query {
            owner,
            number,
            args,
            path,
            base: Some(base),
            descriptor: None,
            fd_slot: None,
            inode: before.raw_inode(),
        };
        // All work after capture is owned by Opening, including failure cleanup.
        Ok(Box::new(Opening {
            query,
            pin,
            retained,
            original: None,
            original_errno: None,
            installed: None,
            expected_native_fd: None,
        }))
    }
    .await;
    if result.is_err() {
        let _ = guest.inject(Close::new().with_fd(pin)).await;
    }
    result
}

pub(crate) async fn duplicate_proof_pin<G, T>(guest: &mut G, fd: i32) -> Result<i32, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // Any failure, including EMFILE, belongs to the proof, not the guest open.
    let copied = guest
        .inject(Fcntl::new().with_fd(fd).with_cmd(F_DUPFD_CLOEXEC(0)))
        .await
        .map_err(|e| refuse(&format!("proof-slot-duplicate-{e}")))?;
    i32::try_from(copied).map_err(|_| refuse("proof-slot-duplicate-invalid-fd"))
}

/// Runs immediately before the original Linux open, with no intervening guest
/// injection. The first O_PATH probe took Linux's lowest free descriptor. Move
/// only that retained reference, then release its old slot. No object is ever
/// unpinned, and every ancestor lookup continues to name the moved reference.
/// The exclusive effect and single-holder table rule exclude fd allocators.
pub(crate) async fn before_original_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: &mut Opening,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    query_current(guest, &opening.query)?;
    if opening.expected_native_fd.is_some() {
        return Err(refuse("duplicate-open-preparation"));
    }
    opening.retained.validate(tool, guest).await?;
    let old = opening.pin;
    let new = duplicate_proof_pin(guest, old).await?;
    if let Err(error) = opening.retained.relocate_selected(old, new) {
        let _ = guest.inject(Close::new().with_fd(new)).await;
        return Err(error);
    }
    opening.pin = new;
    guest
        .inject(Close::new().with_fd(old))
        .await
        .map_err(|e| refuse(&format!("proof-slot-release-{e}")))?;
    opening.expected_native_fd = Some(old);
    Ok(())
}

pub(crate) async fn require_pins_closed<G, T>(guest: &mut G, pins: &[i32]) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    for fd in pins {
        match guest
            .inject(Fcntl::new().with_fd(*fd).with_cmd(F_GETFD))
            .await
        {
            Err(reverie::syscalls::Errno::EBADF) => {}
            other => return Err(refuse(&format!("proof-fd-still-open-{fd}: {other:?}"))),
        }
    }
    Ok(())
}

async fn actual<G, T>(tool: &Detcore<T>, guest: &mut G, fd: i32) -> Result<Identity, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let stat = DetStat::from(
        tool.inject_fstat(guest, fd)
            .await
            .map_err(|e| refuse(&format!("native-stat-{e}")))?,
    );
    let flags = guest
        .inject(Fcntl::new().with_fd(fd).with_cmd(F_GETFL))
        .await
        .map_err(|e| refuse(&format!("native-flags-{e}")))?;
    if stat.mode & libc::S_IFMT != libc::S_IFDIR || !actual_flags(flags as i32) {
        return Err(refuse("native-not-read-only-directory"));
    }
    Ok(Identity {
        inode: stat.raw_inode(),
        mount: crate::parallel_permission::mount_id(guest, fd).await?,
    })
}

/// Errors must also come from the original Linux attempt; no probe errno
/// or alternate modeled handler may supply the directory open's answer.
pub(crate) async fn original_result<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: &mut Opening,
    result: &Result<i64, reverie::syscalls::Errno>,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if opening.expected_native_fd.is_none() {
        return Err(refuse("original-open-without-free-slot"));
    }
    match result {
        Ok(fd) => original_open(tool, guest, opening, *fd as i32).await,
        Err(errno) => {
            query_current(guest, &opening.query)?;
            opening
                .retained
                .validate(tool, guest)
                .await
                .map_err(|e| refuse(&format!("proof-{e}")))?;
            if opening.original.is_some()
                || opening.original_errno.replace(errno.into_raw()).is_some()
            {
                return Err(refuse("duplicate-original-open"));
            }
            Ok(())
        }
    }
}

fn original_error_matches(original: Option<i32>, result: &Result<i64, Error>) -> Result<(), Error> {
    if let Err(Error::Errno(errno)) = result
        && original != Some(errno.into_raw())
    {
        return Err(refuse("open-error-not-original"));
    }
    Ok(())
}

pub(crate) async fn original_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: &mut Opening,
    fd: i32,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    query_current(guest, &opening.query)?;
    if opening.expected_native_fd != Some(fd) {
        return Err(refuse("native-open-changed-lowest-free-fd"));
    }
    opening
        .retained
        .validate(tool, guest)
        .await
        .map_err(|e| refuse(&format!("proof-{e}")))?;
    let (inode, mount) = opening.retained.identity();
    validate_identity(Identity { inode, mount }, actual(tool, guest, fd).await?)?;
    if opening.original.replace(fd).is_some() {
        return Err(refuse("duplicate-original-open"));
    }
    disjoint(guest, opening.query.owner, inode).await
}

pub(crate) fn installed<T>(
    state: &ThreadState<T>,
    opening: &mut Opening,
    fd: i32,
) -> Result<(), Error> {
    let current = binding(state, fd)?;
    if opening.original != Some(fd)
        || opening.installed.is_some()
        || current.owner != opening.query.owner
        || current.inode != opening.query.inode
    {
        return Err(refuse("not-original-installed-open"));
    }
    opening.installed = Some(current);
    Ok(())
}

pub(crate) async fn finish_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: &mut Opening,
    fd: i32,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    query_current(guest, &opening.query)?;
    if opening.expected_native_fd != Some(fd) {
        return Err(refuse("native-open-changed-lowest-free-fd"));
    }
    opening
        .retained
        .validate(tool, guest)
        .await
        .map_err(|e| refuse(&format!("proof-{e}")))?;
    let (inode, mount) = opening.retained.identity();
    let before = binding(guest.thread_state(), fd)?;
    let proof = validate_completion(
        opening.query.owner,
        Identity { inode, mount },
        opening.original,
        opening.installed,
        fd,
        actual(tool, guest, fd).await?,
    )?;
    validate_proof(Some(&proof), before, Identity { inode, mount })?;
    disjoint(guest, proof.binding.owner, inode).await?;
    if binding(guest.thread_state(), fd)? != before {
        return Err(refuse("descriptor-changed-during-proof"));
    }
    guest
        .thread_state_mut()
        .parallel_directory_descriptors
        .insert(fd, proof);
    Ok(())
}

/// Pending opens cannot return alternate successes. Every exit closes the proof
/// pins, including errors and completed normal opens. The caller marks success
/// only after finish_open, without taking the pending cleanup owner away.
pub(crate) async fn completed_result<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: Option<Box<Opening>>,
    completed: bool,
    result: Result<i64, Error>,
) -> Result<i64, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(opening) = opening else {
        return result;
    };
    let validation = opening.retained.validate(tool, guest).await;
    let native_error = original_error_matches(opening.original_errno, &result);
    let pins = opening.retained.proof_fds();
    let ancestors = opening.retained.close(guest).await;
    let closed = guest.inject(Close::new().with_fd(opening.pin)).await;
    validation.map_err(|e| refuse(&format!("final-proof-{e}")))?;
    native_error?;
    ancestors?;
    closed.map_err(|e| refuse(&format!("pin-cleanup-{e}")))?;
    // This is the final handler return boundary, not only a test assertion.
    // No original success or errno is published with a live proof descriptor.
    require_pins_closed(guest, &pins).await?;
    if result.is_ok() && !completed {
        return Err(refuse("open-completion-missing"));
    }
    result
}

pub(crate) async fn check_lookup_base<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    fd: i32,
    path: &[u8],
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if fd != libc::AT_FDCWD && !path.is_empty() && !path.starts_with(b"/") {
        check(tool, guest, fd).await?;
    }
    Ok(())
}

pub(crate) async fn check<G, T>(tool: &Detcore<T>, guest: &mut G, fd: i32) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    stream(guest)?;
    let proof = guest
        .thread_state()
        .parallel_directory_descriptors
        .get(&fd)
        .cloned()
        .ok_or_else(|| refuse("descriptor-unproven"))?;
    let before = binding(guest.thread_state(), fd)?;
    let shape = Shape {
        dirfd: fd,
        path_address: None,
        flags: libc::AT_EMPTY_PATH as u32,
    };
    let pin = crate::parallel_metadata::pin(guest, shape, b"").await?;
    let result: Result<(), Error> = async {
        let stat = DetStat::from(tool.inject_fstat(guest, pin).await?);
        let retained = RetainedDirectory::capture(tool, guest, shape, b"", pin, stat).await?;
        let result: Result<(), Error> = async {
            let (inode, mount) = retained.identity();
            validate_proof(Some(&proof), before, Identity { inode, mount })?;
            retained.validate(tool, guest).await?;
            validate_proof(
                Some(&proof),
                binding(guest.thread_state(), fd)?,
                actual(tool, guest, fd).await?,
            )?;
            disjoint(guest, before.owner, inode).await
        }
        .await;
        let closed = retained.close(guest).await;
        closed?;
        result
    }
    .await;
    let closed = guest.inject(Close::new().with_fd(pin)).await;
    closed.map_err(|e| refuse(&format!("pin-cleanup-{e}")))?;
    result.map_err(|e| refuse(&format!("proof-{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel_files::tests::metadata_proof;

    fn binding() -> DescriptorBinding {
        metadata_proof(5, 1, RawInode::new(8, 27)).binding()
    }
    fn id(b: DescriptorBinding) -> Identity {
        Identity {
            inode: b.inode,
            mount: 71,
        }
    }
    fn reason<T>(result: Result<T, Error>) -> Option<String> {
        result.err().map(|e| e.to_string())
    }

    #[test]
    fn directory_open_errors_require_original_linux_return() {
        let denied = Err(reverie::syscalls::Errno::EACCES.into());
        assert!(original_error_matches(Some(libc::EACCES), &denied).is_ok());
        assert_eq!(
            reason(original_error_matches(None, &denied)).as_deref(),
            Some("logical-directory-open-error-not-original")
        );
        assert_eq!(
            reason(original_error_matches(Some(libc::ENOENT), &denied)).as_deref(),
            Some("logical-directory-open-error-not-original")
        );
    }

    #[test]
    fn directory_observation_stream_guard_refuses_record_and_replay_identically() {
        use detcore_model::config::Config;
        use detcore_model::config::ExperimentalParallelPolicy;
        use reverie::ToolStreamRole::BinaryRecord;
        use reverie::ToolStreamRole::BinaryReplay;
        use reverie::ToolStreamRole::Plain;
        use reverie::ToolStreamRole::Unknown;
        let on = Config {
            experimental_parallel_processes: 2,
            experimental_parallel_policy: ExperimentalParallelPolicy::LogicalOwnedFiles,
            ..Config::default()
        };
        assert!(require_plain(&on, Plain).is_ok());
        let record = reason(require_plain(&on, BinaryRecord));
        let replay = reason(require_plain(&on, BinaryReplay));
        assert_eq!(
            record.as_deref(),
            Some("logical-private-directory-binary-stream-unsupported")
        );
        assert_eq!(
            record, replay,
            "directory open/metadata/fd share this pre-probe gate"
        );
        assert_eq!(reason(require_plain(&on, Unknown)), record);
        for role in [BinaryRecord, BinaryReplay, Plain, Unknown] {
            assert!(
                require_plain(&Config::default(), role).is_ok(),
                "feature OFF remains unchanged"
            );
        }
    }

    #[test]
    fn directory_open_flags_are_total_and_do_not_grant_content_rights() {
        for bits in 0..8 {
            let flags = libc::O_DIRECTORY
                | if bits & 1 != 0 { libc::O_CLOEXEC } else { 0 }
                | if bits & 2 != 0 { libc::O_NOFOLLOW } else { 0 }
                | if bits & 4 != 0 { libc::O_LARGEFILE } else { 0 };
            assert!(open_flags(flags));
            assert!(!crate::parallel_inputs::open_flags(flags));
        }
        for extra in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_CREAT,
            libc::O_EXCL,
            libc::O_TRUNC,
            libc::O_PATH,
            libc::O_APPEND,
            libc::O_NONBLOCK,
            libc::O_ASYNC,
            libc::O_DIRECT,
            0x40000000,
        ] {
            assert!(
                !open_flags(libc::O_DIRECTORY | extra),
                "forbidden directory open flag {extra:#x}"
            );
        }
        assert!(!open_flags(libc::O_RDONLY));
    }

    #[test]
    fn diropen_result_replaced_is_refused() {
        let b = binding();
        let expected = id(b);
        for actual in [
            Identity {
                inode: RawInode::new(8, 28),
                ..expected
            },
            Identity {
                mount: 72,
                ..expected
            },
        ] {
            assert_eq!(
                reason(validate_identity(expected, actual)).as_deref(),
                Some("logical-directory-object-or-mount-replaced"),
                "DIROPEN-RESULT-REPLACED"
            );
        }
        assert!(validate_identity(expected, expected).is_ok());
    }

    #[test]
    fn dirfd_reuse_and_owner_incarnation_are_refused() {
        let b = binding();
        let proof = DirectoryProof {
            binding: b,
            mount: 71,
        };
        let mut other_fd = b;
        other_fd.slot.fd += 1;
        let mut other_ofd = b;
        other_ofd.open_file = crate::types::OpenFileId::new(b.owner.thread, 99);
        let mut other_owner = b;
        other_owner.owner.mm = crate::types::MmId::initial(crate::types::DetTid::from_raw(9));
        for changed in [other_fd, other_ofd, other_owner] {
            assert_eq!(
                reason(validate_proof(Some(&proof), changed, id(b))).as_deref(),
                Some("logical-directory-descriptor-replaced"),
                "DIRFD-REUSE"
            );
        }
        assert_eq!(
            reason(validate_proof(
                Some(&proof),
                b,
                Identity { mount: 72, ..id(b) }
            ))
            .as_deref(),
            Some("logical-directory-descriptor-replaced"),
            "DIRFD-MOUNT-REPLACED"
        );
        assert_eq!(
            reason(validate_proof(None, b, id(b))).as_deref(),
            Some("logical-directory-descriptor-unproven")
        );
        assert!(validate_proof(Some(&proof), b, id(b)).is_ok());
    }

    #[test]
    fn diropen_completion_requires_original_return_and_installation() {
        let b = binding();
        let expected = id(b);
        assert_eq!(
            reason(validate_completion(
                b.owner,
                expected,
                None,
                Some(b),
                b.slot.fd,
                expected
            ))
            .as_deref(),
            Some("logical-directory-not-original-installed-open"),
            "DIROPEN-MISSING-ORIGINAL"
        );
        assert_eq!(
            reason(validate_completion(
                b.owner,
                expected,
                Some(b.slot.fd),
                None,
                b.slot.fd,
                expected
            ))
            .as_deref(),
            Some("logical-directory-open-completion-missing"),
            "DIROPEN-MISSING-INSTALL"
        );
        let mut swapped = b;
        swapped.slot.fd += 1;
        assert_eq!(
            reason(validate_completion(
                b.owner,
                expected,
                Some(b.slot.fd),
                Some(swapped),
                b.slot.fd,
                expected
            ))
            .as_deref(),
            Some("logical-directory-not-original-installed-open"),
            "DIROPEN-INSTALL-REPLACED"
        );
        assert!(
            validate_completion(
                b.owner,
                expected,
                Some(b.slot.fd),
                Some(b),
                b.slot.fd,
                expected
            )
            .is_ok()
        );
    }
    #[test]
    fn directory_pin_capacity_failure_is_not_a_guest_errno() {
        use crate::record_or_replay::NoopTool;
        use crate::syscall_hot_path_tests::InjectGuest;
        futures::executor::block_on(async {
            let mut guest = InjectGuest::<NoopTool>::new(Err(reverie::syscalls::Errno::EMFILE));
            let failure = duplicate_proof_pin(&mut guest, 6).await.unwrap_err();
            assert!(
                matches!(failure, Error::Tool(_)),
                "PROOF-CAPACITY must not leak EMFILE"
            );
            assert!(failure.to_string().contains("proof-slot-duplicate"));
            assert_eq!(
                guest.injected().len(),
                1,
                "a failed dup never closes the original pin"
            );
        });
    }

    #[test]
    fn directory_final_return_requires_all_proof_descriptors_closed() {
        use crate::record_or_replay::NoopTool;
        use crate::syscall_hot_path_tests::InjectGuest;
        futures::executor::block_on(async {
            let mut closed = InjectGuest::<NoopTool>::new(Err(reverie::syscalls::Errno::EBADF));
            assert!(require_pins_closed(&mut closed, &[7, 8, 9]).await.is_ok());
            assert_eq!(closed.injected().len(), 3);
            let mut live = InjectGuest::<NoopTool>::new(Ok(0));
            assert!(
                require_pins_closed(&mut live, &[7, 8, 9])
                    .await
                    .err()
                    .is_some_and(|e| e.to_string().contains("proof-fd-still-open-7"))
            );
        });
    }

    #[test]
    fn directory_proof_refuses_thread_process_and_unknown_fd_table_sharers() {
        let mut owner = binding().owner;
        let config = crate::Config::default();
        let state = ThreadState::new(owner.process, &config, ());
        owner.files = state.file_metadata.lock().unwrap().native_exec_files_id();
        assert!(require_private_table(&state, owner).is_ok());
        state
            .file_metadata
            .lock()
            .unwrap()
            .join_holder(owner.process);
        assert!(
            require_private_table(&state, owner).err().is_some_and(
                |e| e.to_string() == "logical-directory-proof-fd-table-shared-or-unknown"
            )
        );
        state
            .file_metadata
            .lock()
            .unwrap()
            .hold_alone(owner.process);
        state
            .file_metadata
            .lock()
            .unwrap()
            .join_holder(crate::types::DetTid::from_raw(99));
        assert!(require_private_table(&state, owner).is_err());
        let mut wrong_owner = owner;
        wrong_owner.process = crate::types::DetTid::from_raw(99);
        assert!(require_private_table(&state, wrong_owner).is_err());
    }
}
