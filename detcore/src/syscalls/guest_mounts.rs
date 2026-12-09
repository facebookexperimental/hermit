/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The guest half of guest-controlled mounts (plan
//! `2026-11-19-hermit-guest-mounts`, steps M1 and M4b): the mount-family
//! handlers and the performer.
//!
//! Each call is one transition of the model (`crate::guest_mounts`), in four
//! steps: identify the operands, decide, perform, commit.
//!
//! - **Identify**: one injected `statx` per operand, in the calling thread,
//!   on the guest's own path pointer and with the call's own follow rule
//!   (`STATX_TYPE | STATX_MNT_ID_UNIQUE`), plus, for an operand that is not a
//!   mount root, the path the kernel names for it. A resolution error is
//!   Linux's and goes to the guest unchanged.
//! - **Decide**: the model admits or refuses the call. A Linux-rule refusal
//!   (`EINVAL`, `ENOTDIR`, ...) is the guest's ordinary result; a refusal by
//!   name (a request Linux would accept that the model does not cover) goes
//!   through the unsupported-operation policy (step M1).
//! - **Perform**: the guest's call, injected exactly as made.
//! - **Commit**: the caller's whole namespace read back through `listmount`
//!   and `statmount`, checked against the model's prediction. A disagreement
//!   stops the run by name; an unmodeled result never reaches the guest.
//!
//! The performer is generic over [`Guest`]: every host operation and read
//! back is a `Guest::inject`. On a backend whose kernel beneath does not
//! implement these calls the injection fails, and that failure is reported
//! by name, never passed to the guest as Linux's answer. Nothing here names
//! a backend.

use std::ffi::CString;

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::guest_mounts::DirIdentity;
use crate::guest_mounts::KernelMount;
use crate::guest_mounts::KernelTable;
use crate::guest_mounts::MountOp;
use crate::guest_mounts::MountReply;
use crate::guest_mounts::MountRpc;
use crate::guest_mounts::Outcome;
use crate::guest_mounts::WireFact;
use crate::guest_mounts::WireFileType;
use crate::procfs_inode;
use crate::record_or_replay::RecordOrReplay;
use crate::tool_local::Detcore;
use crate::types::DetTid;

/// `listmount(2)`: list from the root of the caller's namespace.
const LSMT_ROOT: u64 = u64::MAX;
/// `struct mnt_id_req`, first version (no namespace ID: the caller's).
const MNT_ID_REQ_SIZE_VER0: u32 = 24;
/// `struct mnt_id_req` with `mnt_ns_id`: the namespace to list or to state
/// a mount of, by its ID (Linux 6.11).
const MNT_ID_REQ_SIZE_VER1: u32 = 32;
/// `PIDFD_GET_MNT_NAMESPACE`, `_IO(PIDFS_IOCTL_MAGIC, 3)`: an nsfs
/// descriptor of the mount namespace of the task a pidfd names.
const PIDFD_GET_MNT_NAMESPACE: usize = 0xff03;
/// `NS_GET_MNTNS_ID`, `_IOR(NSIO, 0x5, __u64)`: the ID of the mount
/// namespace an nsfs descriptor names.
const NS_GET_MNTNS_ID: usize = 0x8008_b705;
/// `PIDFD_THREAD` (`O_EXCL`): a pidfd for any thread, not only a leader.
const PIDFD_THREAD: usize = 0o200;
/// `statmount(2)` request mask: superblock and mount basics, propagation
/// source, root, mount point, filesystem type, namespace ID, filesystem
/// options and source.
const STATMOUNT_MASK: u64 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x200;
const STATMOUNT_MNT_ROOT: u64 = 0x8;
const STATMOUNT_MNT_POINT: u64 = 0x10;
const STATMOUNT_FS_TYPE: u64 = 0x20;
const STATMOUNT_MNT_NS_ID: u64 = 0x40;
const STATMOUNT_MNT_OPTS: u64 = 0x80;
const STATMOUNT_SB_SOURCE: u64 = 0x200;
/// The fixed part of `struct statmount`; strings follow.
const STATMOUNT_HEADER: usize = 512;

/// The start of a read-back failure that a retry of the whole reading can
/// cure: a listed mount was detached before its statmount.
const VANISHED_DURING_READ: &str = "a listed mount vanished during the reading";

/// Test-only hook, like `HERMIT_TEST_ACCEPT_BRACKET_FAULT`: a directory
/// holding two FIFOs, `held` and `release`. Every call that makes a mount
/// namespace (`unshare(2)` or `clone(2)` with `CLONE_NEWNS`) then stops
/// after the model admitted it, before it is performed: Detcore writes a
/// line to `held` and reads `release` to its end; it creates nothing. A
/// test plays the host there, between the reading before the call and the
/// call, without a race. It is read from the environment of Detcore's own
/// process, as the other test hooks are; under the ptrace and KVM backends
/// that is Hermit's, which no guest can set (a guest's environment is built
/// for it: `--base-env=minimal` passes it none of Hermit's). Unset, nothing
/// happens ([`hold_before_performing`]).
const MOUNT_HOLD_ENV: &str = "HERMIT_TEST_MOUNT_HOLD";

/// [`MOUNT_HOLD_ENV`]'s stop, for a call that makes a mount namespace.
fn hold_before_performing(op: &MountOp) {
    if !matches!(
        op,
        MountOp::UnshareMountNs { .. } | MountOp::CloneMountNs { .. }
    ) {
        return;
    }
    let Some(dir) = std::env::var_os(MOUNT_HOLD_ENV) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    // Host paths, whatever namespace the calling thread follows the guest
    // into (`crate::host_fs`). Each blocks: opening `held` until the test
    // reads it, reading `release` until the test writes and closes it.
    let Ok(mut held) = crate::host_fs::open_file(dir.join("held"), libc::O_WRONLY, 0) else {
        return;
    };
    let _ = std::io::Write::write_all(&mut held, b"held\n");
    drop(held);
    let _ = crate::host_fs::read(dir.join("release"));
}

/// `statx(2)` mask and attribute bits.
const STATX_TYPE: u32 = 0x1;
const STATX_MNT_ID_UNIQUE: u32 = 0x4000;
const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;

/// The transient scratch area one transition uses: mount ID lists, the
/// `statmount` buffer, a `statx` buffer and short strings. Mapped in the
/// calling guest thread's address space for the transition and unmapped
/// before the guest resumes; its address never reaches the guest.
const SCRATCH_LEN: usize = 168 * 1024;
const IDS_OFFSET: usize = 0;
const IDS_CAPACITY: usize = 4096;
const STATMOUNT_OFFSET: usize = 32 * 1024;
const STATMOUNT_LEN: usize = 96 * 1024;
const REQ_OFFSET: usize = 128 * 1024;
const STATX_OFFSET: usize = REQ_OFFSET + 64;
const NAME_OFFSET: usize = REQ_OFFSET + 512;
const PATH_OFFSET: usize = 136 * 1024;
const PATH_LEN: usize = 4096;
const DATA_OFFSET: usize = 144 * 1024;
const DATA_LEN: usize = 16 * 1024;
/// `capget`'s header (8 bytes) then its two data words (24 bytes).
const CAP_OFFSET: usize = NAME_OFFSET + 2048;
/// `NS_GET_MNTNS_ID`'s answer (8 bytes).
const NS_ID_OFFSET: usize = CAP_OFFSET + 64;
/// The paths a transition stages in place of operands spelled as descriptor
/// links to placeholder directories (`Detcore::placeholder_operands`), one
/// `OPERAND_LEN` slot each.
const OPERAND_OFFSET: usize = 160 * 1024;
const OPERAND_LEN: usize = 4096;
/// How many operands a mount-family call has at most (`mount`'s source and
/// target, `pivot_root`'s two).
const OPERAND_SLOTS: usize = 2;

/// A transient private mapping in the calling thread.
struct Scratch {
    base: usize,
}

impl Scratch {
    fn at(&self, offset: usize) -> usize {
        self.base + offset
    }

    fn addr_mut(&self, offset: usize) -> AddrMut<'static, u8> {
        AddrMut::from_raw(self.at(offset)).expect("scratch is mapped at a nonzero address")
    }

    fn addr(&self, offset: usize) -> Addr<'static, u8> {
        Addr::from_raw(self.at(offset)).expect("scratch is mapped at a nonzero address")
    }
}

/// Why the performer could not do its part: a failure of Detcore's own
/// injected calls, never a guest result.
#[derive(Debug)]
enum PerformerFailure {
    /// The Linux provider beneath the backend answered `ENOSYS`: it does not
    /// implement this call (on KVM, LinuxEmu answers that for the mount
    /// family). Refused by name, never passed to the guest as Linux's
    /// answer and never called a divergence.
    Unimplemented(&'static str),
    /// The Linux provider answered the injected call with an errno it names
    /// as its own refusal (a typed refusal of that errno), not Linux's
    /// answer: on KVM, a lookup that reaches procfs, which LinuxEmu does not
    /// expose as a file system. The call, and the provider's diagnostic.
    /// Refused by name, as `Unimplemented` is.
    Declined(&'static str, &'static str),
    /// Any other failure of Detcore's own injected calls.
    Other(String),
}

/// An operand lookup's error `errno` from injected call `call`: Linux's
/// resolution error, which the guest receives, unless the Linux provider
/// names it as its own refusal with a typed refusal of that errno, taken
/// before another injection replaces it; that is refused by name
/// (`PerformerFailure::Declined`), never handed to the guest as Linux's
/// answer. Keyed on the refusal, not on a backend.
fn lookup_error<T, G, V>(
    guest: &mut G,
    call: &'static str,
    errno: Errno,
) -> Result<Result<V, Errno>, PerformerFailure>
where
    T: RecordOrReplay,
    G: Guest<Detcore<T>>,
{
    match guest
        .take_unsupported_refusal()
        .filter(|refusal| refusal.errno == errno)
    {
        Some(refusal) => Err(PerformerFailure::Declined(call, refusal.diagnostic)),
        None => Ok(Err(errno)),
    }
}

/// The operand an identification names that the Linux provider declined
/// because its path reached procfs (`UnsupportedOperation::Procfs`), built
/// from the object the provider names (`reverie::RefusedObject`). It is
/// built only for the root of a mount of the run's own procfs (`run_procfs`,
/// `procfs_inode::run_procfs_device`), which Detcore serves as `/proc`
/// whatever mount it is reached through (`descriptor_directory`). A bind of
/// it is then the run's procfs again, as on Linux, where the provider
/// exposes none of its own. Such an operand needs no path: `identify` names
/// every mount root "/", and the model finds it by its mount alone. Any other
/// declined lookup, below a mount's root or on another procfs, is refused by
/// name, as before.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-slice-A): a mount operand on the run's
// own procfs, identified from the provider's refusal.
fn served_procfs_root(
    refusal: &reverie::UnsupportedRefusal,
    run_procfs: Option<u64>,
    follow: bool,
) -> Option<WireFact> {
    if refusal.operation != reverie::UnsupportedOperation::Procfs {
        return None;
    }
    let object = refusal.object?;
    if !served_procfs_device(object.device, run_procfs) || !object.mount_root {
        return None;
    }
    let file_type = WireFileType::from_mode(object.mode);
    Some(WireFact {
        kernel_mount_id: object.mount_id?,
        path: b"/".to_vec(),
        file_type,
        is_mount_root: true,
        final_is_symlink: !follow && file_type == WireFileType::Symlink,
    })
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a mount operand on a
// recorded procfs instance, as on the run's own procfs.
/// Whether a procfs object on raw device `device` is one Detcore serves as a
/// mount operand: on the run's own procfs (`run_procfs`), or on a procfs
/// instance a task in a nested PID namespace mounted, which this tool process
/// recorded (`procfs_inode::noted_procfs_instance`) and whose directories it
/// serves as the run's /proc's (`syscalls::files::procfs_instance`): a bind of
/// one of its directories is that instance's directory again, and a remount
/// of such a bind is that mount's, as on Linux. The caller confirms an
/// instance with the registry ([`Detcore::served_instance_device`]).
fn served_procfs_device(device: u64, run_procfs: Option<u64>) -> bool {
    run_procfs == Some(device) || procfs_inode::noted_procfs_instance(device)
}

/// The operand at the absolute guest path `path`, followed where `follow`
/// says so, as Detcore's own lookup finds it in the guest's mount namespace
/// and root, which it shares (`rendered_procfs::GuestProcfs`): only where
/// that is `object`, the object the provider named, on its device, of its
/// type, and reached on its mount. The operand's path is the one the kernel
/// names for that object there, from the root (`/proc/thread-self/fd`). A
/// lookup that finds another object, which a change between the provider's
/// lookup and this one or a root this view does not share would give,
/// yields `None`.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-slice-A): a mount operand on the run's
// own procfs, found again in the tool's view.
fn procfs_object_in_tool_view(
    path: &std::path::Path,
    follow: bool,
    object: &reverie::RefusedObject,
) -> Option<WireFact> {
    use std::os::unix::ffi::OsStrExt;
    let name = CString::new(path.as_os_str().as_bytes()).ok()?;
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    // SAFETY: a NUL-terminated path; the result is checked and owned below.
    let fd = crate::util::raw_result(unsafe {
        crate::util::raw_syscall(
            libc::SYS_openat,
            [
                libc::AT_FDCWD as u64,
                name.as_ptr() as u64,
                (libc::O_PATH | libc::O_CLOEXEC | nofollow) as u64,
                0,
                0,
                0,
            ],
        )
    })
    .ok()? as i32;
    // SAFETY: a descriptor the open just made, owned from here on.
    let held = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let mut status = [0_u8; 256];
    // SAFETY: statx of the descriptor itself into a buffer of a statx's size.
    crate::util::raw_result(unsafe {
        crate::util::raw_syscall(
            libc::SYS_statx,
            [
                fd as u64,
                c"".as_ptr() as u64,
                libc::AT_EMPTY_PATH as u64,
                u64::from(STATX_TYPE | STATX_MNT_ID_UNIQUE),
                status.as_mut_ptr() as u64,
                0,
            ],
        )
    })
    .ok()?;
    let returned = le_u32(&status, 0);
    let mode = u32::from(u16::from_le_bytes([status[28], status[29]]));
    let device = libc::makedev(le_u32(&status, 136), le_u32(&status, 140));
    let mount_id = le_u64(&status, 144);
    let mount_root = le_u64(&status, 8) & STATX_ATTR_MOUNT_ROOT != 0;
    if returned & STATX_MNT_ID_UNIQUE == 0
        || object.mount_id != Some(mount_id)
        || object.device != device
        || object.mode & libc::S_IFMT != mode & libc::S_IFMT
        || object.mount_root != mount_root
    {
        return None;
    }
    let link = crate::host_fs::read_link(format!("/proc/thread-self/fd/{fd}")).ok()?;
    drop(held);
    let file_type = WireFileType::from_mode(mode);
    Some(WireFact {
        kernel_mount_id: mount_id,
        path: if mount_root {
            b"/".to_vec()
        } else {
            link.as_os_str().as_bytes().to_vec()
        },
        file_type,
        is_mount_root: mount_root,
        final_is_symlink: !follow && file_type == WireFileType::Symlink,
    })
}

/// The outcome of the first process's reading at its exit
/// ([`Detcore::reconcile_mounts_at_exit`]).
enum ExitReading {
    /// Read and reconciled.
    Taken,
    /// Read, and the reconcile found a divergence: the run stops by name.
    Diverged(String),
    /// Not read, or not to the end: why.
    NotTaken(String),
}

/// The failure of injected call `call`: unimplemented on `ENOSYS`, else
/// described by `what`.
fn failed(call: &'static str, what: &str, errno: Errno) -> PerformerFailure {
    if errno == Errno::ENOSYS {
        PerformerFailure::Unimplemented(call)
    } else {
        PerformerFailure::Other(format!("{what}: {errno}"))
    }
}

impl PerformerFailure {
    /// The failure in words.
    fn describe(&self) -> String {
        match self {
            Self::Unimplemented(call) => format!("the Linux provider does not implement {call}"),
            Self::Declined(call, diagnostic) => {
                format!("the Linux provider declined {call}: {diagnostic}")
            }
            Self::Other(detail) => detail.clone(),
        }
    }

    /// Before anything is performed: a refusal by name.
    fn before_perform(self) -> Transition {
        match self {
            Self::Unimplemented(call) => Transition::ProviderUnsupported(call),
            Self::Declined(call, diagnostic) => Transition::ProviderDeclined(call, diagnostic),
            Self::Other(detail) => Transition::Refused(detail),
        }
    }

    /// After the call was performed: the run stops by name.
    fn after_perform(self, what: &'static str) -> Transition {
        match self {
            Self::Unimplemented(call) => Transition::ProviderUnsupported(call),
            Self::Declined(call, diagnostic) => Transition::ProviderDeclined(call, diagnostic),
            Self::Other(detail) => Transition::Diverged(what, detail),
        }
    }
}

fn raw(sysno: Sysno, args: [usize; 6]) -> Syscall {
    Syscall::from_raw(
        sysno,
        SyscallArgs::new(args[0], args[1], args[2], args[3], args[4], args[5]),
    )
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

/// Whether `op` mounts a new procfs instance: `mount(2)` of type `proc`, not
/// a bind, move or remount of an existing one.
fn is_new_procfs(op: &MountOp) -> bool {
    matches!(op, MountOp::Mount { fstype: Some(fstype), flags, .. }
        if fstype.as_slice() == b"proc"
            && flags
                & (linux_ns_model::MS_BIND | linux_ns_model::MS_MOVE | linux_ns_model::MS_REMOUNT)
                == 0)
}

/// The raw device of the procfs instance a successful new `proc` mount made,
/// from the table read back after it: the procfs mount with the highest
/// unique mount ID, as the kernel hands those out in increasing order
/// (`mnt_alloc_id`'s cyclic unique ID, `listmount(2)`'s order). `None` when
/// the table shows no procfs mount.
fn new_procfs_device(table: &crate::guest_mounts::KernelTable) -> Option<u64> {
    table
        .mounts
        .iter()
        .filter(|mount| mount.fs_type.as_slice() == b"proc")
        .max_by_key(|mount| mount.unique_id)
        .map(|mount| libc::makedev(mount.dev_major, mount.dev_minor))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// The NUL-terminated string at `offset` in a `statmount` string area.
fn sm_string(strings: &[u8], offset: u32) -> Vec<u8> {
    let start = offset as usize;
    if start >= strings.len() {
        return Vec::new();
    }
    let end = strings[start..]
        .iter()
        .position(|b| *b == 0)
        .map_or(strings.len(), |n| start + n);
    strings[start..end].to_vec()
}

impl<T: RecordOrReplay> Detcore<T> {
    async fn map_scratch<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<Scratch, PerformerFailure> {
        let mapped = guest
            .inject_with_retry(raw(
                Sysno::mmap,
                [
                    0,
                    SCRATCH_LEN,
                    (libc::PROT_READ | libc::PROT_WRITE) as usize,
                    (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as usize,
                    usize::MAX,
                    0,
                ],
            ))
            .await
            .map_err(|errno| failed("mmap", "mapping the performer's scratch", errno))?;
        Ok(Scratch {
            base: mapped as usize,
        })
    }

    async fn unmap_scratch<G: Guest<Self>>(&self, guest: &mut G, scratch: Scratch) {
        if let Err(errno) = guest
            .inject_with_retry(raw(Sysno::munmap, [scratch.base, SCRATCH_LEN, 0, 0, 0, 0]))
            .await
        {
            tracing::warn!("[mounts] could not unmap the performer's scratch: {errno}");
        }
    }

    /// The caller's whole mount namespace, read back by unique mount ID
    /// (`listmount(2)` from the caller's root, or from the mount `list_from`
    /// names, which the reading then includes, as `MountReply::Prepared`
    /// asks for a caller whose root `chroot` moved; then `statmount(2)` per
    /// mount).
    async fn read_table<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        list_from: Option<u64>,
    ) -> Result<KernelTable, PerformerFailure> {
        // A mount the listing names can be detached before its statmount (a
        // host that removes a mount point detaches its mounts in every
        // namespace): the reading is then not one state of the table, so it
        // is taken again, a bounded number of times. What the model makes
        // of the consistent reading is unchanged.
        self.read_table_in(guest, scratch, list_from, None).await
    }

    /// [`Self::read_table`] of the namespace the kernel numbers `in_ns`, when
    /// given, rather than the caller's: listed from that namespace's root
    /// (`grab_requested_root`), so its mount points are from that root, the
    /// form every reading of a namespace takes.
    async fn read_table_in<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        list_from: Option<u64>,
        in_ns: Option<u64>,
    ) -> Result<KernelTable, PerformerFailure> {
        let mut attempts = 0;
        loop {
            match self.read_table_once(guest, scratch, list_from, in_ns).await {
                Err(PerformerFailure::Other(detail))
                    if detail.starts_with(VANISHED_DURING_READ) && attempts < 3 =>
                {
                    attempts += 1;
                }
                other => return other,
            }
        }
    }

    async fn read_table_once<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        list_from: Option<u64>,
        in_ns: Option<u64>,
    ) -> Result<KernelTable, PerformerFailure> {
        // A `struct mnt_id_req`: `mnt_id` and `param`, and the namespace when
        // it is not the caller's.
        let request = |mnt_id: u64, param: u64| -> Vec<u8> {
            let mut req = vec![0_u8; if in_ns.is_some() { 32 } else { 24 }];
            let size = if in_ns.is_some() {
                MNT_ID_REQ_SIZE_VER1
            } else {
                MNT_ID_REQ_SIZE_VER0
            };
            req[0..4].copy_from_slice(&size.to_le_bytes());
            req[8..16].copy_from_slice(&mnt_id.to_le_bytes());
            req[16..24].copy_from_slice(&param.to_le_bytes());
            if let Some(ns) = in_ns {
                req[24..32].copy_from_slice(&ns.to_le_bytes());
            }
            req
        };
        let mut ids: Vec<u64> = Vec::new();
        let mut last = 0_u64;
        loop {
            let req = request(list_from.unwrap_or(LSMT_ROOT), last);
            guest
                .memory()
                .write_exact(scratch.addr_mut(REQ_OFFSET), &req)
                .map_err(|e| PerformerFailure::Other(format!("staging listmount: {e}")))?;
            let n = guest
                .inject_with_retry(raw(
                    Sysno::listmount,
                    [
                        scratch.at(REQ_OFFSET),
                        scratch.at(IDS_OFFSET),
                        IDS_CAPACITY,
                        0,
                        0,
                        0,
                    ],
                ))
                .await
                .map_err(|e| failed("listmount", "listmount", e))? as usize;
            let mut bytes = vec![0_u8; n * 8];
            guest
                .memory()
                .read_exact(scratch.addr(IDS_OFFSET), &mut bytes)
                .map_err(|e| PerformerFailure::Other(format!("reading listmount's answer: {e}")))?;
            ids.extend(bytes.chunks_exact(8).map(|c| le_u64(c, 0)));
            if n < IDS_CAPACITY {
                break;
            }
            last = *ids.last().expect("a full page of ids");
        }
        // `listmount` from a mount lists the mounts below it, not itself; in
        // ID order, as a listing from the caller's root has it.
        if let Some(top) = list_from {
            ids.push(top);
            ids.sort_unstable();
        }
        let mut mounts = Vec::with_capacity(ids.len());
        let mut ns_id = 0;
        for id in ids {
            let req = request(id, STATMOUNT_MASK);
            guest
                .memory()
                .write_exact(scratch.addr_mut(REQ_OFFSET), &req)
                .map_err(|e| PerformerFailure::Other(format!("staging statmount: {e}")))?;
            guest
                .inject_with_retry(raw(
                    Sysno::statmount,
                    [
                        scratch.at(REQ_OFFSET),
                        scratch.at(STATMOUNT_OFFSET),
                        STATMOUNT_LEN,
                        0,
                        0,
                        0,
                    ],
                ))
                .await
                .map_err(|e| {
                    if e == Errno::ENOENT {
                        PerformerFailure::Other(format!(
                            "{VANISHED_DURING_READ}: statmount of a listed mount: {e}"
                        ))
                    } else {
                        failed("statmount", "statmount of a listed mount", e)
                    }
                })?;
            let mut head = [0_u8; 4];
            guest
                .memory()
                .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut head)
                .map_err(|e| PerformerFailure::Other(format!("reading statmount's answer: {e}")))?;
            let size = (u32::from_le_bytes(head) as usize).clamp(STATMOUNT_HEADER, STATMOUNT_LEN);
            let mut buf = vec![0_u8; size];
            guest
                .memory()
                .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut buf)
                .map_err(|e| PerformerFailure::Other(format!("reading statmount's answer: {e}")))?;
            let mask = le_u64(&buf, 8);
            let strings = &buf[STATMOUNT_HEADER..];
            let string = |bit: u64, at: usize| {
                if mask & bit != 0 {
                    sm_string(strings, le_u32(&buf, at))
                } else {
                    Vec::new()
                }
            };
            if mask & STATMOUNT_MNT_NS_ID != 0 {
                ns_id = le_u64(&buf, 112);
            }
            mounts.push(KernelMount {
                unique_id: le_u64(&buf, 40),
                parent_unique_id: le_u64(&buf, 48),
                classic_id: le_u32(&buf, 56),
                classic_parent_id: le_u32(&buf, 60),
                dev_major: le_u32(&buf, 16),
                dev_minor: le_u32(&buf, 20),
                magic: le_u64(&buf, 24),
                sb_flags: le_u32(&buf, 32),
                mnt_attr: le_u64(&buf, 64),
                propagation: le_u64(&buf, 72),
                peer_group: le_u64(&buf, 80),
                master: le_u64(&buf, 88),
                fs_type: string(STATMOUNT_FS_TYPE, 36),
                root: string(STATMOUNT_MNT_ROOT, 104),
                mount_point: string(STATMOUNT_MNT_POINT, 108),
                fs_options: string(STATMOUNT_MNT_OPTS, 4),
                source: string(STATMOUNT_SB_SOURCE, 124),
            });
        }
        if ns_id == 0 {
            return Err(PerformerFailure::Other(
                "statmount reported no mount namespace ID".to_owned(),
            ));
        }
        Ok(KernelTable { ns_id, mounts })
    }

    /// The kernel's ID of the caller's mount namespace: one `listmount` and
    /// one `statmount` of its first mount.
    async fn kernel_ns_id<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
    ) -> Result<u64, PerformerFailure> {
        // The mount the caller's root is on (`statx("/")`): a caller whose
        // root `chroot` moved may have no mount below it to list.
        guest
            .memory()
            .write_exact(scratch.addr_mut(NAME_OFFSET), b"/\0")
            .map_err(|e| PerformerFailure::Other(format!("staging a path: {e}")))?;
        guest
            .inject_with_retry(raw(
                Sysno::statx,
                [
                    libc::AT_FDCWD as usize,
                    scratch.at(NAME_OFFSET),
                    0,
                    STATX_MNT_ID_UNIQUE as usize,
                    scratch.at(STATX_OFFSET),
                    0,
                ],
            ))
            .await
            .map_err(|e| failed("statx", "statx of the caller's root", e))?;
        let mut stx = [0_u8; 256];
        guest
            .memory()
            .read_exact(scratch.addr(STATX_OFFSET), &mut stx)
            .map_err(|e| PerformerFailure::Other(format!("reading statx's answer: {e}")))?;
        if le_u32(&stx, 0) & STATX_MNT_ID_UNIQUE == 0 {
            return Err(PerformerFailure::Unimplemented(
                "statx with STATX_MNT_ID_UNIQUE",
            ));
        }
        let mut req = [0_u8; 24];
        req[0..4].copy_from_slice(&MNT_ID_REQ_SIZE_VER0.to_le_bytes());
        req[8..16].copy_from_slice(&le_u64(&stx, 144).to_le_bytes());
        req[16..24].copy_from_slice(&STATMOUNT_MNT_NS_ID.to_le_bytes());
        guest
            .memory()
            .write_exact(scratch.addr_mut(REQ_OFFSET), &req)
            .map_err(|e| PerformerFailure::Other(format!("staging statmount: {e}")))?;
        guest
            .inject_with_retry(raw(
                Sysno::statmount,
                [
                    scratch.at(REQ_OFFSET),
                    scratch.at(STATMOUNT_OFFSET),
                    STATMOUNT_HEADER,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|e| failed("statmount", "statmount", e))?;
        let mut buf = [0_u8; 120];
        guest
            .memory()
            .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut buf)
            .map_err(|e| PerformerFailure::Other(format!("reading statmount's answer: {e}")))?;
        Ok(le_u64(&buf, 112))
    }

    /// Whether the caller's effective capability set holds CAP_SYS_ADMIN,
    /// as an injected `capget` (version 3, the calling thread) reports it.
    async fn caller_holds_cap_sys_admin<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
    ) -> Result<bool, PerformerFailure> {
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        const CAP_SYS_ADMIN: u32 = 21;
        let mut header = [0_u8; 8];
        header[0..4].copy_from_slice(&LINUX_CAPABILITY_VERSION_3.to_le_bytes());
        guest
            .memory()
            .write_exact(scratch.addr_mut(CAP_OFFSET), &header)
            .map_err(|e| PerformerFailure::Other(format!("staging capget: {e}")))?;
        guest
            .inject_with_retry(raw(
                Sysno::capget,
                [
                    scratch.at(CAP_OFFSET),
                    scratch.at(CAP_OFFSET + 8),
                    0,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|e| failed("capget", "capget of the caller", e))?;
        let mut data = [0_u8; 24];
        guest
            .memory()
            .read_exact(scratch.addr(CAP_OFFSET + 8), &mut data)
            .map_err(|e| PerformerFailure::Other(format!("reading capget's answer: {e}")))?;
        // The first word's `effective` holds capabilities 0 to 31.
        Ok(le_u32(&data, 0) & (1 << CAP_SYS_ADMIN) != 0)
    }

    /// Whether the procfs object a declined identification names
    /// (`refusal`) is on a device Detcore may serve as a mount operand
    /// ([`served_procfs_device`]): the run's own procfs, or a procfs instance
    /// the registry holds (`tool_global::procfs_instance_view`), not one
    /// whose device was reused since this process noted it. `true` for every
    /// other refusal, which the operand checks below decide.
    async fn served_instance_device<G: Guest<Self>>(
        &self,
        guest: &mut G,
        refusal: &reverie::UnsupportedRefusal,
    ) -> bool {
        match refusal.object {
            Some(object)
                if procfs_inode::run_procfs_device() != Some(object.device)
                    && procfs_inode::noted_procfs_instance(object.device) =>
            {
                crate::tool_global::procfs_instance_view(guest, object.device)
                    .await
                    .is_some()
            }
            _ => true,
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a mount operand
    // spelled as a descriptor link to a placeholder directory is that
    // directory.
    /// `call` and its operands `paths` with every operand spelled as one of
    /// the caller's descriptor links to a directory Detcore serves on a
    /// placeholder (crun's `mount("/proc/self/fd/12", "/proc/self/fd/12",
    /// NULL, MS_BIND|MS_REC)` of a read-only path below its container's
    /// procfs) spelled instead as that directory's guest path, staged in
    /// `scratch`: the placeholder's object is no part of the directory, so
    /// the model identifies, and the provider performs the call on, the
    /// directory itself, where a mount of it shows the directory now
    /// (`Detcore::placeholder_path_now`: after a `pivot_root`, as the new root
    /// reaches it). Linux's jump through the link reaches the directory the
    /// descriptor holds; the path reaches it unless a mount was stacked on
    /// its path since the open (a named residual). Only where the
    /// placeholder's object is not the directory (KVM,
    /// `Detcore::decides_instance_names`). Every other operand is as the
    /// guest spelled it. `Err` names a staging failure.
    fn placeholder_operands<G: Guest<Self>>(
        &self,
        guest: &G,
        scratch: &Scratch,
        call: Syscall,
        paths: &[(usize, bool)],
    ) -> Result<(Syscall, Vec<(usize, bool)>), String> {
        use reverie::syscalls::ReadAddr;
        // Where a placeholder's object is the kernel's own procfs directory
        // (ptrace), the kernel's jump through the link reaches it already.
        if !Self::decides_instance_names(guest) {
            return Ok((call, paths.to_vec()));
        }
        let own = self.procfs_caller_ids(guest).unwrap_or((
            self.own_detpid(guest).as_raw(),
            guest.thread_state().dettid.as_raw(),
        ));
        let (sysno, mut args) = call.into_parts();
        let mut staged = Vec::with_capacity(paths.len());
        let mut slot = 0;
        for &(path, follow) in paths {
            let spelled: Option<std::path::PathBuf> =
                reverie::syscalls::PathPtr::from_ptr(path as *const libc::c_char)
                    .and_then(|pointer| pointer.read(&guest.memory()).ok());
            let directory = spelled
                .as_deref()
                .and_then(|spelled| {
                    crate::syscalls::namespace::own_descriptor_link(spelled, Some(own))
                })
                .and_then(|link| Self::placeholder_of(guest, link.fd))
                .map(|state| Self::placeholder_path_now(guest, &state.directory));
            let Some(directory) = directory else {
                staged.push((path, follow));
                continue;
            };
            if slot >= OPERAND_SLOTS {
                return Err("more placeholder operands than the performer stages".to_owned());
            }
            let mut bytes = std::os::unix::ffi::OsStringExt::into_vec(directory.into_os_string());
            bytes.push(0);
            if bytes.len() > OPERAND_LEN {
                return Err(
                    "a placeholder directory's path exceeds the performer's slot".to_owned(),
                );
            }
            let offset = OPERAND_OFFSET + slot * OPERAND_LEN;
            guest
                .memory()
                .write_exact(scratch.addr_mut(offset), &bytes)
                .map_err(|errno| format!("staging a placeholder operand's path: {errno}"))?;
            slot += 1;
            let respelled = scratch.at(offset);
            for arg in [
                &mut args.arg0,
                &mut args.arg1,
                &mut args.arg2,
                &mut args.arg3,
                &mut args.arg4,
                &mut args.arg5,
            ] {
                if *arg == path {
                    *arg = respelled;
                }
            }
            staged.push((respelled, follow));
        }
        Ok((Syscall::from_raw(sysno, args), staged))
    }

    /// Identify one path operand (step D of the brief): `Ok(Err(errno))` is
    /// Linux's resolution error, which the guest receives.
    async fn identify<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        path: usize,
        follow: bool,
    ) -> Result<Result<WireFact, Errno>, PerformerFailure> {
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        let mask = STATX_TYPE | STATX_MNT_ID_UNIQUE;
        match guest
            .inject_with_retry(raw(
                Sysno::statx,
                [
                    libc::AT_FDCWD as usize,
                    path,
                    flags as usize,
                    mask as usize,
                    scratch.at(STATX_OFFSET),
                    0,
                ],
            ))
            .await
        {
            Ok(_) => {}
            Err(Errno::ENOSYS) => return Err(PerformerFailure::Unimplemented("statx")),
            Err(errno) => {
                let refusal = guest
                    .take_unsupported_refusal()
                    .filter(|refusal| refusal.errno == errno);
                return match refusal {
                    Some(refusal) => {
                        let served = if self.served_instance_device(guest, &refusal).await {
                            served_procfs_root(&refusal, procfs_inode::run_procfs_device(), follow)
                                .or_else(|| {
                                    self.served_procfs_operand(guest, path, follow, &refusal)
                                })
                        } else {
                            None
                        };
                        match served {
                            Some(fact) => {
                                procfs_inode::note_procfs_bind_operand();
                                Ok(Ok(fact))
                            }
                            None => Err(PerformerFailure::Declined("statx", refusal.diagnostic)),
                        }
                    }
                    None => Ok(Err(errno)),
                };
            }
        }
        let mut stx = [0_u8; 256];
        guest
            .memory()
            .read_exact(scratch.addr(STATX_OFFSET), &mut stx)
            .map_err(|e| PerformerFailure::Other(format!("reading statx's answer: {e}")))?;
        let returned = le_u32(&stx, 0);
        if returned & STATX_MNT_ID_UNIQUE == 0 {
            return Err(PerformerFailure::Unimplemented(
                "statx with STATX_MNT_ID_UNIQUE",
            ));
        }
        let attributes = le_u64(&stx, 8);
        let mode = u32::from(u16::from_le_bytes([stx[28], stx[29]]));
        let kernel_mount_id = le_u64(&stx, 144);
        let file_type = WireFileType::from_mode(mode);
        let is_mount_root = attributes & STATX_ATTR_MOUNT_ROOT != 0;
        let path_bytes = if is_mount_root {
            b"/".to_vec()
        } else {
            match self
                .kernel_path(guest, scratch, path, follow, file_type)
                .await?
            {
                Ok(bytes) => bytes,
                Err(errno) => return Ok(Err(errno)),
            }
        };
        Ok(Ok(WireFact {
            kernel_mount_id,
            path: path_bytes,
            file_type,
            is_mount_root,
            final_is_symlink: !follow && file_type == WireFileType::Symlink,
        }))
    }

    /// The operand a declined identification names below the root of a
    /// mount of the run's own procfs ([`served_procfs_root`] takes a mount's
    /// root): the provider names the object (`reverie::RefusedObject`), and
    /// Detcore finds it again in its own view of the guest's mount namespace
    /// and root, which it shares (`rendered_procfs::GuestProcfs`), at the
    /// guest's path made absolute (`Detcore::observed_path`). The object found
    /// must be the named one, on its device and reached on its mount
    /// ([`procfs_object_in_tool_view`]), and the path the kernel names for
    /// it there is the operand's. `None`, so a refusal by name, for any
    /// other refusal, an object on another procfs, a path Detcore cannot make
    /// absolute, and a caller that changed its root with `chroot`.
    fn served_procfs_operand<G: Guest<Self>>(
        &self,
        guest: &G,
        path: usize,
        follow: bool,
        refusal: &reverie::UnsupportedRefusal,
    ) -> Option<WireFact> {
        // The guest's path is looked up in the tool's view, which is the
        // guest's only while its root is the tool's.
        if refusal.operation != reverie::UnsupportedOperation::Procfs
            || !self.renders_procfs(guest)
            || guest
                .thread_state()
                .changed_root
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        use reverie::syscalls::ReadAddr;
        let object = refusal.object?;
        if !served_procfs_device(object.device, procfs_inode::run_procfs_device()) {
            return None;
        }
        let spelled: std::path::PathBuf =
            reverie::syscalls::PathPtr::from_ptr(path as *const libc::c_char)?
                .read(&guest.memory())
                .ok()?;
        let absolute = Self::observed_path(guest, libc::AT_FDCWD, &spelled)
            .ok()
            .filter(|absolute| absolute.is_absolute())?;
        procfs_object_in_tool_view(&absolute, follow, &object)
    }

    /// The absolute path, from the caller's root, the kernel names for the
    /// object `path` resolves to: through an `O_PATH` descriptor, by
    /// `getcwd` after `fchdir` for a directory (no procfs needed; the
    /// working directory is put back), else by reading its
    /// `/proc/self/fd` link.
    async fn kernel_path<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        path: usize,
        follow: bool,
        file_type: WireFileType,
    ) -> Result<Result<Vec<u8>, Errno>, PerformerFailure> {
        let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
        let fd = match guest
            .inject_with_retry(raw(
                Sysno::openat,
                [
                    libc::AT_FDCWD as usize,
                    path,
                    (libc::O_PATH | libc::O_CLOEXEC | nofollow) as usize,
                    0,
                    0,
                    0,
                ],
            ))
            .await
        {
            Ok(fd) => fd as usize,
            Err(Errno::ENOSYS) => return Err(PerformerFailure::Unimplemented("openat")),
            Err(errno) => return lookup_error(guest, "openat", errno),
        };
        let result = if file_type == WireFileType::Directory {
            self.directory_path(guest, scratch, fd).await
        } else {
            self.descriptor_link(guest, scratch, fd).await
        };
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [fd, 0, 0, 0, 0, 0]))
            .await;
        result.map(Ok)
    }

    async fn directory_path<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        fd: usize,
    ) -> Result<Vec<u8>, PerformerFailure> {
        guest
            .memory()
            .write_exact(scratch.addr_mut(NAME_OFFSET), b".\0")
            .map_err(|e| PerformerFailure::Other(format!("staging a path: {e}")))?;
        let saved = guest
            .inject_with_retry(raw(
                Sysno::openat,
                [
                    libc::AT_FDCWD as usize,
                    scratch.at(NAME_OFFSET),
                    (libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY) as usize,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|e| failed("openat", "saving the working directory", e))?
            as usize;
        let walked = async {
            guest
                .inject_with_retry(raw(Sysno::fchdir, [fd, 0, 0, 0, 0, 0]))
                .await
                .map_err(|e| failed("fchdir", "fchdir to an operand", e))?;
            let n = guest
                .inject_with_retry(raw(
                    Sysno::getcwd,
                    [scratch.at(PATH_OFFSET), PATH_LEN, 0, 0, 0, 0],
                ))
                .await
                .map_err(|e| failed("getcwd", "getcwd of an operand", e))?
                as usize;
            let mut bytes = vec![0_u8; n.saturating_sub(1)];
            guest
                .memory()
                .read_exact(scratch.addr(PATH_OFFSET), &mut bytes)
                .map_err(|e| PerformerFailure::Other(format!("reading getcwd's answer: {e}")))?;
            Ok::<Vec<u8>, PerformerFailure>(bytes)
        }
        .await;
        let restored = guest
            .inject_with_retry(raw(Sysno::fchdir, [saved, 0, 0, 0, 0, 0]))
            .await;
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [saved, 0, 0, 0, 0, 0]))
            .await;
        if let Err(errno) = restored {
            return Err(PerformerFailure::Other(format!(
                "could not put the guest's working directory back: {errno}"
            )));
        }
        walked
    }

    /// The path the kernel names for the caller's descriptor `fd`. Where
    /// Detcore reads the caller's links from the backend's `link_path` fact
    /// (`Detcore::own_descriptor_link_from_fact`, KVM), it comes from that
    /// fact: an injected read of `/proc/self/fd/<fd>` would reach the
    /// backend's own `/proc` there, not the guest's. Elsewhere it comes
    /// from that injected read.
    async fn descriptor_link<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        fd: usize,
    ) -> Result<Vec<u8>, PerformerFailure> {
        if let Some(fact) = Self::own_descriptor_link_from_fact(guest, fd as i32) {
            return fact.ok_or_else(|| {
                PerformerFailure::Other(
                    "the backend names no path for an operand's descriptor".to_owned(),
                )
            });
        }
        let name = CString::new(format!("/proc/self/fd/{fd}")).expect("no NUL");
        guest
            .memory()
            .write_exact(scratch.addr_mut(NAME_OFFSET), name.as_bytes_with_nul())
            .map_err(|e| PerformerFailure::Other(format!("staging a path: {e}")))?;
        let n = guest
            .inject_with_retry(raw(
                Sysno::readlinkat,
                [
                    libc::AT_FDCWD as usize,
                    scratch.at(NAME_OFFSET),
                    scratch.at(PATH_OFFSET),
                    PATH_LEN,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|e| failed("readlinkat", "reading an operand's descriptor link", e))?
            as usize;
        let mut bytes = vec![0_u8; n];
        guest
            .memory()
            .read_exact(scratch.addr(PATH_OFFSET), &mut bytes)
            .map_err(|e| PerformerFailure::Other(format!("reading readlink's answer: {e}")))?;
        Ok(bytes)
    }

    /// Stop the run by name: the model and the kernel disagree, or Detcore's
    /// own performer failed (step G). Never a guest result.
    async fn mount_divergence<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        what: &str,
        detail: &str,
    ) -> Result<i64, Error> {
        let message = format!(
            "[dtid {}] {sysno}: guest-mount model divergence ({what}): {detail}",
            guest.thread_state().dettid
        );
        crate::syscalls::helpers::report_refusal_reason(true, &message);
        crate::tool_global::report_policy_refusal(guest, message).await;
        crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            .await
    }

    /// A refusal by name (step M1) of a call the model does not cover, or
    /// that Detcore cannot perform here: the reason is logged, then the call
    /// is refused through the one named-refusal path
    /// (`Detcore::refuse_namespace_operation`: the call, its decoded flags
    /// and operands; the run stops, or with `--allow-unsupported-syscalls`
    /// the guest gets `EPERM`).
    pub(crate) async fn refuse_mount_by_name<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        reason: &str,
    ) -> Result<i64, Error> {
        tracing::warn!(
            "[dtid {}] {}: refused by name: {reason}",
            guest.thread_state().dettid,
            call.number()
        );
        self.refuse_namespace_operation(guest, call).await
    }

    /// A mount-family call the Linux provider beneath this backend cannot
    /// carry out (it answered `ENOSYS` to `injected`, one of the calls the
    /// performer injects): refused by name through the same policy as every
    /// named refusal (the run stops; with `--allow-unsupported-syscalls` the
    /// guest gets `EPERM`), never Linux's answer and never a divergence. The
    /// rule is about the provider's answer, not about a backend. `declined`
    /// is the reason a provider that carries the call for other tasks gave
    /// for declining it for this one, which the refusal names instead.
    async fn refuse_provider_unimplemented<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        injected: &'static str,
        declined: Option<&'static str>,
    ) -> Result<i64, Error> {
        let sysno = call.number();
        let (_, raw) = call.into_parts();
        let args = [
            raw.arg0 as u64,
            raw.arg1 as u64,
            raw.arg2 as u64,
            raw.arg3 as u64,
            raw.arg4 as u64,
            raw.arg5 as u64,
        ];
        let described = {
            let memory = guest.memory();
            let mut string = |address: u64| -> Option<Result<Vec<u8>, Errno>> {
                use reverie::syscalls::FromToRaw;
                use reverie::syscalls::ReadAddr;
                Option::<reverie::syscalls::CStrPtr>::from_raw(address as usize)
                    .map(|pointer| pointer.read(&memory).map(|s| s.into_bytes()))
            };
            crate::syscalls::namespace_refusal::describe_call(sysno, args, &mut string)
        };
        let why = match declined {
            Some(diagnostic) => format!("the Linux provider declines {injected}: {diagnostic}"),
            None => {
                format!("the Linux provider beneath this backend does not implement {injected}")
            }
        };
        crate::detlog!("[mounts] {} refused: {}", sysno, why);
        let reason = format!(
            "{described}: {why} (named refusal; with --allow-unsupported-syscalls the guest \
             receives EPERM)"
        );
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {}] {reason}", guest.thread_state().dettid),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
            .await
    }

    /// Model-driven handling of one mount-family call (step E): `mount`,
    /// `umount2`, `pivot_root` and the mount-namespace part of `unshare`.
    /// `op` carries the guest's arguments; `paths` are the guest's own path
    /// pointers to identify, each with its follow rule, in the model's
    /// operand order.
    pub(crate) async fn guest_mount_transition<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        op: MountOp,
        paths: &[(usize, bool)],
    ) -> Result<i64, Error> {
        self.guest_mount_transition_performing(guest, call, call, op, paths)
            .await
    }

    /// [`Self::guest_mount_transition`] of the guest's `call`, performing
    /// `performed` in its place: an `unshare`'s mask less the bits Detcore
    /// performs itself (`handle_unshare_mount_ns`). Refusals and
    /// divergences name the guest's call.
    async fn guest_mount_transition_performing<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        performed: Syscall,
        op: MountOp,
        paths: &[(usize, bool)],
    ) -> Result<i64, Error> {
        let scratch = match self.map_scratch(guest).await {
            Ok(scratch) => scratch,
            Err(failure) => {
                return self
                    .finish_transition(guest, call, failure.before_perform())
                    .await;
            }
        };
        let outcome = self
            .transition_with_scratch(guest, &scratch, performed, &op, paths)
            .await;
        self.unmap_scratch(guest, scratch).await;
        self.finish_transition(guest, call, outcome).await
    }

    /// After a clone with CLONE_NEWNS that the kernel made, before the child
    /// runs: the model makes the child's namespace as Linux made it
    /// (`copy_mnt_ns`, as for an unshare: propagation of the copies, locks
    /// only under a less privileged owner, the shown and hidden mounts
    /// carried over), checked against the child's table, which the parent
    /// reads now by the namespace's ID (`MountOp::CloneMountNs`). `child_tid`
    /// is the child as the caller's PID namespace numbers it, `child` as
    /// Detcore does. A clone the model cannot follow is said by name, and
    /// the child's mount-family calls are then refused by name
    /// (`GuestMountState::prepare`); a disagreement stops the run by name.
    pub(crate) async fn model_clone_mount_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        flags: u64,
        child_tid: i32,
        child: DetTid,
    ) -> Result<(), Error> {
        let op = MountOp::CloneMountNs {
            flags,
            child: child.as_raw(),
        };
        let outcome = match self.map_scratch(guest).await {
            Ok(scratch) => {
                let outcome = self
                    .clone_with_scratch(guest, &scratch, &op, child_tid)
                    .await;
                self.unmap_scratch(guest, scratch).await;
                outcome
            }
            Err(failure) => failure.before_perform(),
        };
        let not_followed = |why: String| {
            tracing::warn!(
                "[mounts] {}: the child's mount namespace is not modeled ({why}); its \
                 mount-family calls are refused by name",
                op.describe()
            );
            crate::detlog!("[mounts] {} not modeled: {}", op.describe(), why);
        };
        match outcome {
            Transition::Guest(_) => Ok(()),
            Transition::Refused(why) => {
                not_followed(why);
                Ok(())
            }
            Transition::ProviderUnsupported(call) => {
                not_followed(format!(
                    "the Linux provider beneath this backend does not implement {call}"
                ));
                Ok(())
            }
            Transition::ProviderDeclined(call, diagnostic) => {
                not_followed(format!(
                    "the Linux provider beneath this backend declined {call}: {diagnostic}"
                ));
                Ok(())
            }
            Transition::Diverged(what, detail) => self
                .mount_divergence(guest, sysno, what, &detail)
                .await
                .map(|_| ()),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-A-M1): the first process's mount
    // namespace is reconciled once more at its exit, and the model is told
    // whether it was.
    /// At the exit of the guest's first process, which ends the run: its
    /// mount namespace, where the model holds it, is read once more and
    /// reconciled as before a call ([`MountRpc::Reconcile`], with no
    /// operand). A host detach after the guest's last mount-family call is
    /// then applied, followed or stops the run by name as one before a call
    /// is (milestone seat A, finding A-M1), so the run's count of followed
    /// host mounts is complete. The model is told the outcome
    /// ([`MountRpc::ExitReconciled`]): taken, or not and why, where the
    /// reading could not be taken or finished (delta review, seat A M1), which
    /// the run's summary records (`RunSummary::exit_reconcile_not_taken`); a
    /// first process that ends without `exit_group` tells nothing, which the
    /// summary records too. A namespace only other processes are in is
    /// reconciled at their own calls. Nothing outside Hermit's container,
    /// where no guest mount is modeled.
    pub(crate) async fn reconcile_mounts_at_exit<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<(), Error> {
        if !guest.is_root_process() || !self.cfg.in_hermit_container {
            return Ok(());
        }
        let outcome = match self.map_scratch(guest).await {
            Ok(scratch) => {
                let outcome = self.reconcile_at_exit_with(guest, &scratch).await;
                self.unmap_scratch(guest, scratch).await;
                outcome
            }
            Err(failure) => ExitReading::NotTaken(format!(
                "mapping the reading's scratch page failed: {}",
                failure.describe()
            )),
        };
        let told = match &outcome {
            ExitReading::Taken | ExitReading::Diverged(_) => Ok(()),
            ExitReading::NotTaken(reason) => Err(reason.clone()),
        };
        crate::tool_global::guest_mounts(guest, MountRpc::ExitReconciled { outcome: told }).await;
        match outcome {
            ExitReading::Diverged(detail) => self
                .mount_divergence(guest, Sysno::exit_group, "reconcile at exit", &detail)
                .await
                .map(|_| ()),
            ExitReading::Taken | ExitReading::NotTaken(_) => Ok(()),
        }
    }

    /// [`Self::reconcile_mounts_at_exit`] with a scratch page.
    async fn reconcile_at_exit_with<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
    ) -> ExitReading {
        let kernel_ns = match self.kernel_ns_id(guest, scratch).await {
            Ok(id) => id,
            Err(failure) => {
                return ExitReading::NotTaken(format!(
                    "reading the first process's mount namespace ID failed: {}",
                    failure.describe()
                ));
            }
        };
        let cap_sys_admin = match self.caller_holds_cap_sys_admin(guest, scratch).await {
            Ok(held) => held,
            Err(failure) => {
                return ExitReading::NotTaken(format!(
                    "reading the first process's capability failed: {}",
                    failure.describe()
                ));
            }
        };
        let list_from = match crate::tool_global::guest_mounts(
            guest,
            MountRpc::Prepare {
                kernel_ns,
                cap_sys_admin,
            },
        )
        .await
        {
            MountReply::Prepared {
                needs_seed: false,
                list_from,
            } => list_from,
            // A namespace the model does not hold has nothing to reconcile:
            // where it holds none at all, no mount-family call was made, and
            // the summary records nothing (`exit_reconcile_not_taken`).
            MountReply::Prepared {
                needs_seed: true, ..
            } => {
                return ExitReading::NotTaken(
                    "the first process's mount namespace is not one the model holds".to_owned(),
                );
            }
            other => {
                return ExitReading::NotTaken(format!(
                    "the model did not prepare the first process's namespace: {other:?}"
                ));
            }
        };
        let table = match self.read_table(guest, scratch, list_from).await {
            Ok(table) => table,
            Err(failure) => {
                return ExitReading::NotTaken(format!(
                    "reading the first process's mount table failed: {}",
                    failure.describe()
                ));
            }
        };
        match crate::tool_global::guest_mounts(
            guest,
            MountRpc::Reconcile {
                table,
                operands: Vec::new(),
            },
        )
        .await
        {
            MountReply::Diverged { detail } => ExitReading::Diverged(detail),
            _ => ExitReading::Taken,
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-locked-covers): the kernel decides
    // whether a new proc, sysfs or mqueue instance is permitted.
    /// Whether the kernel's EPERM decides `op`, a new `proc`, `sysfs` or
    /// `mqueue` instance. Linux refuses one with EPERM where the caller's user
    /// namespace lacks CAP_SYS_ADMIN over the owner of the PID, network or
    /// IPC namespace it would show (`mount_capable` after
    /// `proc_init_fs_context`, `sysfs_init_fs_context`,
    /// `mqueue_init_fs_context`), and, for `proc` and `sysfs`, where no
    /// instance at least as revealing is fully visible in the mount
    /// namespace (`mount_too_revealing`, `mnt_already_visible`). The model
    /// holds neither rule: it knows no PID, network or IPC namespace, and the
    /// caller's identity in them is not a fact Detcore can read on every
    /// backend. So the kernel's answer stands, on every backend, and a
    /// refused mount changes nothing the model holds.
    fn kernel_decides_new_instance(&self, op: &MountOp) -> bool {
        let MountOp::Mount {
            fstype: Some(fstype),
            flags,
            ..
        } = op
        else {
            return false;
        };
        let changes = linux_ns_model::MS_BIND
            | linux_ns_model::MS_REMOUNT
            | linux_ns_model::MS_MOVE
            | linux_ns_model::MS_SHARED
            | linux_ns_model::MS_PRIVATE
            | linux_ns_model::MS_SLAVE
            | linux_ns_model::MS_UNBINDABLE;
        flags & changes == 0 && matches!(fstype.as_slice(), b"proc" | b"sysfs" | b"mqueue")
    }

    async fn clone_with_scratch<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        op: &MountOp,
        child_tid: i32,
    ) -> Transition {
        // The parent's namespace, seeded or checked as before any call; a
        // clone leaves it as it was.
        if let Err(outcome) = self.prepare_transition(guest, scratch, op, &[]).await {
            return outcome;
        }
        let child_ns = match self.mount_ns_id_of(guest, scratch, child_tid).await {
            Ok(id) => id,
            Err(failure) => return failure.before_perform(),
        };
        let table = match self
            .read_table_in(guest, scratch, None, Some(child_ns))
            .await
        {
            Ok(table) => table,
            Err(failure) => return failure.before_perform(),
        };
        let now = self.mount_clock(guest);
        let reply = crate::tool_global::guest_mounts(
            guest,
            MountRpc::Commit {
                op: op.clone(),
                facts: Vec::new(),
                outcome: Outcome {
                    result: Ok(i64::from(child_tid)),
                    table,
                },
                now,
            },
        )
        .await;
        match reply {
            MountReply::Committed { summary, .. } => {
                crate::detlog!("[mounts] committed {}", summary);
                Transition::Guest(Ok(0))
            }
            MountReply::Refuse { reason, .. } => Transition::Refused(reason),
            MountReply::Diverged { detail } => Transition::Diverged("commit", detail),
            other => Transition::Diverged("commit", format!("{other:?}")),
        }
    }

    /// The kernel's ID of the mount namespace of the task the caller's PID
    /// namespace numbers `pid`: through a pidfd (`PIDFD_GET_MNT_NAMESPACE`,
    /// then `NS_GET_MNTNS_ID` on the namespace descriptor), with no procfs.
    async fn mount_ns_id_of<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        pid: i32,
    ) -> Result<u64, PerformerFailure> {
        let pidfd = guest
            .inject_with_retry(raw(
                Sysno::pidfd_open,
                [pid as usize, PIDFD_THREAD, 0, 0, 0, 0],
            ))
            .await
            .map_err(|e| failed("pidfd_open", "pidfd_open of the child", e))?
            as usize;
        let nsfd = guest
            .inject_with_retry(raw(
                Sysno::ioctl,
                [pidfd, PIDFD_GET_MNT_NAMESPACE, 0, 0, 0, 0],
            ))
            .await;
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [pidfd, 0, 0, 0, 0, 0]))
            .await;
        let nsfd = nsfd.map_err(|e| failed("ioctl", "PIDFD_GET_MNT_NAMESPACE", e))? as usize;
        let asked = guest
            .inject_with_retry(raw(
                Sysno::ioctl,
                [nsfd, NS_GET_MNTNS_ID, scratch.at(NS_ID_OFFSET), 0, 0, 0],
            ))
            .await;
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [nsfd, 0, 0, 0, 0, 0]))
            .await;
        asked.map_err(|e| failed("ioctl", "NS_GET_MNTNS_ID", e))?;
        let mut id = [0_u8; 8];
        guest
            .memory()
            .read_exact(scratch.addr(NS_ID_OFFSET), &mut id)
            .map_err(|e| {
                PerformerFailure::Other(format!("reading NS_GET_MNTNS_ID's answer: {e}"))
            })?;
        Ok(u64::from_le_bytes(id))
    }

    /// Before an unshare or clone that makes a cgroup namespace: tell
    /// Detcore's record of namespaces where the new namespace is rooted, the
    /// cgroup the caller is in now (`copy_cgroup_ns`), as its
    /// `/proc/self/cgroup` names it from its own namespace's root. Linux names
    /// a cgroup mount's root from the reader's cgroup namespace root
    /// (`cgroup_show_path`), so the guest-mount model reads and renders cgroup
    /// mounts from it. Where the cgroup cannot be read, nothing is sent: the
    /// new namespace's root stays unknown, and a cgroup mount read or shown
    /// from it is a stop or a refusal by name.
    pub(crate) async fn prepare_cgroup_root<G: Guest<Self>>(&self, guest: &mut G) {
        let Ok(scratch) = self.map_scratch(guest).await else {
            return;
        };
        let path = self.current_cgroup_path(guest, &scratch).await;
        self.unmap_scratch(guest, scratch).await;
        match path {
            Some(path) => {
                crate::tool_global::guest_mounts(guest, MountRpc::PrepareCgroupRoot { path }).await;
            }
            None => tracing::warn!(
                "[mounts] the caller's cgroup could not be read before it made a cgroup \
                 namespace: that namespace's root is not known"
            ),
        }
    }

    /// The kernel's ID of the mount namespace the caller's descriptor `fd`
    /// names (`ioctl(fd, NS_GET_MNTNS_ID)`, the ID `statmount` reports as
    /// `mnt_ns_id`), read through an injected call; `None` where it cannot
    /// be read.
    pub(crate) async fn mount_ns_id_of_fd<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: i32,
    ) -> Option<u64> {
        let scratch = self.map_scratch(guest).await.ok()?;
        let id = match guest
            .inject_with_retry(raw(
                Sysno::ioctl,
                [
                    fd as usize,
                    NS_GET_MNTNS_ID,
                    scratch.at(NS_ID_OFFSET),
                    0,
                    0,
                    0,
                ],
            ))
            .await
        {
            Ok(_) => {
                let mut bytes = [0_u8; 8];
                guest
                    .memory()
                    .read_exact(scratch.addr(NS_ID_OFFSET), &mut bytes)
                    .ok()
                    .map(|()| u64::from_le_bytes(bytes))
            }
            Err(_) => None,
        };
        self.unmap_scratch(guest, scratch).await;
        id
    }

    /// The caller's cgroup in the unified (v2) hierarchy, as its
    /// `/proc/self/cgroup` names it (the `0::` line), read through injected
    /// calls; `None` where it cannot be read.
    async fn current_cgroup_path<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
    ) -> Option<Vec<u8>> {
        guest
            .memory()
            .write_exact(scratch.addr_mut(NAME_OFFSET), b"/proc/self/cgroup\0")
            .ok()?;
        let fd = guest
            .inject_with_retry(raw(
                Sysno::openat,
                [
                    libc::AT_FDCWD as usize,
                    scratch.at(NAME_OFFSET),
                    (libc::O_RDONLY | libc::O_CLOEXEC) as usize,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .ok()? as usize;
        let read = guest
            .inject_with_retry(raw(
                Sysno::read,
                [fd, scratch.at(PATH_OFFSET), PATH_LEN, 0, 0, 0],
            ))
            .await;
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [fd, 0, 0, 0, 0, 0]))
            .await;
        let len = read.ok()? as usize;
        let mut text = vec![0_u8; len];
        guest
            .memory()
            .read_exact(scratch.addr(PATH_OFFSET), &mut text)
            .ok()?;
        text.split(|b| *b == b'\n')
            .find_map(|line| line.strip_prefix(b"0::"))
            .map(<[u8]>::to_vec)
    }

    /// The root a `chroot` of the guest's `path` gives, identified as an
    /// operand is, from the caller's root before the call, for the mount
    /// model (`MountRpc::Chroot`); `None` when it cannot be identified, and
    /// Linux's own answer to the call then decides it.
    pub(crate) async fn identify_chroot_root<G: Guest<Self>>(
        &self,
        guest: &mut G,
        path: usize,
    ) -> Option<WireFact> {
        if path == 0 {
            return None;
        }
        let scratch = self.map_scratch(guest).await.ok()?;
        let fact = self.identify(guest, &scratch, path, true).await;
        self.unmap_scratch(guest, scratch).await;
        match fact {
            Ok(Ok(fact)) if fact.file_type == WireFileType::Directory => Some(fact),
            _ => None,
        }
    }

    /// The guest's answer for a transition's outcome: its result, or a
    /// refusal by name, or a stop by name.
    async fn finish_transition<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        outcome: Transition,
    ) -> Result<i64, Error> {
        let sysno = call.number();
        match outcome {
            Transition::Guest(result) => result,
            Transition::Refused(reason) => self.refuse_mount_by_name(guest, call, &reason).await,
            Transition::ProviderUnsupported(name) => {
                self.refuse_provider_unimplemented(guest, call, name, None)
                    .await
            }
            Transition::ProviderDeclined(name, diagnostic) => {
                self.refuse_provider_unimplemented(guest, call, name, Some(diagnostic))
                    .await
            }
            Transition::Diverged(what, detail) => {
                self.mount_divergence(guest, sysno, what, &detail).await
            }
        }
    }

    /// The start of every transition: the caller's namespace and
    /// capability for the model (`MountRpc::Prepare`), then a seed of a
    /// namespace met for the first time, or a check of the model against a
    /// fresh reading outside any transition. `Ok(list_from)`, the mount to
    /// list the caller's namespace from (`MountReply::Prepared`), or the
    /// transition's outcome when it cannot go on.
    async fn prepare_transition<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        op: &MountOp,
        facts: &[Result<WireFact, i32>],
    ) -> Result<Option<u64>, Transition> {
        let kernel_ns = match self.kernel_ns_id(guest, scratch).await {
            Ok(id) => id,
            Err(failure) => return Err(failure.before_perform()),
        };
        let cap_sys_admin = match self.caller_holds_cap_sys_admin(guest, scratch).await {
            Ok(held) => held,
            Err(failure) => return Err(failure.before_perform()),
        };
        let list_from = match crate::tool_global::guest_mounts(
            guest,
            MountRpc::Prepare {
                kernel_ns,
                cap_sys_admin,
            },
        )
        .await
        {
            MountReply::Prepared {
                needs_seed: false,
                list_from,
            } => {
                // A reading before the call, outside any transition: the
                // host may have detached hidden mounts since the last one
                // (a removed mount point detaches its mounts everywhere).
                let table = match self.read_table(guest, scratch, list_from).await {
                    Ok(table) => table,
                    Err(failure) => return Err(failure.before_perform()),
                };
                // The operands were identified before this reading: a call
                // whose operand the host detached in between depends on it.
                let operands = facts
                    .iter()
                    .flatten()
                    .map(|fact| fact.kernel_mount_id)
                    .collect();
                match crate::tool_global::guest_mounts(
                    guest,
                    MountRpc::Reconcile { table, operands },
                )
                .await
                {
                    MountReply::Seeded => {}
                    MountReply::Diverged { detail } => {
                        return Err(Transition::Diverged("reconcile", detail));
                    }
                    other => return Err(Transition::Diverged("reconcile", format!("{other:?}"))),
                }
                list_from
            }
            MountReply::Prepared {
                needs_seed: true,
                list_from,
            } => {
                let table = match self.read_table(guest, scratch, list_from).await {
                    Ok(table) => table,
                    Err(failure) => return Err(failure.before_perform()),
                };
                let now = self.mount_clock(guest);
                match crate::tool_global::guest_mounts(guest, MountRpc::Seed { table, now }).await {
                    MountReply::Seeded => {}
                    MountReply::Diverged { detail } => {
                        return Err(Transition::Diverged("seed", detail));
                    }
                    other => return Err(Transition::Diverged("seed", format!("{other:?}"))),
                }
                list_from
            }
            MountReply::Refuse { reason, .. } => {
                crate::detlog!("[mounts] {} refused: {}", op.describe(), reason);
                return Err(Transition::Refused(format!(
                    "the mount model does not cover it ({reason})"
                )));
            }
            other => return Err(Transition::Diverged("prepare", format!("{other:?}"))),
        };
        Ok(list_from)
    }

    async fn transition_with_scratch<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        call: Syscall,
        op: &MountOp,
        paths: &[(usize, bool)],
    ) -> Transition {
        // An operand spelled as a descriptor link to a placeholder directory
        // is that directory, by its path (`placeholder_operands`).
        let (mut call, paths) = match self.placeholder_operands(guest, scratch, call, paths) {
            Ok(respelled) => respelled,
            Err(reason) => return Transition::Refused(reason),
        };
        let paths = paths.as_slice();
        // Identify every operand the model asks for, keeping Linux's lookup
        // errors: the model orders them against its own checks, as Linux
        // does (`Model::admit_lookups`).
        let mut facts: Vec<Result<WireFact, i32>> = Vec::with_capacity(paths.len());
        for (path, follow) in paths {
            if *path == 0 {
                facts.push(Err(libc::EFAULT));
                continue;
            }
            match self.identify(guest, scratch, *path, *follow).await {
                Ok(Ok(fact)) => facts.push(Ok(fact)),
                Ok(Err(errno)) => facts.push(Err(errno.into_raw())),
                Err(failure) => return failure.before_perform(),
            }
        }
        // Seed the caller's namespace from the kernel at its first
        // transition (step C), or check the model against a fresh reading.
        let list_from = match self.prepare_transition(guest, scratch, op, &facts).await {
            Ok(list_from) => list_from,
            Err(outcome) => return outcome,
        };
        let decision = crate::tool_global::guest_mounts(
            guest,
            MountRpc::Decide {
                op: op.clone(),
                facts: facts.clone(),
            },
        )
        .await;
        match decision {
            MountReply::Admit {
                effective_data: Some(data),
            } => {
                // The model's effective options for a filesystem it creates
                // (machine-derived limits made explicit) replace the guest's
                // data; everything else is the guest's call as made.
                if data.len() + 1 > DATA_LEN {
                    return Transition::Refused(
                        "the model's effective mount options exceed the performer's buffer"
                            .to_owned(),
                    );
                }
                let mut bytes = data.clone();
                bytes.push(0);
                if let Err(errno) = guest
                    .memory()
                    .write_exact(scratch.addr_mut(DATA_OFFSET), &bytes)
                {
                    return Transition::Refused(format!(
                        "staging effective mount options: {errno}"
                    ));
                }
                let (sysno, mut args) = call.into_parts();
                args.arg4 = scratch.at(DATA_OFFSET);
                call = Syscall::from_raw(sysno, args);
            }
            MountReply::Admit {
                effective_data: None,
            } => {}
            MountReply::Refuse {
                errno,
                reason,
                unsupported,
            } => {
                crate::detlog!(
                    "[mounts] {} refused by the model: {} (errno {})",
                    op.describe(),
                    reason,
                    errno
                );
                return if unsupported {
                    Transition::Refused(format!("the mount model does not cover it ({reason})"))
                } else {
                    Transition::Guest(Err(Errno::new(errno).into()))
                };
            }
            MountReply::ConfirmRefusal { errno, reason } => {
                // The model's errno rests on a lock it infers: the kernel's
                // answer to the guest's own call decides. A refusing kernel
                // changes nothing; any other answer is a stop by name.
                let answer = guest.inject_with_retry(call).await;
                if answer == Err(Errno::new(errno)) {
                    crate::detlog!(
                        "[mounts] {} refused by the model: {} (errno {}), as the kernel answers",
                        op.describe(),
                        reason,
                        errno
                    );
                    return Transition::Guest(Err(Errno::new(errno).into()));
                }
                return Transition::Diverged(
                    "decide",
                    format!(
                        "the model refused {} for a lock it infers ({reason}, errno {errno}), but \
                         the kernel answered {answer:?}",
                        op.describe()
                    ),
                );
            }
            MountReply::Diverged { detail } => return Transition::Diverged("decide", detail),
            other => return Transition::Diverged("decide", format!("{other:?}")),
        }
        crate::detlog!("[mounts] {} admitted", op.describe());
        // An unmount can release a guest overlay, after which its temporary
        // names are presented (`present_released_overlays`): before the
        // call, find which guest-overlay mounts a lazy unmount detaches that
        // nothing holds (`probe_overlay_unmount`).
        let probed = match (op, facts.first()) {
            (MountOp::Umount { flags, .. }, Some(Ok(target))) => {
                match self
                    .probe_overlay_unmount(guest, scratch, *flags, target)
                    .await
                {
                    Ok(probed) => probed,
                    Err(transition) => return transition,
                }
            }
            _ => None,
        };
        hold_before_performing(op);
        // Perform: the guest's own call, as made.
        let result = guest.inject_with_retry(call).await;
        // A provider that carries this call for other tasks but declines it
        // for this one names why with a typed refusal, taken before another
        // injection replaces it.
        let declined = if result == Err(Errno::ENOSYS) {
            guest
                .take_unsupported_refusal()
                .filter(|refusal| refusal.errno == Errno::ENOSYS)
                .map(|refusal| refusal.diagnostic)
        } else {
            None
        };
        if result == Err(Errno::ENOSYS) {
            return match declined {
                Some(diagnostic) => Transition::ProviderDeclined(call.number().name(), diagnostic),
                None => Transition::ProviderUnsupported(call.number().name()),
            };
        }
        if result == Err(Errno::EPERM) && self.kernel_decides_new_instance(op) {
            // A refused mount changes nothing the model holds.
            crate::detlog!(
                "[mounts] {} refused by the kernel (errno {}): the caller may not make this \
                 instance (the namespace it shows is not its user namespace's, or one as \
                 revealing is not fully visible)",
                op.describe(),
                libc::EPERM
            );
            return Transition::Guest(Err(Errno::EPERM.into()));
        }
        let table = match self.read_table(guest, scratch, list_from).await {
            Ok(table) => table,
            Err(failure) => return failure.after_perform("read-back"),
        };
        // The device of a procfs instance this call made: the newest procfs
        // mount in the table read back after it (`new_procfs_device`).
        let new_procfs = (result.is_ok() && is_new_procfs(op))
            .then(|| new_procfs_device(&table))
            .flatten();
        let now = self.mount_clock(guest);
        let reply = crate::tool_global::guest_mounts(
            guest,
            MountRpc::Commit {
                op: op.clone(),
                facts,
                outcome: Outcome {
                    result: result.map_err(|errno| errno.into_raw()),
                    table,
                },
                now,
            },
        )
        .await;
        match reply {
            MountReply::Committed { result, summary } => {
                // This process's procfs mount cache reads the tables again
                // (`procfs_inode::note_mount_change`; in-guest tools keep it
                // per process).
                crate::procfs_inode::note_mount_change();
                crate::detlog!("[mounts] committed {}", summary);
                // A pivot moved this task's root: the guest's `/` is no
                // longer the launch namespace's, so Detcore treats its root
                // as changed, as after chroot (the model, not the static
                // table, renders its mount table).
                if matches!(op, MountOp::PivotRoot { .. }) && result.is_ok() {
                    guest
                        .thread_state()
                        .changed_root
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    crate::tool_global::mark_pivoted_root(guest).await;
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                if result.is_ok()
                    && is_new_overlay(op)
                    && let Err(failure) = self.track_new_overlay(guest, scratch, call).await
                {
                    return failure.after_perform("overlay layers and temporary names");
                }
                if result.is_ok()
                    && let Some(freed) = probed
                    && let Err(failure) =
                        self.present_released_overlays(guest, scratch, freed).await
                {
                    return failure.after_perform("overlay temporary names");
                }
                if result.is_ok() && is_new_procfs(op) && guest.thread_state().nested_pid_namespace
                {
                    self.record_procfs_instance(guest, new_procfs).await;
                }
                Transition::Guest(result.map_err(|errno| Errno::new(errno).into()))
            }
            MountReply::Diverged { detail } => Transition::Diverged("commit", detail),
            other => Transition::Diverged("commit", format!("{other:?}")),
        }
    }

    /// The work directory of the overlay mount the kernel numbers
    /// `kernel_mount_id` (its `workdir=` option, `overlay_workdir_option`),
    /// or `None` for an overlay without an upper layer, which has no work
    /// directory. Read right after the `mount` that created it, in the
    /// mounter, whose root and working directory the kernel resolved the
    /// option from. A step that fails, or a mount that is not an overlay,
    /// is a failure by name.
    async fn overlay_options<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        kernel_mount_id: u64,
    ) -> Result<Vec<u8>, PerformerFailure> {
        let mut req = [0_u8; 24];
        req[0..4].copy_from_slice(&MNT_ID_REQ_SIZE_VER0.to_le_bytes());
        req[8..16].copy_from_slice(&kernel_mount_id.to_le_bytes());
        req[16..24].copy_from_slice(&(STATMOUNT_FS_TYPE | STATMOUNT_MNT_OPTS).to_le_bytes());
        guest
            .memory()
            .write_exact(scratch.addr_mut(REQ_OFFSET), &req)
            .map_err(|e| {
                PerformerFailure::Other(format!("staging the new overlay's statmount: {e}"))
            })?;
        guest
            .inject_with_retry(raw(
                Sysno::statmount,
                [
                    scratch.at(REQ_OFFSET),
                    scratch.at(STATMOUNT_OFFSET),
                    STATMOUNT_LEN,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|errno| failed("statmount", "statmount of the new overlay mount", errno))?;
        let mut head = [0_u8; 4];
        guest
            .memory()
            .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut head)
            .map_err(|e| {
                PerformerFailure::Other(format!("reading the new overlay's statmount: {e}"))
            })?;
        let size = (u32::from_le_bytes(head) as usize).clamp(STATMOUNT_HEADER, STATMOUNT_LEN);
        let mut buf = vec![0_u8; size];
        guest
            .memory()
            .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut buf)
            .map_err(|e| {
                PerformerFailure::Other(format!("reading the new overlay's statmount: {e}"))
            })?;
        let mask = le_u64(&buf, 8);
        let strings = &buf[STATMOUNT_HEADER..];
        if mask & STATMOUNT_FS_TYPE == 0 || sm_string(strings, le_u32(&buf, 36)) != b"overlay" {
            return Err(PerformerFailure::Other(
                "the mount an overlay mount created does not read back as an overlay".to_owned(),
            ));
        }
        // An overlay always shows its layers: no options is a failed reading.
        if mask & STATMOUNT_MNT_OPTS == 0 {
            return Err(PerformerFailure::Other(
                "statmount gave no options for the new overlay".to_owned(),
            ));
        }
        Ok(sm_string(strings, le_u32(&buf, 4)))
    }

    /// The identity `statx` gives of the object `path` (a NUL-terminated
    /// string at scratch offset `path_at`) names from `dirfd` with `flags`,
    /// with its `stx_mnt_id` (unique), or Linux's errno for the lookup.
    async fn statx_identity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        dirfd: usize,
        path_at: usize,
        flags: i32,
    ) -> Result<Result<(DirIdentity, u32, u64), Errno>, PerformerFailure> {
        const STATX_INO: u32 = 0x100;
        const STATX_BTIME: u32 = 0x800;
        let mask = STATX_TYPE | STATX_INO | STATX_BTIME | STATX_MNT_ID_UNIQUE;
        match guest
            .inject_with_retry(raw(
                Sysno::statx,
                [
                    dirfd,
                    scratch.at(path_at),
                    flags as usize,
                    mask as usize,
                    scratch.at(STATX_OFFSET),
                    0,
                ],
            ))
            .await
        {
            Ok(_) => {}
            Err(Errno::ENOSYS) => return Err(PerformerFailure::Unimplemented("statx")),
            Err(errno) => return lookup_error(guest, "statx", errno),
        }
        let mut stx = [0_u8; 256];
        guest
            .memory()
            .read_exact(scratch.addr(STATX_OFFSET), &mut stx)
            .map_err(|e| PerformerFailure::Other(format!("reading statx's answer: {e}")))?;
        Ok(Ok(statx_dir_identity(&stx)))
    }

    /// Stage `bytes` and a NUL at scratch offset `at`, within `room` bytes.
    fn stage_path<G: Guest<Self>>(
        guest: &mut G,
        scratch: &Scratch,
        at: usize,
        room: usize,
        bytes: &[u8],
    ) -> Result<(), PerformerFailure> {
        let shown = String::from_utf8_lossy(bytes).into_owned();
        if bytes.len() + 1 > room || bytes.contains(&0) {
            return Err(PerformerFailure::Other(format!(
                "the path {shown} does not fit the performer's buffer"
            )));
        }
        let mut staged = bytes.to_vec();
        staged.push(0);
        guest
            .memory()
            .write_exact(scratch.addr_mut(at), &staged)
            .map_err(|e| PerformerFailure::Other(format!("staging {shown}: {e}")))
    }

    /// After a committed `mount` that created an overlay (`call`, the
    /// guest's own): identify the overlay's `work` directory, where
    /// overlayfs keeps its temporary files, and have the model guard it
    /// (`MountRpc::TrackOverlay`) until their names are presented. It is
    /// identified here, in the mounter, right after the call: the kernel
    /// resolved the `workdir=` option from this task's root and working
    /// directory a moment ago, and no guest code ran since. The mount just
    /// made does not cover it (the overlay's own layers are found before it
    /// is attached), which the identification checks. An overlay without
    /// an upper layer has no work directory and nothing to guard.
    async fn track_new_overlay<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        call: Syscall,
    ) -> Result<(), PerformerFailure> {
        let (_, args) = call.into_parts();
        // The new mount: the topmost at the call's target, which `mount(2)`
        // resolves following a final symlink.
        let kernel_mount_id = match self.identify(guest, scratch, args.arg1, true).await? {
            Ok(fact) if fact.is_mount_root => fact.kernel_mount_id,
            Ok(_) => {
                return Err(PerformerFailure::Other(
                    "the target of a committed overlay mount is not a mount root".to_owned(),
                ));
            }
            Err(errno) => {
                return Err(PerformerFailure::Other(format!(
                    "the target of a committed overlay mount cannot be found again: {errno}"
                )));
            }
        };
        let options = self
            .overlay_options(guest, scratch, kernel_mount_id)
            .await?;
        // The mounts its layers lie on, resolved as the kernel resolved them
        // a moment ago (following symlinks, from this task's root and
        // working directory): a guest overlay among them is held by this
        // one's private layer mount.
        let mut layers = Vec::new();
        let mut layer_devices = std::collections::BTreeSet::new();
        for layer in overlay_layer_paths(&options).map_err(PerformerFailure::Other)? {
            Self::stage_path(guest, scratch, DATA_OFFSET, DATA_LEN, &layer)?;
            match self
                .statx_identity(guest, scratch, libc::AT_FDCWD as usize, DATA_OFFSET, 0)
                .await?
            {
                Ok((identity, _, mount)) => {
                    layers.push(mount);
                    layer_devices.insert(identity.dev);
                }
                Err(errno) => {
                    return Err(PerformerFailure::Other(format!(
                        "a layer of the new overlay, {}, cannot be found: {errno}",
                        String::from_utf8_lossy(&layer)
                    )));
                }
            }
        }
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-C): an overlay whose layers
        // span file systems without xino stops the run by name.
        // Layers on more than one file system without xino: overlayfs shows
        // each lower layer's files on an anonymous device of its own
        // (`ovl_map_dev_ino`, fs/overlayfs/inode.c; allocated in
        // `ovl_get_fsid`, fs/overlayfs/super.c), which it frees at unmount
        // and Linux reuses, outside any call Detcore follows, so Detcore
        // cannot keep those files' identities from another file system's
        // that once had the number (`InodePool::forget_device`).
        if layer_devices.len() > 1 && !overlay_xino_enabled(&options) {
            return Err(PerformerFailure::Other(
                "an overlay whose layers are on more than one file system, with xino off: \
                 Linux shows its lower layers' files on anonymous devices it allocates and \
                 reuses outside any call Detcore follows, so Detcore cannot keep their \
                 identities"
                    .to_owned(),
            ));
        }
        let Some(workdir) = overlay_workdir_option(&options).map_err(PerformerFailure::Other)?
        else {
            return Ok(());
        };
        let mut work = workdir;
        work.extend_from_slice(b"/work");
        let shown = String::from_utf8_lossy(&work).into_owned();
        Self::stage_path(guest, scratch, DATA_OFFSET, DATA_LEN, &work)?;
        let (identity, mode, mount_id) = match self
            .statx_identity(
                guest,
                scratch,
                libc::AT_FDCWD as usize,
                DATA_OFFSET,
                libc::AT_SYMLINK_NOFOLLOW,
            )
            .await?
        {
            Ok(found) => found,
            Err(errno) => {
                return Err(PerformerFailure::Other(format!(
                    "the new overlay's work directory {shown} cannot be found: {errno}"
                )));
            }
        };
        if WireFileType::from_mode(mode) != WireFileType::Directory || mount_id == kernel_mount_id {
            return Err(PerformerFailure::Other(format!(
                "{shown} is not the new overlay's work directory (not a directory, or on the \
                 overlay itself)"
            )));
        }
        let path = match self
            .kernel_path(
                guest,
                scratch,
                scratch.at(DATA_OFFSET),
                false,
                WireFileType::Directory,
            )
            .await?
        {
            Ok(path) => path,
            Err(errno) => {
                return Err(PerformerFailure::Other(format!(
                    "naming the new overlay's work directory {shown}: {errno}"
                )));
            }
        };
        match crate::tool_global::guest_mounts(
            guest,
            MountRpc::TrackOverlay {
                kernel_mount_id,
                work: identity,
                path,
                layers,
            },
        )
        .await
        {
            MountReply::Seeded => Ok(()),
            MountReply::Diverged { detail } => Err(PerformerFailure::Other(detail)),
            other => Err(PerformerFailure::Other(format!(
                "tracking the new overlay's work directory: {other:?}"
            ))),
        }
    }

    /// Before an admitted unmount of the mount `target` names (`flags`, the
    /// guest's): whether it can remove a mount of a guest overlay, and, for a
    /// lazy unmount, which guest-overlay mounts it detaches that nothing
    /// holds. `Ok(None)`: it removes none, and nothing is done. `Ok(Some)`:
    /// the kernel unique IDs of the detached mounts that held no reference,
    /// which the kernel frees with the call, for the model's release
    /// decision after it (`MountRpc::OverlaysUnmounted`).
    ///
    /// A plain unmount needs no probe: the kernel refuses one whose victims
    /// are in use (`EBUSY`), so a committed one freed them. A lazy unmount
    /// never refuses, and frees each detached mount when its last reference
    /// goes, which may be later, at a moment Detcore does not see. So each
    /// guest-overlay mount it detaches that the caller reaches from its root
    /// is checked first, with the kernel's own busy check: `umount2(path,
    /// MNT_EXPIRE)` answers `EBUSY` for a mount with a submount or any use
    /// (count above the two of its attachment and this lookup), and
    /// otherwise `EAGAIN`, unmounting nothing (`do_umount`, fs/namespace.c).
    /// The `EAGAIN` path marks the mount expired, which matters only to a
    /// second `MNT_EXPIRE`, which the guest's call removes the chance of
    /// (the mount model refuses a guest's own `MNT_EXPIRE` by name). No guest
    /// code runs between the probe and the call. Each probed path is first
    /// checked to reach the very mount the model named.
    ///
    /// The host first finishes every exit the schedule granted, waited for
    /// on the event itself (`Detcore::await_granted_exit_teardowns_or_livelock`):
    /// a task's exit drops its working directory, files and mappings on the
    /// host's timing (`exit_fs`, `exit_files`, `exit_mm`), so without that
    /// the busy check, and a plain unmount's `EBUSY`, could follow the
    /// host's timing. The wait lasts as long as the host takes; only a
    /// teardown never reported within [`OVERLAY_TEARDOWN_LIVELOCK`] ends it,
    /// by stopping the run by name, never by deciding a result.
    async fn probe_overlay_unmount<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        flags: u64,
        target: &WireFact,
    ) -> Result<Option<Vec<u64>>, Transition> {
        const MNT_EXPIRE: usize = 4;
        const UMOUNT_NOFOLLOW: usize = 8;
        let detach = flags & linux_ns_model::MNT_DETACH != 0;
        let (affected, probes) = match crate::tool_global::guest_mounts(
            guest,
            MountRpc::OverlayUnmountCandidates {
                target: target.clone(),
                detach,
            },
        )
        .await
        {
            MountReply::OverlayUnmountCandidates { affected, probes } => (affected, probes),
            other => {
                return Err(PerformerFailure::Other(format!(
                    "the guest overlays an unmount can release: {other:?}"
                ))
                .before_perform());
            }
        };
        if !affected {
            return Ok(None);
        }
        if let Err(livelock) = self
            .await_granted_exit_teardowns_or_livelock(guest, OVERLAY_TEARDOWN_LIVELOCK)
            .await
        {
            return Err(Transition::Diverged(
                "overlay temporary names",
                format!(
                    "an unmount that can release a guest overlay waited for the host teardown \
                     of the exits the schedule granted: {livelock}"
                ),
            ));
        }
        let mut freed = Vec::new();
        for (path, kernel_mount_id) in probes {
            let probed = async {
                Self::stage_path(guest, scratch, PATH_OFFSET, PATH_LEN, &path)?;
                match self
                    .statx_identity(
                        guest,
                        scratch,
                        libc::AT_FDCWD as usize,
                        PATH_OFFSET,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                    .await?
                {
                    Ok((_, _, reached)) if reached == kernel_mount_id => {}
                    // Not reached as the model holds it: not probed, so not
                    // known to be free.
                    _ => return Ok(false),
                }
                match guest
                    .inject_with_retry(raw(
                        Sysno::umount2,
                        [
                            scratch.at(PATH_OFFSET),
                            MNT_EXPIRE | UMOUNT_NOFOLLOW,
                            0,
                            0,
                            0,
                            0,
                        ],
                    ))
                    .await
                {
                    Err(Errno::EAGAIN) => Ok(true),
                    Err(Errno::ENOSYS) => Err(PerformerFailure::Unimplemented("umount2")),
                    // A second expiry: the probe itself unmounted it.
                    Ok(_) => Err(PerformerFailure::Other(format!(
                        "an expiry probe of the guest overlay mount at {} unmounted it",
                        String::from_utf8_lossy(&path)
                    ))),
                    // In use, with a submount, locked, or the caller's root:
                    // not known to be free.
                    Err(_) => Ok(false),
                }
            }
            .await;
            match probed {
                Ok(true) => freed.push(kernel_mount_id),
                Ok(false) => {}
                // The probe changed the guest's mounts (`Other`): the run
                // stops by name.
                Err(PerformerFailure::Other(detail)) => {
                    return Err(Transition::Diverged("overlay temporary names", detail));
                }
                // A provider that does not carry the probe, or declines it:
                // the guest's unmount, not yet performed, is refused by name.
                Err(failure) => return Err(failure.before_perform()),
            }
        }
        Ok(Some(freed))
    }

    /// Present the temporary names of each guest overlay a committed
    /// unmount released, as the model decides it (`freed`, from
    /// `probe_overlay_unmount`; `MountRpc::OverlaysUnmounted`), in its
    /// `work` directory, found where the mounter identified it, from the
    /// caller's root, and checked to be that very directory: never the
    /// `workdir=` option resolved again from the unmounting task's root,
    /// which can name an unrelated directory. A directory the caller cannot
    /// reach, or finds to be another, is not touched: it stays guarded, with
    /// why (`MountRpc::OverlayPresentation`). So does every overlay that is
    /// not released: overlayfs leaves changing an overlay's work directory
    /// while it is mounted undefined (Documentation/filesystems/overlayfs.rst,
    /// "Changes to underlying filesystems"), and it would draw new names
    /// from the host's counter again. A failed rename is a failure by name.
    async fn present_released_overlays<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        freed: Vec<u64>,
    ) -> Result<(), PerformerFailure> {
        let found =
            match crate::tool_global::guest_mounts(guest, MountRpc::OverlaysUnmounted { freed })
                .await
            {
                MountReply::OverlaysToPresent(found) => found,
                other => {
                    return Err(PerformerFailure::Other(format!(
                        "finding the released overlays' work directories: {other:?}"
                    )));
                }
            };
        for (sb, identity, path) in found {
            let outcome = match path {
                None => {
                    Err("its work directory lies outside the unmounting task's root".to_owned())
                }
                Some(path) => {
                    self.present_overlay_temp_names(guest, scratch, identity, &path)
                        .await?
                }
            };
            crate::tool_global::guest_mounts(guest, MountRpc::OverlayPresentation { sb, outcome })
                .await;
        }
        Ok(())
    }

    /// Present the temporary names a released overlay left in its `work`
    /// directory, at `path` from the caller's root, under names of this
    /// run's own: `Ok(Err(why))` when `path` does not lead to the directory
    /// `identity` names.
    ///
    /// overlayfs names them `#%x` of one counter for the whole host
    /// (`ovl_tempname`, fs/overlayfs/dir.c: a static `atomic_t`), and keeps
    /// one, the whiteout it links new whiteouts to, after the unmount
    /// (`ovl_free_fs` drops it without unlinking it), so the name a guest
    /// lists there depends on every overlay the host ever used: podman's
    /// storage probes list and remove it. Once the superblock is gone the
    /// files are the guest's ordinary files, which only the kernel named, so
    /// Detcore renames each, in the order the host counter gave them
    /// (`overlay_temp_names`), to `#` and the hex of the next number of the
    /// run's one sequence (`MountRpc::ReserveOverlayTempNames`: from
    /// 0x8000_0000, never restarted, passing over names the directory
    /// holds), with `renameat2(RENAME_NOREPLACE)`. Any such value is one a
    /// kernel could have given; the sequence starts high so that the host's
    /// counter, which an overlay reusing the directory draws from, does not
    /// meet it. A step that fails is returned by name and stops the run
    /// (the unmount itself is done): never names left as the host gave them
    /// in silence.
    // TODO-HUMAN-REVIEW(nested-containers-s2): overlayfs temporary names in
    // a released overlay's work directory renamed to run-local ones.
    async fn present_overlay_temp_names<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        identity: DirIdentity,
        path: &[u8],
    ) -> Result<Result<(), String>, PerformerFailure> {
        let shown = String::from_utf8_lossy(path).into_owned();
        Self::stage_path(guest, scratch, PATH_OFFSET, PATH_LEN, path)?;
        let dirfd = match guest
            .inject_with_retry(raw(
                Sysno::openat,
                [
                    libc::AT_FDCWD as usize,
                    scratch.at(PATH_OFFSET),
                    (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
                        as usize,
                    0,
                    0,
                    0,
                ],
            ))
            .await
        {
            Ok(fd) => fd as usize,
            Err(Errno::ENOSYS) => return Err(PerformerFailure::Unimplemented("openat")),
            Err(errno) => {
                return Ok(Err(format!(
                    "its work directory is not at {shown} from the unmounting task's root \
                     ({errno})"
                )));
            }
        };
        let presented = async {
            Self::stage_path(guest, scratch, NAME_OFFSET, 8, b"")?;
            match self
                .statx_identity(guest, scratch, dirfd, NAME_OFFSET, libc::AT_EMPTY_PATH)
                .await?
            {
                Ok((found, _, _)) if found == identity => {}
                _ => {
                    return Ok(Err(format!(
                        "{shown} from the unmounting task's root is another directory than its \
                         work directory"
                    )));
                }
            }
            self.rename_overlay_temp_names(guest, scratch, dirfd, &shown)
                .await
                .map(Ok)
        }
        .await;
        let closed = guest
            .inject_with_retry(raw(Sysno::close, [dirfd, 0, 0, 0, 0, 0]))
            .await;
        let presented = presented?;
        closed.map_err(|errno| failed("close", &format!("closing {shown}"), errno))?;
        Ok(presented)
    }

    /// The renames of `present_overlay_temp_names` in the open directory
    /// `dirfd` (`shown` names it in failures): list it, draw the run's
    /// numbers, rename each name.
    async fn rename_overlay_temp_names<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        dirfd: usize,
        shown: &str,
    ) -> Result<(), PerformerFailure> {
        const DIRENT_LEN: usize = 32 * 1024;
        const RENAME_NOREPLACE: usize = 1;
        let mut listing: Vec<Vec<u8>> = Vec::new();
        loop {
            let n = guest
                .inject_with_retry(raw(
                    Sysno::getdents64,
                    [dirfd, scratch.at(STATMOUNT_OFFSET), DIRENT_LEN, 0, 0, 0],
                ))
                .await
                .map_err(|errno| failed("getdents64", &format!("listing {shown}"), errno))?
                as usize;
            if n == 0 {
                break;
            }
            let mut buf = vec![0_u8; n];
            guest
                .memory()
                .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut buf)
                .map_err(|e| {
                    PerformerFailure::Other(format!("reading the listing of {shown}: {e}"))
                })?;
            listing.extend(
                dirent_names(&buf).map_err(|detail| {
                    PerformerFailure::Other(format!("listing {shown}: {detail}"))
                })?,
            );
        }
        let (temps, taken) = overlay_temp_names(&listing);
        if temps.is_empty() {
            return Ok(());
        }
        let count = temps.len();
        let numbers = match crate::tool_global::guest_mounts(
            guest,
            MountRpc::ReserveOverlayTempNames {
                count: count as u64,
                taken,
            },
        )
        .await
        {
            MountReply::OverlayTempNames { numbers } if numbers.len() == count => numbers,
            MountReply::OverlayTempNames { numbers } => {
                return Err(PerformerFailure::Other(format!(
                    "the run's sequence of overlay temporary names is used up ({} of {count} \
                     names for {shown})",
                    numbers.len()
                )));
            }
            other => {
                return Err(PerformerFailure::Other(format!(
                    "drawing the run's overlay temporary names for {shown}: {other:?}"
                )));
            }
        };
        for (old, new) in overlay_temp_renames(temps, &numbers) {
            let described = format!(
                "renaming {} to {} in {shown}",
                String::from_utf8_lossy(&old),
                String::from_utf8_lossy(&new)
            );
            let mut staged = old;
            staged.push(0);
            let new_at = staged.len();
            staged.extend_from_slice(&new);
            staged.push(0);
            if staged.len() > PATH_OFFSET - NAME_OFFSET {
                return Err(PerformerFailure::Other(format!(
                    "{described}: the names exceed the performer's buffer"
                )));
            }
            guest
                .memory()
                .write_exact(scratch.addr_mut(NAME_OFFSET), &staged)
                .map_err(|e| PerformerFailure::Other(format!("{described}: staging: {e}")))?;
            guest
                .inject_with_retry(raw(
                    Sysno::renameat2,
                    [
                        dirfd,
                        scratch.at(NAME_OFFSET),
                        dirfd,
                        scratch.at(NAME_OFFSET + new_at),
                        RENAME_NOREPLACE,
                        0,
                    ],
                ))
                .await
                .map_err(|errno| failed("renameat2", &described, errno))?;
            crate::detlog!(
                "[mounts] an overlay's temporary file in its work directory is shown as {}",
                String::from_utf8_lossy(&new)
            );
        }
        Ok(())
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-X1c): a procfs instance a task in a
    // nested PID namespace mounted, recorded with that namespace.
    /// The calling thread, in a nested PID namespace, has just mounted a new
    /// procfs instance, on raw device `device` (`new_procfs_device`): record
    /// the instance with the thread's namespace, in which the instance
    /// numbers every task (`PidNamespaces::record_procfs_instance`). An
    /// instance whose device the table read back does not show is left
    /// unrecorded, numbered as the container's, and says so.
    ///
    /// The device comes from the mount table, not from a lookup of the call's
    /// target as the guest spelled it: a target spelled as a descriptor link
    /// (crun's `mount("proc", "/proc/self/fd/9", "proc", ...)`) still names
    /// the directory the new mount covers, as Linux's jump through a magic
    /// link does not cross the mount on it, so its device is the covered file
    /// system's, not the instance's.
    async fn record_procfs_instance<G: Guest<Self>>(&self, guest: &mut G, device: Option<u64>) {
        match device {
            Some(device) => {
                crate::tool_global::record_procfs_instance(guest, device).await;
                // Lookups that reach the instance are then decided as its
                // (`procfs_inode::noted_procfs_instance`,
                // `files::procfs_instance`).
                procfs_inode::note_procfs_instance(device);
            }
            None => tracing::warn!(
                "[mounts] the mount table read back after a procfs instance mounted in a nested \
                 PID namespace shows no new procfs mount: it numbers tasks as the container's \
                 /proc does"
            ),
        }
    }

    /// The caller's virtual time as a realtime timestamp: the run's epoch
    /// plus the thread's logical time (the model's `Clock`).
    fn mount_clock<G: Guest<Self>>(&self, guest: &G) -> (i64, i32) {
        let logical = guest.thread_state().thread_logical_time.as_nanos();
        let epoch = self.cfg.epoch.timestamp_nanos_opt().unwrap_or(0);
        let total = i128::from(epoch) + logical.as_nanos() as i128;
        let sec = total.div_euclid(1_000_000_000) as i64;
        let nsec = total.rem_euclid(1_000_000_000) as i32;
        (sec, nsec)
    }

    /// The model's rendering of `/proc/<task>/mountinfo` (or `mounts`), when
    /// the task's mount namespace is modeled (step H): `Ok(None)` when it is
    /// not, `Err(reason)` when the model holds it but cannot place the
    /// task's root (a refusal by name).
    pub(crate) async fn modeled_mount_table<G: Guest<Self>>(
        &self,
        guest: &mut G,
        task: detcore_model::pid::DetTid,
        mounts: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        match crate::tool_global::guest_mounts(guest, MountRpc::Render { task, mounts }).await {
            MountReply::Rendered(bytes) => Ok(bytes),
            MountReply::Refuse { reason, .. } => Err(reason),
            _ => Ok(None),
        }
    }
}

/// How one transition ended.
enum Transition {
    /// The guest's result: a Linux errno or the call's value.
    Guest(Result<i64, Error>),
    /// A refusal by name.
    Refused(String),
    /// The Linux provider beneath the backend does not implement this
    /// injected call: a refusal by name.
    ProviderUnsupported(&'static str),
    /// The Linux provider carries the guest's call for other tasks but
    /// declined it for this one, for the reason its typed refusal gives
    /// (`reverie::UnsupportedRefusal::diagnostic`): a refusal by name.
    ProviderDeclined(&'static str, &'static str),
    /// A divergence or a performer failure after the call was performed:
    /// the run stops.
    Diverged(&'static str, String),
}

/// Whether `op` creates a new overlay: `mount(2)` of type `overlay`, not a
/// bind, move, remount or propagation change.
fn is_new_overlay(op: &MountOp) -> bool {
    matches!(op, MountOp::Mount { fstype: Some(fstype), flags, .. }
        if fstype.as_slice() == b"overlay"
            && flags
                & (linux_ns_model::MS_BIND
                    | linux_ns_model::MS_MOVE
                    | linux_ns_model::MS_REMOUNT
                    | linux_ns_model::MS_SHARED
                    | linux_ns_model::MS_PRIVATE
                    | linux_ns_model::MS_SLAVE
                    | linux_ns_model::MS_UNBINDABLE)
                == 0)
}

/// From a `struct statx` answer: the object's identity (device, inode
/// number, birth time where `STATX_BTIME` is reported), its mode and its
/// unique mount ID.
fn statx_dir_identity(stx: &[u8; 256]) -> (DirIdentity, u32, u64) {
    const STATX_BTIME: u32 = 0x800;
    let btime =
        (le_u32(stx, 0) & STATX_BTIME != 0).then(|| (le_u64(stx, 80) as i64, le_u32(stx, 88)));
    (
        DirIdentity {
            dev: libc::makedev(le_u32(stx, 136), le_u32(stx, 140)),
            ino: le_u64(stx, 32),
            btime,
        },
        u32::from(u16::from_le_bytes([stx[28], stx[29]])),
        le_u64(stx, 144),
    )
}

/// The outer bound on the wait for the host teardown of granted exits
/// before an unmount that can release a guest overlay: generous, since the
/// host's load decides how long a teardown takes, and reached only by a
/// teardown never reported (a livelock), which stops the run by name.
const OVERLAY_TEARDOWN_LIVELOCK: std::time::Duration = std::time::Duration::from_secs(600);

/// `unshare(2)`'s mount-namespace flag.
pub(crate) const CLONE_NEWNS: u64 = libc::CLONE_NEWNS as u64;

/// Every namespace flag `unshare(2)` takes except `CLONE_NEWNS`: the part
/// the other-namespace handling decides
/// (`crate::syscalls::unshare_namespaces`).
pub(crate) const OTHER_NAMESPACE_FLAGS: u64 = (libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWTIME) as u64;

/// The flags an `unshare(CLONE_NEWNS)` may carry beside it here:
/// `CLONE_FS`, which `CLONE_NEWNS` implies anyway (`ksys_unshare`), and
/// `CLONE_SYSVSEM`, whose undo list Detcore never fills (System V semaphores
/// are refused), so unsharing it changes nothing the guest can see.
const NEWNS_COMPANION_FLAGS: u64 = (libc::CLONE_FS | libc::CLONE_SYSVSEM) as u64;

/// `mount(2)`'s magic in the upper half of old flags (`MS_MGC_VAL`), which
/// Linux strips (`path_mount`).
const MS_MGC_MSK: u64 = 0xffff_0000;
const MS_MGC_VAL: u64 = 0xc0ed_0000;

/// The work directory of an overlay from its options as the kernel shows
/// them (`statmount`'s `STATMOUNT_MNT_OPTS`, from `ovl_show_options`), or
/// `Ok(None)` without a `workdir=` option: an overlay without an upper
/// layer has none.
///
/// Options are separated by plain commas: `seq_show_option` writes every
/// comma, space, tab, newline and backslash of a value as a backslash and
/// three octal digits (`seq_escape`, so `\054`, `\040`, `\011`, `\012`,
/// `\134`). The value it shows is the mounter's own spelling, in which
/// overlayfs takes a backslash to escape the next character (`ovl_unescape`,
/// which `ovl_mount_dir` applies before its lookup), so both are undone, in
/// that order. A value the kernel does not write is an error. A relative
/// path is the mounter's own spelling, which the kernel resolved from its
/// working directory (`kern_path`, `ovl_mount_dir`), as
/// `Detcore::track_new_overlay` resolves it, in the mounter, right after the
/// call.
fn overlay_workdir_option(options: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let Some(shown) = options
        .split(|b| *b == b',')
        .find_map(|option| option.strip_prefix(b"workdir="))
    else {
        return Ok(None);
    };
    let lossy = || String::from_utf8_lossy(shown).into_owned();
    let spelled = seq_unescape(shown).ok_or_else(|| {
        format!(
            "the overlay's workdir option {:?} is not escaped as the kernel writes it",
            lossy()
        )
    })?;
    let path = overlay_unescape(&spelled);
    if path.is_empty() {
        return Err(format!(
            "the overlay's workdir option {:?} is empty",
            lossy()
        ));
    }
    Ok(Some(path))
}

/// Whether an overlay with the options the kernel shows (`options`) maps
/// every layer's inode numbers into its own device (xino,
/// Documentation/filesystems/overlayfs.rst): the kernel shows `xino=` only
/// where it differs from the default (`ovl_show_options`), which is
/// `xino=auto` where the overlay module's `xino_auto` parameter is set and
/// `xino=off` otherwise.
fn overlay_xino_enabled(options: &[u8]) -> bool {
    for option in options.split(|b| *b == b',') {
        match option {
            b"xino=on" | b"xino=auto" => return true,
            b"xino=off" => return false,
            _ => {}
        }
    }
    crate::host_fs::read("/sys/module/overlay/parameters/xino_auto")
        .is_ok_and(|value| value.trim_ascii() == b"Y")
}

/// The layers of an overlay from its options as the kernel shows them:
/// each lower layer of `lowerdir=` (the mounter's colon-separated list, in
/// which a backslash escapes the next character and an empty entry, "::",
/// begins the data-only layers: `ovl_parse_param_split_lowerdirs`,
/// fs/overlayfs/params.c), each `lowerdir+=` and `datadir+=`, and
/// `upperdir=`, each unescaped as `overlay_workdir_option` unescapes its
/// value. A value the kernel does not write is an error.
fn overlay_layer_paths(options: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut layers = Vec::new();
    for option in options.split(|b| *b == b',') {
        let Some((key, shown)) = option
            .iter()
            .position(|b| *b == b'=')
            .map(|at| (&option[..at], &option[at + 1..]))
        else {
            continue;
        };
        if !matches!(key, b"lowerdir" | b"lowerdir+" | b"datadir+" | b"upperdir") {
            continue;
        }
        let spelled = seq_unescape(shown).ok_or_else(|| {
            format!(
                "the overlay's {} option {:?} is not escaped as the kernel writes it",
                String::from_utf8_lossy(key),
                String::from_utf8_lossy(shown)
            )
        })?;
        if key != b"lowerdir" {
            layers.push(overlay_unescape(&spelled));
            continue;
        }
        let mut entry = Vec::new();
        let mut bytes = spelled.iter();
        while let Some(&byte) = bytes.next() {
            match byte {
                b'\\' => {
                    entry.push(byte);
                    if let Some(&next) = bytes.next() {
                        entry.push(next);
                    }
                }
                b':' => {
                    if !entry.is_empty() {
                        layers.push(overlay_unescape(&entry));
                    }
                    entry.clear();
                }
                _ => entry.push(byte),
            }
        }
        if !entry.is_empty() {
            layers.push(overlay_unescape(&entry));
        }
    }
    Ok(layers)
}

/// `shown` with each `seq_escape` escape (a backslash and three octal
/// digits) replaced by its byte, or `None` for any other backslash, which
/// `seq_escape` never writes since it escapes the backslash itself.
fn seq_unescape(shown: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(shown.len());
    let mut rest = shown;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte != b'\\' {
            bytes.push(byte);
            rest = tail;
            continue;
        }
        let digits = tail.get(..3)?;
        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
            return None;
        }
        let value = digits
            .iter()
            .fold(0_u32, |value, d| value * 8 + u32::from(d - b'0'));
        bytes.push(u8::try_from(value).ok()?);
        rest = &tail[3..];
    }
    Some(bytes)
}

/// `spelled` as overlayfs reads a layer path (`ovl_unescape`): a backslash
/// takes the next byte as it is, and a final backslash is dropped.
fn overlay_unescape(spelled: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(spelled.len());
    let mut bytes = spelled.iter();
    while let Some(&byte) = bytes.next() {
        if byte != b'\\' {
            path.push(byte);
        } else if let Some(&next) = bytes.next() {
            path.push(next);
        }
    }
    path
}

/// The names in a `getdents64` answer (`struct linux_dirent64`: the record
/// length at byte 16, the NUL-terminated name from byte 19), or what is
/// wrong with it.
fn dirent_names(buf: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut names = Vec::new();
    let mut at = 0;
    while at < buf.len() {
        let reclen = buf
            .get(at + 16..at + 18)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
            .ok_or_else(|| format!("a directory entry cut short at byte {at}"))?;
        if reclen < 20 || at + reclen > buf.len() {
            return Err(format!(
                "a directory entry of {reclen} bytes at byte {at} of {}",
                buf.len()
            ));
        }
        let name = &buf[at + 19..at + reclen];
        let len = name
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| format!("a directory entry without its NUL at byte {at}"))?;
        names.push(name[..len].to_vec());
        at += reclen;
    }
    Ok(names)
}

/// The number of an overlayfs temporary name as `ovl_tempname` writes it
/// (`#%x` of an `atomic_t`: `#` and one to eight lowercase hex digits
/// without a leading zero), or `None` for any other name.
fn overlay_temp_number(name: &[u8]) -> Option<u64> {
    let digits = name.strip_prefix(b"#")?;
    if digits.is_empty()
        || digits.len() > 8
        || (digits.len() > 1 && digits[0] == b'0')
        || !digits
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// The overlayfs temporary names in the directory listing `listing`, in the
/// order the host counter gave them (by number: a wrap of the host's 32-bit
/// counter between two of them would swap them), and their numbers: the
/// numbers the run's new names must pass over, since they are written the
/// same way.
fn overlay_temp_names(listing: &[Vec<u8>]) -> (Vec<Vec<u8>>, Vec<u64>) {
    let mut temps: Vec<(u64, Vec<u8>)> = listing
        .iter()
        .filter_map(|name| Some((overlay_temp_number(name)?, name.clone())))
        .collect();
    temps.sort();
    let taken = temps.iter().map(|(number, _)| *number).collect();
    (temps.into_iter().map(|(_, name)| name).collect(), taken)
}

/// The renames that show `temps` (`overlay_temp_names`) under the run's
/// `numbers`, one each, in order: `(old, new)` names.
fn overlay_temp_renames(temps: Vec<Vec<u8>>, numbers: &[u64]) -> Vec<(Vec<u8>, Vec<u8>)> {
    temps
        .into_iter()
        .zip(numbers)
        .map(|(old, number)| (old, format!("#{number:x}").into_bytes()))
        .collect()
}

/// One operand through which a call can read a directory's entries or
/// look a name up in one (`overlay_work_operands`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkOperand {
    /// A descriptor whose directory the call lists (`getdents`).
    Listed(i32),
    /// A path from `dirfd`: each of its components that can be an
    /// overlayfs temporary name is looked up in the directory before it.
    Named { dirfd: i32, path: usize },
    /// A path from `dirfd` whose object the call watches for entry events,
    /// which name the entries (`inotify_add_watch`).
    Watched { dirfd: i32, path: usize },
}

/// Whether a call numbered `sysno` has an operand
/// [`overlay_work_operands`] reads. Reads the number only.
pub(crate) fn may_read_overlay_work(sysno: Sysno) -> bool {
    !overlay_work_operand_slots(sysno).is_empty()
}

/// Where a call numbered `sysno` carries what [`WorkOperand`] describes:
/// `(kind, dirfd argument or None for AT_FDCWD, path or descriptor
/// argument)`. Kind 0 lists, 1 names, 2 watches.
fn overlay_work_operand_slots(sysno: Sysno) -> &'static [(u8, Option<usize>, usize)] {
    match sysno {
        #[cfg(target_arch = "x86_64")]
        Sysno::getdents => &[(0, None, 0)],
        Sysno::getdents64 => &[(0, None, 0)],
        #[cfg(target_arch = "x86_64")]
        Sysno::open
        | Sysno::creat
        | Sysno::stat
        | Sysno::lstat
        | Sysno::access
        | Sysno::readlink
        | Sysno::unlink
        | Sysno::rmdir
        | Sysno::mkdir
        | Sysno::mknod
        | Sysno::chmod
        | Sysno::chown
        | Sysno::lchown
        | Sysno::utime
        | Sysno::utimes => &[(1, None, 0)],
        #[cfg(target_arch = "x86_64")]
        Sysno::rename | Sysno::link => &[(1, None, 0), (1, None, 1)],
        #[cfg(target_arch = "x86_64")]
        Sysno::symlink => &[(1, None, 1)],
        Sysno::truncate
        | Sysno::chdir
        | Sysno::chroot
        | Sysno::statfs
        | Sysno::execve
        | Sysno::getxattr
        | Sysno::lgetxattr
        | Sysno::setxattr
        | Sysno::lsetxattr
        | Sysno::listxattr
        | Sysno::llistxattr
        | Sysno::removexattr
        | Sysno::lremovexattr
        | Sysno::umount2 => &[(1, None, 0)],
        Sysno::openat
        | Sysno::openat2
        | Sysno::newfstatat
        | Sysno::statx
        | Sysno::faccessat
        | Sysno::faccessat2
        | Sysno::readlinkat
        | Sysno::unlinkat
        | Sysno::mkdirat
        | Sysno::mknodat
        | Sysno::fchmodat
        | Sysno::fchmodat2
        | Sysno::fchownat
        | Sysno::utimensat
        | Sysno::futimesat
        | Sysno::execveat
        | Sysno::name_to_handle_at => &[(1, Some(0), 1)],
        Sysno::renameat | Sysno::renameat2 | Sysno::linkat => &[(1, Some(0), 1), (1, Some(2), 3)],
        Sysno::symlinkat => &[(1, Some(1), 2)],
        Sysno::mount => &[(1, None, 0), (1, None, 1)],
        Sysno::inotify_add_watch => &[(2, None, 1)],
        // fanotify_mark(fd, flags, mask, dirfd, pathname): its events can
        // report entry names.
        Sysno::fanotify_mark => &[(2, Some(3), 4)],
        _ => &[],
    }
}

/// The operands of `call` through which it can read a directory's entries
/// or look a name up in one: what `Detcore::refuse_overlay_work_access`
/// checks against the guest overlays' `work` directories.
fn overlay_work_operands(call: &Syscall) -> Vec<WorkOperand> {
    let (sysno, args) = call.into_parts();
    let args = [
        args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
    ];
    overlay_work_operand_slots(sysno)
        .iter()
        .map(|&(kind, dirfd, at)| {
            let dirfd = dirfd.map_or(libc::AT_FDCWD, |slot| args[slot] as i32);
            match kind {
                0 => WorkOperand::Listed(args[at] as i32),
                1 => WorkOperand::Named {
                    dirfd,
                    path: args[at],
                },
                _ => WorkOperand::Watched {
                    dirfd,
                    path: args[at],
                },
            }
        })
        .collect()
}

/// The directories, as paths from the same `dirfd`, in which `path` looks
/// up a component that can be an overlayfs temporary name
/// (`overlay_temp_number`): the path before each such component (`.` for
/// a first component of a relative path, `/` for one of an absolute path).
fn temp_name_parents(path: &[u8]) -> Vec<Vec<u8>> {
    let mut parents = Vec::new();
    let mut at = 0;
    while at < path.len() {
        let end = path[at..]
            .iter()
            .position(|b| *b == b'/')
            .map_or(path.len(), |n| at + n);
        if overlay_temp_number(&path[at..end]).is_some() {
            let parent = match path[..at].iter().rposition(|b| *b != b'/') {
                Some(last) => path[..=last].to_vec(),
                None if path.first() == Some(&b'/') => b"/".to_vec(),
                None => b".".to_vec(),
            };
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        at = end + 1;
    }
    parents
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Refuse by name a guest call that could read an overlayfs temporary
    /// name in the `work` directory of an overlay a guest mounted whose
    /// names Detcore has not presented (`MountRpc::GuardedWorkDirs`): a
    /// listing of it (`getdents`), or a lookup of a name of the temporary
    /// form in it (by any spelling of the directory: it is identified by the
    /// kernel, by device, inode number and birth time), while it holds such
    /// a name; or a watch on it, whose events name the entries made later.
    /// overlayfs names those files from one counter for the whole host
    /// (`ovl_tempname`, fs/overlayfs/dir.c), so they would differ between
    /// runs. A listing or a lookup of a directory that holds none reveals
    /// no such name, and gets Linux's answer: which temporary files exist
    /// follows from the guest's own calls (a whiteout made through the
    /// overlay keeps one), and no other guest task runs meanwhile.
    ///
    /// Refused, not presented under other names: while an overlay is
    /// mounted its work directory is overlayfs's own scratch space (created
    /// mode 000, `ovl_workdir_create`), where it keeps creating and
    /// renaming host-named files, and Linux leaves using an overlay's
    /// underlying directories while it is mounted undefined
    /// (Documentation/filesystems/overlayfs.rst, "Changes to underlying
    /// filesystems"); a translation of every name in both directions would
    /// model overlayfs's private state for programs that depend on
    /// undefined behaviour. Once the model sees the overlay released and
    /// Detcore presented its names, the directory is the guest's ordinary
    /// directory. `None`: the call reads no guarded name.
    ///
    /// Not seen here: a path whose final component is a symlink to a
    /// temporary name in a guarded directory. `symlink(2)` does not resolve
    /// its target, so a guest can make one to a guessed name and learn from
    /// a lookup through it whether the host's counter made that name; seeing
    /// it would take resolving every final symlink of every path call.
    pub(crate) async fn refuse_overlay_work_access<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
    ) -> Option<Result<i64, Error>> {
        // What to identify: (dirfd, path from it, flags, whether the call
        // watches it).
        let mut probes: Vec<(i32, Vec<u8>, i32, bool)> = Vec::new();
        for operand in overlay_work_operands(call) {
            match operand {
                WorkOperand::Listed(fd) => {
                    probes.push((fd, Vec::new(), libc::AT_EMPTY_PATH, false))
                }
                WorkOperand::Named { dirfd, path } => {
                    if let Ok(Some(path)) = Self::guest_string(guest, path) {
                        for parent in temp_name_parents(&path) {
                            probes.push((dirfd, parent, 0, false));
                        }
                    }
                }
                WorkOperand::Watched { dirfd, path } => match Self::guest_string(guest, path) {
                    Ok(Some(path)) if !path.is_empty() => probes.push((dirfd, path, 0, true)),
                    // fanotify_mark with no path marks `dirfd` itself.
                    Ok(None) => probes.push((dirfd, Vec::new(), libc::AT_EMPTY_PATH, true)),
                    _ => {}
                },
            }
        }
        if probes.is_empty() {
            return None;
        }
        let guarded = match crate::tool_global::guest_mounts(guest, MountRpc::GuardedWorkDirs).await
        {
            MountReply::GuardedWorkDirs(guarded) if !guarded.is_empty() => guarded,
            _ => return None,
        };
        // A transient mapping for the lookups, as the mount performer uses
        // (its address never reaches the guest); without one nothing can be
        // identified, which is a refusal by name, never a pass.
        let scratch = match self.map_scratch(guest).await {
            Ok(scratch) => scratch,
            Err(_) => {
                let sysno = call.number();
                return Some(
                    self.refuse_unserviceable_operation_because(
                        guest,
                        sysno,
                        Errno::EPERM,
                        &format!(
                            "{sysno} may read a guest overlay's work directory, and Detcore \
                             could not map the memory to check which directory it reads"
                        ),
                    )
                    .await,
                );
            }
        };
        let mut found = None;
        for (dirfd, path, flags, watched) in probes {
            let Some(identity) = self
                .probe_identity(guest, &scratch, dirfd, &path, flags)
                .await
            else {
                continue;
            };
            let Some((_, why)) = guarded.iter().find(|(work, _)| *work == identity) else {
                continue;
            };
            // A listing or a lookup now reveals a host name only if the
            // directory holds one now: which of overlayfs's temporary files
            // exist follows from the guest's own calls, and no other guest
            // task runs meanwhile. A watch reports entries made later, while
            // the overlay may still make them.
            if watched
                || self
                    .holds_temp_names(guest, &scratch, dirfd, &path, flags)
                    .await
                    .unwrap_or(true)
            {
                found = Some(why.clone());
                break;
            }
        }
        self.unmap_scratch(guest, scratch).await;
        let why = found?;
        let sysno = call.number();
        let reason = format!(
            "{sysno} reads the work directory of an overlay a guest mounted ({why}): overlayfs \
             names its temporary files there from one counter for the whole host (ovl_tempname, \
             fs/overlayfs/dir.c), so they would differ between runs, and Linux leaves using an \
             overlay's underlying directories while it is mounted undefined \
             (Documentation/filesystems/overlayfs.rst)"
        );
        crate::detlog!(
            "[mounts] {} refused: it reads a guarded overlay work directory",
            sysno
        );
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!(
                "[dtid {}] {reason} (named refusal; with --allow-unsupported-syscalls the guest \
                 receives EPERM)",
                guest.thread_state().dettid
            ),
        );
        Some(
            self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
                .await,
        )
    }

    /// Whether the directory `path` names from `dirfd` (itself, with
    /// `AT_EMPTY_PATH` in `flags`) holds a name of overlayfs's temporary form
    /// (`overlay_temp_number`), read with Detcore's own descriptor; `Err`
    /// when it cannot be read, which the caller takes as holding one.
    async fn holds_temp_names<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        dirfd: i32,
        path: &[u8],
        flags: i32,
    ) -> Result<bool, ()> {
        const DIRENT_LEN: usize = 32 * 1024;
        let path: &[u8] = if flags & libc::AT_EMPTY_PATH != 0 {
            b"."
        } else {
            path
        };
        Self::stage_path(guest, scratch, PATH_OFFSET, PATH_LEN, path).map_err(|_| ())?;
        let fd = guest
            .inject_with_retry(raw(
                Sysno::openat,
                [
                    dirfd as usize,
                    scratch.at(PATH_OFFSET),
                    (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as usize,
                    0,
                    0,
                    0,
                ],
            ))
            .await
            .map_err(|_| ())? as usize;
        let mut holds = Ok(false);
        loop {
            let n = match guest
                .inject_with_retry(raw(
                    Sysno::getdents64,
                    [fd, scratch.at(STATMOUNT_OFFSET), DIRENT_LEN, 0, 0, 0],
                ))
                .await
            {
                Ok(n) => n as usize,
                Err(_) => {
                    holds = Err(());
                    break;
                }
            };
            if n == 0 {
                break;
            }
            let mut buf = vec![0_u8; n];
            let names = guest
                .memory()
                .read_exact(scratch.addr(STATMOUNT_OFFSET), &mut buf)
                .map_err(|_| ())
                .and_then(|()| dirent_names(&buf).map_err(|_| ()));
            match names {
                Ok(names) if names.iter().any(|name| overlay_temp_number(name).is_some()) => {
                    holds = Ok(true);
                    break;
                }
                Ok(_) => {}
                Err(()) => {
                    holds = Err(());
                    break;
                }
            }
        }
        let _ = guest
            .inject_with_retry(raw(Sysno::close, [fd, 0, 0, 0, 0, 0]))
            .await;
        holds
    }

    /// The identity of what `path` names from `dirfd` (with `flags`, for
    /// `statx`), or `None` when it cannot be read: a lookup that fails
    /// reads nothing.
    async fn probe_identity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        scratch: &Scratch,
        dirfd: i32,
        path: &[u8],
        flags: i32,
    ) -> Option<DirIdentity> {
        Self::stage_path(guest, scratch, PATH_OFFSET, PATH_LEN, path).ok()?;
        match self
            .statx_identity(guest, scratch, dirfd as usize, PATH_OFFSET, flags)
            .await
        {
            Ok(Ok((identity, _, _))) => Some(identity),
            _ => None,
        }
    }
}

/// Whether the guest-mount handling owns `sysno`: the mount family Detcore
/// models through the mount model. (The new mount API answers `ENOSYS` in
/// `syscalls::namespace_refusal`.)
pub(crate) const fn is_guest_mount_call(sysno: Sysno) -> bool {
    matches!(sysno, Sysno::mount | Sysno::umount2 | Sysno::pivot_root)
}

impl<T: RecordOrReplay> Detcore<T> {
    fn guest_string<G: Guest<Self>>(guest: &G, ptr: usize) -> Result<Option<Vec<u8>>, Errno> {
        if ptr == 0 {
            return Ok(None);
        }
        let addr = Addr::from_raw(ptr).ok_or(Errno::EFAULT)?;
        Ok(Some(guest.memory().read_cstring(addr)?.into_bytes()))
    }

    /// The guest's own pointers for the operands the model asks to identify
    /// (`linux_ns_model::Request::operands`), each with its follow rule.
    /// `pointers` are the call's first two arguments: mount's source and
    /// target, umount2's target, pivot_root's new root and old root.
    fn operand_pointers(op: &MountOp, pointers: [usize; 2]) -> Vec<(usize, bool)> {
        use linux_ns_model::OperandRole;
        let request = crate::guest_mounts::request_of(op, linux_ns_model::NsId(0));
        request
            .operands()
            .iter()
            .map(|operand| {
                let pointer = match (op, operand.role) {
                    (MountOp::Mount { .. }, OperandRole::Source) => pointers[0],
                    (MountOp::Mount { .. }, _) => pointers[1],
                    (MountOp::PivotRoot { .. }, OperandRole::PutOld) => pointers[1],
                    _ => pointers[0],
                };
                (
                    pointer,
                    operand.follow == linux_ns_model::Follow::FollowFinal,
                )
            })
            .collect()
    }

    /// Handle one call [`is_guest_mount_call`] owns, or an `unshare` with
    /// `CLONE_NEWNS`.
    pub(crate) async fn handle_guest_mount_call<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let (sysno, args) = call.into_parts();
        match sysno {
            Sysno::mount => {
                let target = match Self::guest_string(guest, args.arg1) {
                    Ok(Some(target)) => target,
                    Ok(None) | Err(_) => return Err(Errno::EFAULT.into()),
                };
                let source = Self::guest_string(guest, args.arg0)?;
                let fstype = Self::guest_string(guest, args.arg2)?;
                let flags = args.arg3 as u64;
                let mut effective = flags;
                if effective & MS_MGC_MSK == MS_MGC_VAL {
                    effective &= !MS_MGC_MSK;
                }
                // The data argument matters only to a call that creates or
                // reconfigures a filesystem; Linux ignores it otherwise.
                let ignores_data = effective & linux_ns_model::MS_REMOUNT == 0
                    && effective
                        & (linux_ns_model::MS_BIND
                            | linux_ns_model::MS_MOVE
                            | linux_ns_model::MS_SHARED
                            | linux_ns_model::MS_PRIVATE
                            | linux_ns_model::MS_SLAVE
                            | linux_ns_model::MS_UNBINDABLE)
                        != 0;
                let data = if ignores_data {
                    None
                } else {
                    Self::guest_string(guest, args.arg4)?
                };
                let op = MountOp::Mount {
                    source,
                    target,
                    fstype,
                    flags,
                    data,
                };
                let paths = Self::operand_pointers(&op, [args.arg0, args.arg1]);
                self.guest_mount_transition(guest, call, op, &paths).await
            }
            Sysno::umount2 => {
                let target = match Self::guest_string(guest, args.arg0) {
                    Ok(Some(target)) => target,
                    Ok(None) | Err(_) => return Err(Errno::EFAULT.into()),
                };
                let flags = args.arg1 as u64;
                let op = MountOp::Umount { target, flags };
                let paths = Self::operand_pointers(&op, [args.arg0, 0]);
                self.guest_mount_transition(guest, call, op, &paths).await
            }
            Sysno::pivot_root => {
                let new_root = match Self::guest_string(guest, args.arg0) {
                    Ok(Some(path)) => path,
                    Ok(None) | Err(_) => return Err(Errno::EFAULT.into()),
                };
                let put_old = match Self::guest_string(guest, args.arg1) {
                    Ok(Some(path)) => path,
                    Ok(None) | Err(_) => return Err(Errno::EFAULT.into()),
                };
                let op = MountOp::PivotRoot { new_root, put_old };
                let paths = Self::operand_pointers(&op, [args.arg0, args.arg1]);
                self.guest_mount_transition(guest, call, op, &paths).await
            }
            Sysno::unshare => {
                self.handle_unshare_mount_ns(guest, call, args.arg0 as u64)
                    .await
            }
            // The new mount API: ENOSYS, as a kernel built without it answers
            // (plan section 2.2), so util-linux falls back to `mount(2)`.
            _ => Err(Errno::ENOSYS.into()),
        }
    }

    /// `unshare(2)` with `CLONE_NEWNS` (step E): the mount namespace through
    /// the model, the other namespace flags through their own handling
    /// (`unshare_namespaces`), and one real `unshare` of every flag the
    /// kernel performs, as Linux applies them together
    /// ([`newns_performed_flags`]): the guest's mask less the UTS bit, which
    /// Detcore keeps alone on every backend.
    async fn handle_unshare_mount_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        flags: u64,
    ) -> Result<i64, Error> {
        use crate::syscall_classification::UnshareAnswer;
        if crate::syscall_classification::unshare_answer(flags) == UnshareAnswer::Invalid {
            return Err(Errno::EINVAL.into());
        }
        let rest = flags & !(CLONE_NEWNS | OTHER_NAMESPACE_FLAGS | NEWNS_COMPANION_FLAGS);
        if rest != 0 {
            return self
                .refuse_mount_by_name(
                    guest,
                    call,
                    "unsharing CLONE_NEWNS together with CLONE_FILES, CLONE_THREAD, \
                     CLONE_SIGHAND or CLONE_VM is not modeled",
                )
                .await;
        }
        // The other namespace flags (CLONE_FS is implied by CLONE_NEWNS, so it
        // is not theirs to refuse).
        let plan = self
            .decide_other_namespaces(guest, flags & !NEWNS_COMPANION_FLAGS)
            .await?;
        let performed_flags = newns_performed_flags(plan.performed_flags(), flags);
        let performed = if performed_flags == flags {
            call
        } else {
            Syscall::from_raw(
                Sysno::unshare,
                SyscallArgs::new(performed_flags as usize, 0, 0, 0, 0, 0),
            )
        };
        let result = self
            .guest_mount_transition_performing(
                guest,
                call,
                performed,
                MountOp::UnshareMountNs { flags },
                &[],
            )
            .await;
        self.commit_other_namespaces(guest, plan, &result, None)
            .await?;
        result
    }
}

/// The mask the one real `unshare` of an `unshare(flags)` with `CLONE_NEWNS`
/// performs: the other-namespace plan's (`OtherNsPlan::performed_flags`,
/// the guest's mask less the bits Detcore performs itself, the UTS bit), with
/// `CLONE_NEWNS` and the companion bits the guest asked for. The model is
/// still told the guest's whole mask (`MountOp::UnshareMountNs`). Before,
/// the guest's whole mask was performed, so `CLONE_NEWUTS` reached the
/// kernel, against the rule that a guest never changes the kernel's UTS
/// namespace (cold review of 98cefe1d, item 4 finding 1).
fn newns_performed_flags(plan_performed: u64, flags: u64) -> u64 {
    plan_performed | CLONE_NEWNS | (flags & NEWNS_COMPANION_FLAGS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real `unshare` of a mask with `CLONE_NEWNS` performs the mount
    /// namespace, the kinds the kernel holds and the companion bits, and
    /// never `CLONE_NEWUTS`, which Detcore keeps alone on every backend.
    /// The input is what the other-namespace plan performs for the mask
    /// (the guest's, less the companions, less the virtual bits). crun's
    /// combined unshare is the case the review named; before, the guest's
    /// whole mask was performed.
    #[test]
    fn an_unshare_with_clone_newns_never_performs_the_uts_bit() {
        use crate::syscalls::unshare_namespaces::VIRTUAL_NAMESPACE_FLAGS;
        let ns = |flags: libc::c_int| flags as u64;
        let crun = ns(libc::CLONE_NEWNS
            | libc::CLONE_NEWUTS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNET
            | libc::CLONE_NEWCGROUP);
        for flags in [
            crun,
            crun | ns(libc::CLONE_NEWUSER),
            ns(libc::CLONE_NEWNS | libc::CLONE_NEWUTS),
            ns(libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_FS | libc::CLONE_SYSVSEM),
            ns(libc::CLONE_NEWNS),
            ns(libc::CLONE_NEWNS | libc::CLONE_NEWPID),
        ] {
            let plan_performed = (flags & !NEWNS_COMPANION_FLAGS) & !VIRTUAL_NAMESPACE_FLAGS;
            let performed = newns_performed_flags(plan_performed, flags);
            assert_eq!(performed & ns(libc::CLONE_NEWUTS), 0, "{flags:#x}");
            assert_eq!(
                performed,
                flags & !ns(libc::CLONE_NEWUTS),
                "{flags:#x}: everything else is the guest's own mask"
            );
        }
    }

    #[test]
    fn an_overlay_work_directory_is_read_as_the_kernel_writes_it() {
        // As kernel 7.1 shows an overlay mounted with the mount data
        // `workdir=/t/w\,x y`: `seq_escape`'s octal escapes over the
        // mounter's own backslash escape.
        let options = br"lowerdir=/t/lo,upperdir=/t/up,workdir=/t/w\134\054x\040y,redirect_dir=nofollow,uuid=null";
        assert_eq!(
            overlay_workdir_option(options),
            Ok(Some(b"/t/w,x y".to_vec()))
        );
        // As the new mount API sets it, with nothing escaped by the mounter.
        assert_eq!(
            overlay_workdir_option(br"lowerdir=/l,upperdir=/u,workdir=/w\054x\011y\012z"),
            Ok(Some(b"/w,x\ty\nz".to_vec()))
        );
        // A backslash in the path, escaped by the mounter.
        assert_eq!(
            overlay_workdir_option(br"upperdir=/u,workdir=/a\134\134b,index=off"),
            Ok(Some(br"/a\b".to_vec()))
        );
        // podman's form.
        assert_eq!(
            overlay_workdir_option(
                b"lowerdir=/s/l/A:/s/l/B,upperdir=/s/o/diff,workdir=/s/o/work,userxattr"
            ),
            Ok(Some(b"/s/o/work".to_vec()))
        );
        // Without an upper layer an overlay has no work directory.
        assert_eq!(
            overlay_workdir_option(b"lowerdir=/a:/b,redirect_dir=nofollow"),
            Ok(None)
        );
        // What the kernel does not write, and an empty value, are errors.
        assert!(overlay_workdir_option(br"upperdir=/u,workdir=/w\,x").is_err());
        assert!(overlay_workdir_option(br"upperdir=/u,workdir=/w\12").is_err());
        assert!(overlay_workdir_option(br"upperdir=/u,workdir=/w\400").is_err());
        assert!(overlay_workdir_option(b"upperdir=/u,workdir=").is_err());
        // A relative path is the mounter's spelling, resolved from its working
        // directory right after the mount (`Detcore::track_new_overlay`), as
        // the kernel resolved it.
        assert_eq!(
            overlay_workdir_option(b"upperdir=u,workdir=w"),
            Ok(Some(b"w".to_vec()))
        );
    }

    #[test]
    fn only_overlay_temporary_names_have_a_number() {
        assert_eq!(overlay_temp_number(b"#369"), Some(0x369));
        assert_eq!(overlay_temp_number(b"#0"), Some(0));
        assert_eq!(overlay_temp_number(b"#80000000"), Some(0x8000_0000));
        assert_eq!(overlay_temp_number(b"#ffffffff"), Some(0xffff_ffff));
        assert_eq!(overlay_temp_number(b"#"), None);
        assert_eq!(overlay_temp_number(b"#36G"), None);
        assert_eq!(overlay_temp_number(b"#ABC"), None);
        assert_eq!(overlay_temp_number(b"#0369"), None);
        assert_eq!(overlay_temp_number(b"#100000000"), None);
        assert_eq!(overlay_temp_number(b"work"), None);
        assert_eq!(overlay_temp_number(b"x#1"), None);
    }

    /// One `struct linux_dirent64` record for `name`, padded to 8 bytes.
    fn dirent(ino: u64, name: &[u8]) -> Vec<u8> {
        let reclen = (19 + name.len() + 1).next_multiple_of(8);
        let mut record = vec![0_u8; reclen];
        record[0..8].copy_from_slice(&ino.to_le_bytes());
        record[8..16].copy_from_slice(&(ino + 1).to_le_bytes());
        record[16..18].copy_from_slice(&u16::try_from(reclen).unwrap().to_le_bytes());
        record[18] = libc::DT_REG;
        record[19..19 + name.len()].copy_from_slice(name);
        record
    }

    #[test]
    fn an_unmounted_overlays_temporary_names_are_renamed_in_counter_order() {
        // A work directory as getdents64 lists it: the host counter's names
        // in the filesystem's order, beside names that are not the kernel's.
        let listing_bytes: Vec<u8> = [
            &b"."[..],
            b"..",
            b"#38d",
            b"index",
            b"#369",
            b"#80000001",
            b"#0369",
            b"#ABC",
        ]
        .iter()
        .enumerate()
        .flat_map(|(ino, name)| dirent(ino as u64 + 100, name))
        .collect();
        let listing = dirent_names(&listing_bytes).unwrap();
        assert_eq!(listing.len(), 8);
        assert_eq!(listing[2], b"#38d".to_vec());
        let (temps, taken) = overlay_temp_names(&listing);
        assert_eq!(
            temps,
            vec![b"#369".to_vec(), b"#38d".to_vec(), b"#80000001".to_vec()]
        );
        assert_eq!(taken, vec![0x369, 0x38d, 0x8000_0001]);
        // The run's numbers, drawn passing over the taken ones
        // (`GuestMountState`'s sequence: 0x8000_0001 is skipped).
        let renames = overlay_temp_renames(temps, &[0x8000_0000, 0x8000_0002, 0x8000_0003]);
        assert_eq!(
            renames,
            vec![
                (b"#369".to_vec(), b"#80000000".to_vec()),
                (b"#38d".to_vec(), b"#80000002".to_vec()),
                (b"#80000001".to_vec(), b"#80000003".to_vec()),
            ]
        );
        // No new name is one the directory holds while the renames run.
        for (_, new) in &renames {
            assert!(!listing.contains(new));
        }
        // An answer cut short, or a record without its NUL, is an error.
        assert!(dirent_names(&listing_bytes[..listing_bytes.len() - 3]).is_err());
        let mut unterminated = dirent(1, b"abcd");
        let len = unterminated.len();
        unterminated[19..len].fill(b'x');
        assert!(dirent_names(&unterminated).is_err());
        assert_eq!(dirent_names(&[]), Ok(Vec::new()));
    }

    #[test]
    fn temporary_name_lookups_are_found_in_every_component() {
        let parents = |path: &[u8]| -> Vec<Vec<u8>> { temp_name_parents(path) };
        assert_eq!(parents(b"#5"), vec![b".".to_vec()]);
        assert_eq!(parents(b"#5/"), vec![b".".to_vec()]);
        assert_eq!(parents(b"/#5"), vec![b"/".to_vec()]);
        assert_eq!(parents(b"/w/work/#38d"), vec![b"/w/work".to_vec()]);
        assert_eq!(parents(b"w//work//#38d"), vec![b"w//work".to_vec()]);
        // A component that is looked up, then left: still looked up.
        assert_eq!(parents(b"work/#5/.."), vec![b"work".to_vec()]);
        assert_eq!(parents(b"a/#1/#2/x"), vec![b"a".to_vec(), b"a/#1".to_vec()]);
        // Not overlayfs's names.
        assert!(parents(b"/w/work/#0369").is_empty());
        assert!(parents(b"/w/work/x#1").is_empty());
        assert!(parents(b"").is_empty());
    }

    #[test]
    fn the_operands_that_can_read_a_work_directory() {
        let call = |sysno: Sysno, args: [usize; 6]| raw(sysno, args);
        assert_eq!(
            overlay_work_operands(&call(Sysno::getdents64, [7, 0x1000, 4096, 0, 0, 0])),
            vec![WorkOperand::Listed(7)]
        );
        assert_eq!(
            overlay_work_operands(&call(Sysno::openat, [5, 0x2000, 0, 0, 0, 0])),
            vec![WorkOperand::Named {
                dirfd: 5,
                path: 0x2000
            }]
        );
        assert_eq!(
            overlay_work_operands(&call(Sysno::renameat2, [5, 0x2000, 6, 0x3000, 0, 0])),
            vec![
                WorkOperand::Named {
                    dirfd: 5,
                    path: 0x2000
                },
                WorkOperand::Named {
                    dirfd: 6,
                    path: 0x3000
                }
            ]
        );
        assert_eq!(
            overlay_work_operands(&call(Sysno::inotify_add_watch, [3, 0x2000, 2, 0, 0, 0])),
            vec![WorkOperand::Watched {
                dirfd: libc::AT_FDCWD,
                path: 0x2000
            }]
        );
        assert!(!may_read_overlay_work(Sysno::read));
        assert!(may_read_overlay_work(Sysno::getdents64));
        assert!(may_read_overlay_work(Sysno::newfstatat));
    }

    #[test]
    fn a_new_overlay_is_a_mount_of_type_overlay_that_makes_a_filesystem() {
        let mount = |fstype: &[u8], flags: u64| MountOp::Mount {
            source: Some(b"overlay".to_vec()),
            target: b"/m".to_vec(),
            fstype: Some(fstype.to_vec()),
            flags,
            data: None,
        };
        assert!(is_new_overlay(&mount(b"overlay", 0)));
        assert!(is_new_overlay(&mount(
            b"overlay",
            linux_ns_model::MS_NOSUID
        )));
        assert!(!is_new_overlay(&mount(
            b"overlay",
            linux_ns_model::MS_REMOUNT
        )));
        assert!(!is_new_overlay(&mount(b"overlay", linux_ns_model::MS_BIND)));
        assert!(!is_new_overlay(&mount(
            b"overlay",
            linux_ns_model::MS_PRIVATE
        )));
        assert!(!is_new_overlay(&mount(b"tmpfs", 0)));
    }

    #[test]
    fn a_statx_answer_gives_the_directory_identity() {
        let mut stx = [0_u8; 256];
        stx[0..4].copy_from_slice(&(0x1_u32 | 0x100 | 0x800 | 0x4000).to_le_bytes());
        stx[28..30].copy_from_slice(&(libc::S_IFDIR as u16).to_le_bytes());
        stx[32..40].copy_from_slice(&4242_u64.to_le_bytes());
        stx[80..88].copy_from_slice(&1_700_000_000_i64.to_le_bytes());
        stx[88..92].copy_from_slice(&5_u32.to_le_bytes());
        stx[136..140].copy_from_slice(&8_u32.to_le_bytes());
        stx[140..144].copy_from_slice(&1_u32.to_le_bytes());
        stx[144..152].copy_from_slice(&99_u64.to_le_bytes());
        let (identity, mode, mount) = statx_dir_identity(&stx);
        assert_eq!(
            identity,
            DirIdentity {
                dev: libc::makedev(8, 1),
                ino: 4242,
                btime: Some((1_700_000_000, 5)),
            }
        );
        assert_eq!(WireFileType::from_mode(mode), WireFileType::Directory);
        assert_eq!(mount, 99);
        // Without STATX_BTIME in the answer's mask there is no birth time.
        stx[0..4].copy_from_slice(&(0x1_u32 | 0x100).to_le_bytes());
        assert_eq!(statx_dir_identity(&stx).0.btime, None);
    }

    /// A thread whose injected calls answer from a script, for the rename
    /// steps of `rename_overlay_temp_names`: `getdents64` lists `listing`
    /// once (into the guest's buffer, which is this process's memory), the
    /// run's sequence answers `numbers`, and `renameat2` fails with `rename`;
    /// and for an operand's identification, `statx` fails with `statx`, with
    /// the provider's typed refusal `refusal`.
    struct RenameGuest {
        config: crate::Config,
        thread: crate::ThreadState<()>,
        listing: std::sync::Mutex<Option<Vec<u8>>>,
        numbers: Vec<u64>,
        rename: Errno,
        renames: std::sync::Mutex<Vec<(Vec<u8>, Vec<u8>)>>,
        statx: Errno,
        refusal: Option<reverie::UnsupportedRefusal>,
        /// The answers to `GlobalRequest::ExitTeardownsPending`, in turn
        /// (`false` once they run out), and how many were asked.
        teardowns: std::sync::Mutex<std::collections::VecDeque<bool>>,
        teardown_queries: std::sync::atomic::AtomicUsize,
        /// Where set, the guest-mount model's requests are kept (their debug
        /// form) and answered `Seeded`, and an injected `mmap` or `munmap`
        /// is this process's own: for the exit reconcile's reading.
        mount_requests: Option<std::sync::Mutex<Vec<String>>>,
    }

    impl RenameGuest {
        fn new(config: crate::Config) -> Self {
            let mut thread =
                crate::ThreadState::new(detcore_model::pid::DetPid::from_raw(4343), &config, ());
            thread.detpid = Some(detcore_model::pid::DetPid::from_raw(4343));
            Self {
                config,
                thread,
                listing: std::sync::Mutex::new(None),
                numbers: Vec::new(),
                rename: Errno::EIO,
                renames: std::sync::Mutex::new(Vec::new()),
                statx: Errno::EIO,
                refusal: None,
                teardowns: std::sync::Mutex::new(std::collections::VecDeque::new()),
                teardown_queries: std::sync::atomic::AtomicUsize::new(0),
                mount_requests: None,
            }
        }
    }

    #[reverie::tool]
    impl reverie::GlobalRPC<crate::GlobalState> for RenameGuest {
        async fn send_rpc(
            &self,
            message: <crate::GlobalState as reverie::GlobalTool>::Request,
        ) -> <crate::GlobalState as reverie::GlobalTool>::Response {
            match message.2 {
                crate::tool_global::GlobalRequest::GuestMounts(rpc)
                    if matches!(*rpc, MountRpc::ReserveOverlayTempNames { .. }) =>
                {
                    (
                        None,
                        crate::tool_global::GlobalResponse::GuestMounts(Box::new(
                            MountReply::OverlayTempNames {
                                numbers: self.numbers.clone(),
                            },
                        )),
                    )
                }
                crate::tool_global::GlobalRequest::ExitTeardownsPending => {
                    self.teardown_queries
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let pending = self.teardowns.lock().unwrap().pop_front().unwrap_or(false);
                    (
                        None,
                        crate::tool_global::GlobalResponse::ExitTeardownsPending(pending),
                    )
                }
                crate::tool_global::GlobalRequest::GuestMounts(rpc)
                    if self.mount_requests.is_some() =>
                {
                    self.mount_requests
                        .as_ref()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .push(format!("{rpc:?}"));
                    (
                        None,
                        crate::tool_global::GlobalResponse::GuestMounts(Box::new(
                            MountReply::Seeded,
                        )),
                    )
                }
                other => panic!("an unexpected RPC: {other:?}"),
            }
        }
        fn config(&self) -> &crate::Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore<crate::record_or_replay::NoopTool>> for RenameGuest {
        type Memory = reverie::syscalls::LocalMemory;
        type Stack = crate::syscall_hot_path_tests::UnusedStack;
        fn pid(&self) -> reverie::Pid {
            reverie::Pid::from_raw(4343)
        }
        fn tid(&self) -> reverie::Pid {
            reverie::Pid::from_raw(4343)
        }
        fn ppid(&self) -> Option<reverie::Pid> {
            None
        }
        fn memory(&self) -> reverie::syscalls::LocalMemory {
            reverie::syscalls::LocalMemory::new()
        }
        fn thread_state(&self) -> &crate::ThreadState<()> {
            &self.thread
        }
        fn thread_state_mut(&mut self) -> &mut crate::ThreadState<()> {
            &mut self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("no registers")
        }
        async fn stack(&mut self) -> crate::syscall_hot_path_tests::UnusedStack {
            panic!("no scratch stack")
        }
        async fn daemonize(&mut self) {
            panic!("no daemonizing")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            let (sysno, args) = call.into_parts();
            match sysno {
                Sysno::getdents64 => match self.listing.lock().unwrap().take() {
                    Some(listing) => {
                        // SAFETY: the buffer is the test's own scratch, at
                        // least as long as the count passed.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                listing.as_ptr(),
                                args.arg1 as *mut u8,
                                listing.len(),
                            );
                        }
                        Ok(listing.len() as i64)
                    }
                    None => Ok(0),
                },
                Sysno::renameat2 => {
                    // SAFETY: both names are NUL-terminated in the scratch.
                    let name = |at: usize| unsafe {
                        std::ffi::CStr::from_ptr(at as *const libc::c_char)
                            .to_bytes()
                            .to_vec()
                    };
                    self.renames
                        .lock()
                        .unwrap()
                        .push((name(args.arg1), name(args.arg3)));
                    Err(self.rename)
                }
                Sysno::statx => Err(self.statx),
                // SAFETY: an anonymous mapping, and its unmapping, of this
                // process's own memory, standing for the guest's.
                Sysno::mmap if self.mount_requests.is_some() => Errno::result(unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        args.arg1,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    ) as i64
                }),
                Sysno::munmap if self.mount_requests.is_some() => Errno::result(unsafe {
                    libc::munmap(args.arg0 as *mut libc::c_void, args.arg1) as i64
                }),
                other => panic!("an unexpected injection: {other:?}"),
            }
        }
        async fn inject_with_purpose<S: SyscallInfo>(
            &mut self,
            call: S,
            _purpose: reverie::InjectionPurpose,
        ) -> Result<i64, Error> {
            self.inject(call).await.map_err(Error::from)
        }
        async fn inject_restartable<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            self.inject(call).await
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _call: S) -> reverie::Never {
            panic!("no tail injection")
        }
        fn injected_syscalls(&self) -> Option<u64> {
            None
        }
        fn pidfd_self_spelling(&self) -> reverie::PidfdSelfSpelling {
            reverie::PidfdSelfSpelling::Unknown
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("no clock")
        }
        fn take_unsupported_refusal(&mut self) -> Option<reverie::UnsupportedRefusal> {
            self.refusal.take()
        }
    }

    /// An operand on procfs is found again in the tool's own view only as the
    /// object the provider named. In this test's own view, `/proc/sys` is
    /// found below the root of `/proc`'s mount with the path the kernel names
    /// for it, and `/proc` as that mount's root. A different mount, device,
    /// type or root flag in the named object finds nothing.
    #[test]
    fn a_procfs_operand_is_found_again_only_as_the_named_object() {
        let named = |path: &std::ffi::CStr| {
            let mut status = std::mem::MaybeUninit::<libc::statx>::zeroed();
            // SAFETY: a NUL-terminated path and one writable statx, read only
            // on success.
            let result = unsafe {
                libc::statx(
                    libc::AT_FDCWD,
                    path.as_ptr(),
                    0,
                    libc::STATX_TYPE | libc::STATX_MNT_ID_UNIQUE,
                    status.as_mut_ptr(),
                )
            };
            assert_eq!(result, 0);
            // SAFETY: statx succeeded.
            let status = unsafe { status.assume_init() };
            reverie::RefusedObject::new(
                libc::makedev(status.stx_dev_major, status.stx_dev_minor),
                u32::from(status.stx_mode),
                Some(status.stx_mnt_id),
                status.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0,
            )
        };
        let sys = named(c"/proc/sys");
        let fact = procfs_object_in_tool_view(std::path::Path::new("/proc/sys"), true, &sys)
            .expect("/proc/sys is the named object");
        assert_eq!(fact.kernel_mount_id, sys.mount_id.unwrap());
        assert_eq!(fact.path, b"/proc/sys".to_vec());
        assert_eq!(fact.file_type, WireFileType::Directory);
        assert!(!fact.is_mount_root);
        let proc_root = named(c"/proc");
        let fact = procfs_object_in_tool_view(std::path::Path::new("/proc"), true, &proc_root)
            .expect("/proc is the named object");
        assert!(fact.is_mount_root);
        assert_eq!(fact.path, b"/".to_vec());
        let other = |device, mode, mount_id, mount_root| {
            reverie::RefusedObject::new(device, mode, mount_id, mount_root)
        };
        for object in [
            other(sys.device, sys.mode, Some(sys.mount_id.unwrap() + 1), false),
            other(sys.device + 1, sys.mode, sys.mount_id, false),
            other(sys.device, libc::S_IFREG | 0o444, sys.mount_id, false),
            other(sys.device, sys.mode, sys.mount_id, true),
            other(sys.device, sys.mode, None, false),
        ] {
            assert_eq!(
                procfs_object_in_tool_view(std::path::Path::new("/proc/sys"), true, &object),
                None,
                "{object:?}"
            );
        }
    }

    /// A declined operand that is the root of a mount of the run's own
    /// procfs is identified from the object the provider's refusal names:
    /// its mount, its type, the root of that mount, and no path. Every
    /// other declined operand is not, and is refused by name: one below a
    /// mount's root, one on another procfs instance, one whose mount the
    /// provider could not name, one with no object named, and a refusal of
    /// another operation.
    #[test]
    fn a_declined_operand_at_the_root_of_the_runs_procfs_is_identified() {
        const RUN_PROCFS: u64 = 0x16;
        let declined = |operation, object| {
            let refusal = reverie::UnsupportedRefusal::new(
                operation,
                Errno::EACCES,
                "the provider's diagnostic",
            );
            match object {
                Some(object) => refusal.with_object(object),
                None => refusal,
            }
        };
        let object = |device, mount_id, mount_root| {
            Some(reverie::RefusedObject::new(
                device,
                libc::S_IFDIR | 0o555,
                mount_id,
                mount_root,
            ))
        };
        let procfs = reverie::UnsupportedOperation::Procfs;
        let fact = served_procfs_root(
            &declined(procfs, object(RUN_PROCFS, Some(41), true)),
            Some(RUN_PROCFS),
            true,
        )
        .expect("the root of the run's procfs is identified");
        assert_eq!(fact.kernel_mount_id, 41);
        assert_eq!(fact.path, b"/".to_vec());
        assert_eq!(fact.file_type, WireFileType::Directory);
        assert!(fact.is_mount_root);
        assert!(!fact.final_is_symlink);
        for (refusal, run_procfs) in [
            (
                declined(procfs, object(RUN_PROCFS, Some(41), false)),
                Some(RUN_PROCFS),
            ),
            (
                declined(procfs, object(0x17, Some(41), true)),
                Some(RUN_PROCFS),
            ),
            (declined(procfs, object(RUN_PROCFS, Some(41), true)), None),
            (
                declined(procfs, object(RUN_PROCFS, None, true)),
                Some(RUN_PROCFS),
            ),
            (declined(procfs, None), Some(RUN_PROCFS)),
            (
                declined(
                    reverie::UnsupportedOperation::ChangedRoot,
                    object(RUN_PROCFS, Some(41), true),
                ),
                Some(RUN_PROCFS),
            ),
        ] {
            assert_eq!(
                served_procfs_root(&refusal, run_procfs, true),
                None,
                "{refusal:?} with the run's procfs {run_procfs:?}"
            );
        }
    }

    /// An operand lookup the Linux provider answers with an errno it names
    /// as its own refusal (a typed refusal of that errno, as KVM's LinuxEmu
    /// gives for a lookup that reaches procfs) is refused by name with the
    /// provider's diagnostic; the same errno with no refusal, or with a
    /// refusal of another errno, is Linux's answer, which the guest receives.
    #[test]
    fn an_operand_lookup_the_provider_declines_is_refused_by_name() {
        let config = crate::Config::default();
        let tool: Detcore<crate::record_or_replay::NoopTool> =
            <Detcore<crate::record_or_replay::NoopTool> as reverie::Tool>::new(
                reverie::Pid::from_raw(4343),
                &config,
            );
        let refusal = |errno| {
            reverie::UnsupportedRefusal::new(
                reverie::UnsupportedOperation::Procfs,
                errno,
                "the provider's diagnostic",
            )
        };
        for (refusal, declined) in [
            (Some(refusal(Errno::EACCES)), true),
            (None, false),
            (Some(refusal(Errno::ENOSYS)), false),
        ] {
            let mut thread =
                crate::ThreadState::new(detcore_model::pid::DetPid::from_raw(4343), &config, ());
            thread.detpid = Some(detcore_model::pid::DetPid::from_raw(4343));
            let mut guest = RenameGuest {
                config: config.clone(),
                thread,
                listing: std::sync::Mutex::new(None),
                numbers: Vec::new(),
                rename: Errno::EIO,
                renames: std::sync::Mutex::new(Vec::new()),
                statx: Errno::EACCES,
                refusal,
                teardowns: std::sync::Mutex::new(std::collections::VecDeque::new()),
                teardown_queries: std::sync::atomic::AtomicUsize::new(0),
                mount_requests: None,
            };
            let memory = vec![0_u8; SCRATCH_LEN];
            let scratch = Scratch {
                base: memory.as_ptr() as usize,
            };
            let path = b"/proc\0";
            let result = futures::executor::block_on(tool.identify(
                &mut guest,
                &scratch,
                path.as_ptr() as usize,
                true,
            ));
            match (result, declined) {
                (Err(PerformerFailure::Declined(call, diagnostic)), true) => {
                    assert_eq!((call, diagnostic), ("statx", "the provider's diagnostic"));
                }
                (Ok(Err(Errno::EACCES)), false) => {}
                (other, _) => panic!("declined={declined}: {other:?}"),
            }
        }
    }

    /// The exit reconcile of the guest's first process, whose reading of its
    /// mount namespace fails (fault injected: the `statx` of its root
    /// answers `EPERM`), tells the model why it was not taken, which the
    /// run's summary then records (delta review, seat A M1): never a
    /// reading passed over in silence.
    #[test]
    fn an_exit_reconcile_whose_reading_fails_is_recorded_as_not_taken() {
        let config = crate::Config {
            in_hermit_container: true,
            ..Default::default()
        };
        let mut guest = RenameGuest {
            statx: Errno::EPERM,
            mount_requests: Some(std::sync::Mutex::new(Vec::new())),
            ..RenameGuest::new(config.clone())
        };
        let tool: Detcore<crate::record_or_replay::NoopTool> =
            <Detcore<crate::record_or_replay::NoopTool> as reverie::Tool>::new(
                reverie::Pid::from_raw(4343),
                &config,
            );
        futures::executor::block_on(tool.reconcile_mounts_at_exit(&mut guest)).unwrap();
        let requests = guest.mount_requests.unwrap().into_inner().unwrap();
        assert!(
            requests
                .iter()
                .any(|request| request.contains("ExitReconciled") && request.contains("statx")),
            "{requests:?}"
        );
    }

    /// A rename of a released overlay's temporary file that fails (fault
    /// injected: `renameat2` answers `EIO`) is a failure by name, which,
    /// after the unmount, stops the run as a guest-mount divergence named
    /// "overlay temporary names", with the directory and both names: never
    /// the host's name left in place in silence.
    #[test]
    fn a_failed_rename_stops_the_run_by_name() {
        let config = crate::Config::default();
        let listing: Vec<u8> = [&b"."[..], b"..", b"#369"]
            .iter()
            .enumerate()
            .flat_map(|(ino, name)| dirent(ino as u64 + 100, name))
            .collect();
        let mut guest = RenameGuest {
            listing: std::sync::Mutex::new(Some(listing)),
            numbers: vec![0x8000_0000],
            rename: Errno::EIO,
            ..RenameGuest::new(config.clone())
        };
        let tool: Detcore<crate::record_or_replay::NoopTool> =
            <Detcore<crate::record_or_replay::NoopTool> as reverie::Tool>::new(
                reverie::Pid::from_raw(4343),
                &config,
            );
        let memory = vec![0_u8; SCRATCH_LEN];
        let scratch = Scratch {
            base: memory.as_ptr() as usize,
        };
        let failure = futures::executor::block_on(tool.rename_overlay_temp_names(
            &mut guest,
            &scratch,
            9,
            "/t/w/work",
        ))
        .expect_err("a failed rename is a failure");
        assert_eq!(
            guest.renames.lock().unwrap().clone(),
            vec![(b"#369".to_vec(), b"#80000000".to_vec())]
        );
        match failure.after_perform("overlay temporary names") {
            Transition::Diverged(what, detail) => {
                assert_eq!(what, "overlay temporary names");
                assert!(
                    detail.contains("renaming #369 to #80000000 in /t/w/work"),
                    "{detail}"
                );
                assert!(
                    detail.contains("Input/output error") || detail.contains("EIO"),
                    "{detail}"
                );
            }
            _ => panic!("a failed rename after the unmount must stop the run by name"),
        }
    }

    /// The wait before an unmount that can release a guest overlay lasts as
    /// long as the host takes to report the teardown of the exits the
    /// schedule granted; only a teardown never reported within the outer
    /// bound ends it, and then as a named livelock (which the probe turns
    /// into a stop by name), never as a result. A backend that reports no
    /// teardown is not asked: its scheduler holds every turn until a
    /// physical exit.
    #[test]
    fn the_teardown_wait_ends_only_on_the_event_or_a_named_livelock() {
        let mut reporting = crate::Config::default();
        reporting.backend.reports_child_exit_publication = true;
        let tool: Detcore<crate::record_or_replay::NoopTool> =
            <Detcore<crate::record_or_replay::NoopTool> as reverie::Tool>::new(
                reverie::Pid::from_raw(4343),
                &reporting,
            );
        // Reported after two polls: the wait ends there, however long.
        let mut guest = RenameGuest::new(reporting.clone());
        guest.teardowns.lock().unwrap().extend([true, true, false]);
        assert_eq!(
            futures::executor::block_on(tool.await_granted_exit_teardowns_or_livelock(
                &mut guest,
                std::time::Duration::from_secs(600),
            )),
            Ok(())
        );
        assert_eq!(
            guest
                .teardown_queries
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
        // Never reported: a named livelock at the outer bound.
        let mut guest = RenameGuest::new(reporting.clone());
        guest.teardowns.lock().unwrap().extend([true; 4]);
        let livelock = futures::executor::block_on(
            tool.await_granted_exit_teardowns_or_livelock(&mut guest, std::time::Duration::ZERO),
        )
        .expect_err("a teardown never reported is a livelock");
        assert!(livelock.contains("a livelock"), "{livelock}");
        // A backend that reports no teardown: nothing to wait for.
        let mut silent = crate::Config::default();
        silent.backend.reports_child_exit_publication = false;
        silent.backend.process_exits_complete_asynchronously = false;
        let tool: Detcore<crate::record_or_replay::NoopTool> =
            <Detcore<crate::record_or_replay::NoopTool> as reverie::Tool>::new(
                reverie::Pid::from_raw(4343),
                &silent,
            );
        let mut guest = RenameGuest::new(silent);
        assert_eq!(
            futures::executor::block_on(
                tool.await_granted_exit_teardowns_or_livelock(
                    &mut guest,
                    std::time::Duration::ZERO
                )
            ),
            Ok(())
        );
        assert_eq!(
            guest
                .teardown_queries
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}
