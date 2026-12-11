/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license found in the root LICENSE file.
 */

//! Ordered inputs for the fresh-output-only logical profile.
//!
//! These are descriptor proofs, not permanent file seals. Their caller keeps
//! every input operation globally ordered, checks disjointness against every
//! retained output lease, and permits mutation only of new O_EXCL objects.
//! Reopen/truncate/unlink or concurrent readers of unjoined outputs would need
//! a run-wide object seal before that policy could be relaxed. External file
//! contents and the namespace must remain stable, as for ordinary Hermit run.

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Close;
use reverie::syscalls::Errno;
use reverie::syscalls::Fcntl;
use reverie::syscalls::FcntlCmd::F_GETFL;
use reverie::syscalls::Fstatfs;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Mmap;
use reverie::syscalls::Munmap;
use reverie::syscalls::OFlag;
use reverie::syscalls::Openat;
use reverie::syscalls::Openat2;
use reverie::syscalls::ProtFlags;

use crate::Detcore;
use crate::ThreadState;
use crate::fd::FdType;
use crate::parallel_files::LeaseOwner;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;
use crate::types::FdSlot;
use crate::types::OpenFileId;
use crate::types::RawInode;

fn refuse(reason: &str) -> Error {
    anyhow::anyhow!("logical-owned-input-{reason}").into()
}

/// This boundary is used only for probe failures, never the original open.
/// Even an internal scratch errno is a named refusal, not a guest answer.
/// Escape the lookup so control bytes cannot masquerade as log records.
pub(crate) fn open_error(error: Error, path: &std::path::Path, dirfd: i32, flags: i32) -> Error {
    match error {
        Error::Errno(errno) => refuse(&format!(
            "probe-internal-{errno}: path={path:?} dirfd={dirfd} flags={flags:#x}"
        )),
        _ => refuse(&format!(
            "{error}: path={path:?} dirfd={dirfd} flags={flags:#x}"
        )),
    }
}

// Linux x86-64 UAPI O_LARGEFILE. libc::O_LARGEFILE is zero on this target;
// the guest syscall register can still carry the kernel bit.
const KERNEL_O_LARGEFILE: i32 = 0o100000;

/// Only the existing profile's read-only regular input shape; no creation or
/// flag edits. Linux uses O_NOCTTY only to suppress acquiring a controlling tty;
/// the mandatory regular-object proof excludes that route. Preserve the bit in
/// the original openat, and let Linux clear it from the stored status flags.
pub(crate) fn open_flags(flags: i32) -> bool {
    flags & !(libc::O_CLOEXEC | libc::O_NOFOLLOW | KERNEL_O_LARGEFILE | libc::O_NOCTTY)
        == libc::O_RDONLY
}

fn readable_flags(flags: i32) -> bool {
    flags & libc::O_ACCMODE == libc::O_RDONLY
        && flags
            & (libc::O_PATH | libc::O_APPEND | libc::O_NONBLOCK | libc::O_DIRECT | libc::O_ASYNC)
            == 0
}

/// Ordinary local regular-file operations, not proc/sysfs records, device
/// hooks, FUSE daemons or remote/custom file operations. Values: linux/magic.h.
/// This is not an immutable-bit test: the closed mutation policy above and
/// stable external filesystem are still necessary.
pub(crate) fn ordinary_filesystem(kind: u64) -> bool {
    matches!(
        kind,
        0xef53 | 0x5846_5342 | 0x9123_683e | 0x0102_1994 | 0x7371_7368 | 0xe0f5_e1e2
    )
}

/// The two admitted terminal queries return through their original handler;
/// this decision never manufactures ENOTTY or EBADF. `mode`/`flags` must come
/// from actual injected fstat/F_GETFL, never synthetic inherited stdio stats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IoctlBacking {
    NativeBadFd,
    NativeNonTerminal,
    ProbeFilesystem,
    Refuse,
}

fn ioctl_backing(mode: u32, flags: i32) -> IoctlBacking {
    if flags & libc::O_PATH != 0 {
        return IoctlBacking::NativeBadFd;
    }
    match mode & libc::S_IFMT {
        libc::S_IFIFO => IoctlBacking::NativeNonTerminal,
        libc::S_IFREG => IoctlBacking::ProbeFilesystem,
        _ => IoctlBacking::Refuse,
    }
}

fn check_ioctl_owner<T>(
    state: &ThreadState<T>,
    fd: i32,
    owner: LeaseOwner,
    description: Option<OpenFileId>,
) -> Result<(), Error> {
    if LeaseOwner::from_thread_state(state)? != owner
        || state.tracked_open_file_id(fd) != description
    {
        Err(refuse("ioctl-owner-or-descriptor-changed"))
    } else {
        Ok(())
    }
}

/// Caller has obtained logical_effect_check's exclusive effect grant and
/// restricted the raw ioctl command to TCGETS/TIOCGPGRP. All peers, including
/// native writers, remain stopped; these probes cannot release that grant.
/// No guest argument pointer is read or rewritten. On success the caller
/// invokes the original ioctl with all original arguments through its normal
/// handler, preserving kernel error precedence and ordinary accounting.
pub(crate) async fn nonterminal_ioctl<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    fd: i32,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    let description = guest.thread_state().tracked_open_file_id(fd);
    let result = tool.inject_fstat(guest, fd).await;
    check_ioctl_owner(guest.thread_state(), fd, owner, description)?;
    let stat = match result {
        // Kernel-authenticated invalid fd. The original ioctl, not this probe,
        // supplies its native EBADF, without touching the argument buffer.
        Err(Errno::EBADF) => return Ok(()),
        Err(error) => return Err(refuse(&format!("ioctl-fstat-probe: {error}"))),
        Ok(stat) => stat,
    };
    if description.is_none() {
        return Err(refuse("ioctl-valid-fd-untracked"));
    }
    let result = guest
        .inject(Fcntl::new().with_fd(fd).with_cmd(F_GETFL))
        .await;
    check_ioctl_owner(guest.thread_state(), fd, owner, description)?;
    let flags =
        i32::try_from(result.map_err(|error| refuse(&format!("ioctl-flags-probe: {error}")))?)
            .map_err(|_| refuse("ioctl-flags-out-of-range"))?;
    match ioctl_backing(stat.st_mode, flags) {
        // O_PATH is not a terminal operation: fdget rejects it before any
        // ioctl dispatch. Preserve the original call's native EBADF.
        IoctlBacking::NativeBadFd | IoctlBacking::NativeNonTerminal => Ok(()),
        IoctlBacking::ProbeFilesystem => {
            let result = filesystem(guest, fd).await;
            check_ioctl_owner(guest.thread_state(), fd, owner, description)?;
            if ordinary_filesystem(result?) {
                Ok(())
            } else {
                Err(refuse("ioctl-filesystem-unsupported"))
            }
        }
        // Includes real terminals, /dev/null, other CHAR/BLK, sockets, procfs
        // special objects and unknown backing. No tty settings/pgrp escape.
        IoctlBacking::Refuse => Err(refuse("ioctl-backing-not-proven-nonterminal")),
    }
}

fn regular(stat: DetStat) -> Result<RawInode, Error> {
    if stat.mode & libc::S_IFMT != libc::S_IFREG {
        return Err(refuse("nonregular-object"));
    }
    Ok(stat.raw_inode())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    owner: LeaseOwner,
    slot: FdSlot,
    open_file: OpenFileId,
    inode: RawInode,
}

impl Binding {
    fn read<T>(state: &ThreadState<T>, fd: i32) -> Result<Self, Error> {
        let owner = LeaseOwner::from_thread_state(state)?;
        let tracked = state
            .tracked_open_file_id(fd)
            .ok_or_else(|| refuse("untracked-fd"))?;
        let (open_file, kind, stat, flags, rendered) = state.with_detfd(fd, |entry| {
            (
                entry.open_file_id(),
                entry.ty(),
                entry.stat(),
                entry.status_flags(),
                entry.has_procfs_semantics(),
            )
        })?;
        if tracked != open_file || open_file.is_socket() || kind != FdType::Regular {
            return Err(refuse("descriptor-identity"));
        }
        // The retained native proof is for an ordinary object. A pathname
        // classifier cannot change its read/pread semantics after installation.
        // Check at completion and again on every use, before publishing bytes.
        if rendered {
            return Err(refuse("ordinary-object-has-procfs-semantics"));
        }
        if !readable_flags(flags) {
            return Err(refuse("descriptor-not-read-only"));
        }
        Ok(Self {
            owner,
            slot: FdSlot {
                files: owner.files,
                fd,
            },
            open_file,
            inode: regular(stat.ok_or_else(|| refuse("stat-unavailable"))?)?,
        })
    }
}

/// Created only at the normal real-open seam; absent for inherited synthetic
/// Regular descriptors. Fork starts empty; exec clears it. A stale numeric fd
/// cannot use it because the full task/mm/table/OFD binding is checked again.
#[derive(Clone, Debug)]
pub(crate) struct InputProof {
    binding: Binding,
}

/// The pre-open probe, actual original result and first installed OFD. Kept
/// boxed in the open handler so the OFF future does not carry this record.
#[derive(Debug)]
pub(crate) struct Opening {
    owner: LeaseOwner,
    inode: RawInode,
    original_fd: Option<i32>,
    installed: Option<Binding>,
    retained_outputs: bool,
}

pub(crate) async fn filesystem<G, T>(guest: &mut G, fd: i32) -> Result<u64, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // A temporary private page avoids overwriting an arbitrary guest open
    // pathname or later read destination in borrowed stack bytes. It is
    // unmapped before the real open. Failure never resumes the guest.
    let len = std::mem::size_of::<libc::statfs>();
    let mapped = guest
        .inject(
            Mmap::new()
                .with_len(len)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|_| refuse("filesystem-scratch"))?;
    let page = usize::try_from(mapped)
        .ok()
        .filter(|address| *address != 0)
        .ok_or_else(|| refuse("filesystem-scratch-address"))?;
    let result: Result<u64, Error> = async {
        // Keep the address value across this block, not a shared reference to
        // AddrMut (which is deliberately not Sync). The typed capability is
        // owned by this future while the injection is pending.
        let address = AddrMut::<libc::statfs>::from_raw(page)
            .ok_or_else(|| refuse("filesystem-scratch-address"))?;
        guest
            .inject(Fstatfs::new().with_fd(fd).with_buf(Some(address)))
            .await
            .map_err(|_| refuse("filesystem-unavailable"))?;
        let stat: libc::statfs = guest
            .memory()
            .read_value(address)
            .map_err(|_| refuse("filesystem-readback"))?;
        Ok(stat.f_type as u64)
    }
    .await;
    let cleanup = guest
        .inject(
            Munmap::new()
                .with_addr(Addr::<libc::c_void>::from_raw(page))
                .with_len(len),
        )
        .await;
    match result {
        Err(error) => Err(error),
        Ok(_) if cleanup.is_err() => Err(refuse("filesystem-scratch-cleanup")),
        Ok(kind) => Ok(kind),
    }
}

/// All successful returns, including early rendered/alternate returns, must
/// consume the opening through finish_open. Handler errors remain errors.
pub(crate) fn completed_result(
    pending: Option<&Opening>,
    result: Result<i64, Error>,
) -> Result<i64, Error> {
    match result {
        Ok(_) if pending.is_some() => Err(refuse("open-completion-missing")),
        other => other,
    }
}

fn probe_error(errno: Errno) -> Error {
    match errno {
        Errno::EINTR | Errno::ERESTARTSYS => refuse("probe-interrupted"),
        other => refuse(&format!("open-lookup-unproven: {other}")),
    }
}

/// O_PATH has no ordinary open hook. Resolve ordinary symlinks, but never
/// procfs magic links; unknown kernels/lookup errors refuse rather than falling
/// back. These are probe errors, not answers from the requested Linux open.
async fn probe_fd<G, T>(guest: &mut G, call: Openat) -> Result<i32, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let page = guest
        .inject(
            Mmap::new()
                .with_len(4096)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1),
        )
        .await
        .map_err(|_| refuse("probe-scratch"))? as usize;
    let result: Result<i32, Error> = async {
        let how =
            AddrMut::<[u64; 3]>::from_raw(page).ok_or_else(|| refuse("probe-scratch-address"))?;
        guest.memory().write_value(
            how,
            &[
                (OFlag::O_PATH | OFlag::O_CLOEXEC | (call.flags() & OFlag::O_NOFOLLOW)).bits()
                    as u64,
                0,
                0x02, // RESOLVE_NO_MAGICLINKS; ordinary symlinks remain permitted.
            ],
        )?;
        let fd = guest
            .inject(
                Openat2::new()
                    .with_dirfd(call.dirfd())
                    .with_path(call.path())
                    .with_how(Addr::from_raw(page))
                    .with_size(24),
            )
            .await
            .map_err(probe_error)?;
        i32::try_from(fd).map_err(|_| refuse("probe-fd"))
    }
    .await;
    let cleanup = guest
        .inject(Munmap::new().with_addr(Addr::from_raw(page)).with_len(4096))
        .await;
    match (result, cleanup) {
        (Ok(fd), Ok(_)) => Ok(fd),
        (Ok(fd), Err(_)) => {
            let _ = guest.inject(Close::new().with_fd(fd)).await;
            Err(refuse("probe-scratch-cleanup"))
        }
        (Err(error), _) => Err(error),
    }
}

/// Probe without executing a device/FIFO/virtual-file open hook. Closing before
/// the real open preserves fd allocation. No guest runs between probe and open;
/// external namespace changes remain excluded. Unknown backing refuses. Probe
/// errors are named refusals even when no output lease is retained.
pub(crate) async fn probe_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    call: Openat,
) -> Result<Box<Opening>, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !open_flags(call.flags().bits()) || guest.config().recordreplay_modes {
        return Err(refuse("open-shape"));
    }
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    let (retained_outputs, _, _) = crate::tool_global::owned_file_status(guest, None).await?;
    let fd = probe_fd(guest, call).await?;
    let result: Result<RawInode, Error> = async {
        let stat = DetStat::from(
            tool.inject_fstat(guest, fd)
                .await
                .map_err(|_| refuse("probe-fstat-unavailable"))?,
        );
        if call.flags().contains(OFlag::O_NOFOLLOW) && stat.mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(refuse("nofollow-symlink-unproven"));
        }
        let inode = regular(stat)?;
        let kind = filesystem(guest, fd).await?;
        if !ordinary_filesystem(kind) {
            return Err(refuse(&format!("filesystem-unsupported-{kind:#x}")));
        }
        if retained_outputs {
            crate::tool_global::owned_file_input(guest, owner, inode).await?;
        }
        Ok(inode)
    }
    .await;
    let cleanup = guest.inject(Close::new().with_fd(fd)).await;
    if let Err(errno) = cleanup {
        return Err(refuse(&format!(
            "probe-close: {errno}; original={result:?}"
        )));
    }
    let inode = result?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(refuse("owner-changed-during-open"));
    }
    Ok(Box::new(Opening {
        owner,
        inode,
        original_fd: None,
        installed: None,
        retained_outputs,
    }))
}

async fn actual<G, T>(tool: &Detcore<T>, guest: &mut G, fd: i32) -> Result<RawInode, Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let inode = regular(DetStat::from(
        tool.inject_fstat(guest, fd)
            .await
            .map_err(|_| refuse("fstat-unavailable"))?,
    ))?;
    let flags = guest
        .inject(Fcntl::new().with_fd(fd).with_cmd(F_GETFL))
        .await
        .map_err(|_| refuse("flags-unavailable"))?;
    if !readable_flags(i32::try_from(flags).map_err(|_| refuse("flags-out-of-range"))?) {
        return Err(refuse("actual-fd-not-read-only"));
    }
    Ok(inode)
}

/// Called only for success of the original normal kernel open, before any
/// success-path replacement or classification. Alternate opens cannot mint.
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
    if opening.original_fd.is_some()
        || actual(tool, guest, fd).await? != opening.inode
        || LeaseOwner::from_thread_state(guest.thread_state())? != opening.owner
    {
        return Err(refuse("original-open-object-changed"));
    }
    if opening.retained_outputs {
        crate::tool_global::owned_file_input(guest, opening.owner, opening.inode).await?;
    }
    opening.original_fd = Some(fd);
    Ok(())
}

/// Bind the first installed description before later open success helpers.
pub(crate) fn installed<T>(
    state: &ThreadState<T>,
    opening: &mut Opening,
    fd: i32,
) -> Result<(), Error> {
    let binding = Binding::read(state, fd)?;
    if opening.original_fd != Some(fd)
        || opening.installed.is_some()
        || binding.owner != opening.owner
        || binding.inode != opening.inode
    {
        return Err(refuse("not-original-installed-open"));
    }
    opening.installed = Some(binding);
    Ok(())
}

fn validate(
    proof: Option<&InputProof>,
    binding: Binding,
    actual_inode: RawInode,
) -> Result<(), Error> {
    let proof = proof.ok_or_else(|| refuse("no-authenticated-open"))?;
    if proof.binding != binding || binding.inode != actual_inode {
        return Err(refuse("descriptor-replaced"));
    }
    Ok(())
}

/// Mint after all normal-open helpers, rechecking the actual kernel object
/// and every retained identity. The proof never comes from a guest assertion.
pub(crate) async fn finish_open<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    opening: Opening,
    fd: i32,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let proof = InputProof {
        binding: opening
            .installed
            .ok_or_else(|| refuse("not-original-open"))?,
    };
    let before = Binding::read(guest.thread_state(), fd)?;
    let inode = actual(tool, guest, fd).await?;
    validate(Some(&proof), before, inode)?;
    if opening.retained_outputs {
        crate::tool_global::owned_file_input(guest, before.owner, inode).await?;
    }
    if Binding::read(guest.thread_state(), fd)? != before {
        return Err(refuse("descriptor-changed-during-proof"));
    }
    guest
        .thread_state_mut()
        .parallel_input_descriptors
        .insert(fd, proof);
    Ok(())
}

/// Reauthenticate before an ordered read/pread/private file mmap. The profile
/// must first hold its global effect turn; retained outputs need check_retained.
pub(crate) async fn check<G, T>(tool: &Detcore<T>, guest: &mut G, fd: i32) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let proof = guest
        .thread_state()
        .parallel_input_descriptors
        .get(&fd)
        .cloned();
    if proof.is_none() {
        return Err(refuse("no-authenticated-open"));
    }
    let before = Binding::read(guest.thread_state(), fd)?;
    validate(proof.as_ref(), before, actual(tool, guest, fd).await?)?;
    if Binding::read(guest.thread_state(), fd)? != before {
        return Err(refuse("descriptor-changed-during-proof"));
    }
    Ok(())
}

/// The same actual descriptor proof plus current global output disjointness.
/// A proof minted before another process created an output cannot bypass this.
pub(crate) async fn check_retained<G, T>(
    tool: &Detcore<T>,
    guest: &mut G,
    fd: i32,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    check(tool, guest, fd).await?;
    let before = Binding::read(guest.thread_state(), fd)?;
    crate::tool_global::owned_file_input(guest, before.owner, before.inode).await?;
    if Binding::read(guest.thread_state(), fd)? != before {
        return Err(refuse("descriptor-changed-during-proof"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel_files::TaskRegistrations;
    use crate::types::DetTid;
    use crate::types::FilesId;
    use crate::types::MmId;

    fn binding() -> Binding {
        let tid = DetTid::from_raw(3);
        let owner = LeaseOwner {
            thread: tid,
            process: tid,
            mm: MmId::initial(tid),
            files: FilesId::initial(tid),
            lifetime: TaskRegistrations::default().register(tid, tid).unwrap(),
        };
        Binding {
            owner,
            slot: FdSlot {
                files: owner.files,
                fd: 3,
            },
            open_file: OpenFileId::new(tid, 1),
            inode: RawInode::new(8, 27),
        }
    }

    #[test]
    fn every_success_requires_the_opening_to_be_consumed() {
        let b = binding();
        let pending = Opening {
            owner: b.owner,
            inode: b.inode,
            original_fd: None,
            installed: None,
            retained_outputs: true,
        };
        for fd in [0, 3, 100] {
            assert_eq!(
                completed_result(Some(&pending), Ok(fd))
                    .unwrap_err()
                    .to_string(),
                "logical-owned-input-open-completion-missing",
                "alternate success must not escape"
            );
            assert_eq!(completed_result(None, Ok(fd)).unwrap(), fd);
        }
        assert!(matches!(
            completed_result(Some(&pending), Err(Errno::EACCES.into())),
            Err(Error::Errno(Errno::EACCES))
        ));
        assert_eq!(
            completed_result(None, Err(anyhow::anyhow!("original-off-error").into()))
                .unwrap_err()
                .to_string(),
            "original-off-error"
        );
    }

    #[test]
    fn internal_probe_errno_is_also_a_named_refusal() {
        for errno in [Errno::EFAULT, Errno::ENOMEM, Errno::EACCES] {
            let error = open_error(errno.into(), std::path::Path::new("/input"), -100, 0);
            assert!(
                !matches!(error, Error::Errno(_)),
                "internal probe failure must not become a Linux answer"
            );
            assert!(
                error
                    .to_string()
                    .starts_with("logical-owned-input-probe-internal-")
            );
        }
    }

    #[test]
    fn probe_errno_is_never_a_guest_answer() {
        for errno in [
            Errno::ENOENT,
            Errno::ENOTDIR,
            Errno::EACCES,
            Errno::ELOOP,
            Errno::ENOSYS,
        ] {
            let error = probe_error(errno);
            assert!(
                !matches!(error, Error::Errno(_)),
                "probe errno is not the original open result"
            );
            assert!(
                error
                    .to_string()
                    .starts_with("logical-owned-input-open-lookup-unproven:")
            );
        }
        assert_eq!(
            probe_error(Errno::EINTR).to_string(),
            "logical-owned-input-probe-interrupted"
        );
    }

    #[test]
    fn ioctl_backing_requires_actual_nonterminal_or_path_shape() {
        assert_eq!(
            ioctl_backing(libc::S_IFIFO | 0o600, libc::O_WRONLY),
            IoctlBacking::NativeNonTerminal
        );
        assert_eq!(
            ioctl_backing(libc::S_IFREG | 0o600, libc::O_RDONLY),
            IoctlBacking::ProbeFilesystem
        );
        for mode in [
            libc::S_IFCHR,
            libc::S_IFBLK,
            libc::S_IFSOCK,
            libc::S_IFDIR,
            0,
        ] {
            assert_eq!(ioctl_backing(mode, libc::O_RDONLY), IoctlBacking::Refuse);
            assert_eq!(ioctl_backing(mode, libc::O_PATH), IoctlBacking::NativeBadFd);
        }
    }

    #[test]
    fn ioctl_regular_backing_requires_known_local_filesystem() {
        for kind in [
            0xef53,
            0x5846_5342,
            0x9123_683e,
            0x0102_1994,
            0x7371_7368,
            0xe0f5_e1e2,
        ] {
            assert!(ordinary_filesystem(kind));
        }
        // proc, sysfs, FUSE, NFS and unknown are not ordinary ioctl backings.
        for kind in [0x9fa0, 0x6265_6572, 0x6573_5546, 0x6969, 0, u64::MAX] {
            assert!(!ordinary_filesystem(kind));
        }
    }

    #[test]
    fn inherited_synthetic_regular_has_no_input_proof() {
        let b = binding();
        assert!(
            validate(None, b, b.inode)
                .unwrap_err()
                .to_string()
                .contains("no-authenticated-open")
        );
        assert!(validate(Some(&InputProof { binding: b }), b, b.inode).is_ok());
    }

    #[test]
    fn installed_description_requires_original_open_and_rejects_fd_reuse() {
        let b = binding();
        let mut state = ThreadState::new(b.owner.thread, &crate::Config::default(), ());
        state.detpid = Some(b.owner.process);
        state.parallel_owned_task = Some(b.owner.lifetime);
        // A model descriptor, deliberately not a real native-open witness.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        stat.st_mode = libc::S_IFREG;
        stat.st_dev = b.inode.dev;
        stat.st_ino = b.inode.ino;
        state
            .add_fd(
                3,
                OFlag::O_RDONLY,
                FdType::Regular,
                Some(DetStat::from(stat)),
            )
            .unwrap();
        let owner = LeaseOwner::from_thread_state(&state).unwrap();
        let mut opening = Opening {
            owner,
            inode: b.inode,
            original_fd: None,
            installed: None,
            retained_outputs: false,
        };
        assert!(
            installed(&state, &mut opening, 3)
                .unwrap_err()
                .to_string()
                .contains("not-original-installed-open")
        );
        opening.original_fd = Some(3);
        installed(&state, &mut opening, 3).unwrap();
        let proof = InputProof {
            binding: opening.installed.unwrap(),
        };
        assert!(validate(Some(&proof), Binding::read(&state, 3).unwrap(), b.inode).is_ok());
        assert!(
            installed(&state, &mut opening, 3).is_err(),
            "one install only"
        );
        state
            .with_detfd(3, |entry| {
                entry.set_procfs(
                    crate::procfs::ProcfsFile::from_path(std::path::Path::new("/proc/version"))
                        .unwrap(),
                );
            })
            .unwrap();
        assert_eq!(
            Binding::read(&state, 3).unwrap_err().to_string(),
            "logical-owned-input-ordinary-object-has-procfs-semantics",
            "path classification cannot override the ordinary-object proof"
        );
        state.remove_fd(3);
        state
            .add_fd(
                3,
                OFlag::O_RDONLY,
                FdType::Regular,
                Some(DetStat::from(stat)),
            )
            .unwrap();
        assert!(
            validate(Some(&proof), Binding::read(&state, 3).unwrap(), b.inode).is_err(),
            "same numeric fd and inode are not the original OFD"
        );
    }

    #[test]
    fn changed_slot_ofd_table_mm_task_and_physical_object_refuse() {
        let b = binding();
        let proof = InputProof { binding: b };
        let mut changed = [b; 7];
        changed[0].slot.fd += 1;
        changed[1].open_file = OpenFileId::new(b.owner.thread, 2);
        changed[2].slot.files = FilesId::initial(DetTid::from_raw(5));
        changed[3].owner.files = FilesId::initial(DetTid::from_raw(5));
        changed[4].owner.mm = MmId::initial(DetTid::from_raw(5));
        changed[5].owner.thread = DetTid::from_raw(5);
        let mut ids = TaskRegistrations::default();
        ids.register(b.owner.thread, b.owner.process).unwrap();
        changed[6].owner.lifetime = ids
            .register(DetTid::from_raw(5), DetTid::from_raw(5))
            .unwrap();
        for candidate in changed {
            assert!(
                validate(Some(&proof), candidate, b.inode).is_err(),
                "{candidate:?}"
            );
        }
        assert!(validate(Some(&proof), b, RawInode::new(9, b.inode.ino)).is_err());
        assert!(validate(Some(&proof), b, RawInode::new(b.inode.dev, 28)).is_err());
        assert!(validate(Some(&proof), b, b.inode).is_ok());
    }

    #[test]
    fn nonregular_and_virtual_filesystems_refuse() {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        for kind in [
            libc::S_IFIFO,
            libc::S_IFCHR,
            libc::S_IFBLK,
            libc::S_IFSOCK,
            libc::S_IFDIR,
            libc::S_IFLNK,
        ] {
            stat.st_mode = kind;
            assert!(regular(DetStat::from(stat)).is_err());
        }
        stat.st_mode = libc::S_IFREG;
        assert!(regular(DetStat::from(stat)).is_ok());
        for kind in [0x9fa0, 0x6265_6572, 0x6573_5546, 0x6969, 0, u64::MAX] {
            assert!(!ordinary_filesystem(kind), "{kind:#x}");
        }
        for kind in [
            0xef53,
            0x5846_5342,
            0x9123_683e,
            0x0102_1994,
            0x7371_7368,
            0xe0f5_e1e2,
        ] {
            assert!(ordinary_filesystem(kind));
        }
    }

    #[test]
    fn regular_input_noctty_preserves_the_read_only_flag_boundary() {
        // Independent raw guest ABI values: libc aliases O_LARGEFILE to zero.
        let mut raw_rows = std::collections::BTreeSet::new();
        for row in 0..8 {
            let optional = (if row & 1 != 0 { libc::O_CLOEXEC } else { 0 })
                | (if row & 2 != 0 { libc::O_NOFOLLOW } else { 0 })
                | (if row & 4 != 0 { 0o100000 } else { 0 });
            assert!(raw_rows.insert(optional), "RAW-FLAG-ROWS-MUST-BE-DISTINCT");
            assert!(open_flags(optional), "read-only raw flag shape {row}");
            assert!(
                open_flags(optional | libc::O_NOCTTY),
                "REGULAR-INPUT-NOCTTY-{row}"
            );
            for forbidden in [
                libc::O_WRONLY,
                libc::O_RDWR,
                libc::O_CREAT,
                libc::O_EXCL,
                libc::O_TRUNC,
                libc::O_APPEND,
                libc::O_DIRECTORY,
                libc::O_PATH,
                libc::O_NONBLOCK,
                libc::O_DIRECT,
                libc::O_ASYNC,
            ] {
                assert!(
                    !open_flags(optional | libc::O_NOCTTY | forbidden),
                    "REGULAR-INPUT-NOCTTY-RETAINED-REFUSAL-{row}-{forbidden:#x}"
                );
            }
        }
    }

    #[test]
    fn only_plain_read_only_open_and_actual_status_qualify() {
        assert!(open_flags(
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW
        ));
        assert!(readable_flags(libc::O_RDONLY | libc::O_LARGEFILE));
        for flag in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_PATH,
            libc::O_CREAT,
            libc::O_TRUNC,
            libc::O_APPEND,
            libc::O_NONBLOCK,
            libc::O_DIRECT,
            libc::O_ASYNC,
        ] {
            assert!(!open_flags(flag), "{flag:#x}");
        }
        for flag in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_PATH,
            libc::O_APPEND,
            libc::O_NONBLOCK,
            libc::O_DIRECT,
            libc::O_ASYNC,
        ] {
            assert!(!readable_flags(flag), "{flag:#x}");
        }
    }
}
