/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Guest-controlled mounts: Detcore's wrapper around the Hermit-independent
//! `linux-ns-model` crate (plan `2026-11-19-hermit-guest-mounts`, steps M1
//! and M4b, section 2.1 "Detcore wraps it").
//!
//! This is the global half: the model and the policy Detcore injects into it
//! live here, behind `GlobalRequest::GuestMounts`, because on some backends
//! the global state is in another process. The guest half
//! (`syscalls::guest_mounts`) identifies operands, performs the admitted call
//! and reads the kernel's table back, all through `Guest::inject`, and sends
//! the facts here.
//!
//! Detcore adds no mount semantics of its own: every decision is the model's
//! ([`linux_ns_model::Model::admit`], [`linux_ns_model::Pending::commit`]).
//! What Detcore supplies is policy:
//!
//! - **IdSource**: deterministic counters in creation order. Mount IDs of
//!   mounts the guest can see come from the run's mount-ID pool, keyed by the
//!   kernel's classic mount ID, so `mountinfo`, fdinfo `mnt_id` and `statx`
//!   agree, before and after the namespace is first modeled.
//! - **Clock**: the calling thread's virtual time, carried in each request,
//!   never host time.
//! - **Presentation**: fixed block sizes, Detcore's presented memory size,
//!   and, for mounts the static container table shows, that table's presented
//!   strings, so a guest that read `/proc/self/mountinfo` before the first
//!   mount sees the same rows after it.
//! - **Hidden mounts**: the guest's namespace starts as a copy of the
//!   host's, with hundreds of host mounts the static container table hides
//!   (`detcore_model::container_mounts`). The model holds every mount (it
//!   needs them to predict recursive binds, propagation and pivots), but a
//!   hidden mount, and every copy of one, is never rendered.
//!
//! - **Host detaches**: removing a mount point on the host detaches the
//!   copies of its mounts in every namespace (`detach_mounts`), outside any
//!   guest call. The model stops the run by name wherever a guest result can
//!   observe such a detach (a shown mount, the call's operand, a mount a
//!   guest call made, copied, named or consulted, any mount under a moved
//!   chroot root, and later calls that read or uncover the changed place).
//!   It follows three classes as host input: a mount no guest root reaches,
//!   because another mount covers it; a hidden host mount no guest call
//!   made, copied, touched or was shown (lead-449 ruling on seat C finding 1,
//!   2026-12-08, (B); owner informed, may overrule); and a copy a namespace
//!   copy (an unshare or a clone with CLONE_NEWNS) made of such a hidden host
//!   mount, while no later guest call shows, names or consults the copy (the
//!   lead's extension of (B), 2026-12-08). For those, L2
//!   determinism is relative to an unchanging host filesystem, like every
//!   other host-file input; each is named in a `HERMIT_HOST_MOUNT_FOLLOWED`
//!   line on Hermit's stderr and in the run summary's `host_mounts_followed`,
//!   both outside what `--verify` compares (docs/DIVERGENCE_CLASSES.md).
//!
//! Nothing here runs for a guest that never makes a mount-family call: the
//! state is created lazily by the first seed.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use detcore_model::pid::DetTid;
use linux_ns_model as nsm;
use serde::Deserialize;
use serde::Serialize;

/// `statmount(2)` propagation bits (`mnt_propagation`), as `mount(2)` names
/// them.
const MS_UNBINDABLE: u64 = 1 << 17;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;

/// `statmount(2)` `mnt_attr` bits (`MOUNT_ATTR_*`).
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NODEV: u64 = 0x4;
const MOUNT_ATTR_NOEXEC: u64 = 0x8;

/// `statmount(2)` `sb_flags` bits (`SB_*`).
const SB_RDONLY: u32 = 0x1;
const SB_SYNCHRONOUS: u32 = 0x10;
const SB_MANDLOCK: u32 = 0x40;
const SB_DIRSYNC: u32 = 0x80;
const SB_LAZYTIME: u32 = 0x200_0000;

/// The model's own mount IDs sit at and above this base; they never reach
/// the guest, which is shown pool numbers instead.
const MODEL_MOUNT_ID_BASE: u64 = 1 << 40;

/// The fixed block size and name length Detcore presents for filesystems it
/// did not create (section 2.1's table of presented values).
const PRESENTED_BLOCK_SIZE: u64 = 4096;
const PRESENTED_NAME_MAX: u64 = 255;

/// One mount as the performer read it back from the kernel through
/// `statmount(2)`. Kernel identities (unique and classic IDs, the
/// namespace ID, raw devices) correlate facts with the model; none of them
/// ever reaches the guest or a deterministic log line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelMount {
    /// The kernel's unique (64-bit) mount ID.
    pub unique_id: u64,
    /// The unique ID of its parent (itself for a namespace root).
    pub parent_unique_id: u64,
    /// The classic mount ID `mountinfo` prints.
    pub classic_id: u32,
    /// The classic ID of its parent.
    pub classic_parent_id: u32,
    /// Superblock device major.
    pub dev_major: u32,
    /// Superblock device minor.
    pub dev_minor: u32,
    /// `f_type` magic.
    pub magic: u64,
    /// `SB_*` flags.
    pub sb_flags: u32,
    /// `MOUNT_ATTR_*` flags.
    pub mnt_attr: u64,
    /// `MS_SHARED`/`MS_SLAVE`/`MS_PRIVATE`/`MS_UNBINDABLE`.
    pub propagation: u64,
    /// Peer group, when shared.
    pub peer_group: u64,
    /// Master peer group, when a slave.
    pub master: u64,
    /// Filesystem type.
    pub fs_type: Vec<u8>,
    /// Root of the mount within its filesystem.
    pub root: Vec<u8>,
    /// Mount point, from the reading thread's root.
    pub mount_point: Vec<u8>,
    /// The filesystem's own options (`show_options`), without `rw`/`ro`.
    pub fs_options: Vec<u8>,
    /// The mount source.
    pub source: Vec<u8>,
}

impl KernelMount {
    /// The raw superblock device, as `mountinfo`'s third field encodes it.
    fn raw_device(&self) -> u64 {
        libc::makedev(self.dev_major, self.dev_minor)
    }

    /// This row as the model reads a kernel table.
    fn model_row(&self) -> nsm::KernelMount {
        nsm::KernelMount {
            mount_id: self.unique_id,
            parent_id: self.parent_unique_id,
            mount_point: self.mount_point.clone(),
            root: self.root.clone(),
            fs_type: self.fs_type.clone(),
            source: self.source.clone(),
            superblock: self.raw_device(),
            attributes: self.mnt_attr,
            peer_group: if self.propagation & MS_SHARED != 0 {
                self.peer_group
            } else {
                0
            },
            master: if self.propagation & MS_SLAVE != 0 {
                self.master
            } else {
                0
            },
            unbindable: self.propagation & MS_UNBINDABLE != 0,
        }
    }

    /// The superblock options as `show_mountinfo` writes them: `rw`/`ro`,
    /// the superblock flags (`show_sb_opts`), then the filesystem's own.
    fn super_options(&self) -> Vec<u8> {
        let mut out: Vec<u8> = if self.sb_flags & SB_RDONLY != 0 {
            b"ro".to_vec()
        } else {
            b"rw".to_vec()
        };
        for (flag, text) in [
            (SB_SYNCHRONOUS, &b"sync"[..]),
            (SB_DIRSYNC, b"dirsync"),
            (SB_MANDLOCK, b"mand"),
            (SB_LAZYTIME, b"lazytime"),
        ] {
            if self.sb_flags & flag != 0 {
                out.push(b',');
                out.extend_from_slice(text);
            }
        }
        if !self.fs_options.is_empty() {
            out.push(b',');
            out.extend_from_slice(&self.fs_options);
        }
        out
    }
}

/// A namespace's whole mount table, as the performer read it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelTable {
    /// The kernel's ID of the mount namespace the reading thread is in.
    pub ns_id: u64,
    /// Every mount `listmount(2)` lists from the reading thread's root, in
    /// the kernel's (unique ID, creation) order.
    pub mounts: Vec<KernelMount>,
}

/// The file type of an identified operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireFileType {
    /// A directory.
    Directory,
    /// A regular file.
    RegularFile,
    /// A symbolic link.
    Symlink,
    /// Anything else.
    Other,
}

impl WireFileType {
    /// From `st_mode`.
    pub fn from_mode(mode: u32) -> Self {
        match mode & libc::S_IFMT {
            libc::S_IFDIR => Self::Directory,
            libc::S_IFREG => Self::RegularFile,
            libc::S_IFLNK => Self::Symlink,
            _ => Self::Other,
        }
    }

    fn model(self) -> nsm::FileType {
        match self {
            Self::Directory => nsm::FileType::Directory,
            Self::RegularFile => nsm::FileType::RegularFile,
            Self::Symlink => nsm::FileType::Symlink,
            Self::Other => nsm::FileType::Other,
        }
    }
}

/// One identified path operand, as the performer resolved it in the calling
/// thread (one `statx`, plus the path the kernel names for an `O_PATH`
/// descriptor on the object).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFact {
    /// The unique ID of the mount the path resolved on.
    pub kernel_mount_id: u64,
    /// The object's absolute path from the calling thread's root.
    pub path: Vec<u8>,
    /// Its file type.
    pub file_type: WireFileType,
    /// `STATX_ATTR_MOUNT_ROOT`.
    pub is_mount_root: bool,
    /// Whether the final component as spelled is a symlink.
    pub final_is_symlink: bool,
}

/// A guest mount-family call, with its arguments as the guest passed them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountOp {
    /// `mount(2)`.
    Mount {
        /// The source argument (NULL is `None`).
        source: Option<Vec<u8>>,
        /// The target argument.
        target: Vec<u8>,
        /// The filesystem type (NULL is `None`).
        fstype: Option<Vec<u8>>,
        /// The mount flags, as the guest passed them.
        flags: u64,
        /// The mount data, read as a string (NULL is `None`).
        data: Option<Vec<u8>>,
    },
    /// `umount2(2)`.
    Umount {
        /// The target argument.
        target: Vec<u8>,
        /// The flags.
        flags: u64,
    },
    /// `pivot_root(2)`.
    PivotRoot {
        /// The new root.
        new_root: Vec<u8>,
        /// Where the old root goes.
        put_old: Vec<u8>,
    },
    /// The mount-namespace part of `unshare(2)`.
    UnshareMountNs {
        /// The whole flags argument.
        flags: u64,
    },
    /// Appended last, so the earlier variants keep their wire tags. A
    /// `clone(2)`/`clone3(2)` with CLONE_NEWNS that the kernel has made: the
    /// child starts in the model's copy of the caller's namespace, as after
    /// an unshare (Linux makes both with `copy_mnt_ns`). It is committed
    /// right after the clone, against the child's table read back then,
    /// before the child runs.
    CloneMountNs {
        /// The clone's flags.
        flags: u64,
        /// The child's Detcore thread ID.
        child: i32,
    },
}

impl MountOp {
    /// The call's name, for refusal lines and log events.
    pub fn call_name(&self) -> &'static str {
        match self {
            Self::Mount { .. } => "mount",
            Self::Umount { .. } => "umount2",
            Self::PivotRoot { .. } => "pivot_root",
            Self::UnshareMountNs { .. } => "unshare",
            Self::CloneMountNs { .. } => "clone",
        }
    }

    /// The call, its filesystem type and flags, as one refusal line names
    /// them (step M1).
    pub fn describe(&self) -> String {
        match self {
            Self::Mount { fstype, flags, .. } => format!(
                "mount(type={}, flags={})",
                fstype
                    .as_deref()
                    .map_or_else(|| "NULL".to_owned(), |t| String::from_utf8_lossy(t).into()),
                mount_flag_names(*flags)
            ),
            Self::Umount { flags, .. } => format!("umount2(flags={flags:#x})"),
            Self::PivotRoot { .. } => "pivot_root".to_owned(),
            Self::UnshareMountNs { flags } => format!("unshare(flags={flags:#x})"),
            Self::CloneMountNs { flags, child } => {
                format!("clone(flags={flags:#x}) of child {child}")
            }
        }
    }
}

/// `MS_*` flag names, for refusal lines.
pub fn mount_flag_names(flags: u64) -> String {
    const NAMES: [(u64, &str); 25] = [
        (nsm::MS_RDONLY, "MS_RDONLY"),
        (nsm::MS_NOSUID, "MS_NOSUID"),
        (nsm::MS_NODEV, "MS_NODEV"),
        (nsm::MS_NOEXEC, "MS_NOEXEC"),
        (nsm::MS_SYNCHRONOUS, "MS_SYNCHRONOUS"),
        (nsm::MS_REMOUNT, "MS_REMOUNT"),
        (nsm::MS_MANDLOCK, "MS_MANDLOCK"),
        (nsm::MS_DIRSYNC, "MS_DIRSYNC"),
        (nsm::MS_NOSYMFOLLOW, "MS_NOSYMFOLLOW"),
        (nsm::MS_NOATIME, "MS_NOATIME"),
        (nsm::MS_NODIRATIME, "MS_NODIRATIME"),
        (nsm::MS_BIND, "MS_BIND"),
        (nsm::MS_MOVE, "MS_MOVE"),
        (nsm::MS_REC, "MS_REC"),
        (nsm::MS_SILENT, "MS_SILENT"),
        (nsm::MS_POSIXACL, "MS_POSIXACL"),
        (nsm::MS_UNBINDABLE, "MS_UNBINDABLE"),
        (nsm::MS_PRIVATE, "MS_PRIVATE"),
        (nsm::MS_SLAVE, "MS_SLAVE"),
        (nsm::MS_SHARED, "MS_SHARED"),
        (nsm::MS_RELATIME, "MS_RELATIME"),
        (nsm::MS_I_VERSION, "MS_I_VERSION"),
        (nsm::MS_STRICTATIME, "MS_STRICTATIME"),
        (nsm::MS_LAZYTIME, "MS_LAZYTIME"),
        (1 << 31, "MS_NOUSER"),
    ];
    let mut names: Vec<String> = Vec::new();
    let mut rest = flags;
    for (bit, name) in NAMES {
        if flags & bit != 0 {
            names.push(name.to_owned());
            rest &= !bit;
        }
    }
    if rest != 0 {
        names.push(format!("{rest:#x}"));
    }
    if names.is_empty() {
        "0".to_owned()
    } else {
        names.join("|")
    }
}

/// The model request for a guest call. `caller_user_ns` is the user
/// namespace that owns the caller's mount namespace (for `unshare`).
pub fn request_of(op: &MountOp, caller_user_ns: nsm::NsId) -> nsm::Request {
    match op {
        MountOp::Mount {
            source,
            target,
            fstype,
            flags,
            data,
        } => nsm::Request::Mount(nsm::MountRequest {
            source: source.clone(),
            target: target.clone(),
            fs_type: fstype.clone(),
            flags: *flags,
            data: data.clone(),
        }),
        MountOp::Umount { target, flags } => nsm::Request::Umount(nsm::UmountRequest {
            target: target.clone(),
            flags: *flags,
        }),
        MountOp::PivotRoot { new_root, put_old } => {
            nsm::Request::PivotRoot(nsm::PivotRootRequest {
                new_root: new_root.clone(),
                put_old: put_old.clone(),
            })
        }
        MountOp::UnshareMountNs { flags } => nsm::Request::NewNs(nsm::NewNsRequest {
            flags: *flags,
            caller_user_ns,
            via: nsm::NsVia::Unshare,
        }),
        MountOp::CloneMountNs { flags, .. } => nsm::Request::NewNs(nsm::NewNsRequest {
            flags: *flags,
            caller_user_ns,
            via: nsm::NsVia::Clone,
        }),
    }
}

/// The guest-visible outcome of a performed call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// The kernel's answer to the performed call: its return value or errno.
    pub result: Result<i64, i32>,
    /// The caller's namespace read back after the call.
    pub table: KernelTable,
}

/// The guest half's requests (`GlobalRequest::GuestMounts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountRpc {
    /// Whether the namespace the kernel names `kernel_ns` is modeled. Also
    /// records the caller as a member of it, and its capability for the
    /// transition this request starts.
    Prepare {
        /// The kernel's ID of the caller's mount namespace.
        kernel_ns: u64,
        /// Whether the caller's effective capability set holds
        /// CAP_SYS_ADMIN (an injected `capget`), which the model's
        /// `CallerContext::cap_sys_admin_in_owner` is made from.
        cap_sys_admin: bool,
    },
    /// Seed the caller's namespace from a read-back of the kernel's table,
    /// with the raw devices of the mounts it shows already numbered by the
    /// run's device pool (`devices`, raw `mountinfo` device to presented).
    Seed {
        /// The read-back.
        table: KernelTable,
        /// The caller's virtual time, as a realtime timestamp.
        now: (i64, i32),
    },
    /// Admit or refuse a call. The model is unchanged either way.
    Decide {
        /// The call.
        op: MountOp,
        /// Its identified operands, in the model's order (`Err` is Linux's
        /// lookup errno).
        facts: Vec<Result<WireFact, i32>>,
    },
    /// Admit the same call again on the same inputs and commit the observed
    /// effect.
    Commit {
        /// The call.
        op: MountOp,
        /// Its identified operands, as given to `Decide`.
        facts: Vec<Result<WireFact, i32>>,
        /// What the kernel did.
        outcome: Outcome,
        /// The caller's virtual time, as a realtime timestamp.
        now: (i64, i32),
    },
    /// `/proc/<task>/mountinfo` (or `mounts`) of `task`, when its namespace
    /// is modeled.
    Render {
        /// The task the path names.
        task: DetTid,
        /// `mounts` rather than `mountinfo`.
        mounts: bool,
    },
    /// Appended last, so the earlier variants keep their wire tags. A reading of the caller's namespace taken before a call, outside
    /// any transition: mounts the host detached meanwhile (a removed mount
    /// point detaches its mounts in every namespace, `detach_mounts`) are
    /// applied to the model as host input, and what they change is marked
    /// (`GuestMountState::host_changed`); a call whose result depends on
    /// it stops the run by name.
    Reconcile {
        /// The reading.
        table: KernelTable,
        /// The kernel mount IDs the call's operands resolved on, identified
        /// before this reading: a call whose operand vanished depends on it.
        operands: Vec<u64>,
    },
    /// Appended last. Draw `count` numbers from the run's one sequence of
    /// names for overlayfs temporary files, passing over every number in
    /// `taken` (the names the directory already holds), in the caller's
    /// turn: answered with [`MountReply::OverlayTempNames`].
    ReserveOverlayTempNames {
        /// How many numbers.
        count: u64,
        /// Numbers whose names the directory already holds.
        taken: Vec<u64>,
    },
    /// Appended last, so the earlier variants keep their wire tags. The
    /// sender's `chroot` succeeded: its new root, identified before the call
    /// (from its old root), or `None` when that could not be done; a root
    /// the model cannot place keeps the task's mount-family calls refused by
    /// name.
    Chroot {
        /// The new root, as the performer identifies an operand.
        root: Option<WireFact>,
    },
    /// Appended last. The caller's committed `mount` created an overlay
    /// with a work directory: the kernel's unique ID of the new mount, and
    /// the overlay's `work` directory as the caller identified it right
    /// after the call, from the root and working directory the kernel
    /// resolved the `workdir=` option from. Answered with
    /// [`MountReply::Seeded`], or [`MountReply::Diverged`].
    TrackOverlay {
        /// The new overlay mount.
        kernel_mount_id: u64,
        /// Its `work` directory.
        work: DirIdentity,
        /// The absolute path of that directory from the caller's root, as
        /// the kernel names it.
        path: Vec<u8>,
        /// The kernel unique IDs of the mounts its layers (each lower layer,
        /// the upper layer) lie on: an overlay holds a private mount of each
        /// (`clone_private_mount` in `ovl_get_layers`, fs/overlayfs/super.c),
        /// which keeps a guest overlay among them alive whatever happens to
        /// its own mounts.
        layers: Vec<u64>,
    },
    /// Appended last. The `work` directories of guest overlays whose
    /// temporary names Detcore has not presented, which a guest must not
    /// read ([`MountReply::GuardedWorkDirs`]). Answered without logical
    /// time: it changes nothing.
    GuardedWorkDirs,
    /// Appended last. Before an admitted unmount of the mount `target`
    /// names (`detach`: with `MNT_DETACH`): whether it can remove a mount of
    /// a guest overlay, and the guest-overlay mounts a lazy unmount detaches
    /// that the caller can probe for references
    /// ([`MountReply::OverlayUnmountCandidates`]).
    OverlayUnmountCandidates {
        /// The unmount's operand, as identified for the call.
        target: WireFact,
        /// Whether the call is a lazy unmount.
        detach: bool,
    },
    /// Appended last. After a committed unmount: the guest-overlay mounts
    /// it detached that held no reference before the call (an expiry probe
    /// answered `EAGAIN`: no submount, no use), which the kernel therefore
    /// freed with the call. Answered with each guest overlay the call
    /// released and where the caller finds its `work` directory
    /// ([`MountReply::OverlaysToPresent`]).
    OverlaysUnmounted {
        /// The kernel unique IDs of those mounts.
        freed: Vec<u64>,
    },
    /// Appended last. The temporary names of guest overlay `sb` are
    /// presented (`Ok`: it is forgotten), or cannot be (`Err`, why: its
    /// `work` directory stays guarded). Answered with
    /// [`MountReply::Seeded`].
    OverlayPresentation {
        /// The superblock, as [`MountReply::OverlaysToPresent`] named it.
        sb: u64,
        /// The outcome.
        outcome: Result<(), String>,
    },
    /// Appended last, so the earlier variants keep their wire tags. The
    /// sender is about to make a cgroup namespace (an unshare or clone with
    /// CLONE_NEWCGROUP) from the cgroup it is in, `path` as its
    /// `/proc/self/cgroup` names it: the new namespace is rooted there
    /// (`copy_cgroup_ns`). Handled by Detcore's record of namespaces
    /// (`OtherNamespaces::prepare_cgroup_root`), which both the reading and
    /// the rendering of cgroup mounts consult ([`ReaderCgroupRoots`]).
    PrepareCgroupRoot {
        /// The sender's cgroup, from its own cgroup namespace's root.
        path: Vec<u8>,
    },
    /// Appended last. Before the sender's `setns` into the mount namespace
    /// the kernel numbers `kernel_ns` (`NS_GET_MNTNS_ID` of its
    /// descriptor): whether the model holds that namespace, so that it can
    /// follow the move. `Seeded` when it does, a refusal by name when it
    /// does not.
    CanEnterMountNs {
        /// The namespace's kernel ID.
        kernel_ns: u64,
    },
    /// Appended last. The sender's `setns` into the mount namespace the
    /// kernel numbers `kernel_ns` succeeded: Linux moved it there and set
    /// its root and working directory to that namespace's root
    /// (`mntns_install`).
    EnteredMountNs {
        /// The namespace's kernel ID.
        kernel_ns: u64,
    },
    /// Appended last. The guest's first process, at its `exit_group`: its
    /// mount namespace was read and reconciled (`Ok`), or the reading could
    /// not be taken or finished (`Err`, why), which the run's summary records
    /// (`GuestMountState::exit_reconcile_not_taken`). Answered with
    /// [`MountReply::Seeded`], without logical time.
    ExitReconciled {
        /// Whether the reconcile was taken.
        outcome: Result<(), String>,
    },
}

/// The cgroup-namespace roots of the task a guest-mount request comes from,
/// from Detcore's record of namespaces (`OtherNamespaces::cgroup_root_of`),
/// as paths from the container's cgroup namespace root (empty for that
/// root). Linux names a cgroup mount's root from the reader's cgroup
/// namespace root (`cgroup_show_path`), in a `statmount` reading and in
/// `mountinfo` alike, so the model holds cgroup roots from the container's
/// root, reads them from the reader's and renders them for the reader's.
/// `None`: a namespace whose root Detcore did not learn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReaderCgroupRoots {
    /// The root of the namespace the task lives in.
    pub(crate) current: Option<Vec<u8>>,
    /// The root of the namespace it is about to make, if it prepared one
    /// (`MountRpc::PrepareCgroupRoot`): an unshare with CLONE_NEWCGROUP reads
    /// its table back from there.
    pub(crate) pending: Option<Vec<u8>>,
}

impl Default for ReaderCgroupRoots {
    /// A task of the container's own cgroup namespace.
    fn default() -> Self {
        Self {
            current: Some(Vec::new()),
            pending: None,
        }
    }
}

/// A directory as the performer identified it with `statx`: its device
/// (`makedev` of `stx_dev_major` and `stx_dev_minor`), its inode number,
/// and its birth time where the filesystem reports one (`STATX_BTIME`), so
/// that a directory made later on a reused inode number is not taken for
/// it. Host facts: never shown to the guest nor written to a compared log
/// line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirIdentity {
    /// The device.
    pub dev: u64,
    /// The inode number.
    pub ino: u64,
    /// The birth time (seconds, nanoseconds), where reported.
    pub btime: Option<(i64, u32)>,
}

/// Answers to [`MountRpc`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountReply {
    /// [`MountRpc::Prepare`]: whether the namespace is modeled.
    Prepared {
        /// Whether a seed is needed first.
        needs_seed: bool,
        /// The kernel's ID of the mount to list the namespace from, for a
        /// caller whose root `chroot` moved below its namespace's root:
        /// `listmount` from that caller's own root sees only the mounts
        /// below it. `None`: from the caller's root (`LSMT_ROOT`).
        list_from: Option<u64>,
    },
    /// [`MountRpc::Seed`] succeeded; nothing to report.
    Seeded,
    /// The model refused the call: Linux's errno, or a refusal by name.
    Refuse {
        /// The errno the guest receives.
        errno: i32,
        /// The model's reason, by name.
        reason: String,
        /// Whether this is a refusal by name of a request Linux would accept.
        unsupported: bool,
    },
    /// The model admitted the call; perform it.
    Admit {
        /// The mount data to pass instead of the guest's (a filesystem the
        /// model creates), or `None` to perform the guest's call as made.
        effective_data: Option<Vec<u8>>,
    },
    /// The transition committed; the guest receives `result`.
    Committed {
        /// The guest call's result.
        result: Result<i64, i32>,
        /// A deterministic summary (model identities only) for the INFO log.
        summary: String,
    },
    /// The facts or the outcome disagree with the model: stop the run.
    Diverged {
        /// What disagreed.
        detail: String,
    },
    /// [`MountRpc::Render`]: the rendered bytes, or `None` when the task's
    /// namespace is not modeled (the static container table answers).
    Rendered(Option<Vec<u8>>),
    /// Appended last. [`MountRpc::ReserveOverlayTempNames`]: the numbers
    /// drawn, in order; fewer than asked for only when the sequence has
    /// reached [`OVERLAY_TEMP_NAME_LAST`].
    OverlayTempNames {
        /// The numbers.
        numbers: Vec<u64>,
    },
    /// Appended last. [`MountRpc::GuardedWorkDirs`]: each guarded `work`
    /// directory, with why its names are not presented.
    GuardedWorkDirs(Vec<(DirIdentity, String)>),
    /// Appended last. [`MountRpc::OverlayUnmountCandidates`].
    OverlayUnmountCandidates {
        /// Whether the call can remove a mount of a guest overlay: the
        /// mount it unmounts is one, or, for a lazy unmount, a mount below
        /// it is.
        affected: bool,
        /// For a lazy unmount, each guest-overlay mount it detaches that the
        /// caller reaches from its root (the topmost mount at its place):
        /// its path from that root, and its kernel unique ID (the caller
        /// checks it reaches that very mount before it probes it).
        probes: Vec<(Vec<u8>, u64)>,
    },
    /// Appended last. [`MountRpc::OverlaysUnmounted`]: for each guest
    /// overlay the unmount released, its superblock, its `work` directory's
    /// identity, and that directory's path from the caller's root (`None`:
    /// outside it).
    OverlaysToPresent(Vec<(u64, DirIdentity, Option<Vec<u8>>)>),
    /// Appended last. [`MountRpc::Decide`]: the model refuses the call with
    /// Linux's errno for a lock (`MNT_LOCKED` and the `MNT_LOCK_*` flags).
    /// No kernel interface reports lock state, and the model infers the
    /// locks of the mounts it seeded from the order of their IDs, so the
    /// performer makes the call: the guest receives `errno` if the kernel
    /// answers it, and any other answer stops the run by name.
    ConfirmRefusal {
        /// The errno the model predicts, which the guest receives.
        errno: i32,
        /// The model's reason, by name.
        reason: String,
    },
}

/// An overlay a guest `mount` created that has a work directory, from the
/// mount until Detcore presents the temporary names in its `work`
/// directory: until then a guest's reading of that directory is refused by
/// name (`MountRpc::GuardedWorkDirs`).
#[derive(Clone, Debug)]
struct GuestOverlay {
    /// The `work` directory, as the mounter identified it right after the
    /// mount.
    work: DirIdentity,
    /// That directory's namespace-absolute path in the mounter's namespace
    /// then.
    path: Vec<u8>,
    /// Why its names could not be presented when the kernel released it, if
    /// they could not.
    unpresentable: Option<String>,
    /// Why Detcore cannot tell when the kernel releases it, if it cannot: a
    /// lazy unmount left a mount of it that something may still hold, a
    /// copy of it went to a mount namespace the model does not hold, or
    /// another overlay uses it as a layer. Its names are then never
    /// presented, and its `work` directory stays guarded.
    lifetime_unknown: Option<String>,
}

/// The first number of the run's one sequence of names for overlayfs
/// temporary files (`MountRpc::ReserveOverlayTempNames`): high, so that the
/// host's own counter, which overlayfs draws `#%x` names from
/// (`ovl_tempname`, fs/overlayfs/dir.c), does not meet it.
pub(crate) const OVERLAY_TEMP_NAME_BASE: u64 = 0x8000_0000;

/// The last number of that sequence: `ovl_tempname` prints an `atomic_t`,
/// so no kernel name is wider than 32 bits.
pub(crate) const OVERLAY_TEMP_NAME_LAST: u64 = 0xffff_ffff;

/// Deterministic counters for the model's identifiers, in creation order.
#[derive(Debug, Default)]
struct Counters {
    peer_group: u64,
    device_minor: u64,
    namespace: u64,
    filesystem: u64,
    /// Mount IDs drawn when the run's mount-ID pool cannot number them.
    mount: u64,
}

/// The mount-ID numbering Detcore shares with fdinfo and `statx`: the
/// run's mount-ID pool. Implemented by `tool_global`'s pool.
pub(crate) trait MountNumbering {
    /// The guest-visible number for classic mount ID `raw`, numbering it next
    /// if this is its first observation. `None` where the pool cannot.
    fn number(&mut self, raw: u64) -> Option<u64>;
    /// The next number, for a mount the guest just created whose classic ID
    /// is `raw`. Linux reuses classic IDs (the lowest free one, host-wide),
    /// so `raw` may name a mount numbered earlier that is gone: the new
    /// mount still gets the next number, never the old one. `None` where
    /// the pool cannot.
    fn fresh(&mut self, raw: u64) -> Option<u64>;
}

/// The run's device numbering (`DevicePool`), for the superblocks the guest
/// is shown.
pub(crate) trait DeviceNumbering {
    /// The presented device for raw device `raw`.
    fn number(&mut self, raw: u64) -> u64;
    /// The next presented device, for a superblock the guest just created
    /// whose raw device is `raw` (Linux reuses anonymous device numbers):
    /// only one the model says the call created (`nsm::Committed`'s
    /// `new_superblocks`), never an existing superblock the guest is shown
    /// for the first time, whose files keep their numbers.
    fn fresh(&mut self, raw: u64) -> u64;
}

/// The `IdSource` Detcore injects: deterministic counters in creation
/// order. Model mount IDs are internal (the guest is shown pool numbers,
/// `GuestMountState::presented`), so they come from a private range.
struct DetIds<'a> {
    counters: &'a mut Counters,
    planned_mounts: VecDeque<u64>,
    planned_minors: VecDeque<u64>,
}

impl nsm::IdSource for DetIds<'_> {
    fn next_id(&mut self, kind: nsm::IdKind) -> u64 {
        match kind {
            nsm::IdKind::Mount => self.planned_mounts.pop_front().unwrap_or_else(|| {
                self.counters.mount += 1;
                MODEL_MOUNT_ID_BASE + self.counters.mount
            }),
            nsm::IdKind::DeviceMinor => self.planned_minors.pop_front().unwrap_or_else(|| {
                self.counters.device_minor += 1;
                // Above the device pool's small numbers; the guest is shown
                // the pool's number (`GuestMountState::presented_dev`).
                (1 << 19) + self.counters.device_minor
            }),
            nsm::IdKind::PeerGroup => {
                self.counters.peer_group += 1;
                self.counters.peer_group
            }
            nsm::IdKind::Namespace => {
                self.counters.namespace += 1;
                self.counters.namespace
            }
            nsm::IdKind::FilesystemId => {
                self.counters.filesystem += 1;
                self.counters.filesystem
            }
        }
    }
}

/// The `Clock` Detcore injects: the caller's virtual time, carried in the
/// request (continuous virtual time is unchanged; nothing here reads the
/// host's clock).
struct VirtualClock(nsm::Timespec);

impl nsm::Clock for VirtualClock {
    fn now(&mut self) -> nsm::Timespec {
        self.0
    }
}

/// The `Presentation` Detcore injects (section 2.1's table of presented
/// values).
pub(crate) struct DetPresentation {
    /// Detcore's presented memory size (`/proc/meminfo`'s `MemTotal`).
    pub memory: u64,
}

impl nsm::Presentation for DetPresentation {
    fn filesystem_view(&self, facts: &nsm::FsFacts) -> nsm::StatfsView {
        let blocks = self.memory / PRESENTED_BLOCK_SIZE;
        nsm::StatfsView {
            magic: facts.magic,
            block_size: PRESENTED_BLOCK_SIZE,
            blocks,
            blocks_free: blocks,
            blocks_available: blocks,
            files: blocks,
            files_free: blocks,
            fsid: 0,
            name_max: PRESENTED_NAME_MAX,
            fragment_size: PRESENTED_BLOCK_SIZE,
            flags: 0,
        }
    }

    fn memory_size(&self) -> u64 {
        self.memory
    }

    fn new_filesystem_facts(
        &self,
        fs_type: &[u8],
        source: &[u8],
        data: Option<&[u8]>,
    ) -> Option<nsm::FsFacts> {
        let magic = match fs_type {
            b"tmpfs" => 0x0102_1994,
            b"proc" => 0x9fa0,
            b"sysfs" => 0x6265_6572,
            b"devpts" => 0x1cd1,
            b"mqueue" => 0x1980_0202,
            b"cgroup2" => 0x6367_7270,
            b"overlay" => 0x794c_7630,
            _ => return None,
        };
        Some(nsm::FsFacts {
            fs_type: fs_type.to_vec(),
            source: source.to_vec(),
            super_options: presented_super_options(fs_type, data.unwrap_or_default()),
            magic,
            dev_major: 0,
            block_size: PRESENTED_BLOCK_SIZE,
            name_max: PRESENTED_NAME_MAX,
        })
    }
}

/// The superblock options shown for a filesystem the guest mounts, from the
/// options the kernel received (for tmpfs, the model's effective options):
/// in the order the filesystem's `show_options` writes them, with nothing
/// derived from the host. Linux prints a fresh tmpfs's owner as the initial
/// user namespace sees it (the host user who ran Hermit) where the same
/// mount by root names no one, so `uid=`/`gid=` appear only as the guest
/// gave them; the host's tmpfs `huge=` default is not shown.
fn presented_super_options(fs_type: &[u8], data: &[u8]) -> Vec<u8> {
    let tokens: Vec<&[u8]> = data
        .split(|b| *b == b',')
        .filter(|token| !token.is_empty())
        .collect();
    let value = |key: &[u8]| -> Option<&[u8]> {
        tokens.iter().rev().find_map(|token| {
            token
                .strip_prefix(key)
                .and_then(|rest| rest.strip_prefix(b"="))
        })
    };
    let mut out: Vec<Vec<u8>> = vec![b"rw".to_vec()];
    let mut keyed = |key: &[u8], shown: Option<Vec<u8>>| {
        if let Some(v) = shown {
            let mut token = key.to_vec();
            token.push(b'=');
            token.extend_from_slice(&v);
            out.push(token);
        }
    };
    let octal = |v: &[u8]| -> Vec<u8> {
        let trimmed: &[u8] = {
            let mut t = v;
            while t.len() > 3 && t.first() == Some(&b'0') {
                t = &t[1..];
            }
            t
        };
        trimmed.to_vec()
    };
    match fs_type {
        b"tmpfs" => {
            keyed(b"size", value(b"size").map(<[u8]>::to_vec));
            keyed(b"nr_inodes", value(b"nr_inodes").map(<[u8]>::to_vec));
            keyed(b"mode", value(b"mode").map(octal));
            keyed(b"uid", value(b"uid").map(<[u8]>::to_vec));
            keyed(b"gid", value(b"gid").map(<[u8]>::to_vec));
            out.push(b"inode64".to_vec());
        }
        // The keyed types (`KEYED_FS`) print no option a mount passes: sysfs
        // and mqueue have no `show_options`, and cgroup2 prints the host's
        // global root flags, presented as the declared fixed set none
        // (`presented_keyed_facts`).
        t if KEYED_FS.contains(&t) => {}
        b"devpts" => {
            keyed(b"uid", value(b"uid").map(<[u8]>::to_vec));
            keyed(b"gid", value(b"gid").map(<[u8]>::to_vec));
            keyed(
                b"mode",
                Some(value(b"mode").map_or_else(|| b"600".to_vec(), octal)),
            );
            keyed(
                b"ptmxmode",
                Some(value(b"ptmxmode").map_or_else(|| b"000".to_vec(), octal)),
            );
        }
        _ => {
            for token in &tokens {
                if !matches!(*token, b"ro" | b"rw") {
                    out.push(token.to_vec());
                }
            }
        }
    }
    out.join(&b","[..])
}

/// The reason [`GuestMountState::why_a_detach_stops`] gives for a host
/// detach under a locked mount, which is applied without being followed
/// (`GuestMountState::covered_by_a_locked_mount`).
const BENEATH_A_LOCKED_MOUNT: &str = "beneath-a-locked-mount";

/// What the static container table presents for one mount it shows.
#[derive(Clone, Debug)]
pub(crate) struct ShownRow {
    /// Field 4, after Detcore's proven root rewrite.
    pub root: Vec<u8>,
    /// The filesystem type.
    pub fstype: Vec<u8>,
    /// The source.
    pub source: Vec<u8>,
    /// The superblock options.
    pub super_options: Vec<u8>,
}

/// The run's static presentation of the launch namespace: which classic
/// mount IDs the guest is shown, with the strings shown for them.
pub(crate) struct StaticView {
    /// Shown rows by classic mount ID; `None` where the run has no container
    /// mount table (everything is shown with the kernel's strings).
    pub shown: Option<BTreeMap<u64, ShownRow>>,
    /// Proven `mountinfo` device to `stat` device rewrites.
    pub device_rewrites: BTreeMap<u64, u64>,
    /// Mount-point prefix rewrites (raw, as the guest is shown it), as the
    /// static renderer applies them to Hermit's internal staging prefixes
    /// (`MountInfoRootRewrite::raw_mountpoint_prefix`), in `mountinfo`'s
    /// escaped form, longest raw prefix first.
    pub mountpoint_rewrites: Vec<(Vec<u8>, Vec<u8>)>,
    /// Whether the launch namespace is a copy made for a user namespace
    /// nested in the container's, every mount of which but its root is
    /// locked (`ContainerMountTable::mounts_locked`).
    pub mounts_locked: bool,
    /// Whether a user namespace above the guest's owns the PID and the IPC
    /// namespaces the guest starts in (`ContainerMountTable::container_pid_ns`
    /// and `container_ipc_ns` name them): then the container's user
    /// namespace owns the superblocks of Hermit's `proc` and `mqueue`, and
    /// otherwise the guest's own does.
    pub pid_and_ipc_owned_above: (bool, bool),
}

impl StaticView {
    fn shows(&self, classic: u64, mount: &KernelMount) -> bool {
        match &self.shown {
            Some(rows) => rows.contains_key(&classic),
            None => !detcore_model::procfs::is_ephemeral_host_seed_fields(
                &mount.mount_point,
                &mount.fs_type,
            ),
        }
    }
}

/// The model of the guest's namespaces and mounts, with Detcore's policy
/// state beside it.
#[derive(Debug, Default)]
pub(crate) struct GuestMountState {
    model: nsm::Model,
    counters: Counters,
    /// Kernel mount-namespace ID to model namespace.
    ns_by_kernel: BTreeMap<u64, nsm::NsId>,
    /// The namespace a task without a recorded membership is in: the
    /// launch namespace, once seeded.
    default_ns: Option<nsm::NsId>,
    /// The user namespace that owns the launch namespace, as a model node:
    /// Hermit's container's, or, where the container locks its mounts
    /// (`StaticView::mounts_locked`), the one nested in it that the guest
    /// starts in.
    user_ns: Option<nsm::NsId>,
    /// The user namespace of Hermit's container, which owns the filesystems
    /// its setup mounted: [`Self::user_ns`] itself, or its parent where the
    /// container locks its mounts.
    container_user_ns: Option<nsm::NsId>,
    /// The number the guest is shown for each mount it can see, from the
    /// run's mount-ID pool by classic ID. A model mount with no entry here
    /// is hidden: never rendered. Model IDs themselves never reach the
    /// guest.
    presented: BTreeMap<nsm::MountId, u64>,
    /// The number shown as the parent of each namespace's root mount (a
    /// mount outside the listing, as Linux shows it).
    root_parent: BTreeMap<nsm::NsId, u64>,
    /// The device shown for each superblock, from the run's device pool.
    presented_dev: BTreeMap<nsm::SbId, (u32, u32)>,
    /// Tasks whose root `chroot` changed to a place the model could not
    /// locate (identified before the model held the namespace, or not at
    /// all): their mount-family calls are refused by name.
    chrooted: std::collections::BTreeSet<nsm::TaskKey>,
    /// The root of each task whose root `chroot` moved, as a model location
    /// (the call's operand, identified from the task's old root). Every
    /// other task's root is its namespace's root.
    roots: BTreeMap<nsm::TaskKey, nsm::PathInNs>,
    /// Whether each task held CAP_SYS_ADMIN in its effective set when its
    /// current transition started (`MountRpc::Prepare`).
    cap_sys_admin: BTreeMap<nsm::TaskKey, bool>,
    /// Tasks a clone with CLONE_NEWNS put in a namespace the model has not
    /// made (yet): the parent commits the copy right after the clone
    /// (`MountOp::CloneMountNs`), and a clone it could not follow leaves its
    /// child, and that child's own children, here, with their mount-family
    /// calls refused by name.
    pending_clones: std::collections::BTreeSet<nsm::TaskKey>,
    /// Mounts whose child set a host detach changed (the parents of the
    /// subtrees the host detached, and the copies a guest call made of such
    /// a mount): a non-lazy umount of one that is not locked is busy with the
    /// vanished child in one run and not in another, and a non-recursive
    /// bind of one checks the locked children it had. A call whose result
    /// depends on one stops the run by name (`depends_on_host_change`).
    host_changed: std::collections::BTreeSet<nsm::MountId>,
    /// The mounts a guest call copied by naming them (a bind's source, a
    /// recursive bind's submounts): a host detach of one that a guest lookup
    /// reaches stops the run by name (lead-449 ruling on seat C finding 1).
    /// A namespace copy names no mount: it leaves its originals out of this
    /// set (`host_copies`).
    copied: std::collections::BTreeSet<nsm::MountId>,
    /// The copies a namespace copy (an unshare or a clone with
    /// `CLONE_NEWNS`) made of hidden mounts that came from the host: seeded
    /// originals, or such copies themselves. Each is exactly as invisible
    /// as its original: a host detach of one is applied or followed where
    /// no lookup reaches it, and stops the run where one does, as for its
    /// original (`why_a_detach_stops`), and none is shown.
    host_copies: std::collections::BTreeSet<nsm::MountId>,
    /// The host mounts the host detached that the model followed as host
    /// input, for the run's summary (`RunSummary::host_mounts_followed`).
    followed: Vec<detcore_model::summary::FollowedHostMount>,
    /// The cgroup-namespace roots of the task whose request is being
    /// handled ([`ReaderCgroupRoots`]), set before each request.
    reader_cgroup: ReaderCgroupRoots,
    /// The static view's mount-point prefix rewrites
    /// (`StaticView::mountpoint_rewrites`), kept from the first seed.
    mountpoint_rewrites: Vec<(Vec<u8>, Vec<u8>)>,
    /// How far the run's one sequence of names for overlayfs temporary
    /// files has been drawn (`MountRpc::ReserveOverlayTempNames`), from
    /// [`OVERLAY_TEMP_NAME_BASE`]: one counter for the whole run, so no two
    /// unmounts show the same name.
    overlay_temp_names: u64,
    /// The mounts a seed read from the kernel (originals). Every other model
    /// mount was created by a guest call: a bind, a copy an unshare, a clone
    /// or a recursive bind made, a propagation copy.
    seeded: std::collections::BTreeSet<nsm::MountId>,
    /// The mounts a guest call named or that the model consulted for one: the
    /// mounts its operands resolved on, and those mounts' parents and
    /// children (an umount is busy with a child, a bind copies a subtree).
    touched: std::collections::BTreeSet<nsm::MountId>,
    /// The overlays guest calls created that have a work directory, by
    /// superblock (every mount of one shares it: binds, copies an unshare
    /// or propagation made), until their temporary names are presented.
    guest_overlays: BTreeMap<nsm::SbId, GuestOverlay>,
    /// Mounts a lazy unmount detached that the kernel freed with the call
    /// (`MountRpc::OverlaysUnmounted`): their records stay in the model, as
    /// every detached mount's does, but nothing holds them.
    freed_detached: std::collections::BTreeSet<nsm::MountId>,
    /// The guest overlays that had an attached mount before the last
    /// committed call, for `MountRpc::OverlaysUnmounted`.
    overlays_attached_before: Vec<nsm::SbId>,
    /// The number the guest is shown for each peer group, by model group ID:
    /// one map for the whole run, each number drawn at the group's first
    /// appearance (at the seed that first holds it, in the order the static
    /// view numbers groups, else in the first rendering that shows it) and
    /// kept for the group's life. Linux allocates `mnt_group_id` once, when a
    /// mount becomes shared (`invent_group_ids`, fs/pnode.c), and every
    /// member keeps it in every namespace, so `shared:N` stays N across
    /// readings and a slave in another namespace shows its master's number
    /// as `master:N`. Model group IDs count hidden host groups too and never
    /// reach the guest; numbers are not reused, which a guest cannot tell
    /// from Linux, whose allocator is shared with the rest of the host.
    peer_numbers: BTreeMap<u64, u64>,
    /// The guest's first process's exit reconcile, once it has told its
    /// outcome ([`MountRpc::ExitReconciled`]).
    exit_reconcile: Option<Result<(), String>>,
    /// Copies a guest call made (a bind's, a recursive bind's, a namespace
    /// copy's) of a mount the launch namespace had (`seeded`: Hermit's and
    /// the host's), or of such a copy. Each was made at once with the copies
    /// of what it covers, so no guest reference reaches below it
    /// ([`Self::covered_by_a_locked_launch_mount`]).
    launch_copies: std::collections::BTreeSet<nsm::MountId>,
}

fn timespec((sec, nsec): (i64, i32)) -> nsm::Timespec {
    nsm::Timespec { sec, nsec }
}

/// `path` relative to `base` (both absolute): `Some("")` when equal,
/// `Some("a/b")` below it, `None` outside it.
fn below(path: &[u8], base: &[u8]) -> Option<Vec<u8>> {
    if path == base {
        return Some(Vec::new());
    }
    if base == b"/" {
        return path.strip_prefix(b"/").map(<[u8]>::to_vec);
    }
    path.strip_prefix(base)
        .and_then(|rest| rest.strip_prefix(b"/"))
        .map(<[u8]>::to_vec)
}

/// The superblock-owning filesystems Hermit itself mounts inside the
/// container's user namespace; a superblock first seen on a mount Hermit
/// installed, of one of these types, is owned by that namespace.
const CONTAINER_OWNED_FS: [&[u8]; 4] = [b"tmpfs", b"proc", b"mqueue", b"devpts"];

/// Filesystem types whose superblock the kernel gives to later mounts of
/// the same type: cgroup2 one for the whole host (`cgroup_init_fs_context`
/// sets `fc->global`), mqueue one per IPC namespace and sysfs one per
/// network namespace (keyed `get_tree`). A guest's own mount of one can
/// land on the superblock of a host mount the guest is never shown, and is
/// then shown that superblock's options.
const KEYED_FS: [&[u8]; 3] = [b"sysfs", b"mqueue", b"cgroup2"];

/// The facts presented for the superblock of a hidden host mount of a keyed
/// type (`KEYED_FS`), which a guest's mount may reuse: nothing of the host's
/// configuration. The read-only state and the superblock flags
/// (`show_sb_opts`) are kept; the filesystem's own options are not. sysfs
/// and mqueue print none (no `show_options`). cgroup2 prints the host's
/// global root flags (`cgroup_show_options`: nsdelegate, favordynmods,
/// memory_localevents, memory_recursiveprot, memory_hugetlb_accounting,
/// pids_localevents), which only a mount from the initial cgroup namespace
/// sets (`apply_cgroup_root_flags`, kernel/cgroup/cgroup.c) and a guest
/// cannot: they are presented as a declared fixed set, none, as on a kernel
/// built without `CONFIG_CGROUP_FAVOR_DYNMODS` whose init mounted cgroup2
/// with no options. The source is the type's name: a hidden mount is never
/// shown, and a guest mount on its superblock shows its own source.
fn presented_keyed_facts(m: &KernelMount) -> nsm::FsFacts {
    let without_fs_options = KernelMount {
        fs_options: Vec::new(),
        ..m.clone()
    };
    nsm::FsFacts {
        fs_type: m.fs_type.clone(),
        source: m.fs_type.clone(),
        super_options: without_fs_options.super_options(),
        magic: m.magic,
        dev_major: 0,
        block_size: PRESENTED_BLOCK_SIZE,
        name_max: PRESENTED_NAME_MAX,
    }
}

impl GuestMountState {
    fn task_key(task: DetTid) -> nsm::TaskKey {
        nsm::TaskKey(task.as_raw() as u64)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-nslinks): the number a task's
    // `ns/mnt` link shows.
    /// The number `task`'s mount namespace shows as its `ns/mnt` link's inode
    /// (`mnt:[N]`, the nsfs file's `st_ino`): the launch namespace's
    /// canonical number, and for a namespace the guest made one of its own,
    /// fixed by the model's numbering, never by the host's (which reuses a
    /// dead namespace's number). `None` while the model knows no namespace.
    pub(crate) fn mount_namespace_inode(&self, task: DetTid) -> Option<u64> {
        let ns = self.ns_of(task)?;
        Some(if Some(ns) == self.default_ns {
            crate::syscalls::INITIAL_MOUNT_NAMESPACE_INODE
        } else {
            crate::syscalls::GUEST_MOUNT_NAMESPACE_INODE_BASE + ns.0
        })
    }

    /// The modeled namespace `task` is in.
    fn ns_of(&self, task: DetTid) -> Option<nsm::NsId> {
        self.model
            .task_mount_ns(Self::task_key(task))
            .or(self.default_ns)
    }

    /// The user namespace that owns mount namespace `ns`, which `request_of`
    /// takes as the caller's for an unshare: the container's (`fallback`)
    /// for a namespace the model knows no owner of. A copy is locked and
    /// made a slave only when the new namespace's owner differs from the
    /// source's (`copy_mnt_ns`), so a nested unshare(CLONE_NEWNS) inside a
    /// user namespace the guest made must not be taken as one from the
    /// container's. Open problem: a caller that entered a user namespace by
    /// a separate unshare(CLONE_NEWUSER) is in a namespace the model does
    /// not see, and its unshare(CLONE_NEWNS) is still taken as one by the
    /// owner.
    fn owner_of(&self, ns: nsm::NsId, fallback: nsm::NsId) -> nsm::NsId {
        self.model
            .namespace(ns)
            .and_then(|namespace| namespace.owner_user_ns)
            .unwrap_or(fallback)
    }

    /// The root `chroot` gave `task`, when it is not its namespace's root
    /// (a root the model places on a mount of another namespace, as after an
    /// unshare, is not followed and counts as unplaced: `None`, and the
    /// caller is refused by name in `prepare`).
    fn moved_root(&self, task: DetTid, ns: nsm::NsId) -> Option<&nsm::PathInNs> {
        let root = self.roots.get(&Self::task_key(task))?;
        let at_namespace_root =
            Some(root.mount) == self.model.namespace_root(ns) && root.below_root.is_empty();
        (!at_namespace_root).then_some(root)
    }

    /// Whether `task`'s root is a model location in `ns`: its namespace's
    /// root, or a root `chroot` gave it on a mount of `ns`.
    fn root_placed(&self, task: DetTid, ns: nsm::NsId) -> bool {
        let key = Self::task_key(task);
        if self.chrooted.contains(&key) {
            return false;
        }
        match self.roots.get(&key) {
            None => true,
            Some(root) => self.model.mount(root.mount).is_some_and(|m| m.ns == ns),
        }
    }

    /// The caller's context, in model terms. Its root is its namespace's
    /// root, or the one `chroot` gave it (`roots`); its working directory,
    /// which the performer's operands never need (they arrive identified
    /// from the root), is taken to be its root.
    fn caller(&self, task: DetTid, ns: nsm::NsId) -> Option<nsm::CallerContext> {
        let root = match self.moved_root(task, ns) {
            Some(root) => root.clone(),
            None => nsm::PathInNs {
                mount: self.model.namespace_root(ns)?,
                below_root: Vec::new(),
            },
        };
        Some(nsm::CallerContext {
            task: Self::task_key(task),
            mount_ns: ns,
            cwd: root.clone(),
            root,
            // The capability in the caller's effective set, as its
            // transition's `Prepare` reported it: a guest can drop it
            // (capset is passed through; crun drops it for a container's
            // processes), and Linux then refuses with EPERM. Open problem:
            // a caller in a user namespace below its mount namespace's
            // owner holds no capability there whatever its set says.
            cap_sys_admin_in_owner: self
                .cap_sys_admin
                .get(&Self::task_key(task))
                .copied()
                .unwrap_or(false),
        })
    }

    /// Draw `count` numbers from the run's one sequence of names for
    /// overlayfs temporary files, in order, passing over the numbers in
    /// `taken`; fewer only when the sequence is used up.
    fn draw_overlay_temp_names(&mut self, count: u64, taken: &[u64]) -> Vec<u64> {
        let mut numbers = Vec::new();
        while (numbers.len() as u64) < count {
            let number = OVERLAY_TEMP_NAME_BASE + self.overlay_temp_names;
            if number > OVERLAY_TEMP_NAME_LAST {
                break;
            }
            self.overlay_temp_names += 1;
            if !taken.contains(&number) {
                numbers.push(number);
            }
        }
        numbers
    }

    /// Answer one request from the guest half.
    /// The cgroup-namespace roots of the task whose request comes next.
    pub(crate) fn set_reader_cgroup(&mut self, roots: ReaderCgroupRoots) {
        self.reader_cgroup = roots;
    }

    pub(crate) fn handle(
        &mut self,
        task: DetTid,
        rpc: MountRpc,
        numbering: &mut dyn MountNumbering,
        devices: &mut dyn DeviceNumbering,
        view: &StaticView,
        presentation: &DetPresentation,
    ) -> MountReply {
        match rpc {
            MountRpc::Prepare {
                kernel_ns,
                cap_sys_admin,
            } => {
                self.cap_sys_admin
                    .insert(Self::task_key(task), cap_sys_admin);
                self.prepare(task, kernel_ns)
            }
            MountRpc::Seed { table, now } => {
                let table = match Self::cgroup_roots_from_reader(
                    self.reader_cgroup.current.as_deref(),
                    &table,
                ) {
                    Ok(table) => table.into_owned(),
                    Err(detail) => return MountReply::Diverged { detail },
                };
                match self.seed(&table, now, numbering, devices, view) {
                    Ok(()) => {
                        self.number_seeded_peer_groups(task);
                        MountReply::Seeded
                    }
                    Err(detail) => MountReply::Diverged { detail },
                }
            }
            MountRpc::Reconcile { table, operands } => self.reconcile(task, &table, &operands),
            MountRpc::Decide { op, facts } => self.decide(task, &op, &facts, presentation),
            MountRpc::Commit {
                op,
                facts,
                outcome,
                now,
            } => self.commit(
                task,
                &op,
                &facts,
                outcome,
                now,
                numbering,
                devices,
                view,
                presentation,
            ),
            MountRpc::Render { task, mounts } => match self.render(task, mounts) {
                Ok(bytes) => MountReply::Rendered(bytes),
                Err(reason) => MountReply::Refuse {
                    errno: libc::EPERM,
                    reason,
                    unsupported: true,
                },
            },
            MountRpc::ReserveOverlayTempNames { count, taken } => MountReply::OverlayTempNames {
                numbers: self.draw_overlay_temp_names(count, &taken),
            },
            MountRpc::Chroot { root } => {
                self.chroot(task, root.as_ref());
                MountReply::Seeded
            }
            // Detcore's record of namespaces takes it (`tool_global`).
            MountRpc::PrepareCgroupRoot { .. } => MountReply::Seeded,
            MountRpc::CanEnterMountNs { kernel_ns } => self.can_enter_mount_ns(kernel_ns),
            MountRpc::EnteredMountNs { kernel_ns } => self.entered_mount_ns(task, kernel_ns),
            MountRpc::ExitReconciled { outcome } => {
                self.exit_reconciled(outcome);
                MountReply::Seeded
            }
            MountRpc::TrackOverlay {
                kernel_mount_id,
                work,
                path,
                layers,
            } => self.track_overlay(task, kernel_mount_id, work, &path, &layers),
            MountRpc::GuardedWorkDirs => MountReply::GuardedWorkDirs(self.guarded_work_dirs()),
            MountRpc::OverlayUnmountCandidates { target, detach } => {
                self.overlay_unmount_candidates(task, &target, detach)
            }
            MountRpc::OverlaysUnmounted { freed } => {
                MountReply::OverlaysToPresent(self.overlays_unmounted(task, &freed))
            }
            MountRpc::OverlayPresentation { sb, outcome } => {
                match outcome {
                    Ok(()) => {
                        self.guest_overlays.remove(&nsm::SbId(sb));
                    }
                    Err(why) => {
                        if let Some(overlay) = self.guest_overlays.get_mut(&nsm::SbId(sb)) {
                            overlay.unpresentable = Some(why);
                        }
                    }
                }
                MountReply::Seeded
            }
        }
    }

    /// The caller's root as a namespace-absolute path, when its namespace
    /// is modeled.
    fn caller_root_visible(&self, task: DetTid) -> Option<(nsm::NsId, Vec<u8>)> {
        let ns = self.ns_of(task)?;
        let caller = self.caller(task, ns)?;
        Some((ns, self.model.path_visible(&caller.root)?))
    }

    /// [`MountRpc::TrackOverlay`]: guard the new overlay's `work` directory
    /// until its names are presented. The mount recreated that directory
    /// (`ovl_workdir_create` removes an existing one, with what an earlier
    /// overlay left in it), so an earlier guest overlay recorded at the same
    /// place guards nothing any more. A guest overlay the new one stacks on
    /// (one of its layers lies on a mount of it) is held by the new one's
    /// private layer mount, beyond every mount the model sees.
    fn track_overlay(
        &mut self,
        task: DetTid,
        kernel_mount_id: u64,
        work: DirIdentity,
        path: &[u8],
        layers: &[u64],
    ) -> MountReply {
        let diverged = |detail: &str| MountReply::Diverged {
            detail: format!("tracking a new overlay's work directory: {detail}"),
        };
        let Some((_, root_visible)) = self.caller_root_visible(task) else {
            return diverged("the caller's mount namespace is not modeled");
        };
        let Some((new_mount, sb, covered)) =
            self.model.mount_by_kernel(kernel_mount_id).and_then(|id| {
                self.model
                    .mount(id)
                    .map(|mount| (id, mount.sb, mount.parent))
            })
        else {
            return diverged("the new overlay mount is not in the model");
        };
        let Some(rel) = below(path, b"/") else {
            return diverged("the path the kernel named for it is not absolute");
        };
        let path = nsm_join(&root_visible, &rel);
        self.guest_overlays
            .retain(|_, overlay| overlay.path != path);
        for layer in layers {
            // A layer the new overlay now covers (one at or below its own
            // mount point, which the kernel resolved before it attached the
            // mount) lies on the mount it covers.
            let mount = match self.model.mount_by_kernel(*layer) {
                Some(id) if id == new_mount => Some(covered),
                other => other,
            };
            let Some(held) = mount
                .and_then(|mount| self.model.mount(mount))
                .map(|mount| mount.sb)
            else {
                continue;
            };
            if let Some(overlay) = self.guest_overlays.get_mut(&held) {
                overlay.lifetime_unknown.get_or_insert_with(|| {
                    "another overlay uses it as a layer, and holds it as long as that one lives"
                        .to_owned()
                });
            }
        }
        self.guest_overlays.insert(
            sb,
            GuestOverlay {
                work,
                path,
                unpresentable: None,
                lifetime_unknown: None,
            },
        );
        MountReply::Seeded
    }

    /// Every mount of superblock `sb` in a modeled namespace, attached or
    /// detached.
    fn mounts_of(&self, sb: nsm::SbId) -> Vec<&nsm::Mount> {
        self.ns_by_kernel
            .values()
            .flat_map(|ns| self.model.mounts_in(*ns))
            .filter(|m| m.sb == sb)
            .collect()
    }

    /// Whether the model holds a mount of superblock `sb` that is attached
    /// in a modeled namespace.
    fn mounted_anywhere(&self, sb: nsm::SbId) -> bool {
        self.mounts_of(sb)
            .iter()
            .any(|m| m.state == nsm::MountState::Visible)
    }

    /// The answer to [`MountRpc::GuardedWorkDirs`], which the global state
    /// gives without logical time.
    pub(crate) fn guarded(&self) -> MountReply {
        MountReply::GuardedWorkDirs(self.guarded_work_dirs())
    }

    /// [`MountRpc::GuardedWorkDirs`]: every guest overlay's `work`
    /// directory, with why its names are not presented.
    fn guarded_work_dirs(&self) -> Vec<(DirIdentity, String)> {
        self.guest_overlays
            .iter()
            .map(|(sb, overlay)| {
                let why = match (&overlay.unpresentable, &overlay.lifetime_unknown) {
                    (Some(why), _) => format!("the kernel released the overlay, but {why}"),
                    (None, Some(why)) => {
                        format!("Detcore cannot tell when the kernel releases the overlay: {why}")
                    }
                    (None, None) if self.mounted_anywhere(*sb) => {
                        "the overlay is mounted".to_owned()
                    }
                    (None, None) => "the overlay is not released".to_owned(),
                };
                (overlay.work, why)
            })
            .collect()
    }

    /// The mount an unmount of `target` acts on: the mount it resolved on,
    /// or, at a mount root, the topmost mount stacked there, as `ksys_umount`
    /// looks its path up with `LOOKUP_MOUNTPOINT` (the model's own rule,
    /// `linux_ns_model` `plan_umount`).
    fn unmount_victim(&self, target: &WireFact) -> Option<nsm::MountId> {
        let mut victim = self.model.mount_by_kernel(target.kernel_mount_id)?;
        if target.is_mount_root {
            while let Some(above) = self.model.children(victim).into_iter().rev().find(|c| {
                self.model
                    .mount(*c)
                    .is_some_and(|m| m.mountpoint_in_parent.is_empty())
            }) {
                victim = above;
            }
        }
        Some(victim)
    }

    /// [`MountRpc::OverlayUnmountCandidates`]: whether an unmount of
    /// `target` can remove a mount of a guest overlay (the mount it acts on
    /// is one, which every copy propagation removes with it shares; or, for
    /// a lazy unmount, a mount below it is), and the guest-overlay mounts a
    /// lazy unmount detaches in the caller's namespace that the caller
    /// reaches from its root, to probe.
    fn overlay_unmount_candidates(
        &self,
        task: DetTid,
        target: &WireFact,
        detach: bool,
    ) -> MountReply {
        let none = MountReply::OverlayUnmountCandidates {
            affected: false,
            probes: Vec::new(),
        };
        if self.guest_overlays.is_empty() {
            return none;
        }
        let (Some((ns, root_visible)), Some(victim)) =
            (self.caller_root_visible(task), self.unmount_victim(target))
        else {
            return none;
        };
        let is_guest_overlay = |id: nsm::MountId| {
            self.model
                .mount(id)
                .is_some_and(|m| self.guest_overlays.contains_key(&m.sb))
        };
        let mut subtree = vec![victim];
        if detach {
            let mut at = 0;
            while at < subtree.len() {
                subtree.extend(self.model.children(subtree[at]));
                at += 1;
            }
        }
        let overlays: Vec<nsm::MountId> = subtree
            .into_iter()
            .filter(|id| is_guest_overlay(*id))
            .collect();
        let probes = if detach {
            overlays
                .iter()
                .filter_map(|id| {
                    let kernel = self.model.mount(*id)?.kernel_id?;
                    let path = self.model.visible_path(*id)?;
                    if self.model.mount_at_path(ns, &path) != Some(*id) {
                        return None;
                    }
                    let rel = below(&path, &root_visible)?;
                    Some((nsm_join(b"/", &rel), kernel))
                })
                .collect()
        } else {
            Vec::new()
        };
        MountReply::OverlayUnmountCandidates {
            affected: !overlays.is_empty(),
            probes,
        }
    }

    /// [`MountRpc::OverlaysUnmounted`]: after a committed unmount, the guest
    /// overlays it released, each with its `work` directory's identity and
    /// path from the caller's root.
    ///
    /// The model decides, from what it holds, not from host state: a guest
    /// overlay the call removed a mount of is released when no mount of it
    /// is left attached in any modeled namespace, and every detached one is
    /// a mount the kernel freed with its unmount: a plain unmount frees its
    /// victims (the kernel refuses one that is in use, `EBUSY`), and a lazy
    /// unmount frees a detached mount that held no reference before the
    /// call (`freed`, from an expiry probe). A detached mount that may still
    /// be held, by a file, a working directory or a mapping Detcore does not
    /// see, leaves the overlay's lifetime unknown for good: its names are
    /// never presented. So does a copy in a namespace the model does not
    /// hold, or a stacked overlay (`lifetime_unknown`). A mount namespace
    /// whose last task left keeps its mounts in the model, as it does not
    /// release namespaces; the kernel releases them on the host's timing,
    /// which therefore never decides anything here.
    fn overlays_unmounted(
        &mut self,
        task: DetTid,
        freed: &[u64],
    ) -> Vec<(u64, DirIdentity, Option<Vec<u8>>)> {
        let attached_before = std::mem::take(&mut self.overlays_attached_before);
        // The probed mounts the call detached, which nothing held: the
        // victim or any mount below it (the model's `removed` names only the
        // victims of a lazy unmount, not the subtree it detached with them).
        for kernel in freed {
            if let Some(id) = self.model.mount_by_kernel(*kernel)
                && self
                    .model
                    .mount(id)
                    .is_some_and(|m| m.state == nsm::MountState::Detached)
            {
                self.freed_detached.insert(id);
            }
        }
        // The guest overlays the call left with no attached mount (a plain
        // unmount deletes its victims' records, so they are found by what
        // was attached before it).
        let affected: Vec<nsm::SbId> = attached_before
            .into_iter()
            .filter(|sb| {
                self.guest_overlays.get(sb).is_some_and(|overlay| {
                    overlay.lifetime_unknown.is_none() && overlay.unpresentable.is_none()
                }) && !self.mounted_anywhere(*sb)
            })
            .collect();
        let root_visible = self.caller_root_visible(task).map(|(_, root)| root);
        let mut released = Vec::new();
        for sb in affected {
            let held = self
                .mounts_of(sb)
                .iter()
                .find(|m| {
                    m.state == nsm::MountState::Detached && !self.freed_detached.contains(&m.id)
                })
                .map(|m| m.id);
            let Some(overlay) = self.guest_overlays.get_mut(&sb) else {
                continue;
            };
            if held.is_some() {
                overlay.lifetime_unknown = Some(
                    "a lazy unmount detached a mount of it that a file, a working directory or a \
                     mapping may still hold, which Detcore does not see"
                        .to_owned(),
                );
                continue;
            }
            let path = root_visible
                .as_deref()
                .and_then(|root| below(&overlay.path, root))
                .map(|rel| nsm_join(b"/", &rel));
            released.push((sb.0, overlay.work, path));
        }
        released
    }

    /// A clone with `CLONE_NEWNS` that the model could not follow: the
    /// child's namespace holds a copy of every mount of `parent`'s, which
    /// the model does not see, so a guest overlay mounted there may live on
    /// in it.
    fn overlays_copied_out_of_sight(&mut self, parent: DetTid) {
        let Some(ns) = self.ns_of(parent) else {
            return;
        };
        let copied: Vec<nsm::SbId> = self
            .model
            .mounts_in(ns)
            .iter()
            .filter(|m| m.state == nsm::MountState::Visible)
            .map(|m| m.sb)
            .collect();
        for sb in copied {
            if let Some(overlay) = self.guest_overlays.get_mut(&sb) {
                overlay.lifetime_unknown.get_or_insert_with(|| {
                    "a clone copied a mount of it into a mount namespace the model does not hold"
                        .to_owned()
                });
            }
        }
    }

    /// Place the caller in the namespace the kernel numbers `kernel_ns`
    /// (its first call there needs a seed), and say where to list it from.
    /// A caller whose root `chroot` moved somewhere the model cannot place
    /// is refused by name here, before any reading: a seed or a check
    /// against the model needs the namespace listed from its root.
    /// Whether the model holds the mount namespace the kernel numbers
    /// `kernel_ns`, which a `setns` is about to enter: it holds the
    /// namespace the run started in and every one a guest call it followed
    /// made. A namespace it does not hold is refused by name before the
    /// call is made, since the model could not follow the move.
    fn can_enter_mount_ns(&self, kernel_ns: u64) -> MountReply {
        if self.ns_by_kernel.contains_key(&kernel_ns) {
            MountReply::Seeded
        } else {
            MountReply::Refuse {
                errno: libc::EPERM,
                reason: "the mount model does not hold the namespace the descriptor names"
                    .to_owned(),
                unsupported: true,
            }
        }
    }

    /// The sender's `setns` into the mount namespace the kernel numbers
    /// `kernel_ns` succeeded (`mntns_install`): Linux moved it there and
    /// set its root and working directory to that namespace's root (the
    /// topmost mount on its root), so the model places it there, its root
    /// no longer moved by any `chroot` it made before.
    fn entered_mount_ns(&mut self, task: DetTid, kernel_ns: u64) -> MountReply {
        let Some(ns) = self.ns_by_kernel.get(&kernel_ns).copied() else {
            return MountReply::Diverged {
                detail: "a setns entered a mount namespace the model does not hold".to_owned(),
            };
        };
        let key = Self::task_key(task);
        self.model.register_task(key, ns);
        self.roots.remove(&key);
        self.chrooted.remove(&key);
        MountReply::Seeded
    }

    fn prepare(&mut self, task: DetTid, kernel_ns: u64) -> MountReply {
        if self.pending_clones.contains(&Self::task_key(task)) {
            return MountReply::Refuse {
                errno: libc::EPERM,
                reason: "the clone that made the caller's mount namespace could not be modeled"
                    .to_owned(),
                unsupported: true,
            };
        }
        let refuse_unplaced = || MountReply::Refuse {
            errno: libc::EPERM,
            reason: "the caller changed its root with chroot to a place the mount model does \
                     not hold"
                .to_owned(),
            unsupported: true,
        };
        let Some(ns) = self.ns_by_kernel.get(&kernel_ns).copied() else {
            let key = Self::task_key(task);
            if self.chrooted.contains(&key) || self.roots.contains_key(&key) {
                return refuse_unplaced();
            }
            // The first namespace the model meets is the launch namespace,
            // seeded from the kernel; the model makes every later one itself,
            // so a namespace it does not know came from a call it did not see.
            if self.default_ns.is_some() {
                return MountReply::Refuse {
                    errno: libc::EPERM,
                    reason: "the caller's mount namespace was made by a call the mount model did \
                             not see"
                        .to_owned(),
                    unsupported: true,
                };
            }
            return MountReply::Prepared {
                needs_seed: true,
                list_from: None,
            };
        };
        if self.ns_of(task) != Some(ns) {
            self.model.register_task(Self::task_key(task), ns);
        }
        if !self.root_placed(task, ns) {
            return refuse_unplaced();
        }
        let list_from = match self.moved_root(task, ns) {
            None => None,
            Some(_) => {
                let top = self
                    .model
                    .namespace_root(ns)
                    .and_then(|root| self.model.mount(root))
                    .and_then(|root| root.kernel_id);
                match top {
                    Some(top) => Some(top),
                    None => return refuse_unplaced(),
                }
            }
        };
        MountReply::Prepared {
            needs_seed: false,
            list_from,
        }
    }

    /// The sender's `chroot` succeeded, to `root` (identified from its old
    /// root before the call): record it as a model location, or, when the
    /// model cannot place it, mark the task so its mount-family calls are
    /// refused by name.
    fn chroot(&mut self, task: DetTid, root: Option<&WireFact>) {
        let key = Self::task_key(task);
        let placed = root.zip(self.ns_of(task)).and_then(|(fact, ns)| {
            if !self.root_placed(task, ns) {
                return None;
            }
            let caller = self.caller(task, ns)?;
            let identified = self
                .lookups(&caller, std::slice::from_ref(&Ok(fact.clone())))
                .ok()?
                .pop()?
                .ok()?;
            let mount = self.model.mount_by_kernel(identified.kernel_mount_id)?;
            Some(nsm::PathInNs {
                mount,
                below_root: identified.below_mount_root,
            })
        });
        match placed {
            Some(root) => {
                self.chrooted.remove(&key);
                self.roots.insert(key, root);
            }
            None => {
                self.roots.remove(&key);
                self.chrooted.insert(key);
            }
        }
    }

    /// A clone (from Detcore's clone bookkeeping): `child` starts in
    /// `parent`'s mount namespace. A child with `CLONE_NEWNS` starts in the
    /// copy the parent committed right after the clone, before this
    /// registration (`MountOp::CloneMountNs`), or, when it could not, waits
    /// in `pending_clones`. Nothing is recorded for a parent in the launch
    /// namespace, or before the model exists.
    pub(crate) fn fork(&mut self, parent: DetTid, child: DetTid, new_mount_ns: bool) {
        if self.chrooted.contains(&Self::task_key(parent)) {
            self.chrooted.insert(Self::task_key(child));
        }
        // A child in a new mount namespace is placed by the clone's commit,
        // which the parent makes before it registers the child
        // (`MountOp::CloneMountNs`). One it did not place, and a child of a
        // task left unplaced, waits in `pending_clones`.
        let placed = self.model.task_mount_ns(Self::task_key(child)).is_some();
        if new_mount_ns && !placed {
            self.overlays_copied_out_of_sight(parent);
        }
        if (new_mount_ns && !placed) || self.pending_clones.contains(&Self::task_key(parent)) {
            self.pending_clones.insert(Self::task_key(child));
        }
        // A child starts with its parent's root (shared under CLONE_FS, a
        // copy otherwise; a later chroot by either is the sender's own).
        if let Some(root) = self.roots.get(&Self::task_key(parent)).cloned() {
            self.roots.insert(Self::task_key(child), root);
        }
        if let Some(ns) = self.ns_of(parent)
            && !new_mount_ns
            && self.default_ns != Some(ns)
        {
            self.model.register_task(Self::task_key(child), ns);
        }
    }

    /// A thread left (from Detcore's exit bookkeeping).
    pub(crate) fn forget(&mut self, task: DetTid) {
        self.model.forget_task(Self::task_key(task));
        self.chrooted.remove(&Self::task_key(task));
        self.roots.remove(&Self::task_key(task));
        self.cap_sys_admin.remove(&Self::task_key(task));
        self.pending_clones.remove(&Self::task_key(task));
    }

    /// Seed the caller's namespace (step C of the brief): every mount of the
    /// read-back, the ones the static container table hides never shown.
    fn seed(
        &mut self,
        table: &KernelTable,
        now: (i64, i32),
        numbering: &mut dyn MountNumbering,
        devices: &mut dyn DeviceNumbering,
        view: &StaticView,
    ) -> Result<(), String> {
        if self.ns_by_kernel.contains_key(&table.ns_id) {
            return Ok(());
        }
        // Only the launch namespace is seeded: the first one the model meets,
        // by Detcore's own record. Every other namespace is the model's copy,
        // made by the unshare or clone that made it (`MountOp::UnshareMountNs`,
        // `MountOp::CloneMountNs`), and a task in a namespace the model did not
        // make is refused by name before any reading (`prepare`). Mount IDs
        // cannot decide it: classic IDs are host-global and reused, so whether
        // a namespace held a static row's ID would depend on the host.
        if self.default_ns.is_some() {
            return Err(
                "a second mount namespace to seed: the model seeds only the launch namespace"
                    .to_owned(),
            );
        }
        let shown_row = |m: &KernelMount| -> Option<&ShownRow> {
            view.shown
                .as_ref()
                .and_then(|rows| rows.get(&u64::from(m.classic_id)))
        };
        let shows = |m: &KernelMount| view.shows(u64::from(m.classic_id), m);
        // The mounts copied in when the container's namespace was created
        // are locked to their parents (`lock_mnt_tree`); the mounts Hermit
        // installed afterwards are not. Unique IDs only grow, and every
        // host mount the static rule hides is such a copy, so a mount is a
        // copy when its ID is at most the largest hidden one.
        let copies_end = table
            .mounts
            .iter()
            .filter(|m| !shows(m))
            .map(|m| m.unique_id)
            .max()
            .unwrap_or(0);
        // Superblock facts are per superblock: a shown mount's presented
        // strings take precedence over the kernel's.
        let mut sb_facts: BTreeMap<u64, nsm::FsFacts> = BTreeMap::new();
        let mut sb_owned: BTreeMap<u64, bool> = BTreeMap::new();
        if self.mountpoint_rewrites.is_empty() {
            self.mountpoint_rewrites = view.mountpoint_rewrites.clone();
        }
        // The first shown row of a superblock decides its presented strings
        // (an installation's own row, which hermit-cli strips of host-owner
        // options, comes before the copies propagation made of it).
        let mut sb_from_shown: std::collections::BTreeSet<u64> = Default::default();
        let hidden_devices: std::collections::BTreeSet<u64> = table
            .mounts
            .iter()
            .filter(|m| !shows(m))
            .map(KernelMount::raw_device)
            .collect();
        for m in &table.mounts {
            let raw_dev = m.raw_device();
            let row = shown_row(m);
            if sb_from_shown.contains(&raw_dev) {
                continue;
            }
            if row.is_some() {
                sb_from_shown.insert(raw_dev);
            }
            if !sb_facts.contains_key(&raw_dev) || row.is_some() {
                let facts = match row {
                    Some(r) => nsm::FsFacts {
                        fs_type: r.fstype.clone(),
                        source: r.source.clone(),
                        super_options: r.super_options.clone(),
                        magic: m.magic,
                        dev_major: 0,
                        block_size: PRESENTED_BLOCK_SIZE,
                        name_max: PRESENTED_NAME_MAX,
                    },
                    // A keyed superblock a guest mount can reuse shows nothing
                    // of the host's configuration (`presented_keyed_facts`).
                    None if KEYED_FS.contains(&m.fs_type.as_slice()) => presented_keyed_facts(m),
                    None => nsm::FsFacts {
                        fs_type: m.fs_type.clone(),
                        source: m.source.clone(),
                        super_options: m.super_options(),
                        magic: m.magic,
                        dev_major: 0,
                        block_size: PRESENTED_BLOCK_SIZE,
                        name_max: PRESENTED_NAME_MAX,
                    },
                };
                sb_facts.insert(raw_dev, facts);
            }
            sb_owned.entry(raw_dev).or_insert_with(|| {
                CONTAINER_OWNED_FS.contains(&m.fs_type.as_slice())
                    && if view.mounts_locked {
                        // Every mount of a locked namespace is a copy, so an
                        // ID no longer tells Hermit's installations from the
                        // host's: a filesystem Hermit mounted is one that only
                        // shown rows are on.
                        shows(m) && !hidden_devices.contains(&raw_dev)
                    } else {
                        m.unique_id > copies_end
                    }
            });
        }
        let user_ns = match self.user_ns {
            Some(ns) => ns,
            None => {
                let mut ids = DetIds {
                    counters: &mut self.counters,
                    planned_mounts: VecDeque::new(),
                    planned_minors: VecDeque::new(),
                };
                let container = self
                    .model
                    .add_namespace(nsm::NsKind::User, None, None, &mut ids);
                // Where the container locks its mounts, the guest starts in a
                // user namespace nested in the container's, which owns the
                // launch namespace (`Container::lock_mounts`).
                let ns = if view.mounts_locked {
                    self.model.add_namespace(
                        nsm::NsKind::User,
                        Some(container),
                        Some(container),
                        &mut ids,
                    )
                } else {
                    container
                };
                self.container_user_ns = Some(container);
                self.user_ns = Some(ns);
                ns
            }
        };
        let container_user_ns = self.container_user_ns.unwrap_or(user_ns);
        // A `proc` or `mqueue` superblock belongs to the user namespace that
        // owns the PID or IPC namespace it shows (`proc_init_fs_context`,
        // `mqueue_init_fs_context`): the guest's own where the container made
        // those namespaces in the guest's user namespace, the container's
        // where a user namespace above the guest's owns them. Hermit's other
        // filesystems belong to the container's user namespace, whose
        // process mounted them.
        let (pid_above, ipc_above) = view.pid_and_ipc_owned_above;
        let owner_above = |above: bool| if above { container_user_ns } else { user_ns };
        let (proc_owner, mqueue_owner) = (owner_above(pid_above), owner_above(ipc_above));
        let owner_of = |fs_type: &[u8]| match fs_type {
            b"proc" => proc_owner,
            b"mqueue" => mqueue_owner,
            _ => container_user_ns,
        };
        let rows: Vec<nsm::KernelMount> = table.mounts.iter().map(KernelMount::model_row).collect();
        let by_unique: BTreeMap<u64, &KernelMount> =
            table.mounts.iter().map(|m| (m.unique_id, m)).collect();
        let mut seed_of = |row: &nsm::KernelMount| -> nsm::KernelSeed {
            let m = by_unique[&row.mount_id];
            // In a namespace the container locked, every mount but the
            // namespace's own root is locked (`lock_mnt_tree`), Hermit's
            // installations included.
            let locked = if view.mounts_locked {
                m.parent_unique_id != m.unique_id
            } else {
                m.unique_id <= copies_end
            };
            nsm::KernelSeed {
                fs: sb_facts[&row.superblock].clone(),
                root: shown_row(m).map(|r| r.root.clone()),
                locks: if locked {
                    nsm::MountLocks {
                        readonly: m.mnt_attr & MOUNT_ATTR_RDONLY != 0,
                        nodev: m.mnt_attr & MOUNT_ATTR_NODEV != 0,
                        nosuid: m.mnt_attr & MOUNT_ATTR_NOSUID != 0,
                        noexec: m.mnt_attr & MOUNT_ATTR_NOEXEC != 0,
                        atime: true,
                        to_parent: true,
                    }
                } else {
                    nsm::MountLocks::default()
                },
                sb_owner: sb_owned[&row.superblock].then(|| owner_of(&m.fs_type)),
                created: timespec(now),
            }
        };
        let mut ids = DetIds {
            counters: &mut self.counters,
            planned_mounts: VecDeque::new(),
            planned_minors: VecDeque::new(),
        };
        let ns = self
            .model
            .add_namespace(nsm::NsKind::Mount, None, Some(user_ns), &mut ids);
        self.model
            .seed_from_kernel(ns, &rows, &mut seed_of, &mut ids)
            .map_err(|error| error.to_string())?;
        drop(ids);
        // Presented numbers and devices, in row order (as the static
        // renderer numbers a view: rows, then the parent outside it).
        let mut shown_count = 0usize;
        for m in &table.mounts {
            let Some(id) = self.model.mount_by_kernel(m.unique_id) else {
                continue;
            };
            self.seeded.insert(id);
            if shows(m) {
                shown_count += 1;
                if let Some(number) = numbering.number(u64::from(m.classic_id)) {
                    self.presented.insert(id, number);
                }
                let sb = self.model.mount(id).map(|mount| mount.sb);
                if let Some(sb) = sb
                    && !self.presented_dev.contains_key(&sb)
                {
                    let raw = m.raw_device();
                    let metadata = view.device_rewrites.get(&raw).copied().unwrap_or(raw);
                    let dev = devices.number(metadata);
                    self.presented_dev
                        .insert(sb, (libc::major(dev), libc::minor(dev)));
                }
            }
        }
        if let Some(root) = table.mounts.iter().find(|m| {
            !by_unique.contains_key(&m.parent_unique_id) || m.parent_unique_id == m.unique_id
        }) && root.parent_unique_id != root.unique_id
            && let Some(number) = numbering.number(u64::from(root.classic_parent_id))
        {
            self.root_parent.insert(ns, number);
        }
        self.ns_by_kernel.insert(table.ns_id, ns);
        // The launch namespace: every task the model has not placed elsewhere.
        self.default_ns = Some(ns);
        // Only presented facts: how many host mounts the namespace holds is
        // the host's business and changes between runs.
        crate::detlog!(
            "[mounts] seeded mount namespace {} ({} mounts shown)",
            ns.0,
            shown_count
        );
        Ok(())
    }

    /// [`MountRpc::Reconcile`]: apply the host's detaches of mounts the
    /// guest is never shown. A namespace's copies of host mounts share
    /// their mount points' dentries with the host, so a host that removes
    /// such a directory detaches the copies in the guest's namespaces too,
    /// whatever their propagation (`detach_mounts`); no guest call caused
    /// it and no prediction can include it. Hidden mounts (the host mounts
    /// the static rule hides, and their copies) change nothing the guest
    /// observes, so the model follows the kernel there. A detached mount
    /// the guest is shown is a guest-visible change the host made: the run
    /// stops by name. The reading must otherwise agree with the model
    /// (`Model::detach_vanished`). Copies that another namespace's call made
    /// in the caller's namespace, which the model holds with no kernel ID,
    /// are bound from the same reading (`Model::sync_table`).
    fn reconcile(&mut self, task: DetTid, table: &KernelTable, operands: &[u64]) -> MountReply {
        let Some(ns) = self.ns_of(task) else {
            return MountReply::Diverged {
                detail: "the caller's mount namespace is not modeled".to_owned(),
            };
        };
        let table = match self.rebased_on_namespace_root(task, ns, table) {
            Ok(table) => table,
            Err(detail) => return MountReply::Diverged { detail },
        };
        let table =
            match Self::cgroup_roots_from_reader(self.reader_cgroup.current.as_deref(), &table) {
                Ok(normalized) => normalized.into_owned(),
                Err(detail) => return MountReply::Diverged { detail },
            };
        let table = &table;
        if self.ns_by_kernel.get(&table.ns_id) != Some(&ns) {
            return MountReply::Diverged {
                detail: "the reading is of another mount namespace than the caller's".to_owned(),
            };
        }
        if let Err(detail) = self.follow_root_changes(ns, table) {
            return MountReply::Diverged { detail };
        }
        let rows: Vec<nsm::KernelMount> = table.mounts.iter().map(KernelMount::model_row).collect();
        // Which mounts vanished, found on a copy: the reading must fit a
        // detach of whole subtrees (`detach_vanished`).
        let mut probe = self.model.clone();
        let detached = match probe.detach_vanished(ns, &rows) {
            Ok(detached) => detached,
            Err(divergence) => {
                return MountReply::Diverged {
                    detail: format!("a reading outside any transition: {}", divergence.detail),
                };
            }
        };
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-clonens): copies a call in
        // another mount namespace made here are bound at this namespace's
        // next reading.
        // A call in another mount namespace (a task that entered it with
        // setns, say) may have made copies of its mount here through
        // propagation, while that namespace's table was read back, not this
        // one's: the model holds them with no kernel ID, and an operand of
        // this call may resolve on one, naming an ID the model does not know.
        // Bind them from this reading, on the copy that already holds the
        // host's detaches (`Model::sync_table` checks the whole reading
        // against the model, binds only mounts with no ID yet, and changes
        // nothing when the reading does not match). A reading it cannot
        // match stops the run when an operand needs such a mount.
        if probe
            .mounts_in(ns)
            .iter()
            .any(|m| m.state == nsm::MountState::Visible && m.kernel_id.is_none())
        {
            match probe.sync_table(ns, &rows) {
                Ok(_) => {}
                Err(divergence)
                    if operands
                        .iter()
                        .any(|kernel| probe.mount_by_kernel(*kernel).is_none()) =>
                {
                    return MountReply::Diverged {
                        detail: format!(
                            "copies another namespace's call made here do not match this \
                             namespace's reading: {}",
                            divergence.detail
                        ),
                    };
                }
                Err(_) => {}
            }
        }
        if detached.is_empty() {
            self.model = probe;
            return MountReply::Seeded;
        }
        // The host detached mounts outside the guest's calls. The model
        // follows such a detach only where no guest result can observe it,
        // and stops the run by name everywhere else:
        // - a mount the guest is shown: its mountinfo row vanished;
        // - a mount an operand of the call about to be decided resolved on
        //   (identified before this reading);
        // - a mount whose location a guest path lookup reaches: a lookup
        //   through it answers differently once it is gone (ENOENT where it
        //   found a file, another filesystem's contents), whoever made the
        //   mount and whether or not it is shown.
        // What is followed is a subtree no guest root reaches, because a
        // mount covers its location (`location_reachable`): Hermit's own /run
        // covering the host's /run/user/<uid>, say. Its parent is marked as
        // host-changed, and a later call that reads that parent's children
        // stops then (`depends_on_host_change`).
        let operand_mounts: std::collections::BTreeSet<nsm::MountId> = operands
            .iter()
            .filter_map(|k| probe.mount_by_kernel(*k))
            .collect();
        let gone: std::collections::BTreeSet<nsm::MountId> = detached.iter().copied().collect();
        let mut followed: Vec<(nsm::MountId, &'static str)> = Vec::new();
        let mut beneath: Vec<nsm::MountId> = Vec::new();
        let mut decisive = None;
        for root in detached.iter().copied().filter(|id| {
            let parent = self.model.mount(*id).map_or(*id, |m| m.parent);
            parent == *id || !gone.contains(&parent)
        }) {
            let subtree: Vec<nsm::MountId> = detached
                .iter()
                .copied()
                .filter(|id| self.is_in_subtree(*id, root))
                .collect();
            match self.why_a_detach_stops(ns, root, &subtree, &operand_mounts, &[]) {
                Ok(BENEATH_A_LOCKED_MOUNT) => beneath.push(root),
                Ok(reason) => followed.push((root, reason)),
                Err((mount, why)) => {
                    decisive = Some((mount, why));
                    break;
                }
            }
        }
        if let Some((decisive, why)) = decisive {
            let path = self
                .model
                .visible_path(decisive)
                .map(|p| String::from_utf8_lossy(&p).into_owned())
                .unwrap_or_default();
            return MountReply::Diverged {
                detail: format!(
                    "a mount at {} vanished outside any of the guest's mount calls (a removed \
                     mount point detaches its mounts in every namespace), and {why}; results that \
                     consult it could differ between runs",
                    String::from_utf8_lossy(&self.presented_mount_point(path.as_bytes()))
                ),
            };
        }
        let parents = host_detach_parents(&probe, &detached);
        self.host_changed.extend(parents);
        self.record_beneath(ns, &beneath);
        self.record_followed(ns, &followed);
        self.model = probe;
        MountReply::Seeded
    }

    /// Whether the mount `id` is `root` or below it.
    fn is_in_subtree(&self, id: nsm::MountId, root: nsm::MountId) -> bool {
        let mut at = id;
        for _ in 0..1_000_000 {
            if at == root {
                return true;
            }
            match self.model.mount(at).map(|m| m.parent) {
                Some(parent) if parent != at => at = parent,
                _ => return false,
            }
        }
        false
    }

    /// Whether the host's detach of `subtree` (rooted at `root`, in `ns`) is
    /// followed (`Ok`, with the reason no guest result can observe it) or
    /// stops the run by name (`Err`, with the mount and why).
    ///
    /// It stops for a mount the guest is shown; for one an operand of the
    /// call resolved on (`operands`, identified before the reading, or
    /// `consulted` by the call being committed); for any task of `ns` whose
    /// root chroot moved; and, where a guest lookup reaches the subtree's
    /// location, for a mount a guest call made, copied, named or consulted.
    ///
    /// It follows only a subtree no guest root reaches (`covered`), by the
    /// lead-449 ruling on seat C finding 1 (2026-12-08, (B)): its change comes
    /// only through the host filesystem, which Hermit's stated scope leaves
    /// out, so L2 determinism is relative to an unchanging host filesystem
    /// for it. A subtree a guest lookup reaches stops the run, whoever made
    /// it (milestone seat A, finding A-M1).
    ///
    /// A covered subtree under a locked mount ([`BENEATH_A_LOCKED_MOUNT`],
    /// lead-449's ruling (A), 2026-12-08) is applied without being followed:
    /// no route of the guest's reaches it (`covered_by_a_locked_mount`), so
    /// its detach is not host input to the run at all.
    fn why_a_detach_stops(
        &self,
        ns: nsm::NsId,
        root: nsm::MountId,
        subtree: &[nsm::MountId],
        operands: &std::collections::BTreeSet<nsm::MountId>,
        consulted: &[nsm::MountId],
    ) -> Result<&'static str, (nsm::MountId, &'static str)> {
        if let Some(shown) = subtree.iter().find(|m| self.presented.contains_key(m)) {
            return Err((*shown, "the guest is shown it, so its mount table changed"));
        }
        if let Some(operand) = subtree
            .iter()
            .find(|m| operands.contains(m) || consulted.contains(m))
        {
            return Err((*operand, "an operand of the guest's call resolved on it"));
        }
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-locked-covers): a detach below
        // a locked cover of the launch namespace's, or a copy of one, is
        // applied whatever root a task has.
        // Below a locked cover the launch namespace had, or a copy of one,
        // no lookup reaches, from any root: a root a task takes by path
        // resolves through the cover (it cannot be unmounted, moved or
        // pivoted onto), and no guest reference predates it (Hermit placed
        // it before the guest started; a copy is made at once with what it
        // covers, and `copy_tree` keeps `MNT_LOCKED` on every copy but the
        // new bind's top). So a moved root changes nothing here.
        if self.covered_by_a_locked_launch_mount(ns, root) {
            return Ok(BENEATH_A_LOCKED_MOUNT);
        }
        if self.chroot_in_namespace(ns) {
            return Err((
                root,
                "a task of the namespace has a root chroot moved, from which a lookup can reach any \
                 place",
            ));
        }
        if !self.location_reachable(ns, root) {
            if self.covered_by_a_locked_mount(ns, root) {
                return Ok(BENEATH_A_LOCKED_MOUNT);
            }
            return Ok("covered");
        }
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-A-M1): a reachable subtree's
        // detach stops the run, whoever made it.
        // A subtree a guest lookup reaches: a lookup through it answers
        // differently once it is gone, so its detach stops the run by name
        // (ruling (B) as milestone seat A restated it, finding A-M1), naming
        // what the guest did with it where it did anything.
        for mount in subtree {
            if !self.seeded.contains(mount) && !self.host_copies.contains(mount) {
                return Err((
                    *mount,
                    "a guest call made it, and a guest path lookup reaches its location",
                ));
            }
            if self.copied.contains(mount) {
                return Err((
                    *mount,
                    "a guest call copied it, and a guest path lookup reaches its location",
                ));
            }
            if self.touched.contains(mount) {
                return Err((
                    *mount,
                    "a guest call named or consulted it, and a guest path lookup reaches its \
                     location",
                ));
            }
        }
        Err((root, "a guest path lookup reaches its location"))
    }

    /// Record, for the run's evidence, the host detaches followed as host
    /// input (each subtree root and why no guest result can observe it), and
    /// say so in one machine-readable line with a stable prefix on Hermit's
    /// own stderr. Host facts only, and never a compared line: which host
    /// mounts vanished, and their kernel IDs, depend on the host. So it is
    /// not a log record, since `--verify` compares each run's log (its INFO
    /// records, or every record under the full-trace comparison) while
    /// Hermit's stderr is outside every comparison; nor is it filtered by the
    /// log level, so it is never silent.
    fn record_followed(&mut self, ns: nsm::NsId, followed: &[(nsm::MountId, &'static str)]) {
        if followed.is_empty() {
            return;
        }
        let mut listed = Vec::new();
        for (mount, reason) in followed {
            let entry = detcore_model::summary::FollowedHostMount {
                kernel_id: self
                    .model
                    .mount(*mount)
                    .and_then(|m| m.kernel_id)
                    .unwrap_or_default(),
                mount_point: self
                    .model
                    .visible_path(*mount)
                    .map(|p| String::from_utf8_lossy(&p).into_owned())
                    .unwrap_or_default(),
                reason: (*reason).to_owned(),
            };
            listed.push(format!(
                "{}:{}:{}",
                entry.kernel_id, entry.reason, entry.mount_point
            ));
            self.followed.push(entry);
        }
        use std::io::Write;
        let _ = writeln!(
            crate::util::RetryingStderr,
            "HERMIT_HOST_MOUNT_FOLLOWED count={} namespace={} mounts=[{}] (host mounts the host \
             detached, followed as host input: L2 holds relative to an unchanging host \
             filesystem for them)",
            followed.len(),
            ns.0,
            listed.join(" ")
        );
    }

    /// Say, for audit, which host mounts the host detached below a locked
    /// cover ([`BENEATH_A_LOCKED_MOUNT`]): applied without being followed,
    /// since no route of the guest's reaches them, so never host input to
    /// the run, nor a reason to withhold an L2 claim. One machine-readable
    /// line on Hermit's own stderr, outside every comparison, as
    /// [`Self::record_followed`] writes its own (delta review, seat A on
    /// 74499e29).
    fn record_beneath(&self, ns: nsm::NsId, beneath: &[nsm::MountId]) {
        if beneath.is_empty() {
            return;
        }
        let listed: Vec<String> = beneath
            .iter()
            .map(|mount| {
                format!(
                    "{}:{}",
                    self.model
                        .mount(*mount)
                        .and_then(|m| m.kernel_id)
                        .unwrap_or_default(),
                    self.model
                        .visible_path(*mount)
                        .map(|p| String::from_utf8_lossy(&p).into_owned())
                        .unwrap_or_default()
                )
            })
            .collect();
        use std::io::Write;
        let _ = writeln!(
            crate::util::RetryingStderr,
            "HERMIT_HOST_MOUNT_BELOW_LOCKED_COVER count={} namespace={} mounts=[{}] (host mounts \
             the host detached below a locked cover, applied without being followed: no route \
             of the guest's reaches them; for audit, outside every comparison)",
            beneath.len(),
            ns.0,
            listed.join(" ")
        );
    }

    /// The host mounts the host detached that the model followed as host
    /// input, for the run's summary.
    pub(crate) fn followed_host_mounts(&self) -> Vec<detcore_model::summary::FollowedHostMount> {
        self.followed.clone()
    }

    /// [`MountRpc::ExitReconciled`]: the first outcome the guest's first
    /// process tells is kept.
    pub(crate) fn exit_reconciled(&mut self, outcome: Result<(), String>) {
        self.exit_reconcile.get_or_insert(outcome);
    }

    /// Why the mount namespace of the guest's first process was not
    /// reconciled at its end, for the run's summary
    /// (`RunSummary::exit_reconcile_not_taken`): the reason its reading gave,
    /// or, where it told nothing, that it ended without `exit_group`. `None`
    /// where it was reconciled, and where the model holds no namespace: no
    /// mount-family call was made, so nothing the model holds can be stale.
    pub(crate) fn exit_reconcile_not_taken(&self) -> Option<String> {
        if self.ns_by_kernel.is_empty() {
            return None;
        }
        match &self.exit_reconcile {
            Some(Ok(())) => None,
            Some(Err(reason)) => Some(reason.clone()),
            None => Some(
                "the guest's first process ended without exit_group (killed by a signal, or \
                 the run stopped first)"
                    .to_owned(),
            ),
        }
    }

    /// Whether a task of `ns` has a root `chroot` moved, placed or not: a
    /// lookup from it can start inside a covered place.
    fn chroot_in_namespace(&self, ns: nsm::NsId) -> bool {
        self.roots
            .values()
            .any(|root| self.model.mount(root.mount).is_some_and(|m| m.ns == ns))
            || self
                .chrooted
                .iter()
                .any(|task| self.model.task_mount_ns(*task).or(self.default_ns) == Some(ns))
    }

    /// Whether a guest path lookup can reach the location of `mount` in
    /// `ns`: walking up from it to the namespace's root, no step's location
    /// is covered by another mount (`lookup_mnt` resolves a path to the
    /// topmost mount there). A sibling mounted on a directory at or above
    /// the step's mount point covers it, as a mount stacked on the parent's
    /// root does; a sibling at the same place covers it only if it was
    /// mounted later (it is on top). A task whose root `chroot` moved can
    /// start a lookup inside a covered place, so with one in `ns` every
    /// location counts as reachable. Lookups from a working directory or an
    /// open directory inside a place covered after the fact are not
    /// followed.
    fn location_reachable(&self, ns: nsm::NsId, mount: nsm::MountId) -> bool {
        if self.chroot_in_namespace(ns) {
            return true;
        }
        let covers = |above: &[u8], below: &[u8]| {
            above.is_empty()
                || below == above
                || below
                    .strip_prefix(above)
                    .is_some_and(|rest| rest.first() == Some(&b'/'))
        };
        let mut at = mount;
        for _ in 0..=self.model.mounts_in(ns).len() {
            let Some(m) = self.model.mount(at) else {
                return true;
            };
            if m.parent == at {
                return true;
            }
            let covered = self.model.children(m.parent).into_iter().any(|sibling| {
                sibling != at
                    && self.model.mount(sibling).is_some_and(|s| {
                        covers(&s.mountpoint_in_parent, &m.mountpoint_in_parent)
                            && (s.mountpoint_in_parent != m.mountpoint_in_parent || s.seq > m.seq)
                    })
            });
            if covered {
                return false;
            }
            at = m.parent;
        }
        true
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-locked-covers): a host detach below a
    // locked cover is applied without being counted as followed host input.
    /// Whether a locked mount covers the location of `mount` in `ns`: walking
    /// up from it to the namespace's root as [`Self::location_reachable`]
    /// does, some step's location is covered by a sibling locked to its
    /// parent (`MountLocks::to_parent`, `MNT_LOCKED`). The guest can neither
    /// unmount, move nor `pivot_root` onto such a mount (EINVAL), and neither
    /// a lazy unmount of an ancestor nor the end of the namespace detaches it
    /// from its parent (`disconnect_mount`, `lock_mnt_tree`), so no lookup of
    /// the guest's reaches the location again, from any root, working
    /// directory or descriptor: what the host does below it the guest cannot
    /// observe. Every mount Hermit placed is locked where the container locks
    /// its mounts (`StaticView::mounts_locked`), and copies of a mount keep
    /// its lock (`clone_mnt`), except the top of a bind.
    fn covered_by_a_locked_mount(&self, ns: nsm::NsId, mount: nsm::MountId) -> bool {
        self.covered_by_a_locked_mount_such_that(ns, mount, |_| true)
    }

    /// [`Self::covered_by_a_locked_mount`] where the locked cover is one the
    /// launch namespace had (`seeded`) or a copy of one (`launch_copies`):
    /// no guest reference reaches below such a cover, so its subtree is
    /// unreachable from any root a task has, a moved one included.
    fn covered_by_a_locked_launch_mount(&self, ns: nsm::NsId, mount: nsm::MountId) -> bool {
        self.covered_by_a_locked_mount_such_that(ns, mount, |cover| {
            self.seeded.contains(&cover) || self.launch_copies.contains(&cover)
        })
    }

    /// The walk of [`Self::covered_by_a_locked_mount`], counting only covers
    /// `eligible` admits.
    fn covered_by_a_locked_mount_such_that(
        &self,
        ns: nsm::NsId,
        mount: nsm::MountId,
        eligible: impl Fn(nsm::MountId) -> bool,
    ) -> bool {
        let covers = |above: &[u8], below: &[u8]| {
            above.is_empty()
                || below == above
                || below
                    .strip_prefix(above)
                    .is_some_and(|rest| rest.first() == Some(&b'/'))
        };
        let mut at = mount;
        for _ in 0..=self.model.mounts_in(ns).len() {
            let Some(m) = self.model.mount(at) else {
                return false;
            };
            if m.parent == at {
                return false;
            }
            let locked_cover = self.model.children(m.parent).into_iter().any(|sibling| {
                sibling != at
                    && eligible(sibling)
                    && self.model.mount(sibling).is_some_and(|s| {
                        s.state == nsm::MountState::Visible
                            && s.locks.to_parent
                            && covers(&s.mountpoint_in_parent, &m.mountpoint_in_parent)
                            && (s.mountpoint_in_parent != m.mountpoint_in_parent || s.seq > m.seq)
                    })
            });
            if locked_cover {
                return true;
            }
            at = m.parent;
        }
        false
    }

    /// Hidden mounts the host detached while the call was performed, between
    /// the reading before it and the reading back after it (review W36),
    /// followed as `reconcile` follows them between calls: a vanished
    /// subtree that the call did not consult, that holds no mount the guest
    /// is shown, and whose location no guest root reaches
    /// (`location_reachable`) is detached in the model, and its parent
    /// marked as host-changed, before the call is committed. Any other vanished mount,
    /// the call's own victims among them, is left to the commit's check
    /// against the reading back, which stops the run by name if the call
    /// cannot explain it.
    fn follow_detaches_during_call(
        &mut self,
        ns: nsm::NsId,
        table: &KernelTable,
        facts: &[Result<WireFact, i32>],
    ) -> Result<(), String> {
        let listed: std::collections::BTreeSet<u64> =
            table.mounts.iter().map(|m| m.unique_id).collect();
        let vanished: std::collections::BTreeSet<nsm::MountId> = self
            .model
            .mounts_in(ns)
            .into_iter()
            .filter(|m| m.state == nsm::MountState::Visible)
            .filter(|m| m.kernel_id.is_some_and(|k| !listed.contains(&k)))
            .map(|m| m.id)
            .collect();
        if vanished.is_empty() {
            return Ok(());
        }
        let consulted: Vec<nsm::MountId> = self.consulted_by(facts).into_iter().collect();
        let no_operands = std::collections::BTreeSet::new();
        let mut roots = Vec::new();
        let mut followed = Vec::new();
        let mut beneath: Vec<nsm::MountId> = Vec::new();
        for id in &vanished {
            let parent = self.model.mount(*id).map_or(*id, |m| m.parent);
            if parent != *id && vanished.contains(&parent) {
                continue;
            }
            let mut subtree = vec![*id];
            let mut at = 0;
            while at < subtree.len() {
                subtree.extend(self.model.children(subtree[at]));
                at += 1;
            }
            // A subtree only part of which vanished, or one the rule does not
            // follow, is left to the commit's check, which stops by name.
            if !subtree.iter().all(|m| vanished.contains(m)) {
                continue;
            }
            if let Ok(reason) = self.why_a_detach_stops(ns, *id, &subtree, &no_operands, &consulted)
            {
                roots.push(*id);
                if reason == BENEATH_A_LOCKED_MOUNT {
                    beneath.push(*id);
                } else {
                    followed.push((*id, reason));
                }
            }
        }
        if roots.is_empty() {
            return Ok(());
        }
        // The identities, before the detach makes the mounts invisible.
        self.record_beneath(ns, &beneath);
        self.record_followed(ns, &followed);
        let rows: Vec<nsm::KernelMount> = table.mounts.iter().map(KernelMount::model_row).collect();
        let detached = self
            .model
            .detach_vanished_during_call(ns, &roots, &rows)
            .map_err(|divergence| divergence.detail)?;
        let parents = host_detach_parents(&self.model, &detached);
        self.host_changed.extend(parents);
        Ok(())
    }

    /// A new namespace's read-back lacks the copies of `uncopied`, mounts of
    /// the copied namespace `ns`, and nothing else disagrees with the model
    /// (`nsm::Divergence::uncopied`): the host detached them between the
    /// reading before the call and the copy, or their copies right after it
    /// (a removed mount point detaches its mounts in every namespace). The
    /// reconcile's rule decides each subtree ([`Self::why_a_detach_stops`],
    /// as [`Self::follow_detaches_during_call`] applies it to a call's own
    /// namespace), but only a detach below a locked cover of the launch
    /// namespace's, or a copy of one ([`BENEATH_A_LOCKED_MOUNT`]), is applied
    /// here: logged for audit, then applied to `ns`, so that the copy,
    /// admitted again, holds none of them. Stricter than the reconcile: a
    /// subtree the rule would follow as host input (below a cover a guest
    /// made) keeps the commit's divergence, as does one it stops at. Returns
    /// whether the detaches were applied; when not, nothing changed.
    fn apply_uncopied(
        &mut self,
        ns: nsm::NsId,
        uncopied: &[nsm::MountId],
        rows: &[nsm::KernelMount],
        facts: &[Result<WireFact, i32>],
    ) -> bool {
        let consulted: Vec<nsm::MountId> = self.consulted_by(facts).into_iter().collect();
        let no_operands = std::collections::BTreeSet::new();
        for root in uncopied {
            let mut subtree = vec![*root];
            let mut at = 0;
            while at < subtree.len() {
                subtree.extend(self.model.children(subtree[at]));
                at += 1;
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(nested-containers-locked-covers): a host detach
            // below a locked cover that a namespace copy is found to lack is
            // applied without being counted as followed host input.
            if !matches!(
                self.why_a_detach_stops(ns, *root, &subtree, &no_operands, &consulted),
                Ok(BENEATH_A_LOCKED_MOUNT)
            ) {
                return false;
            }
        }
        let mut probe = self.model.clone();
        let Ok(detached) = probe.detach_vanished_during_call(ns, uncopied, rows) else {
            return false;
        };
        // The identities, before the detach makes the mounts invisible.
        self.record_beneath(ns, uncopied);
        let parents = host_detach_parents(&probe, &detached);
        self.host_changed.extend(parents);
        self.model = probe;
        true
    }

    /// `table` with every cgroup mount's root restated from the container's
    /// cgroup namespace root, the form the model holds (`cgroup_from_reader`):
    /// Linux names a cgroup mount's root from the reading task's cgroup
    /// namespace root (`cgroup_show_path`), here `reader`. A reading with a
    /// cgroup mount by a task whose namespace root Detcore did not learn
    /// (`None`) stops the run by name: the model cannot place that root.
    fn cgroup_roots_from_reader<'t>(
        reader: Option<&[u8]>,
        table: &'t KernelTable,
    ) -> Result<std::borrow::Cow<'t, KernelTable>, String> {
        if !table.mounts.iter().any(|m| is_cgroup_fs(&m.fs_type)) {
            return Ok(std::borrow::Cow::Borrowed(table));
        }
        let Some(reader) = reader else {
            return Err(
                "a task whose cgroup namespace root Detcore did not learn read a cgroup mount, \
                 whose root Linux names from that namespace's root"
                    .to_owned(),
            );
        };
        if reader.is_empty() {
            return Ok(std::borrow::Cow::Borrowed(table));
        }
        let mut table = table.clone();
        for row in table.mounts.iter_mut().filter(|m| is_cgroup_fs(&m.fs_type)) {
            row.root = cgroup_from_reader(reader, &row.root);
        }
        Ok(std::borrow::Cow::Owned(table))
    }

    /// Roots the host renamed, outside the guest's calls, on mounts the model
    /// holds in `ns`: when the host replaces or removes the file or directory
    /// a bind's root is (a service refreshing a bound file under /etc by a
    /// rename over it), the mount stays attached on the old dentry and Linux
    /// names its root `<path>//deleted` from then on. That is host input, as
    /// a host file change is. A hidden mount's new root name is followed: no
    /// row the guest is shown carries it, and no call the guest can make
    /// reads a hidden mount's root (a bind of a hidden source is refused by
    /// name; a recursive bind's copies of it are hidden too). A mount the
    /// guest is shown whose root changed stops the run by name.
    fn follow_root_changes(&mut self, ns: nsm::NsId, table: &KernelTable) -> Result<(), String> {
        for row in &table.mounts {
            let Some(id) = self.model.mount_by_kernel(row.unique_id) else {
                continue;
            };
            let changed = self.model.mount(id).is_some_and(|m| {
                m.ns == ns && m.state == nsm::MountState::Visible && m.kernel_root != row.root
            });
            if !changed {
                continue;
            }
            if self.presented.contains_key(&id) {
                let path = self
                    .model
                    .visible_path(id)
                    .map(|p| String::from_utf8_lossy(&p).into_owned())
                    .unwrap_or_default();
                return Err(format!(
                    "the host changed the root of a mount the guest is shown ({}) outside any of \
                     its mount calls: the file or directory it binds was replaced or removed",
                    String::from_utf8_lossy(&self.presented_mount_point(path.as_bytes()))
                ));
            }
            self.model
                .follow_kernel_root(id, row.root.clone())
                .map_err(|divergence| divergence.detail)?;
            // Host facts only, and never a compared line.
            tracing::warn!(
                "[mounts] the host changed the root of a hidden mount in model namespace {} (a \
                 bound file or directory was replaced or removed)",
                ns.0
            );
        }
        Ok(())
    }

    /// The mounts a call with operands `facts` consults: the mounts its
    /// operands resolved on, the mounts stacked on them, their parents and
    /// their children.
    fn consulted_by(
        &self,
        facts: &[Result<WireFact, i32>],
    ) -> std::collections::BTreeSet<nsm::MountId> {
        let mut out = std::collections::BTreeSet::new();
        for fact in facts.iter().flatten() {
            let Some(mut id) = self.model.mount_by_kernel(fact.kernel_mount_id) else {
                continue;
            };
            loop {
                out.insert(id);
                if let Some(parent) = self.model.mount(id).map(|m| m.parent) {
                    out.insert(parent);
                }
                let children = self.model.children(id);
                out.extend(children.iter().copied());
                match children.into_iter().find(|c| {
                    self.model
                        .mount(*c)
                        .is_some_and(|m| m.mountpoint_in_parent.is_empty())
                }) {
                    Some(above) => id = above,
                    None => break,
                }
            }
        }
        out
    }

    /// Why the call `op`, whose operands resolved as `facts`, depends on a
    /// host change the model followed (`host_changed`), if it does. A host
    /// detach changes one thing about the mounts that remain: the child set
    /// of the detached subtree's parent (and of the copies a call made of
    /// it). The calls whose admission or result reads a child set, and so
    /// stop here, are:
    /// - a non-lazy umount of a host-changed mount that is not locked:
    ///   `do_umount`'s busy check (`propagate_mount_busy`) counts its
    ///   children;
    /// - a non-recursive bind of a host-changed mount: `has_locked_children`;
    /// - a move of a host-changed mount or of an ancestor of one:
    ///   `do_move_mount` refuses a tree holding an unbindable mount under a
    ///   shared parent (`tree_contains_unbindable`).
    ///
    /// - an umount (lazy or not) or a move of a mount that covers a place
    ///   holding a host-changed mount: the host's detach was followed only
    ///   because no guest lookup reached that place (`location_reachable`),
    ///   and the call makes it reachable.
    ///
    /// Calls that do not stop, with the kernel rule that makes their answer
    /// the same either way:
    /// - a non-lazy umount of a locked mount: `can_umount` returns EINVAL for
    ///   MNT_LOCKED before `do_umount` looks at children (mounts copied into
    ///   the container, which has its own user namespace, are locked, and so
    ///   are their copies; only a bind's root is not). The model infers the
    ///   locks of the mounts it seeded, so its EINVAL is the kernel's to
    ///   confirm (`MountReply::ConfirmRefusal`): a wrong lock is a stop;
    /// - a lazy umount: MNT_DETACH skips the busy check, and the mounts it
    ///   removes beyond the guest's shown ones are hidden (never rendered;
    ///   the compared summary counts shown mounts only);
    /// - a recursive bind (`copy_tree` reads no child set for its answer;
    ///   its copies of a host-changed mount are host-changed in turn), a
    ///   new mount or a remount on a host-changed mount, and a propagation
    ///   change: none reads the children for its answer, and what they do
    ///   to hidden mounts is never rendered.
    fn depends_on_host_change(
        &self,
        op: &MountOp,
        facts: &[Result<WireFact, i32>],
    ) -> Option<String> {
        let changed = |fact: Option<&Result<WireFact, i32>>| -> Option<nsm::MountId> {
            let fact = fact?.as_ref().ok()?;
            let mount = self.model.mount_by_kernel(fact.kernel_mount_id)?;
            // `umount2` steps onto the topmost mount stacked on a mount root
            // (LOOKUP_MOUNTPOINT); any of the stack can be the one.
            let mut stack = vec![mount];
            while let Some(above) = self
                .model
                .children(*stack.last().expect("non-empty"))
                .into_iter()
                .find(|c| {
                    self.model
                        .mount(*c)
                        .is_some_and(|m| m.mountpoint_in_parent.is_empty())
                })
            {
                stack.push(above);
            }
            stack.into_iter().find(|m| self.host_changed.contains(m))
        };
        // The mount an umount removes (the topmost stacked at its operand)
        // or a move takes away: what it covered becomes reachable.
        let removed = match op {
            MountOp::Umount { .. } => facts.first().and_then(|fact| {
                let fact = fact.as_ref().ok()?;
                let mut mount = self.model.mount_by_kernel(fact.kernel_mount_id)?;
                while let Some(above) = self.model.children(mount).into_iter().find(|c| {
                    self.model
                        .mount(*c)
                        .is_some_and(|m| m.mountpoint_in_parent.is_empty())
                }) {
                    mount = above;
                }
                Some(mount)
            }),
            MountOp::Mount { flags, .. } if flags & nsm::MS_MOVE != 0 => facts
                .first()
                .and_then(|fact| fact.as_ref().ok())
                .and_then(|fact| self.model.mount_by_kernel(fact.kernel_mount_id)),
            _ => None,
        };
        if let Some(uncovered) = removed.and_then(|mount| self.covered_host_change(mount)) {
            let path = self
                .model
                .visible_path(uncovered)
                .map(|p| String::from_utf8_lossy(&p).into_owned())
                .unwrap_or_default();
            return Some(format!(
                "the host detached a mount below {} outside any of the guest's mount calls, where \
                 no guest lookup reached, and the call uncovers that place: lookups there answer \
                 differently once it is gone",
                String::from_utf8_lossy(&self.presented_mount_point(path.as_bytes()))
            ));
        }
        let (mount, what) = match op {
            MountOp::Umount { flags, .. } if flags & nsm::MNT_DETACH == 0 => {
                let mount = changed(facts.first())?;
                if self.model.mount(mount).is_some_and(|m| m.locks.to_parent) {
                    return None;
                }
                (
                    mount,
                    "an umount of it is busy with the child in one run and not in another",
                )
            }
            MountOp::Mount { flags, .. }
                if flags & nsm::MS_BIND != 0
                    && flags & (nsm::MS_REC | nsm::MS_REMOUNT | nsm::MS_MOVE) == 0 =>
            {
                let mount = changed(facts.first())?;
                (mount, "a bind of it checks the locked children it had")
            }
            MountOp::Mount { flags, .. } if flags & nsm::MS_MOVE != 0 => {
                let fact = facts.first()?.as_ref().ok()?;
                let moved = self.model.mount_by_kernel(fact.kernel_mount_id)?;
                // The moved tree holds a host-changed mount: the moved mount
                // itself, or a descendant of it.
                let mount = self.host_changed.iter().copied().find(|changed| {
                    let mut at = *changed;
                    loop {
                        if at == moved {
                            return true;
                        }
                        match self.model.mount(at).map(|m| m.parent) {
                            Some(parent) if parent != at => at = parent,
                            _ => return false,
                        }
                    }
                })?;
                (
                    mount,
                    "a move of the tree holding it checks that tree for unbindable mounts",
                )
            }
            _ => return None,
        };
        let path = self
            .model
            .visible_path(mount)
            .map(|p| String::from_utf8_lossy(&p).into_owned())
            .unwrap_or_default();
        Some(format!(
            "the host detached a mount below {} outside any of the guest's mount calls, and the \
             call depends on it: {what}; results could differ between runs",
            String::from_utf8_lossy(&self.presented_mount_point(path.as_bytes()))
        ))
    }

    /// A host-changed mount (`host_changed`) in the place `mount` covers: its
    /// parent when it is stacked on the parent's root (it covers the whole
    /// parent) or the parent itself (conservatively, for the parent's own
    /// directories under the mount point), or a mount below the parent whose
    /// path from the parent lies under `mount`'s mount point.
    fn covered_host_change(&self, mount: nsm::MountId) -> Option<nsm::MountId> {
        let m = self.model.mount(mount)?;
        let parent = m.parent;
        if parent == mount {
            return None;
        }
        let covers = |above: &[u8], below: &[u8]| {
            above.is_empty()
                || below == above
                || below
                    .strip_prefix(above)
                    .is_some_and(|rest| rest.first() == Some(&b'/'))
        };
        self.host_changed.iter().copied().find(|changed| {
            if *changed == parent {
                return true;
            }
            // The child of `parent` on the way up from the changed mount.
            let mut at = *changed;
            for _ in 0..=self.model.mounts_in(m.ns).len() {
                let Some(up) = self.model.mount(at) else {
                    return false;
                };
                if up.parent == at {
                    return false;
                }
                if up.parent == parent {
                    return at != mount
                        && covers(&m.mountpoint_in_parent, &up.mountpoint_in_parent);
                }
                at = up.parent;
            }
            false
        })
    }

    /// Why a bind is refused by name when its source lies on a mount the
    /// guest is not shown (third review seat, finding 5): the copy would be
    /// shown with that host filesystem's facts, its device path, its
    /// options and the host path of its root within the filesystem, which
    /// Detcore does not present (the static container table never shows a
    /// hidden mount). A remount or a move is not a bind of a source.
    fn hidden_bind_source(
        &self,
        op: &MountOp,
        facts: &[Result<WireFact, i32>],
    ) -> Option<&'static str> {
        let MountOp::Mount { flags, .. } = op else {
            return None;
        };
        if flags & nsm::MS_BIND == 0 || flags & (nsm::MS_REMOUNT | nsm::MS_MOVE) != 0 {
            return None;
        }
        let source = facts.first()?.as_ref().ok()?;
        let mount = self.model.mount_by_kernel(source.kernel_mount_id)?;
        (!self.presented.contains_key(&mount)).then_some(
            "a bind whose source is on a mount the guest is not shown (a host mount whose \
             filesystem facts Detcore does not present)",
        )
    }

    /// Record the mounts a guest call's operands resolved on, with their
    /// parents and their children, as consulted by that call
    /// ([`Self::touched`]).
    fn note_touched(&mut self, facts: &[Result<WireFact, i32>]) {
        for fact in facts.iter().flatten() {
            let Some(id) = self.model.mount_by_kernel(fact.kernel_mount_id) else {
                continue;
            };
            self.touched.insert(id);
            if let Some(parent) = self.model.mount(id).map(|m| m.parent) {
                self.touched.insert(parent);
            }
            for child in self.model.children(id) {
                self.touched.insert(child);
            }
        }
    }

    /// Convert the guest half's lookups into the model's, relative to the
    /// model's view of the caller's namespace.
    /// `table` with every mount point absolute from its namespace's root,
    /// the form seeding and every observation share
    /// (`nsm::KernelMount::mount_point`). Unchanged for a caller at its
    /// namespace's root; for one whose root `chroot` moved, the performer
    /// listed from the namespace's root mount (`MountReply::Prepared`) and
    /// `statmount` named each mount point from the caller's root, or none
    /// for a mount outside it: that one's is where the model holds it, and
    /// a mount outside it the model does not hold stops the run by name.
    fn rebased_on_namespace_root<'t>(
        &self,
        task: DetTid,
        ns: nsm::NsId,
        table: &'t KernelTable,
    ) -> Result<std::borrow::Cow<'t, KernelTable>, String> {
        let Some(root) = self.moved_root(task, ns) else {
            return Ok(std::borrow::Cow::Borrowed(table));
        };
        let root_visible = self
            .model
            .path_visible(root)
            .ok_or("the caller's root is not visible in its namespace")?;
        let mut table = table.clone();
        for row in &mut table.mounts {
            row.mount_point = if row.mount_point.is_empty() {
                self.model
                    .mount_by_kernel(row.unique_id)
                    .and_then(|id| self.model.visible_path(id))
                    .ok_or_else(|| {
                        format!(
                            "mount {} lies outside the caller's root, and the model does not \
                             hold it",
                            row.unique_id
                        )
                    })?
            } else {
                let rel = below(&row.mount_point, b"/")
                    .ok_or("a mount point the kernel named is not absolute")?;
                nsm_join(&root_visible, &rel)
            };
        }
        Ok(std::borrow::Cow::Owned(table))
    }

    fn lookups(
        &self,
        caller: &nsm::CallerContext,
        facts: &[Result<WireFact, i32>],
    ) -> Result<Vec<Result<nsm::IdentifiedPath, nsm::Errno>>, String> {
        let root_visible = self
            .model
            .path_visible(&caller.root)
            .ok_or("the caller's root is not visible in its namespace")?;
        facts
            .iter()
            .map(|fact| {
                let fact = match fact {
                    Ok(fact) => fact,
                    Err(errno) => return Ok(Err(nsm::Errno::from_raw(*errno))),
                };
                let mount = self
                    .model
                    .mount_by_kernel(fact.kernel_mount_id)
                    .ok_or_else(|| {
                        "an operand resolved on a mount the model does not hold".to_owned()
                    })?;
                // An operand at the root of a mount the model holds as
                // detached (a working directory on a lazily unmounted tree,
                // as crun's second `umount2(".", MNT_DETACH)` after its
                // `pivot_root` has) needs no path: Linux refuses any mount
                // operation on it (`check_mnt`, EINVAL), which the model
                // decides from the mount alone (`NotInNamespace`).
                let below_mount_root = if fact.is_mount_root {
                    Vec::new()
                } else {
                    let mount_visible = self
                        .model
                        .visible_path(mount)
                        .ok_or("an operand resolved below the root of a detached mount")?;
                    // The path the kernel named is from the caller's root.
                    let rel = below(&fact.path, b"/")
                        .ok_or("an operand's kernel path is not absolute")?;
                    let absolute = nsm_join(&root_visible, &rel);
                    below(&absolute, &mount_visible).ok_or_else(|| {
                        "an operand's path is not below the mount it resolved on".to_owned()
                    })?
                };
                Ok(Ok(nsm::IdentifiedPath {
                    kernel_mount_id: fact.kernel_mount_id,
                    below_mount_root,
                    file_type: fact.file_type.model(),
                    is_mount_root: fact.is_mount_root,
                    final_is_symlink: fact.final_is_symlink,
                }))
            })
            .collect()
    }

    fn decide(
        &mut self,
        task: DetTid,
        op: &MountOp,
        facts: &[Result<WireFact, i32>],
        presentation: &DetPresentation,
    ) -> MountReply {
        let (Some(ns), Some(user_ns)) = (self.ns_of(task), self.user_ns) else {
            return MountReply::Diverged {
                detail: "the caller's mount namespace is not modeled".to_owned(),
            };
        };
        let refuse = |reason: &str| MountReply::Refuse {
            errno: libc::EPERM,
            reason: reason.to_owned(),
            unsupported: true,
        };
        if !self.root_placed(task, ns) {
            return refuse(
                "the caller changed its root with chroot to a place the mount model does not hold",
            );
        }
        // Below a moved root the performer lists the namespace from its
        // root mount (`MountReply::Prepared::list_from`); a call that moves
        // that mount (pivot_root) or leaves the namespace (unshare) would
        // leave the read-back after it listed from a mount of the old
        // arrangement.
        if self.moved_root(task, ns).is_some()
            && matches!(
                op,
                MountOp::PivotRoot { .. }
                    | MountOp::UnshareMountNs { .. }
                    | MountOp::CloneMountNs { .. }
            )
        {
            return refuse(
                "pivot_root or unshare(CLONE_NEWNS) from a caller whose root chroot moved is not \
                 modeled yet",
            );
        }
        let Some(caller) = self.caller(task, ns) else {
            return MountReply::Diverged {
                detail: "the caller's mount namespace has no root".to_owned(),
            };
        };
        let request = request_of(op, self.owner_of(ns, user_ns));
        let lookups = match self.lookups(&caller, facts) {
            Ok(lookups) => lookups,
            Err(detail) => return MountReply::Diverged { detail },
        };
        self.note_touched(facts);
        if let Some(detail) = self.depends_on_host_change(op, facts) {
            return MountReply::Diverged { detail };
        }
        if let Some(reason) = self.hidden_bind_source(op, facts) {
            return refuse(reason);
        }
        // A pivot_root from the root the guest started with in its first
        // namespace, which Hermit's own processes share (below).
        let pivots_the_launch_root = matches!(op, MountOp::PivotRoot { .. })
            && Some(ns) == self.default_ns
            && self.moved_root(task, ns).is_none();
        match self
            .model
            .admit_with_presentation(&caller, &request, &lookups, presentation)
        {
            Err(divergence) => MountReply::Diverged {
                detail: divergence.detail,
            },
            // A refusal for a lock rests on lock state the model infers for
            // the mounts it seeded (`seed`, from the order of mount IDs): the
            // kernel's own answer confirms it (third review seat, C2).
            Ok(nsm::Decision::Refuse(refusal))
                if matches!(
                    refusal.reason,
                    nsm::RefuseReason::LockedMount
                        | nsm::RefuseReason::LockedFlags
                        | nsm::RefuseReason::LockedChildren
                ) =>
            {
                MountReply::ConfirmRefusal {
                    errno: refusal.errno.code(),
                    reason: refusal.reason.name().to_owned(),
                }
            }
            Ok(nsm::Decision::Refuse(refusal)) => MountReply::Refuse {
                errno: refusal.errno.code(),
                reason: refusal.reason.name().to_owned(),
                unsupported: refusal.reason.is_unsupported(),
            },
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(nested-containers-locked-covers): a pivot_root
            // that would move the root Hermit's own processes share is refused
            // by name.
            // Linux moves the root of every task whose root is the caller's
            // old root (`chroot_fs_refs`, fs/fs_struct.c), and Hermit's own
            // processes in the container share the root the guest starts with
            // in its first mount namespace: a pivot_root from that root would
            // move theirs too, onto the guest's new root, where they no longer
            // reach the host's `/proc` (dh-5zz8j8). A call Linux refuses is
            // answered as Linux answers it.
            Ok(nsm::Decision::Admit(_)) if pivots_the_launch_root => refuse(
                "pivot_root from the root the guest started with in its first mount namespace \
                     would move the root of Hermit's own processes, which share it; pivot_root \
                     in a mount namespace of the guest's own (unshare -m) is followed",
            ),
            // Dropping the pending transition aborts it: the model is
            // unchanged until the commit re-admits the same inputs.
            Ok(nsm::Decision::Admit(pending)) => MountReply::Admit {
                effective_data: pending.effective_data().map(<[u8]>::to_vec),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        task: DetTid,
        op: &MountOp,
        facts: &[Result<WireFact, i32>],
        outcome: Outcome,
        now: (i64, i32),
        numbering: &mut dyn MountNumbering,
        devices: &mut dyn DeviceNumbering,
        view: &StaticView,
        presentation: &DetPresentation,
    ) -> MountReply {
        let diverged = |detail: String| MountReply::Diverged { detail };
        let (Some(ns), Some(user_ns)) = (self.ns_of(task), self.user_ns) else {
            return diverged("the caller's mount namespace is not modeled".to_owned());
        };
        let new_ns = matches!(
            op,
            MountOp::UnshareMountNs { .. } | MountOp::CloneMountNs { .. }
        );
        // The task the new namespace holds: the caller after an unshare, the
        // child after a clone.
        let member = match op {
            MountOp::CloneMountNs { child, .. } => DetTid::from_raw(*child),
            _ => task,
        };
        // A clone by a caller whose root chroot moved is not followed: the
        // child's root would be that root's copy in the new namespace, which
        // `roots` does not hold. The child keeps the parent's root entry, which
        // is on a mount of another namespace, so the child's mount-family calls
        // are refused by name (`prepare`).
        if matches!(op, MountOp::CloneMountNs { .. })
            && (self.moved_root(task, ns).is_some() || !self.root_placed(task, ns))
        {
            return MountReply::Refuse {
                errno: libc::EPERM,
                reason: "a clone with CLONE_NEWNS from a caller whose root chroot moved is not \
                         modeled yet"
                    .to_owned(),
                unsupported: true,
            };
        }
        // An unshare that makes a cgroup namespace reads its table back from
        // the new namespace's root, which the caller prepared
        // (`MountRpc::PrepareCgroupRoot`); every other reading is from the
        // caller's own (a clone's child table is read by the caller).
        let reader_cgroup = match op {
            MountOp::UnshareMountNs { flags } if flags & libc::CLONE_NEWCGROUP as u64 != 0 => {
                self.reader_cgroup.pending.clone()
            }
            _ => self.reader_cgroup.current.clone(),
        };
        let outcome = match Self::cgroup_roots_from_reader(reader_cgroup.as_deref(), &outcome.table)
        {
            Ok(std::borrow::Cow::Borrowed(_)) => outcome,
            Ok(std::borrow::Cow::Owned(table)) => Outcome {
                result: outcome.result,
                table,
            },
            Err(detail) => return diverged(detail),
        };
        let outcome = match self.rebased_on_namespace_root(task, ns, &outcome.table) {
            Ok(std::borrow::Cow::Borrowed(_)) => outcome,
            Ok(std::borrow::Cow::Owned(table)) => Outcome {
                result: outcome.result,
                table,
            },
            Err(detail) => return diverged(detail),
        };
        if outcome.result.is_ok() {
            match self.ns_by_kernel.get(&outcome.table.ns_id) {
                Some(observed_ns) if *observed_ns == ns && !new_ns => {}
                None if new_ns => {}
                _ => {
                    return diverged(
                        "the read-back is of another mount namespace than the call's".to_owned(),
                    );
                }
            }
        }
        if !new_ns && !outcome.table.mounts.is_empty() {
            if let Err(detail) = self.follow_root_changes(ns, &outcome.table) {
                return diverged(detail);
            }
            if let Err(detail) = self.follow_detaches_during_call(ns, &outcome.table, facts) {
                return diverged(detail);
            }
        }
        let Some(caller) = self.caller(task, ns) else {
            return diverged("the caller's mount namespace has no root".to_owned());
        };
        let request = request_of(op, self.owner_of(ns, user_ns));
        let lookups = match self.lookups(&caller, facts) {
            Ok(lookups) => lookups,
            Err(detail) => return diverged(detail),
        };
        // Where a bind's source and target lie (namespace-absolute), to
        // carry hiddenness to the copies of hidden submounts.
        let root_visible = self.model.path_visible(&caller.root).unwrap_or_default();
        let absolute = |fact: &Result<WireFact, i32>| -> Option<Vec<u8>> {
            let fact = fact.as_ref().ok()?;
            // An operand at a mount root carries no kernel path (`identify`
            // names it "/"; the mount alone identifies it): it lies where
            // the model holds that mount. Taken as the caller's root, a
            // recursive bind of `/sys` would find no originals for the copies
            // of its hidden submounts, and show them.
            if fact.is_mount_root {
                return self
                    .model
                    .mount_by_kernel(fact.kernel_mount_id)
                    .and_then(|mount| self.model.visible_path(mount));
            }
            let rel = below(&fact.path, b"/")?;
            let joined = nsm_join(&root_visible, &rel);
            Some(joined)
        };
        let bind_paths = match op {
            MountOp::Mount { flags, .. }
                if flags & nsm::MS_BIND != 0 && flags & nsm::MS_REMOUNT == 0 =>
            {
                match (
                    facts.first().and_then(absolute),
                    facts.get(1).and_then(absolute),
                ) {
                    (Some(source), Some(target)) => Some((source, target)),
                    _ => None,
                }
            }
            _ => None,
        };
        let rows: Vec<nsm::KernelMount> = outcome
            .table
            .mounts
            .iter()
            .map(KernelMount::model_row)
            .collect();
        // The guest overlays attached before the call, for
        // `MountRpc::OverlaysUnmounted`.
        let overlays_attached_before: Vec<nsm::SbId> = self
            .guest_overlays
            .keys()
            .copied()
            .filter(|sb| self.mounted_anywhere(*sb))
            .collect();
        let mut clock = VirtualClock(timespec(now));
        // A new namespace's read-back may lack the copies of mounts the host
        // detached between the reading before the call and the copy. Where
        // the reconcile's rule applies such a detach (`apply_uncopied`), the
        // call is admitted and committed once more, the copied namespace now
        // without them; at most once.
        let mut applied_uncopied: Option<usize> = None;
        let committed = loop {
            let mut ids = DetIds {
                counters: &mut self.counters,
                planned_mounts: VecDeque::new(),
                planned_minors: VecDeque::new(),
            };
            let attempt =
                match self
                    .model
                    .admit_with_presentation(&caller, &request, &lookups, presentation)
                {
                    Err(divergence) => return diverged(divergence.detail),
                    Ok(nsm::Decision::Refuse(refusal)) => {
                        return diverged(format!(
                            "admission changed between decision and commit: now refused ({})",
                            refusal.reason.name()
                        ));
                    }
                    Ok(nsm::Decision::Admit(pending)) => pending.commit(
                        nsm::Observed::Table {
                            result: outcome.result.map_err(nsm::Errno::from_raw),
                            mounts: rows.clone(),
                        },
                        &mut ids,
                        &mut clock,
                    ),
                };
            drop(ids);
            match attempt {
                Ok(committed) => break committed,
                // A divergence consumes neither identifiers nor time, and
                // leaves the model unchanged (`Pending::commit`).
                Err(divergence)
                    if applied_uncopied.is_none()
                        && !divergence.uncopied.is_empty()
                        && self.apply_uncopied(ns, &divergence.uncopied, &rows, facts) =>
                {
                    applied_uncopied = Some(divergence.uncopied.len());
                }
                Err(divergence) => {
                    let dump = self.divergence_dump(ns, op, &outcome);
                    let second = applied_uncopied.map_or_else(String::new, |applied| {
                        format!(
                            " (at the second binding, after the host's detach of {applied} \
                             mount(s) below a locked cover was applied)"
                        )
                    });
                    return diverged(format!("{}{second}{dump}", divergence.detail));
                }
            }
        };
        self.overlays_attached_before = overlays_attached_before;
        let by_unique: BTreeMap<u64, &KernelMount> = outcome
            .table
            .mounts
            .iter()
            .map(|m| (m.unique_id, m))
            .collect();
        // Which created mounts the guest is shown: a copy of a hidden mount
        // stays hidden, everything else is shown.
        // A bind copies its source mount (its submounts' copies are matched
        // below): a host detach of the source then stops the run by name.
        if let (MountOp::Mount { flags, .. }, Some(Ok(source))) = (op, facts.first())
            && flags & nsm::MS_BIND != 0
            && flags & (nsm::MS_REMOUNT | nsm::MS_MOVE) == 0
            && let Some(mount) = self.model.mount_by_kernel(source.kernel_mount_id)
        {
            self.copied.insert(mount);
        }
        let mut shown_created = 0usize;
        for created in &committed.created {
            let Some(mount) = self.model.mount(*created) else {
                continue;
            };
            let (sb, root) = (mount.sb, mount.root.clone());
            let visible = self.model.visible_path(*created);
            let original = match (&committed.new_mount_ns, &bind_paths, &visible) {
                // An unshare's copy: the mount of the old namespace at the
                // same place, on the same filesystem object.
                (Some(_), _, Some(path)) => self
                    .model
                    .mounts_in(ns)
                    .into_iter()
                    .filter(|m| m.state == nsm::MountState::Visible && m.sb == sb && m.root == root)
                    .find(|m| self.model.visible_path(m.id).as_deref() == Some(path.as_slice()))
                    .map(|m| m.id),
                // A recursive bind's copy of a submount below the source.
                (None, Some((source, target)), Some(path)) if path != target => below(path, target)
                    .and_then(|rel| {
                        let at = nsm_join(source, &rel);
                        self.model
                            .mounts_in(ns)
                            .into_iter()
                            .filter(|m| {
                                m.id != *created
                                    && m.state == nsm::MountState::Visible
                                    && m.sb == sb
                                    && m.root == root
                            })
                            .find(|m| {
                                self.model.visible_path(m.id).as_deref() == Some(at.as_slice())
                            })
                            .map(|m| m.id)
                    }),
                _ => None,
            };
            // A copy of a mount whose child set the host changed holds the
            // copies of what was left: it is host-changed as well.
            if original.is_some_and(|o| self.host_changed.contains(&o)) {
                self.host_changed.insert(*created);
            }
            // A copy of a mount the launch namespace had, or of such a copy
            // (`launch_copies`).
            if original.is_some_and(|o| self.seeded.contains(&o) || self.launch_copies.contains(&o))
            {
                self.launch_copies.insert(*created);
            }
            // A host detach of a mount a guest call copied by naming it (a
            // bind's source, a recursive bind's submounts) stops the run by
            // name (`why_a_detach_stops`). A namespace copy (an unshare or a
            // clone with CLONE_NEWNS) copies the whole table and names no
            // mount: it observes nothing of the original, which stays as
            // followable as it was, and its copy of a hidden mount that came
            // from the host is exactly as invisible as that original
            // (`host_copies`; lead-449's extension of ruling (B)).
            if let Some(original) = original {
                if committed.new_mount_ns.is_none() {
                    self.copied.insert(original);
                } else if !self.presented.contains_key(&original)
                    && (self.seeded.contains(&original) || self.host_copies.contains(&original))
                {
                    self.host_copies.insert(*created);
                }
            }
            let hidden = original.is_some_and(|o| !self.presented.contains_key(&o));
            if hidden {
                continue;
            }
            let kernel = mount.kernel_id;
            if let Some(row) = kernel.and_then(|k| by_unique.get(&k)) {
                shown_created += 1;
                if let Some(number) = numbering.fresh(u64::from(row.classic_id)) {
                    self.presented.insert(*created, number);
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(nested-containers-C): fresh unless the
                // model proves the superblock existing.
                // A superblock the guest is shown for the first time: one the
                // model says the call created (`new_superblocks`: a new
                // filesystem's, the kernel reusing none) gets a fresh device,
                // and the run forgets what it knew of the raw device
                // (`DeviceNumbering::fresh`), since Linux hands a new
                // superblock the lowest free anonymous device; one the model
                // proves existing (a bind's or a copy's source, a keyed
                // type's reused superblock) keeps the number its files
                // already have, through the seed's proven device rewrites.
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    self.presented_dev.entry(sb)
                {
                    let raw = row.raw_device();
                    let dev = if committed.new_superblocks.contains(&sb) {
                        devices.fresh(raw)
                    } else {
                        devices.number(view.device_rewrites.get(&raw).copied().unwrap_or(raw))
                    };
                    slot.insert((libc::major(dev), libc::minor(dev)));
                }
            }
        }
        if let Some(new_ns) = committed.new_mount_ns {
            self.ns_by_kernel.insert(outcome.table.ns_id, new_ns);
            if let Some(root) = outcome.table.mounts.iter().find(|m| {
                !by_unique.contains_key(&m.parent_unique_id) || m.parent_unique_id == m.unique_id
            }) && root.parent_unique_id != root.unique_id
                && let Some(number) = numbering.fresh(u64::from(root.classic_parent_id))
            {
                self.root_parent.insert(new_ns, number);
            }
            if self.model.task_mount_ns(Self::task_key(member)) != Some(new_ns) {
                self.model.register_task(Self::task_key(member), new_ns);
            }
            self.pending_clones.remove(&Self::task_key(member));
        }
        self.apply_root_retargets(&committed.retargets);
        let mut removed_shown = 0usize;
        for removed in &committed.removed {
            if self.presented.contains_key(removed) {
                removed_shown += 1;
            }
            if self
                .model
                .mount(*removed)
                .is_none_or(|m| m.state != nsm::MountState::Visible)
            {
                self.presented.remove(removed);
            }
        }
        // Only presented facts (shown mounts, model namespaces): the copies
        // of hidden host mounts an unshare or a recursive bind makes depend
        // on the host's mount table.
        let summary = format!(
            "{} -> {}; created {} shown; removed {} shown{}",
            op.describe(),
            match committed.guest {
                Ok(()) => "0".to_owned(),
                Err(errno) => format!("-{}", errno.code()),
            },
            shown_created,
            removed_shown,
            committed
                .new_mount_ns
                .map_or_else(String::new, |ns| format!("; new mount namespace {}", ns.0)),
        );
        MountReply::Committed {
            result: match committed.guest {
                Ok(()) => outcome.result,
                Err(errno) => Err(errno.code()),
            },
            summary,
        }
    }

    /// Apply the root changes a committed transition implies
    /// (`nsm::Committed::retargets`) to the roots `chroot` recorded
    /// (`roots`): `pivot_root` moves the root of every task whose root was
    /// the caller's (`chroot_fs_refs`, fs/fs_struct.c), and `unshare` moves
    /// the caller's to its copy (`copy_mnt_ns`, fs/namespace.c). A task with
    /// no recorded root is at its namespace's root, which the model already
    /// moved. Working directories are not recorded here (operands arrive
    /// identified from the caller's root). A clone's child starts at its
    /// namespace's root: the clone of a caller whose root `chroot` moved is
    /// not modeled (`commit`, `MountOp::CloneMountNs`).
    fn apply_root_retargets(&mut self, retargets: &[nsm::FsRetarget]) {
        for retarget in retargets.iter().filter(|retarget| retarget.roots) {
            for (task, root) in self.roots.iter_mut() {
                let in_scope = match retarget.scope {
                    nsm::RetargetScope::Task(caller) => *task == caller,
                    nsm::RetargetScope::AllTasks => true,
                    nsm::RetargetScope::NewChild => false,
                };
                if in_scope && *root == retarget.from {
                    *root = retarget.to.clone();
                }
            }
        }
    }

    /// A rendered (escaped) mount point as the guest is shown it: a raw
    /// staging prefix of Hermit's, at the start or below a component (a
    /// pivot puts the old root's mounts below the put-old directory), is
    /// replaced by the path the static view shows it as. Hermit's staging
    /// directories have random names, so the raw path would differ between
    /// runs, and it is a host path.
    fn presented_mount_point(&self, point: &[u8]) -> Vec<u8> {
        for (raw, shown) in &self.mountpoint_rewrites {
            if raw.is_empty() {
                continue;
            }
            let found = point
                .windows(raw.len())
                .enumerate()
                .find(|(at, window)| {
                    *window == raw.as_slice()
                        && (*at == 0 || point[*at - 1] == b'/')
                        && matches!(point.get(at + raw.len()), None | Some(b'/'))
                })
                .map(|(at, _)| at);
            if let Some(at) = found {
                let mut out = point[..at].to_vec();
                if at > 0 && out.ends_with(b"/") && shown.starts_with(b"/") {
                    out.pop();
                }
                out.extend_from_slice(shown);
                out.extend_from_slice(&point[at + raw.len()..]);
                return out;
            }
        }
        point.to_vec()
    }

    /// For a commit that diverged: the kernel table the performer read and
    /// the model's view of the same namespace, written to a file in the
    /// run's temporary directory for triage, and the file named in the
    /// divergence. Host facts go only to that file, never to the guest or
    /// to a compared log line. Nothing is written unless the run is already
    /// stopping.
    fn divergence_dump(&self, ns: nsm::NsId, op: &MountOp, outcome: &Outcome) -> String {
        use std::fmt::Write as _;
        let mut text = String::new();
        let _ = writeln!(
            text,
            "call: {} result: {:?}\nkernel namespace {} ({} rows):",
            op.describe(),
            outcome.result,
            outcome.table.ns_id,
            outcome.table.mounts.len()
        );
        for m in &outcome.table.mounts {
            let _ = writeln!(
                text,
                "  {} parent {} {} {} prop {:#x} peer {} master {}",
                m.unique_id,
                m.parent_unique_id,
                String::from_utf8_lossy(&m.mount_point),
                String::from_utf8_lossy(&m.fs_type),
                m.propagation,
                m.peer_group,
                m.master
            );
        }
        let _ = writeln!(text, "model namespace {}:", ns.0);
        for m in self.model.mounts_in(ns) {
            let _ = writeln!(
                text,
                "  model {} kernel {:?} {:?} {} {:?} shown {}",
                m.id.0,
                m.kernel_id,
                m.state,
                self.model.visible_path(m.id).map_or_else(
                    || "-".to_owned(),
                    |p| String::from_utf8_lossy(&p).into_owned()
                ),
                m.propagation,
                self.presented.contains_key(&m.id)
            );
        }
        let dir = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
        // The run's numbers, one sequence for every table it writes.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        match write_divergence_table(std::path::Path::new(&dir), &text, &NEXT) {
            Some(path) => format!(" (tables: {})", path.display()),
            None => String::new(),
        }
    }

    /// The nearest mount above `id` the guest is shown.
    fn shown_ancestor(&self, mut id: nsm::MountId) -> Option<u64> {
        for _ in 0..1_000_000 {
            let mount = self.model.mount(id)?;
            if mount.parent == id {
                return None;
            }
            id = mount.parent;
            if let Some(number) = self.presented.get(&id) {
                return Some(*number);
            }
        }
        None
    }

    /// `/proc/<task>/mountinfo` or `mounts`, rendered by the model for the
    /// task's namespace and root, presented: the guest's mount numbers and
    /// devices in place of the model's, without the mounts it is never
    /// shown, and the run's peer-group numbers (`peer_numbers`). `task` is
    /// the task the file names, whoever reads it: `mounts_open_common`
    /// (fs/proc_namespace.c) takes that task's namespace and root
    /// (`get_fs_root`), and `show_mountinfo` writes each mount point from
    /// that root and skips the mounts outside it (`seq_path_root`). `Ok(None)`
    /// when the model does not hold the namespace; `Err` (a refusal by name)
    /// when it does but cannot place the task's root, since a rendering from
    /// any other root would not be Linux's.
    fn render(&mut self, task: DetTid, mounts: bool) -> Result<Option<Vec<u8>>, String> {
        // A task a clone put in a namespace the model did not make: `ns_of`
        // would fall back to the launch namespace, whose table is not its.
        if self.pending_clones.contains(&Self::task_key(task)) {
            return Err(
                "the clone that made the task's mount namespace could not be modeled, so its \
                 mount table cannot be shown"
                    .to_owned(),
            );
        }
        let Some(ns) = self.ns_of(task) else {
            return Ok(None);
        };
        let Some(namespace_root) = self.model.namespace_root(ns) else {
            return Ok(None);
        };
        if !self.root_placed(task, ns) {
            return Err(
                "the task changed its root with chroot to a place the mount model does not \
                 hold, so its mount table cannot be shown from its root"
                    .to_owned(),
            );
        }
        let viewer_root = match self.moved_root(task, ns) {
            Some(root) => root.clone(),
            None => nsm::PathInNs {
                mount: namespace_root,
                below_root: Vec::new(),
            },
        };
        // Linux names a cgroup mount's root from the reader's cgroup
        // namespace root (`cgroup_show_path`); a reader whose root Detcore
        // did not learn cannot be shown one.
        if self.reader_cgroup.current.is_none()
            && self.model.mounts_in(ns).into_iter().any(|m| {
                self.presented.contains_key(&m.id)
                    && self
                        .model
                        .superblock(m.sb)
                        .is_some_and(|sb| is_cgroup_fs(&sb.facts.fs_type))
            })
        {
            return Err(
                "the reader's cgroup namespace root is not known to Detcore, and Linux names a \
                 cgroup mount's root from it"
                    .to_owned(),
            );
        }
        Ok(self.render_numbered(ns, &viewer_root, mounts))
    }

    /// Number the peer groups of the namespace `task` was just seeded in, in
    /// the order its shown rows present them from the namespace's root: the
    /// order the static view numbered them in, so a group the guest saw
    /// before the seed keeps its number.
    fn number_seeded_peer_groups(&mut self, task: DetTid) {
        let Some(ns) = self.ns_of(task) else {
            return;
        };
        let Some(mount) = self.model.namespace_root(ns) else {
            return;
        };
        let viewer_root = nsm::PathInNs {
            mount,
            below_root: Vec::new(),
        };
        let _ = self.render_numbered(ns, &viewer_root, false);
    }

    /// [`Self::render_view`] with the run's peer-group numbering, which it
    /// extends with any group it shows for the first time.
    fn render_numbered(
        &mut self,
        ns: nsm::NsId,
        viewer_root: &nsm::PathInNs,
        mounts: bool,
    ) -> Option<Vec<u8>> {
        let mut groups = std::mem::take(&mut self.peer_numbers);
        let rendered = self.render_view(ns, viewer_root, mounts, &mut groups);
        self.peer_numbers = groups;
        rendered
    }

    /// The presented rendering of namespace `ns` for a reader rooted at
    /// `viewer_root`, numbering peer groups through `groups`.
    fn render_view(
        &self,
        ns: nsm::NsId,
        viewer_root: &nsm::PathInNs,
        mounts: bool,
        groups: &mut BTreeMap<u64, u64>,
    ) -> Option<Vec<u8>> {
        let root_mount = self.model.namespace_root(ns)?;
        let info = self.model.render_mountinfo(ns, viewer_root);
        let listing = self.model.render_mounts(ns, viewer_root);
        let listing_lines: Vec<&[u8]> = listing.split_inclusive(|b| *b == b'\n').collect();
        let mut out = Vec::new();
        for (index, line) in info.split_inclusive(|b| *b == b'\n').enumerate() {
            let mut fields = line.splitn(4, |b| *b == b' ');
            let id = fields
                .next()
                .and_then(|f| std::str::from_utf8(f).ok()?.parse::<u64>().ok())
                .map(nsm::MountId)?;
            let parent = fields
                .next()
                .and_then(|f| std::str::from_utf8(f).ok()?.parse::<u64>().ok())
                .map(nsm::MountId)?;
            let _device = fields.next()?;
            let rest = fields.next()?;
            let Some(number) = self.presented.get(&id) else {
                continue;
            };
            if mounts {
                // `source mountpoint ...`: the mount point is field 2.
                let line = listing_lines.get(index)?;
                let mut parts = line.splitn(3, |b| *b == b' ');
                let source = parts.next()?;
                let point = parts.next()?;
                let tail = parts.next()?;
                out.extend_from_slice(source);
                out.push(b' ');
                out.extend_from_slice(&self.presented_mount_point(point));
                out.push(b' ');
                out.extend_from_slice(tail);
                continue;
            }
            let parent_number = if id == root_mount || parent == id {
                self.root_parent.get(&ns).copied().unwrap_or(*number)
            } else {
                match self.presented.get(&parent) {
                    Some(number) => *number,
                    None => self.shown_ancestor(id).unwrap_or(*number),
                }
            };
            let sb = self.model.mount(id)?.sb;
            let (major, minor) = match self.presented_dev.get(&sb) {
                Some(dev) => *dev,
                None => self.model.device_of(id)?,
            };
            out.extend_from_slice(format!("{number} {parent_number} {major}:{minor} ").as_bytes());
            // `root mountpoint ...`: the mount point shown where the static
            // view shows it (Hermit's staging prefixes rewritten).
            let mut parts = rest.splitn(3, |b| *b == b' ');
            let root = parts.next()?;
            let point = parts.next()?;
            let tail = parts.next()?;
            // A cgroup mount's root, which the model holds from the
            // container's cgroup namespace root, as the reader's namespace
            // names it (`cgroup_show_path`).
            let cgroup_root = self
                .model
                .mount(id)
                .filter(|m| {
                    self.model
                        .superblock(m.sb)
                        .is_some_and(|sb| is_cgroup_fs(&sb.facts.fs_type))
                })
                .and_then(|m| {
                    let reader = self.reader_cgroup.current.as_deref()?;
                    Some(mountinfo_escape(&cgroup_for_reader(reader, &m.root)))
                });
            match &cgroup_root {
                Some(shown) => out.extend_from_slice(shown),
                None => out.extend_from_slice(root),
            }
            out.push(b' ');
            out.extend_from_slice(&self.presented_mount_point(point));
            out.push(b' ');
            out.extend_from_slice(&renumber_peer_groups(tail, groups));
        }
        Some(out)
    }
}

/// `tail` (a mountinfo line after its mount point) with each peer-group
/// number in its optional fields (`shared:`, `master:`, `propagate_from:`)
/// replaced by that group's number in `groups` (the run's numbering,
/// `GuestMountState::peer_numbers`), a group not numbered yet taking the
/// next number. The model draws group numbers for hidden host mounts too,
/// so its own numbers depend on the host. The static view numbers groups in
/// order of first appearance as well (`procfs`).
fn renumber_peer_groups(tail: &[u8], groups: &mut BTreeMap<u64, u64>) -> Vec<u8> {
    const TAGS: [&[u8]; 3] = [b"shared:", b"master:", b"propagate_from:"];
    let mut out = Vec::with_capacity(tail.len());
    // The optional fields lie between the mount options (token 0) and the
    // `-` separator.
    let mut optional = true;
    for (index, token) in tail.split(|b| *b == b' ').enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        if optional && index > 0 {
            if token == b"-" {
                optional = false;
            } else if let Some((tag, number)) = TAGS.iter().find_map(|tag| {
                let number = token.strip_prefix(*tag)?;
                Some((*tag, std::str::from_utf8(number).ok()?.parse::<u64>().ok()?))
            }) {
                let next = groups.len() as u64 + 1;
                let shown = *groups.entry(number).or_insert(next);
                out.extend_from_slice(tag);
                out.extend_from_slice(shown.to_string().as_bytes());
                continue;
            }
        }
        out.extend_from_slice(token);
    }
    out
}

/// Write a divergence table into `dir`, under a name no other run took:
/// the process ID is the container's, 1 in every run, so runs that share
/// TMPDIR name their tables alike. A file is created only where none exists
/// (O_EXCL), and a taken name is skipped. `None` when it cannot be written.
fn write_divergence_table(
    dir: &std::path::Path,
    text: &str,
    next: &std::sync::atomic::AtomicUsize,
) -> Option<std::path::PathBuf> {
    for _ in 0..10_000 {
        let path = dir.join(format!(
            "hermit-mount-divergence-{}-{}.txt",
            std::process::id(),
            next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        match crate::host_fs::open_file(&path, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o666)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                return file.write_all(text.as_bytes()).ok().map(|()| path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// The mounts whose child set the detach of `detached` (roots first, as
/// `model` now holds them) changed: the parent of each detached subtree.
fn host_detach_parents(model: &nsm::Model, detached: &[nsm::MountId]) -> Vec<nsm::MountId> {
    let gone: std::collections::BTreeSet<nsm::MountId> = detached.iter().copied().collect();
    detached
        .iter()
        .filter_map(|id| model.mount(*id).map(|m| (*id, m.parent)))
        .filter(|(id, parent)| parent != id && !gone.contains(parent))
        .map(|(_, parent)| parent)
        .collect()
}

/// Whether a mount of filesystem type `fs_type` names its root from the
/// reader's cgroup namespace root (`cgroup_show_path`).
fn is_cgroup_fs(fs_type: &[u8]) -> bool {
    fs_type == b"cgroup2" || fs_type == b"cgroup"
}

/// The components of a cgroup path, `..` resolved lexically and kept where
/// it climbs above the start (a namespace rooted below a mount's root names
/// that root with leading `/..`).
fn cgroup_components(path: &[u8]) -> Vec<&[u8]> {
    let mut out: Vec<&[u8]> = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." if out.last().is_some_and(|last| *last != b"..") => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    out
}

fn cgroup_path(components: &[&[u8]]) -> Vec<u8> {
    if components.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::new();
    for part in components {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    out
}

/// A cgroup mount's root `root`, as Linux names it to a reader whose cgroup
/// namespace is rooted at `reader` (a path from the container's cgroup
/// namespace root), restated from the container's root.
fn cgroup_from_reader(reader: &[u8], root: &[u8]) -> Vec<u8> {
    let mut joined = reader.to_vec();
    joined.push(b'/');
    joined.extend_from_slice(root);
    cgroup_path(&cgroup_components(&joined))
}

/// The inverse of [`cgroup_from_reader`]: `root` (from the container's cgroup
/// namespace root) as a reader rooted at `reader` names it, as
/// `kernfs_path_from_node` writes it: `/..` for each level from `reader` up
/// to their common ancestor, then the rest of `root`; `/` for the same place.
fn cgroup_for_reader(reader: &[u8], root: &[u8]) -> Vec<u8> {
    let reader = cgroup_components(reader);
    let root = cgroup_components(root);
    let common = reader
        .iter()
        .zip(root.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<&[u8]> = vec![b".."; reader.len() - common];
    out.extend_from_slice(&root[common..]);
    cgroup_path(&out)
}

/// `bytes` escaped as `show_mountinfo` escapes a path (`seq_escape` of
/// space, tab, newline and backslash, in octal).
fn mountinfo_escape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b' ' | b'\t' | b'\n' | b'\\' => {
                out.extend_from_slice(format!("\\{byte:03o}").as_bytes())
            }
            _ => out.push(*byte),
        }
    }
    out
}

fn nsm_join(base: &[u8], rel: &[u8]) -> Vec<u8> {
    if rel.is_empty() {
        return base.to_vec();
    }
    let mut out = base.to_vec();
    if base != b"/" {
        out.push(b'/');
    }
    out.extend_from_slice(rel);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pool(u64);
    impl MountNumbering for Pool {
        fn number(&mut self, _raw: u64) -> Option<u64> {
            self.0 += 1;
            Some(self.0)
        }
        fn fresh(&mut self, raw: u64) -> Option<u64> {
            self.number(raw)
        }
    }
    struct Devs(u64);
    impl DeviceNumbering for Devs {
        fn number(&mut self, _raw: u64) -> u64 {
            self.0 += 1;
            self.0
        }
        fn fresh(&mut self, raw: u64) -> u64 {
            self.number(raw)
        }
    }

    fn km(unique: u64, parent: u64, classic: u32, point: &str, minor: u32) -> KernelMount {
        KernelMount {
            unique_id: unique,
            parent_unique_id: parent,
            classic_id: classic,
            classic_parent_id: 0,
            dev_major: 0,
            dev_minor: minor,
            magic: 0x9123683e,
            sb_flags: 0,
            mnt_attr: 0,
            propagation: 1 << 18,
            peer_group: 0,
            master: 0,
            fs_type: b"btrfs".to_vec(),
            root: b"/".to_vec(),
            mount_point: point.as_bytes().to_vec(),
            fs_options: b"ssd".to_vec(),
            source: b"/dev/host".to_vec(),
        }
    }

    #[test]
    fn hidden_host_mounts_are_never_rendered() {
        let mut state = GuestMountState::default();
        let table = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                km(101, 100, 11, "/proc", 2),
                km(102, 100, 12, "/data/host-secret", 3),
                km(103, 102, 13, "/data/host-secret/inner", 4),
            ],
        };
        let mut shown = BTreeMap::new();
        for classic in [10, 11] {
            shown.insert(
                classic,
                ShownRow {
                    root: b"/".to_vec(),
                    fstype: b"btrfs".to_vec(),
                    source: b"none".to_vec(),
                    super_options: b"rw".to_vec(),
                },
            );
        }
        let view = StaticView {
            shown: Some(shown),
            device_rewrites: BTreeMap::new(),
            mountpoint_rewrites: Vec::new(),
            mounts_locked: false,
            pid_and_ipc_owned_above: (false, false),
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let reply = state.handle(
            task,
            MountRpc::Seed { table, now: (0, 0) },
            &mut Pool(0),
            &mut Devs(0),
            &view,
            &presentation,
        );
        assert_eq!(reply, MountReply::Seeded);
        let MountReply::Rendered(Some(text)) = state.handle(
            task,
            MountRpc::Render {
                task,
                mounts: false,
            },
            &mut Pool(100),
            &mut Devs(0),
            &view,
            &presentation,
        ) else {
            panic!("not rendered");
        };
        let text = String::from_utf8(text).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(!text.contains("host-secret"), "{text}");
        assert!(!text.contains("/dev/host"), "{text}");
    }

    /// The devices a commit numbers, and which it numbers afresh.
    #[derive(Default)]
    struct RecordedDevs(Vec<(&'static str, u64)>);
    impl DeviceNumbering for RecordedDevs {
        fn number(&mut self, raw: u64) -> u64 {
            self.0.push(("number", raw));
            self.0.len() as u64
        }
        fn fresh(&mut self, raw: u64) -> u64 {
            self.0.push(("fresh", raw));
            self.0.len() as u64
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-C)
    /// Only a superblock the model says the call created gets a fresh
    /// device: a guest's cgroup2 and mqueue mounts, which land on host
    /// superblocks the guest is never shown (the kernel reuses keyed ones),
    /// keep the numbers their raw devices have, through the seed's proven
    /// device rewrites (Linux keeps those files' identities), while a tmpfs
    /// and a keyed type's new superblock (sysfs in a network namespace of the
    /// guest's own, mqueue in a new IPC namespace) are numbered afresh, as
    /// Linux hands each the lowest free anonymous device.
    #[test]
    fn only_a_new_superblock_gets_a_fresh_device() {
        let keyed = |mut m: KernelMount, fs_type: &str| {
            m.fs_type = fs_type.as_bytes().to_vec();
            m
        };
        let mut table = vec![
            km(100, 99, 10, "/", 1),
            keyed(km(101, 100, 11, "/sys/fs/cgroup", 2), "cgroup2"),
            keyed(km(102, 100, 12, "/dev/mqueue", 3), "mqueue"),
        ];
        let raw = |minor| km(0, 0, 0, "/", minor).raw_device();
        let mut view = shown_view(&[10]);
        // The cgroup2 superblock's stat device differs from its mountinfo
        // device, as the seed proved.
        view.device_rewrites.insert(raw(2), raw(42));
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        let mut devices = RecordedDevs::default();
        assert_eq!(
            state.handle(
                task,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: table.clone(),
                    },
                    now: (0, 0),
                },
                &mut Pool(0),
                &mut devices,
                &view,
                &presentation,
            ),
            MountReply::Seeded
        );
        devices.0.clear();
        for (unique, classic, target, fs_type, minor) in [
            (103, 13, "/cg", "cgroup2", 2),
            (104, 14, "/mq", "mqueue", 3),
            (105, 15, "/t", "tmpfs", 9),
            (106, 16, "/s", "sysfs", 20),
            (107, 17, "/mq2", "mqueue", 21),
        ] {
            state.handle(
                task,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
                &mut Pool(0),
                &mut devices,
                &view,
                &presentation,
            );
            table.push(keyed(km(unique, 100, classic, target, minor), fs_type));
            let reply = state.handle(
                task,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(b"none".to_vec()),
                        target: target.as_bytes().to_vec(),
                        fstype: Some(fs_type.as_bytes().to_vec()),
                        flags: 0,
                        data: None,
                    },
                    facts: vec![Ok(WireFact {
                        kernel_mount_id: 100,
                        path: target.as_bytes().to_vec(),
                        file_type: WireFileType::Directory,
                        is_mount_root: false,
                        final_is_symlink: false,
                    })],
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable {
                            ns_id: 77,
                            mounts: table.clone(),
                        },
                    },
                    now: (0, 0),
                },
                &mut Pool(0),
                &mut devices,
                &view,
                &presentation,
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{target}: {reply:?}"
            );
        }
        assert_eq!(
            devices.0,
            vec![
                ("number", raw(42)),
                ("number", raw(3)),
                ("fresh", raw(9)),
                ("fresh", raw(20)),
                ("fresh", raw(21)),
            ]
        );
    }

    /// A guest's own mount of a keyed filesystem type can land on the
    /// superblock of a host mount the guest is never shown: cgroup2 has one
    /// superblock for the whole host (`fc->global`), mqueue one per IPC
    /// namespace. The mount is shown its own source and none of the host's
    /// options (cgroup2's root flags), in mountinfo and in mounts.
    #[test]
    fn a_guest_mount_on_a_hidden_keyed_superblock_shows_no_host_options() {
        let keyed = |mut m: KernelMount, fs_type: &str, source: &str, options: &str| {
            m.fs_type = fs_type.as_bytes().to_vec();
            m.source = source.as_bytes().to_vec();
            m.fs_options = options.as_bytes().to_vec();
            m
        };
        let host_flags = "nsdelegate,favordynmods,memory_recursiveprot";
        let mut table = vec![
            km(100, 99, 10, "/", 1),
            keyed(
                km(101, 100, 11, "/sys/fs/cgroup", 2),
                "cgroup2",
                "cgroup2",
                host_flags,
            ),
            keyed(km(102, 100, 12, "/dev/mqueue", 3), "mqueue", "mqueue", ""),
        ];
        let view = shown_view(&[10]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: table.clone(),
                    },
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        // The kernel's rows for the guest's mounts carry the shared
        // superblock (its device) and its options, and the call's source.
        for (unique, classic, target, fs_type, minor, options) in [
            (103, 13, "/cg", "cgroup2", 2, host_flags),
            (104, 14, "/mq", "mqueue", 3, ""),
        ] {
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            table.push(keyed(
                km(unique, 100, classic, target, minor),
                fs_type,
                "none",
                options,
            ));
            let reply = handle(
                &mut state,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(b"none".to_vec()),
                        target: target.as_bytes().to_vec(),
                        fstype: Some(fs_type.as_bytes().to_vec()),
                        flags: 0,
                        data: None,
                    },
                    facts: vec![Ok(WireFact {
                        kernel_mount_id: 100,
                        path: target.as_bytes().to_vec(),
                        file_type: WireFileType::Directory,
                        is_mount_root: false,
                        final_is_symlink: false,
                    })],
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable {
                            ns_id: 77,
                            mounts: table.clone(),
                        },
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{target}: {reply:?}"
            );
        }
        let info = String::from_utf8(state.render(task, false).unwrap().unwrap()).unwrap();
        assert!(
            info.contains(" /cg rw,relatime - cgroup2 none rw\n"),
            "{info}"
        );
        assert!(
            info.contains(" /mq rw,relatime - mqueue none rw\n"),
            "{info}"
        );
        let listing = String::from_utf8(state.render(task, true).unwrap().unwrap()).unwrap();
        assert!(
            listing.contains("none /cg cgroup2 rw,relatime 0 0\n"),
            "{listing}"
        );
        assert!(
            listing.contains("none /mq mqueue rw,relatime 0 0\n"),
            "{listing}"
        );
        for text in [&info, &listing] {
            assert!(!text.contains("nsdelegate"), "{text}");
            assert!(!text.contains("memory_recursiveprot"), "{text}");
        }
    }

    /// A caller that dropped CAP_SYS_ADMIN from its effective set (crun
    /// does for a container's processes) is refused with Linux's EPERM by
    /// the model, not admitted and then stopped when the kernel refuses.
    #[test]
    fn a_caller_without_cap_sys_admin_is_refused_with_eperm() {
        let view = shown_view(&[10]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        let mut handle = |rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        assert_eq!(
            handle(MountRpc::Seed {
                table: KernelTable {
                    ns_id: 77,
                    mounts: vec![km(100, 99, 10, "/", 1)],
                },
                now: (0, 0),
            }),
            MountReply::Seeded
        );
        let decide = || MountRpc::Decide {
            op: MountOp::Mount {
                source: Some(b"none".to_vec()),
                target: b"/mnt".to_vec(),
                fstype: Some(b"tmpfs".to_vec()),
                flags: 0,
                data: None,
            },
            facts: vec![Ok(WireFact {
                kernel_mount_id: 100,
                path: b"/mnt".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: false,
                final_is_symlink: false,
            })],
        };
        for (cap_sys_admin, refused) in [(false, true), (true, false)] {
            handle(MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin,
            });
            match handle(decide()) {
                MountReply::Refuse {
                    errno: libc::EPERM,
                    unsupported: false,
                    ..
                } if refused => {}
                MountReply::Admit { .. } if !refused => {}
                other => panic!("cap_sys_admin={cap_sys_admin}: got {other:?}"),
            }
        }
    }

    /// A clone with CLONE_NEWNS (review W3, cause b): the parent commits the
    /// model's copy of its namespace before the child is registered, so the
    /// child is shown its copies of the shown mounts from the start, a copy
    /// in the same user namespace is not locked (its unmount is admitted),
    /// and a child whose clone was not committed is refused by name.
    #[test]
    fn a_clone_with_clone_newns_starts_in_the_models_copy() {
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let parent = DetTid::from_raw(3);
        let child = DetTid::from_raw(5);
        let unplaced = DetTid::from_raw(6);
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        let seed = KernelTable {
            ns_id: 77,
            // The hidden host copy (locked: copied in when the container's
            // namespace was made) before the mount Hermit installed after it.
            mounts: vec![
                km(100, 99, 10, "/", 1),
                km(101, 100, 12, "/data", 3),
                km(102, 100, 11, "/tmp/w", 2),
            ],
        };
        assert_eq!(
            handle(
                &mut state,
                parent,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0)
                }
            ),
            MountReply::Seeded
        );
        handle(
            &mut state,
            parent,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        let flags = (libc::CLONE_NEWNS | libc::SIGCHLD) as u64;
        let copies = KernelTable {
            ns_id: 88,
            mounts: vec![
                km(200, 199, 20, "/", 1),
                km(201, 200, 22, "/data", 3),
                km(202, 200, 21, "/tmp/w", 2),
            ],
        };
        match handle(
            &mut state,
            parent,
            MountRpc::Commit {
                op: MountOp::CloneMountNs {
                    flags,
                    child: child.as_raw(),
                },
                facts: Vec::new(),
                outcome: Outcome {
                    result: Ok(5),
                    table: copies,
                },
                now: (0, 0),
            },
        ) {
            MountReply::Committed { summary, .. } => {
                assert!(summary.contains("created 2 shown"), "{summary}");
                assert!(summary.contains("new mount namespace"), "{summary}");
            }
            other => panic!("expected a commit, got {other:?}"),
        }
        // Detcore registers the child after the commit; it is placed.
        state.fork(parent, child, true);
        state.fork(parent, unplaced, true);
        let text = String::from_utf8(
            state
                .render(child, false)
                .expect("rendered")
                .expect("a namespace"),
        )
        .unwrap();
        // The child whose clone was not committed is refused by name, not
        // shown the launch namespace's table (third review seat, C3).
        assert!(state.render(unplaced, false).is_err());
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains(" /tmp/w "), "{text}");
        assert!(!text.contains("/data"), "{text}");
        assert_eq!(
            handle(
                &mut state,
                child,
                MountRpc::Prepare {
                    kernel_ns: 88,
                    cap_sys_admin: true,
                }
            ),
            MountReply::Prepared {
                needs_seed: false,
                list_from: None,
            }
        );
        let umount = MountRpc::Decide {
            op: MountOp::Umount {
                target: b"/tmp/w".to_vec(),
                flags: 0,
            },
            facts: vec![Ok(WireFact {
                kernel_mount_id: 202,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })],
        };
        match handle(&mut state, child, umount) {
            MountReply::Admit { .. } => {}
            other => panic!("the copy's unmount should be admitted, got {other:?}"),
        }
        match handle(
            &mut state,
            unplaced,
            MountRpc::Prepare {
                kernel_ns: 99,
                cap_sys_admin: true,
            },
        ) {
            MountReply::Refuse {
                unsupported: true, ..
            } => {}
            other => panic!("an unplaced clone child should be refused by name, got {other:?}"),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-nslinks): the `ns/mnt` number.
    /// The number a task's `ns/mnt` link and its nsfs file show is the
    /// model's, never the host's (`GuestMountState::mount_namespace_inode`):
    /// none before the model exists, the launch namespace's canonical number
    /// for a task there, and for a task in a namespace a clone made, a number
    /// of that namespace's own, which its threads share and the parent does
    /// not, and which a second new namespace does not repeat. The kernel's
    /// namespace IDs (77, 88, 89 here) never reach it.
    #[test]
    fn a_tasks_mount_namespace_number_is_the_models() {
        use crate::syscalls::GUEST_MOUNT_NAMESPACE_INODE_BASE;
        use crate::syscalls::INITIAL_MOUNT_NAMESPACE_INODE;
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let parent = DetTid::from_raw(3);
        let child = DetTid::from_raw(5);
        let thread = DetTid::from_raw(6);
        let second = DetTid::from_raw(7);
        let mut state = GuestMountState::default();
        assert_eq!(state.mount_namespace_inode(parent), None, "no model yet");
        let handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        let seed = KernelTable {
            ns_id: 77,
            mounts: vec![km(100, 99, 10, "/", 1), km(102, 100, 11, "/tmp/w", 2)],
        };
        assert_eq!(
            handle(
                &mut state,
                parent,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0)
                }
            ),
            MountReply::Seeded
        );
        assert_eq!(
            state.mount_namespace_inode(parent),
            Some(INITIAL_MOUNT_NAMESPACE_INODE)
        );
        // A clone with CLONE_NEWNS, committed as Detcore commits one
        // (`a_clone_with_clone_newns_starts_in_the_models_copy`).
        let clone_into = |state: &mut GuestMountState, child: DetTid, ns_id: u64| {
            handle(
                state,
                parent,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            let committed = handle(
                state,
                parent,
                MountRpc::Commit {
                    op: MountOp::CloneMountNs {
                        flags: (libc::CLONE_NEWNS | libc::SIGCHLD) as u64,
                        child: child.as_raw(),
                    },
                    facts: Vec::new(),
                    outcome: Outcome {
                        result: Ok(i64::from(child.as_raw())),
                        table: KernelTable {
                            ns_id,
                            mounts: vec![
                                km(ns_id * 10, ns_id * 10 - 1, 20, "/", 1),
                                km(ns_id * 10 + 1, ns_id * 10, 21, "/tmp/w", 2),
                            ],
                        },
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(committed, MountReply::Committed { .. }),
                "{committed:?}"
            );
            state.fork(parent, child, true);
        };
        clone_into(&mut state, child, 88);
        let number = state.mount_namespace_inode(child).expect("a namespace");
        assert!(
            number > GUEST_MOUNT_NAMESPACE_INODE_BASE
                && number < GUEST_MOUNT_NAMESPACE_INODE_BASE + 16,
            "{number} is the model's numbering, not a kernel ID"
        );
        assert_eq!(
            state.mount_namespace_inode(parent),
            Some(INITIAL_MOUNT_NAMESPACE_INODE),
            "the parent stays"
        );
        // A thread (no CLONE_NEWNS) is in its creator's namespace.
        state.fork(child, thread, false);
        assert_eq!(state.mount_namespace_inode(thread), Some(number));
        clone_into(&mut state, second, 89);
        let other = state.mount_namespace_inode(second).expect("a namespace");
        assert!(
            other != number && other != INITIAL_MOUNT_NAMESPACE_INODE,
            "{other} vs {number}"
        );
    }

    /// The divergence table of one run never overwrites another's: runs in
    /// separate containers share the process ID (1), so a name already taken
    /// in TMPDIR is skipped (O_EXCL).
    #[test]
    fn a_divergence_table_never_overwrites_another_runs() {
        let dir = tempfile::tempdir().expect("scratch");
        // Another run took every name this process would try first.
        for n in 0..4 {
            std::fs::write(
                dir.path().join(format!(
                    "hermit-mount-divergence-{}-{n}.txt",
                    std::process::id()
                )),
                "another run's table",
            )
            .expect("write");
        }
        // A counter of the test's own: the first four names it tries are the
        // taken ones, whatever other tests wrote before.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let first = write_divergence_table(dir.path(), "first", &next).expect("written");
        let second = write_divergence_table(dir.path(), "second", &next).expect("written");
        assert_eq!(
            first.file_name(),
            Some(
                std::ffi::OsString::from(format!(
                    "hermit-mount-divergence-{}-4.txt",
                    std::process::id()
                ))
                .as_os_str()
            ),
            "the four taken names were skipped"
        );
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).expect("read"), "first");
        assert_eq!(std::fs::read_to_string(&second).expect("read"), "second");
        for n in 0..4 {
            let other = dir.path().join(format!(
                "hermit-mount-divergence-{}-{n}.txt",
                std::process::id()
            ));
            assert_eq!(
                std::fs::read_to_string(other).expect("read"),
                "another run's table"
            );
        }
    }

    /// Third review seat, finding 5: a bind whose source is on a hidden host
    /// mount is refused by name, since its copy would be shown with the host
    /// filesystem's device path, options and root path; a bind from a shown
    /// mount is admitted.
    #[test]
    fn a_bind_from_a_hidden_mount_is_refused_by_name() {
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        let seed = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                km(101, 100, 13, "/boot", 4),
                km(102, 100, 11, "/tmp/w", 2),
            ],
        };
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        handle(
            &mut state,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        let bind = |source_mount: u64, source: &str| MountRpc::Decide {
            op: MountOp::Mount {
                source: Some(source.as_bytes().to_vec()),
                target: b"/tmp/w/b".to_vec(),
                fstype: None,
                flags: nsm::MS_BIND,
                data: None,
            },
            facts: vec![
                Ok(WireFact {
                    kernel_mount_id: source_mount,
                    path: b"/".to_vec(),
                    file_type: WireFileType::Directory,
                    is_mount_root: true,
                    final_is_symlink: false,
                }),
                Ok(WireFact {
                    kernel_mount_id: 102,
                    path: b"/tmp/w/b".to_vec(),
                    file_type: WireFileType::Directory,
                    is_mount_root: false,
                    final_is_symlink: false,
                }),
            ],
        };
        match handle(&mut state, bind(101, "/boot")) {
            MountReply::Refuse {
                errno: libc::EPERM,
                unsupported: true,
                reason,
            } => assert!(reason.contains("not shown"), "{reason}"),
            other => panic!("a bind of a hidden mount should be refused by name, got {other:?}"),
        }
        match handle(&mut state, bind(102, "/tmp/w")) {
            MountReply::Admit { .. } => {}
            other => panic!("a bind of a shown mount should be admitted, got {other:?}"),
        }
    }

    /// A bound file the host replaced (its root is then named `//deleted`):
    /// a hidden mount's new root name is followed, between calls and in a
    /// call's reading back, with no stop; a mount the guest is shown whose
    /// root changed stops the run by name.
    #[test]
    fn a_root_the_host_replaced_is_followed_when_hidden() {
        let table = |state_root: &str, shown_root: &str| {
            let mut state = km(102, 100, 12, "/etc/state", 3);
            state.root = state_root.as_bytes().to_vec();
            let mut hosts = km(101, 100, 11, "/etc/hosts", 2);
            hosts.root = shown_root.as_bytes().to_vec();
            KernelTable {
                ns_id: 77,
                mounts: vec![km(100, 99, 10, "/", 1), hosts, state],
            }
        };
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        let seeded = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    MountRpc::Seed {
                        table: table("/etc/state", "/etc/hosts"),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            state
        };
        // The hidden bind's file was replaced: followed, between calls and
        // in a call's reading back.
        let mut state = seeded();
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: table("/etc/state//deleted", "/etc/hosts"),
                    operands: Vec::new(),
                }
            ),
            MountReply::Seeded
        );
        let mut state = seeded();
        let private_root = MountRpc::Commit {
            op: MountOp::Mount {
                source: None,
                target: b"/".to_vec(),
                fstype: None,
                flags: nsm::MS_PRIVATE,
                data: None,
            },
            facts: vec![Ok(WireFact {
                kernel_mount_id: 100,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })],
            outcome: Outcome {
                result: Ok(0),
                table: table("/etc/state//deleted", "/etc/hosts"),
            },
            now: (0, 0),
        };
        assert!(
            matches!(
                handle(&mut state, private_root),
                MountReply::Committed { result: Ok(0), .. }
            ),
            "a followed root change lets the call commit"
        );
        // A shown bind's file was replaced: a stop by name.
        let mut state = seeded();
        match handle(
            &mut state,
            MountRpc::Reconcile {
                table: table("/etc/state", "/etc/hosts//deleted"),
                operands: Vec::new(),
            },
        ) {
            MountReply::Diverged { detail } => assert!(detail.contains("shown"), "{detail}"),
            other => panic!("not stopped: {other:?}"),
        }
    }

    /// unshare(CLONE_NEWCGROUP|CLONE_NEWNS) in one call (the presentation
    /// subagent's finding): Linux names a cgroup mount's root from the
    /// reader's cgroup namespace root (`cgroup_show_path`), so the copy of a
    /// cgroup2 mount rooted at `/`, read back by a caller whose new
    /// namespace is rooted at `/sub`, shows `/..`. The model holds roots from
    /// the container's namespace root: the commit restates the reading from
    /// the caller's prepared root, and the rendering names the root for each
    /// reader. A reader whose namespace root Detcore did not learn stops the
    /// run by name when it reads a cgroup mount, and is refused a rendering.
    #[test]
    fn a_cgroup_mount_root_is_named_from_the_readers_cgroup_namespace() {
        let mut view = shown_view(&[10]);
        view.shown.as_mut().expect("shown rows").insert(
            11,
            ShownRow {
                root: b"/".to_vec(),
                fstype: b"cgroup2".to_vec(),
                source: b"none".to_vec(),
                super_options: b"rw".to_vec(),
            },
        );
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let cgroup = |m: KernelMount| KernelMount {
            fs_type: b"cgroup2".to_vec(),
            ..m
        };
        let seed = KernelTable {
            ns_id: 77,
            mounts: vec![km(100, 99, 10, "/", 1), cgroup(km(101, 100, 11, "/c", 2))],
        };
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        handle(
            &mut state,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        // The caller moved into /sub and prepared its new namespace's root.
        state.set_reader_cgroup(ReaderCgroupRoots {
            current: Some(Vec::new()),
            pending: Some(b"/sub".to_vec()),
        });
        let mut copy = cgroup(km(201, 200, 21, "/c", 2));
        copy.root = b"/..".to_vec();
        let reply = handle(
            &mut state,
            MountRpc::Commit {
                op: MountOp::UnshareMountNs {
                    flags: (libc::CLONE_NEWNS | libc::CLONE_NEWCGROUP) as u64,
                },
                facts: Vec::new(),
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 88,
                        mounts: vec![km(200, 199, 20, "/", 1), copy],
                    },
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        let cgroup_row = |state: &mut GuestMountState, reader: Option<&[u8]>| {
            state.set_reader_cgroup(ReaderCgroupRoots {
                current: reader.map(<[u8]>::to_vec),
                pending: None,
            });
            state.render(task, false)
        };
        // From the caller's new namespace, rooted at /sub: `/..`.
        let text = String::from_utf8(
            cgroup_row(&mut state, Some(b"/sub"))
                .expect("rendered")
                .expect("a namespace"),
        )
        .unwrap();
        let row = text
            .lines()
            .find(|line| line.contains(" /c "))
            .unwrap_or_else(|| panic!("no cgroup row:\n{text}"));
        assert!(row.contains(" /.. /c "), "{row}");
        // From the container's own namespace: `/`.
        let text = String::from_utf8(
            cgroup_row(&mut state, Some(b""))
                .expect("rendered")
                .expect("a namespace"),
        )
        .unwrap();
        assert!(text.contains(" / /c "), "{text}");
        // A reader whose namespace root Detcore did not learn: refused.
        assert!(cgroup_row(&mut state, None).is_err());
        match handle(
            &mut state,
            MountRpc::Reconcile {
                table: KernelTable {
                    ns_id: 88,
                    mounts: vec![km(200, 199, 20, "/", 1), cgroup(km(201, 200, 21, "/c", 2))],
                },
                operands: Vec::new(),
            },
        ) {
            MountReply::Diverged { detail } => {
                assert!(detail.contains("cgroup namespace root"), "{detail}")
            }
            other => panic!("not stopped: {other:?}"),
        }
    }

    /// The cgroup paths Linux names from a reader's namespace root, and back
    /// (`kernfs_path_from_node`): a root above the reader's is named with
    /// leading `/..`, which is kept above the container's root too.
    #[test]
    fn cgroup_roots_restate_between_readers() {
        let cases: [(&[u8], &[u8], &[u8]); 5] = [
            (b"", b"/", b"/"),
            (b"/sub", b"/", b"/.."),
            (b"/sub", b"/sub/x", b"/x"),
            (b"/a/b", b"/a/c", b"/../c"),
            (b"/sub", b"/../../h", b"/../../../h"),
        ];
        for (reader, container, shown) in cases {
            assert_eq!(cgroup_for_reader(reader, container), shown.to_vec());
            assert_eq!(cgroup_from_reader(reader, shown), container.to_vec());
        }
    }

    /// A static view that shows the mounts of `classics`.
    fn shown_view(classics: &[u64]) -> StaticView {
        let mut shown = BTreeMap::new();
        for classic in classics {
            shown.insert(
                *classic,
                ShownRow {
                    root: b"/".to_vec(),
                    fstype: b"btrfs".to_vec(),
                    source: b"none".to_vec(),
                    super_options: b"rw".to_vec(),
                },
            );
        }
        StaticView {
            shown: Some(shown),
            device_rewrites: BTreeMap::new(),
            mountpoint_rewrites: Vec::new(),
            mounts_locked: false,
            pid_and_ipc_owned_above: (false, false),
        }
    }

    /// The model draws peer-group numbers for hidden host mounts too; the
    /// guest's mountinfo numbers only the groups it is shown, from 1, so a
    /// hidden shared host mount does not shift them.
    #[test]
    fn peer_groups_are_numbered_among_the_shown_mounts() {
        let shared = |mut m: KernelMount, group: u64| {
            m.propagation = MS_SHARED;
            m.peer_group = group;
            m
        };
        let table = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                shared(km(101, 100, 12, "/hidden", 2), 5),
                shared(km(102, 100, 11, "/shown", 3), 7),
            ],
        };
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        assert_eq!(
            state.handle(
                task,
                MountRpc::Seed { table, now: (0, 0) },
                &mut Pool(0),
                &mut Devs(0),
                &view,
                &presentation,
            ),
            MountReply::Seeded
        );
        let text = String::from_utf8(
            state
                .render(task, false)
                .expect("placed")
                .expect("rendered"),
        )
        .unwrap();
        let shown = text
            .lines()
            .find(|line| line.contains(" /shown "))
            .expect("the shown mount");
        assert!(shown.contains(" shared:1 "), "{text}");
        assert!(!text.contains("/hidden"), "{text}");
    }

    /// Peer-group numbers are the run's (`peer_numbers`): a group keeps its
    /// number when an earlier shared mount goes away, and a slave in another
    /// namespace shows its master's number, as the kernel's `mnt_group_id`,
    /// allocated once per group (`invent_group_ids`, fs/pnode.c), would.
    #[test]
    fn peer_group_numbers_last_for_the_group_and_span_namespaces() {
        let shared = |mut m: KernelMount, group: u64| {
            m.propagation = MS_SHARED;
            m.peer_group = group;
            m
        };
        let slave = |mut m: KernelMount, group: u64| {
            m.propagation = MS_SLAVE;
            m.master = group;
            m
        };
        // The hidden mount is a copy from the namespace's creation (its ID
        // is below the ones Hermit installed), so /a and /b are not locked.
        let root = km(100, 99, 10, "/", 1);
        let hidden = shared(km(101, 100, 13, "/hidden", 4), 3);
        let a = shared(km(102, 100, 11, "/a", 2), 5);
        let b = shared(km(103, 100, 12, "/b", 3), 7);
        let view = shown_view(&[10, 11, 12]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let (task, child) = (DetTid::from_raw(3), DetTid::from_raw(4));
        let mut state = GuestMountState::default();
        let (mut pool, mut devs) = (Pool(0), Devs(0));
        let mut handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(task, rpc, &mut pool, &mut devs, &view, &presentation)
        };
        let row = |state: &mut GuestMountState, task: DetTid, point: &str| -> String {
            let text = String::from_utf8(
                state
                    .render(task, false)
                    .expect("placed")
                    .expect("rendered"),
            )
            .unwrap();
            text.lines()
                .find(|line| line.split(' ').nth(4) == Some(point))
                .unwrap_or_else(|| panic!("no row at {point}:\n{text}"))
                .to_owned()
        };
        let root_fact = |kernel_mount_id: u64| {
            Ok(WireFact {
                kernel_mount_id,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })
        };
        let committed = |reply: MountReply| {
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
        };
        let seeded = handle(
            &mut state,
            task,
            MountRpc::Seed {
                table: KernelTable {
                    ns_id: 77,
                    mounts: vec![root.clone(), hidden.clone(), a, b.clone()],
                },
                now: (0, 0),
            },
        );
        assert_eq!(seeded, MountReply::Seeded);
        assert!(row(&mut state, task, "/a").contains(" shared:1 "));
        assert!(row(&mut state, task, "/b").contains(" shared:2 "));
        // umount /a: its group is gone, and /b keeps its number.
        handle(
            &mut state,
            task,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        committed(handle(
            &mut state,
            task,
            MountRpc::Commit {
                op: MountOp::Umount {
                    target: b"/a".to_vec(),
                    flags: 0,
                },
                facts: vec![root_fact(102)],
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 77,
                        mounts: vec![root.clone(), hidden.clone(), b.clone()],
                    },
                },
                now: (0, 0),
            },
        ));
        let b_row = row(&mut state, task, "/b");
        assert!(b_row.contains(" shared:2 "), "{b_row}");
        // unshare(CLONE_NEWNS) by another task in the same user namespace:
        // the copies are peers of the originals (same kernel groups).
        handle(
            &mut state,
            child,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        let copies = vec![
            km(200, 199, 20, "/", 1),
            shared(km(201, 200, 23, "/hidden", 4), 3),
            shared(km(202, 200, 22, "/b", 3), 7),
        ];
        committed(handle(
            &mut state,
            child,
            MountRpc::Commit {
                op: MountOp::UnshareMountNs {
                    flags: nsm::CLONE_NEWNS,
                },
                facts: vec![],
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 78,
                        mounts: copies.clone(),
                    },
                },
                now: (0, 0),
            },
        ));
        let copy_row = row(&mut state, child, "/b");
        assert!(copy_row.contains(" shared:2 "), "{copy_row}");
        // The copy of /b made a slave: it receives from the group the
        // original still holds, under the same number.
        handle(
            &mut state,
            child,
            MountRpc::Prepare {
                kernel_ns: 78,
                cap_sys_admin: true,
            },
        );
        committed(handle(
            &mut state,
            child,
            MountRpc::Commit {
                op: MountOp::Mount {
                    source: None,
                    target: b"/b".to_vec(),
                    fstype: None,
                    flags: MS_SLAVE,
                    data: None,
                },
                facts: vec![root_fact(202)],
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 78,
                        mounts: vec![
                            copies[0].clone(),
                            copies[1].clone(),
                            slave(km(202, 200, 22, "/b", 3), 7),
                        ],
                    },
                },
                now: (0, 0),
            },
        ));
        let slave_row = row(&mut state, child, "/b");
        assert!(slave_row.contains(" master:2 "), "{slave_row}");
        assert!(!slave_row.contains(" shared:"), "{slave_row}");
        let master_row = row(&mut state, task, "/b");
        assert!(master_row.contains(" shared:2 "), "{master_row}");
    }

    /// A recursive bind whose source is a mount root (`mount --rbind /sys
    /// /mnt/sys`): the copy of a hidden submount stays hidden, and only the
    /// copy of the source is shown and counted.
    #[test]
    fn a_recursive_bind_of_a_mount_root_keeps_hidden_submounts_hidden() {
        let mut sys = km(101, 100, 11, "/sys", 2);
        sys.fs_type = b"sysfs".to_vec();
        let mut security = km(102, 101, 12, "/sys/kernel/security", 3);
        security.fs_type = b"securityfs".to_vec();
        let before = vec![km(100, 99, 10, "/", 1), sys.clone(), security.clone()];
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let mut state = GuestMountState::default();
        assert_eq!(
            state.handle(
                task,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: before.clone(),
                    },
                    now: (0, 0)
                },
                &mut Pool(0),
                &mut Devs(0),
                &view,
                &presentation,
            ),
            MountReply::Seeded
        );
        let op = MountOp::Mount {
            source: Some(b"/sys".to_vec()),
            target: b"/mnt/sys".to_vec(),
            fstype: None,
            flags: nsm::MS_BIND | nsm::MS_REC,
            data: None,
        };
        let facts = vec![
            Ok(WireFact {
                kernel_mount_id: 101,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            }),
            Ok(WireFact {
                kernel_mount_id: 100,
                path: b"/mnt/sys".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: false,
                final_is_symlink: false,
            }),
        ];
        let mut sys_copy = km(103, 100, 13, "/mnt/sys", 2);
        sys_copy.fs_type = b"sysfs".to_vec();
        let mut security_copy = km(104, 103, 14, "/mnt/sys/kernel/security", 3);
        security_copy.fs_type = b"securityfs".to_vec();
        let mut after = before;
        after.extend([sys_copy, security_copy]);
        assert_eq!(
            state.handle(
                task,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            ),
            MountReply::Prepared {
                needs_seed: false,
                list_from: None,
            }
        );
        let reply = state.handle(
            task,
            MountRpc::Commit {
                op,
                facts,
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 77,
                        mounts: after,
                    },
                },
                now: (0, 0),
            },
            &mut Pool(100),
            &mut Devs(100),
            &view,
            &presentation,
        );
        match reply {
            MountReply::Committed {
                result: Ok(0),
                summary,
            } => assert!(summary.contains("created 1 shown"), "{summary}"),
            other => panic!("expected a commit, got {other:?}"),
        }
        let text = String::from_utf8(
            state
                .render(task, false)
                .expect("placed")
                .expect("rendered"),
        )
        .unwrap();
        assert!(text.contains(" /mnt/sys "), "{text}");
        assert!(!text.contains("security"), "{text}");
    }

    /// A caller whose root `chroot` moved is listed from its namespace's
    /// root mount, and its reading, whose mount points `statmount` names
    /// from the caller's root (none for a mount outside it), is checked as
    /// one from the namespace's root; a root the model cannot place refuses
    /// the caller by name before any reading (rr's `unshare` test mounts
    /// from inside a chroot).
    #[test]
    fn a_chrooted_caller_is_listed_and_checked_from_its_namespace_root() {
        let mut shown = BTreeMap::new();
        shown.insert(
            10,
            ShownRow {
                root: b"/".to_vec(),
                fstype: b"btrfs".to_vec(),
                source: b"none".to_vec(),
                super_options: b"rw".to_vec(),
            },
        );
        let view = StaticView {
            shown: Some(shown),
            device_rewrites: BTreeMap::new(),
            mountpoint_rewrites: Vec::new(),
            mounts_locked: false,
            pid_and_ipc_owned_above: (false, false),
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
        };
        let jail = WireFact {
            kernel_mount_id: 103,
            path: b"/".to_vec(),
            file_type: WireFileType::Directory,
            is_mount_root: true,
            final_is_symlink: false,
        };
        let mut state = GuestMountState::default();
        let seed = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                km(103, 100, 13, "/data", 4),
                km(104, 103, 14, "/data/x", 5),
            ],
        };
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0)
                }
            ),
            MountReply::Seeded
        );
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Chroot {
                    root: Some(jail.clone())
                }
            ),
            MountReply::Seeded
        );
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true
                }
            ),
            MountReply::Prepared {
                needs_seed: false,
                list_from: Some(100),
            }
        );
        let below_jail = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "", 1),
                km(103, 100, 13, "/", 4),
                km(104, 103, 14, "/x", 5),
            ],
        };
        let ns = state.ns_of(task).expect("seeded");
        let points: Vec<Vec<u8>> = state
            .rebased_on_namespace_root(task, ns, &below_jail)
            .expect("every mount placed")
            .mounts
            .iter()
            .map(|m| m.mount_point.clone())
            .collect();
        assert_eq!(
            points,
            [b"/".to_vec(), b"/data".to_vec(), b"/data/x".to_vec()]
        );
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: below_jail,
                    operands: Vec::new(),
                }
            ),
            MountReply::Seeded
        );
        // A root taken before the model held the namespace is unplaced.
        let mut early = GuestMountState::default();
        assert_eq!(
            handle(&mut early, MountRpc::Chroot { root: Some(jail) }),
            MountReply::Seeded
        );
        match handle(
            &mut early,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        ) {
            MountReply::Refuse {
                errno: libc::EPERM,
                unsupported: true,
                ..
            } => {}
            other => panic!("expected a refusal by name, got {other:?}"),
        }
    }

    /// `/proc/<task>/mountinfo` is shown from the root of the task it names,
    /// as `show_mountinfo` writes it (`seq_path_root`, fs/proc_namespace.c):
    /// only the mounts under that root, at paths relative to it, whoever
    /// reads the file; a task whose root the model cannot place is refused
    /// by name, never shown the namespace from another root.
    #[test]
    fn mountinfo_is_shown_from_the_named_tasks_root() {
        let view = shown_view(&[10, 13, 14]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let (jailed, other) = (DetTid::from_raw(3), DetTid::from_raw(5));
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, sender: DetTid, rpc: MountRpc| {
            state.handle(
                sender,
                rpc,
                &mut Pool(0),
                &mut Devs(0),
                &view,
                &presentation,
            )
        };
        let seed = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                km(103, 100, 13, "/data", 4),
                km(104, 103, 14, "/data/x", 5),
            ],
        };
        assert_eq!(
            handle(
                &mut state,
                jailed,
                MountRpc::Seed {
                    table: seed,
                    now: (0, 0)
                }
            ),
            MountReply::Seeded
        );
        let jail = WireFact {
            kernel_mount_id: 103,
            path: b"/".to_vec(),
            file_type: WireFileType::Directory,
            is_mount_root: true,
            final_is_symlink: false,
        };
        assert_eq!(
            handle(&mut state, jailed, MountRpc::Chroot { root: Some(jail) }),
            MountReply::Seeded
        );
        let points = |reply: MountReply| -> Vec<String> {
            let MountReply::Rendered(Some(text)) = reply else {
                panic!("not rendered: {reply:?}");
            };
            String::from_utf8(text)
                .unwrap()
                .lines()
                .map(|line| line.split(' ').nth(4).unwrap().to_owned())
                .collect()
        };
        let render = |task: DetTid| MountRpc::Render {
            task,
            mounts: false,
        };
        // The jailed task's own reading, and another task's reading of it.
        for sender in [jailed, other] {
            assert_eq!(
                points(handle(&mut state, sender, render(jailed))),
                ["/", "/x"]
            );
        }
        // The other task's own root is the namespace's.
        assert_eq!(
            points(handle(&mut state, jailed, render(other))),
            ["/", "/data", "/data/x"]
        );
        // `mounts` follows the same root.
        let MountReply::Rendered(Some(listing)) = handle(
            &mut state,
            other,
            MountRpc::Render {
                task: jailed,
                mounts: true,
            },
        ) else {
            panic!("not rendered");
        };
        let listed: Vec<String> = String::from_utf8(listing)
            .unwrap()
            .lines()
            .map(|line| line.split(' ').nth(1).unwrap().to_owned())
            .collect();
        assert_eq!(listed, ["/", "/x"]);
        // A root the model cannot place: a refusal by name.
        let unplaced = DetTid::from_raw(7);
        assert_eq!(
            handle(&mut state, unplaced, MountRpc::Chroot { root: None }),
            MountReply::Seeded
        );
        match handle(&mut state, other, render(unplaced)) {
            MountReply::Refuse {
                errno: libc::EPERM,
                unsupported: true,
                ..
            } => {}
            reply => panic!("expected a refusal by name, got {reply:?}"),
        }
    }

    /// `pivot_root` moves the root of every task whose root was the caller's
    /// (`chroot_fs_refs`): a task that `chroot`ed to `/` before the caller's
    /// `pivot_root(".", ".")` is at the new root after it, and its mount
    /// table is shown from there.
    #[test]
    fn pivot_root_moves_the_roots_chroot_recorded() {
        let view = shown_view(&[10, 11]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let (jailed, pivoter) = (DetTid::from_raw(3), DetTid::from_raw(5));
        let mut state = GuestMountState::default();
        let handle = |state: &mut GuestMountState, sender: DetTid, rpc: MountRpc| {
            state.handle(
                sender,
                rpc,
                &mut Pool(0),
                &mut Devs(0),
                &view,
                &presentation,
            )
        };
        let root_fact = |kernel_mount_id: u64| WireFact {
            kernel_mount_id,
            path: b"/".to_vec(),
            file_type: WireFileType::Directory,
            is_mount_root: true,
            final_is_symlink: false,
        };
        assert_eq!(
            handle(
                &mut state,
                pivoter,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: vec![km(100, 99, 10, "/", 1), km(101, 100, 11, "/new", 2)],
                    },
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        // The jailed task's chroot("/") is recorded at the old root.
        assert_eq!(
            handle(
                &mut state,
                jailed,
                MountRpc::Chroot {
                    root: Some(root_fact(100))
                }
            ),
            MountReply::Seeded
        );
        let old_root = state.model.mount_by_kernel(100).expect("seeded");
        let new_root = state.model.mount_by_kernel(101).expect("seeded");
        assert_eq!(
            state.roots.get(&GuestMountState::task_key(jailed)),
            Some(&nsm::PathInNs {
                mount: old_root,
                below_root: Vec::new(),
            })
        );
        // fchdir(/new); pivot_root(".", "."): the old root is stacked on the
        // new one, which takes its place.
        handle(
            &mut state,
            pivoter,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        let reply = handle(
            &mut state,
            pivoter,
            MountRpc::Commit {
                op: MountOp::PivotRoot {
                    new_root: b".".to_vec(),
                    put_old: b".".to_vec(),
                },
                facts: vec![Ok(root_fact(101)), Ok(root_fact(101))],
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 77,
                        mounts: vec![km(101, 99, 11, "/", 2), km(100, 101, 10, "/", 1)],
                    },
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        assert_eq!(
            state.model.namespace_root(state.ns_of(pivoter).unwrap()),
            Some(new_root)
        );
        assert_eq!(
            state.roots.get(&GuestMountState::task_key(jailed)),
            Some(&nsm::PathInNs {
                mount: new_root,
                below_root: Vec::new(),
            })
        );
        // Shown from the new root: it, and the old root stacked on it.
        let MountReply::Rendered(Some(text)) = handle(
            &mut state,
            pivoter,
            MountRpc::Render {
                task: jailed,
                mounts: false,
            },
        ) else {
            panic!("not rendered");
        };
        let text = String::from_utf8(text).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    /// The A4 rule (third review seat, round 2, C1): a host detach stops the
    /// run by name wherever a guest result can observe it, at detection:
    /// a hidden original whose location a path lookup reaches, a hidden
    /// child of a shown mount, a mount the guest is shown, and the call's own
    /// operand. Only a detach no guest root reaches, because a mount covers
    /// its location (Hermit's /run over the host's /run/user/<uid>), is
    /// followed; an umount that removes the cover then stops, since it makes
    /// the changed place reachable. A locked mount's umount is refused with
    /// EINVAL for its lock, which the model infers and the kernel confirms
    /// (C2).
    /// Ruling (A): where the container locks its mounts
    /// (`StaticView::mounts_locked`), the model seeds every mount but the
    /// namespace's root as locked, Hermit's `/run` (107) over the host's
    /// `/run` (101) included, and a host detach below it (the user's runtime
    /// directory, 102) is applied without being followed: no route of the
    /// guest's reaches it. Unlocked, the same detach is followed, `covered`.
    #[test]
    fn a_host_detach_below_a_locked_cover_is_applied_without_being_followed() {
        let table = |without: &[u64]| KernelTable {
            ns_id: 77,
            mounts: [
                km(100, 99, 10, "/", 1),
                km(101, 100, 11, "/run", 2),
                km(102, 101, 12, "/run/user/7", 3),
                km(107, 101, 17, "/run", 8),
            ]
            .into_iter()
            .filter(|m| !without.contains(&m.unique_id))
            .collect(),
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let followed_after_detach = |mounts_locked: bool| {
            let view = StaticView {
                mounts_locked,
                ..shown_view(&[10, 17])
            };
            let mut state = GuestMountState::default();
            let mut handle = |rpc: MountRpc| {
                state.handle(
                    task,
                    rpc,
                    &mut Pool(100),
                    &mut Devs(0),
                    &view,
                    &presentation,
                )
            };
            assert_eq!(
                handle(MountRpc::Seed {
                    table: table(&[]),
                    now: (0, 0),
                }),
                MountReply::Seeded
            );
            handle(MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            });
            assert_eq!(
                handle(MountRpc::Reconcile {
                    table: table(&[102]),
                    operands: Vec::new(),
                }),
                MountReply::Seeded
            );
            state.followed_host_mounts()
        };
        assert_eq!(followed_after_detach(true), Vec::new());
        assert_eq!(
            followed_after_detach(false),
            vec![detcore_model::summary::FollowedHostMount {
                kernel_id: 102,
                mount_point: "/run/user/7".to_owned(),
                reason: "covered".to_owned(),
            }]
        );
    }

    /// Under the lock, the superblock of Hermit's `/proc` and `/dev/mqueue`
    /// belongs to the user namespace that owns the PID or IPC namespace each
    /// shows: the guest's own where the container made those namespaces in
    /// the guest's user namespace, the container's where a user namespace
    /// above the guest's owns them (`StaticView::pid_and_ipc_owned_above`).
    /// Hermit's tmpfs stays the container's, whose process mounted it.
    #[test]
    fn proc_and_mqueue_superblocks_belong_to_the_owner_of_their_namespaces() {
        let row = |unique, classic, point: &str, minor, fs_type: &[u8]| KernelMount {
            fs_type: fs_type.to_vec(),
            ..km(unique, 100, classic, point, minor)
        };
        let table = KernelTable {
            ns_id: 77,
            mounts: vec![
                km(100, 99, 10, "/", 1),
                row(101, 11, "/proc", 2, b"proc"),
                row(102, 12, "/dev/mqueue", 3, b"mqueue"),
                row(103, 13, "/tmp", 4, b"tmpfs"),
            ],
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let owners = |above: (bool, bool)| {
            let view = StaticView {
                mounts_locked: true,
                pid_and_ipc_owned_above: above,
                ..shown_view(&[10, 11, 12, 13])
            };
            let mut state = GuestMountState::default();
            assert_eq!(
                state.handle(
                    task,
                    MountRpc::Seed {
                        table: table.clone(),
                        now: (0, 0),
                    },
                    &mut Pool(100),
                    &mut Devs(0),
                    &view,
                    &presentation,
                ),
                MountReply::Seeded
            );
            let guest = state.user_ns.unwrap();
            let container = state.container_user_ns.unwrap();
            assert_ne!(
                guest, container,
                "the lock nests the guest's user namespace"
            );
            let ns = state.ns_by_kernel[&77];
            let owner = |point: &[u8]| {
                let mount = state.model.mount_at_path(ns, point).unwrap();
                let sb = state.model.mount(mount).unwrap().sb;
                match state.model.superblock(sb).unwrap().owner_user_ns {
                    Some(owner) if owner == guest => "guest",
                    Some(owner) if owner == container => "container",
                    _ => "other",
                }
            };
            [owner(b"/proc"), owner(b"/dev/mqueue"), owner(b"/tmp")]
        };
        assert_eq!(owners((false, false)), ["guest", "guest", "container"]);
        assert_eq!(
            owners((true, true)),
            ["container", "container", "container"]
        );
        assert_eq!(owners((true, false)), ["container", "guest", "container"]);
    }

    /// A guest's recursive bind of `/` (buildah's, crun's) copies Hermit's
    /// locked `/run` cover and the host's `/run/user/7` hidden below it. Linux
    /// keeps `MNT_LOCKED` on every mount `copy_tree` copies for a recursive
    /// bind but its top (`__do_loopback` clears it on the new bind alone;
    /// `clone_mnt` keeps the flags), so the copied cover is locked and the
    /// copy below it as unreachable as the original. When the host removes
    /// the mount point, Linux detaches the original and its copy in every
    /// namespace (`__detach_mounts`): both are applied without being
    /// followed, and the run goes on. Also after the guest lazily detaches
    /// the bind (crun's old root): a lazily detached mount is unhashed, so no
    /// path lookup reaches it, and the copied cover stays connected to its
    /// parent (`disconnect_mount` keeps locked mounts).
    #[test]
    fn a_host_detach_below_a_copy_of_a_locked_cover_is_applied_without_being_followed() {
        let base = vec![
            km(100, 99, 10, "/", 1),
            km(101, 100, 11, "/run", 2),
            km(102, 101, 12, "/run/user/7", 3),
            km(107, 101, 17, "/run", 8),
            km(103, 100, 13, "/mnt", 4),
        ];
        let view = StaticView {
            mounts_locked: true,
            ..shown_view(&[10, 13, 17])
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let fact = |kernel: u64, path: &str, root: bool| {
            Ok(WireFact {
                kernel_mount_id: kernel,
                path: path.as_bytes().to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: root,
                final_is_symlink: false,
            })
        };
        let table = |mounts: Vec<KernelMount>| KernelTable { ns_id: 77, mounts };
        // mount --rbind / /mnt/r: the copy of / (its top, unlocked) and of
        // its submounts, the cover's copy locked.
        let mut after = base.clone();
        after.extend([
            km(110, 103, 20, "/mnt/r", 1),
            km(111, 110, 21, "/mnt/r/run", 2),
            km(112, 111, 22, "/mnt/r/run/user/7", 3),
            km(117, 111, 27, "/mnt/r/run", 8),
            km(113, 110, 23, "/mnt/r/mnt", 4),
        ]);
        let rbound = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    MountRpc::Seed {
                        table: table(base.clone()),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            let reply = handle(
                &mut state,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(b"/".to_vec()),
                        target: b"/mnt/r".to_vec(),
                        fstype: None,
                        flags: nsm::MS_BIND | nsm::MS_REC,
                        data: None,
                    },
                    facts: vec![fact(100, "/", true), fact(103, "/mnt/r", false)],
                    outcome: Outcome {
                        result: Ok(0),
                        table: table(after.clone()),
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
            state
        };
        let without = |rows: &[KernelMount], gone: &[u64]| {
            table(
                rows.iter()
                    .filter(|m| !gone.contains(&m.unique_id))
                    .cloned()
                    .collect(),
            )
        };
        // The host removes /run/user/7: the original and its copy go.
        let mut state = rbound();
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: without(&after, &[102, 112]),
                    operands: Vec::new(),
                },
            ),
            MountReply::Seeded
        );
        assert_eq!(state.followed_host_mounts(), Vec::new());
        // With a task's root moved into the copy (buildah chroots into its
        // root, crun pivots), the same removal: the copied cover still covers
        // what is below it from any root.
        let mut state = rbound();
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Chroot {
                    root: Some(WireFact {
                        kernel_mount_id: 110,
                        path: b"/".to_vec(),
                        file_type: WireFileType::Directory,
                        is_mount_root: true,
                        final_is_symlink: false,
                    }),
                },
            ),
            MountReply::Seeded
        );
        // The reading of a task whose root is the copy's top: every mount
        // listed, at paths from that root, those outside it with none.
        let jailed = |gone: &[u64]| {
            let mut read = without(&after, gone);
            for mount in &mut read.mounts {
                let point = String::from_utf8(mount.mount_point.clone()).unwrap();
                mount.mount_point = match point.strip_prefix("/mnt/r") {
                    Some("") => b"/".to_vec(),
                    Some(rest) if mount.unique_id >= 110 => rest.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
            }
            read
        };
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: jailed(&[102, 112]),
                    operands: Vec::new(),
                },
            ),
            MountReply::Seeded
        );
        assert_eq!(state.followed_host_mounts(), Vec::new());
        // After the guest lazily detaches the bind, as crun does its old
        // root, the same removal.
        let mut state = rbound();
        let reply = handle(
            &mut state,
            MountRpc::Commit {
                op: MountOp::Umount {
                    target: b"/mnt/r".to_vec(),
                    flags: nsm::MNT_DETACH,
                },
                facts: vec![fact(110, "/", true)],
                outcome: Outcome {
                    result: Ok(0),
                    table: without(&after, &[110, 111, 112, 117, 113]),
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: without(&base, &[102]),
                    operands: Vec::new(),
                },
            ),
            MountReply::Seeded
        );
        assert_eq!(state.followed_host_mounts(), Vec::new());
    }

    /// An unshare whose copy the host raced: between the reading before the
    /// call and the copy, the host detached a mount, so the read-back lacks
    /// its copy and the binding alone cannot place the rest. Below a locked
    /// cover of the launch namespace's, the detach is applied as the
    /// reconcile applies it (`why_a_detach_stops`, `BENEATH_A_LOCKED_MOUNT`),
    /// without being followed, and the unshare commits, the copy without it.
    /// The missing copy of a mount a guest lookup reaches, or a read-back
    /// that also holds a row the model cannot account for, still stops the
    /// run by name, as before, and applies nothing.
    #[test]
    fn a_host_detach_below_a_locked_cover_that_a_namespace_copy_lacks_is_applied() {
        // 101 is the host's /run, 102 a user's runtime directory under it,
        // 107 Hermit's /run stacked on 101's root, covering both; 104 is a
        // host mount at /mnt/x, which no mount covers.
        let base = vec![
            km(100, 99, 10, "/", 1),
            km(101, 100, 11, "/run", 2),
            km(102, 101, 12, "/run/user/7", 3),
            km(107, 101, 17, "/run", 8),
            km(103, 100, 13, "/mnt", 4),
            km(104, 103, 14, "/mnt/x", 5),
        ];
        let view = StaticView {
            mounts_locked: true,
            ..shown_view(&[10, 13, 17])
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let seeded = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    MountRpc::Seed {
                        table: KernelTable {
                            ns_id: 77,
                            mounts: base.clone(),
                        },
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            state
        };
        // The new namespace's read-back: a copy of every mount but `gone`'s,
        // with new IDs, and `extra`.
        let unshare = |state: &mut GuestMountState, gone: &[u64], extra: Option<KernelMount>| {
            let mut mounts: Vec<KernelMount> = base
                .iter()
                .filter(|m| !gone.contains(&m.unique_id))
                .map(|m| KernelMount {
                    unique_id: m.unique_id + 100,
                    parent_unique_id: m.parent_unique_id + 100,
                    classic_id: m.classic_id + 10,
                    ..m.clone()
                })
                .collect();
            mounts.extend(extra);
            handle(
                state,
                MountRpc::Commit {
                    op: MountOp::UnshareMountNs {
                        flags: libc::CLONE_NEWNS as u64,
                    },
                    facts: Vec::new(),
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable { ns_id: 78, mounts },
                    },
                    now: (0, 0),
                },
            )
        };
        let state_of = |state: &GuestMountState, kernel: u64| {
            state
                .model
                .mount(state.model.mount_by_kernel(kernel).expect("seeded"))
                .expect("held")
                .state
        };
        // The host removed /run/user/7: applied, not followed, and the copy
        // holds the other five.
        let mut state = seeded();
        let reply = unshare(&mut state, &[102], None);
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        assert_eq!(state_of(&state, 102), nsm::MountState::Detached);
        assert_eq!(state.followed_host_mounts(), Vec::new());
        let copied = state.ns_of(task).expect("the caller's new namespace");
        assert_eq!(state.model.mounts_in(copied).len(), 5);
        // The host removed /mnt/x, which a guest lookup reaches: the
        // binding's stop.
        let mut state = seeded();
        let MountReply::Diverged { detail } = unshare(&mut state, &[104], None) else {
            panic!("a reachable mount's missing copy is applied");
        };
        assert!(
            detail.starts_with("model mount at /mnt/x has no counterpart in the kernel table"),
            "{detail}"
        );
        assert_eq!(state_of(&state, 104), nsm::MountState::Visible);
        // /run/user/7's copy is missing, and a row nothing accounts for is
        // there: the binding's stop.
        let mut state = seeded();
        let MountReply::Diverged { detail } =
            unshare(&mut state, &[102], Some(km(290, 201, 90, "/run/new", 9)))
        else {
            panic!("a read-back with an unexplained row is applied");
        };
        assert!(
            detail.starts_with("model mount at /run/user/7 has no counterpart in the kernel table"),
            "{detail}"
        );
        assert_eq!(state_of(&state, 102), nsm::MountState::Visible);
    }

    #[test]
    fn a_host_detach_stops_wherever_a_guest_result_can_observe_it() {
        // 101 is the host's /run, 102 a user's runtime directory under it,
        // and 107 Hermit's /run stacked on 101's root, covering both.
        let table = |without: &[u64]| KernelTable {
            ns_id: 77,
            mounts: [
                km(100, 99, 10, "/", 1),
                km(101, 100, 11, "/run", 2),
                km(102, 101, 12, "/run/user/7", 3),
                km(103, 100, 13, "/data", 4),
                km(104, 103, 14, "/data/x", 5),
                km(105, 100, 15, "/srv", 6),
                km(106, 105, 16, "/srv/x", 7),
                km(107, 101, 17, "/run", 8),
            ]
            .into_iter()
            .filter(|m| !without.contains(&m.unique_id))
            .collect(),
        };
        let view = shown_view(&[10, 15, 17]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(0),
                &view,
                &presentation,
            )
        };
        let seeded = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    MountRpc::Seed {
                        table: table(&[]),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            state
        };
        let reconcile = |state: &mut GuestMountState, without: &[u64], operands: Vec<u64>| {
            handle(
                state,
                MountRpc::Reconcile {
                    table: table(without),
                    operands,
                },
            )
        };
        let stopped = |reply: MountReply, path: &str, why: &str| match reply {
            MountReply::Diverged { detail } => {
                assert!(detail.contains(path), "{detail}");
                assert!(detail.contains(why), "{detail}");
            }
            other => panic!("{path}: not stopped: {other:?}"),
        };
        let umount = |kernel: u64, target: &str, flags: u64| MountRpc::Decide {
            op: MountOp::Umount {
                target: target.as_bytes().to_vec(),
                flags,
            },
            facts: vec![Ok(WireFact {
                kernel_mount_id: kernel,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })],
        };
        // Ruling (B) as milestone seat A restated it (finding A-M1): a hidden
        // host original a path lookup reaches stops the run by name, though no
        // guest call made, copied, touched or was shown it; so does one under
        // a shown parent. Nothing is followed.
        for (vanished, point) in [(104, "/data/x"), (106, "/srv/x")] {
            let mut state = seeded();
            stopped(
                reconcile(&mut state, &[vanished], Vec::new()),
                point,
                "a guest path lookup reaches its location",
            );
            assert!(state.followed_host_mounts().is_empty(), "{point}");
        }
        // The same mount, once a guest call consulted it (an operand on its
        // parent): a stop at detection.
        let mut state = seeded();
        let private_data = MountRpc::Decide {
            op: MountOp::Mount {
                source: None,
                target: b"/data".to_vec(),
                fstype: None,
                flags: nsm::MS_PRIVATE,
                data: None,
            },
            facts: vec![Ok(WireFact {
                kernel_mount_id: 103,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })],
        };
        handle(&mut state, private_data);
        stopped(
            reconcile(&mut state, &[104], Vec::new()),
            "/data/x",
            "named or consulted",
        );
        // The same mount with a task of the namespace whose root chroot
        // moved, from which a lookup can reach any place: a stop.
        let mut state = seeded();
        state
            .chrooted
            .insert(GuestMountState::task_key(DetTid::from_raw(9)));
        stopped(
            reconcile(&mut state, &[104], Vec::new()),
            "/data/x",
            "chroot",
        );
        // A mount the guest is shown: a stop.
        let mut state = seeded();
        stopped(
            reconcile(&mut state, &[105, 106], Vec::new()),
            "/srv",
            "shown",
        );
        // The call's own operand, even where no lookup reaches: a stop.
        let mut state = seeded();
        stopped(
            reconcile(&mut state, &[102], vec![102]),
            "/run/user/7",
            "operand",
        );
        // A covered place no guest root reaches: followed, no stop.
        let mut state = seeded();
        assert_eq!(
            reconcile(&mut state, &[102], Vec::new()),
            MountReply::Seeded
        );
        let gone = state.model.mount_by_kernel(102).expect("held");
        assert!(state.model.visible_path(gone).is_none());
        // Removing the cover makes the changed place reachable: lazy or not,
        // the umount stops by name.
        for flags in [0, nsm::MNT_DETACH] {
            stopped(
                handle(&mut state, umount(107, "/run", flags)),
                "/run",
                "uncovers",
            );
        }
        // A locked hidden mount's umount: EINVAL for its lock, confirmed by
        // the kernel, and no stop.
        match handle(&mut state, umount(103, "/data", 0)) {
            MountReply::ConfirmRefusal {
                errno: libc::EINVAL,
                reason,
            } => assert_eq!(reason, "locked-mount"),
            other => panic!("expected the kernel-confirmed EINVAL of a lock, got {other:?}"),
        }
    }

    /// Ruling (B)'s boundary for copies (lead-449 on seat C finding 1): a
    /// guest's recursive bind of the shown /srv copies it and its hidden
    /// child /srv/x. A host detach of the original child, which a guest call
    /// copied, stops the run by name; so does one of the copy, which a guest
    /// call made. A reachable hidden original no call copied or touched,
    /// detached while a call is performed, is followed (and recorded) as
    /// between calls.
    #[test]
    fn a_host_detach_of_what_a_guest_call_copied_stops_the_run_by_name() {
        let base = vec![
            km(100, 99, 10, "/", 1),
            km(103, 100, 13, "/data", 4),
            km(104, 103, 14, "/data/x", 5),
            km(105, 100, 15, "/srv", 6),
            km(106, 105, 16, "/srv/x", 7),
        ];
        let view = shown_view(&[10, 15]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let fact = |kernel: u64, path: &str, root: bool| {
            Ok(WireFact {
                kernel_mount_id: kernel,
                path: path.as_bytes().to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: root,
                final_is_symlink: false,
            })
        };
        let table = |mounts: Vec<KernelMount>| KernelTable { ns_id: 77, mounts };
        let seeded = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    MountRpc::Seed {
                        table: table(base.clone()),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            handle(
                &mut state,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            state
        };
        let stopped = |reply: MountReply, why: &str| match reply {
            MountReply::Diverged { detail } => assert!(detail.contains(why), "{detail}"),
            other => panic!("{why}: not stopped: {other:?}"),
        };
        let mut srv_copy = km(108, 100, 18, "/mnt/s", 6);
        srv_copy.fs_type = base[3].fs_type.clone();
        let x_copy = km(109, 108, 19, "/mnt/s/x", 7);
        let mut after = base.clone();
        after.extend([srv_copy, x_copy]);
        let rbind = |state: &mut GuestMountState| {
            let reply = handle(
                state,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(b"/srv".to_vec()),
                        target: b"/mnt/s".to_vec(),
                        fstype: None,
                        flags: nsm::MS_BIND | nsm::MS_REC,
                        data: None,
                    },
                    facts: vec![fact(105, "/", true), fact(100, "/mnt/s", false)],
                    outcome: Outcome {
                        result: Ok(0),
                        table: table(after.clone()),
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
        };
        let without = |gone: u64| {
            table(
                after
                    .iter()
                    .filter(|m| m.unique_id != gone)
                    .cloned()
                    .collect(),
            )
        };
        // The original child, which the rbind copied: a stop.
        let mut state = seeded();
        rbind(&mut state);
        stopped(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: without(106),
                    operands: Vec::new(),
                },
            ),
            "copied",
        );
        // The copy, which the rbind made: a stop.
        let mut state = seeded();
        rbind(&mut state);
        stopped(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: without(109),
                    operands: Vec::new(),
                },
            ),
            "made it",
        );
        // An untouched hidden original detached while a call is performed: a
        // lookup reaches it, so the commit stops the run by name and nothing is
        // followed (ruling (B) as milestone seat A restated it, A-M1).
        let mut state = seeded();
        let reply = handle(
            &mut state,
            MountRpc::Commit {
                op: MountOp::Mount {
                    source: None,
                    target: b"/".to_vec(),
                    fstype: None,
                    flags: nsm::MS_PRIVATE,
                    data: None,
                },
                facts: vec![fact(100, "/", true)],
                outcome: Outcome {
                    result: Ok(0),
                    table: table(
                        base.iter()
                            .filter(|m| m.unique_id != 104)
                            .cloned()
                            .collect(),
                    ),
                },
                now: (0, 0),
            },
        );
        assert!(matches!(reply, MountReply::Diverged { .. }), "{reply:?}");
        assert!(state.followed_host_mounts().is_empty());
    }

    /// An unshare with CLONE_NEWNS copies the whole table, hidden host
    /// mounts included, and names none of them; a host detach of a copy a
    /// lookup reaches stops the run all the same, as one of its original does
    /// (ruling (B) as milestone seat A restated it, finding A-M1; before, both
    /// were followed, `untouched-host-copy` and `untouched-host-original`).
    /// The stops for a copy of a mount the guest is shown, and for a hidden
    /// copy a later guest call named, say so.
    #[test]
    fn a_host_detach_of_a_reachable_namespace_copy_stops_the_run() {
        let base = vec![
            km(100, 99, 10, "/", 1),
            km(103, 100, 13, "/data", 4),
            km(104, 103, 14, "/data/x", 5),
            km(105, 100, 15, "/srv", 6),
        ];
        // The unshare's copies, in the caller's new namespace.
        let copies = vec![
            km(200, 199, 20, "/", 1),
            km(203, 200, 23, "/data", 4),
            km(204, 203, 24, "/data/x", 5),
            km(205, 200, 25, "/srv", 6),
        ];
        let view = shown_view(&[10, 15]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let (caller, stayer) = (DetTid::from_raw(3), DetTid::from_raw(4));
        let handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let launch = |mounts: Vec<KernelMount>| KernelTable { ns_id: 77, mounts };
        let copied = |mounts: Vec<KernelMount>| KernelTable { ns_id: 88, mounts };
        let without = |rows: &[KernelMount], gone: u64| -> Vec<KernelMount> {
            rows.iter()
                .filter(|m| m.unique_id != gone)
                .cloned()
                .collect()
        };
        let unshared = || {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    caller,
                    MountRpc::Seed {
                        table: launch(base.clone()),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            for task in [caller, stayer] {
                handle(
                    &mut state,
                    task,
                    MountRpc::Prepare {
                        kernel_ns: 77,
                        cap_sys_admin: true,
                    },
                );
            }
            let reply = handle(
                &mut state,
                caller,
                MountRpc::Commit {
                    op: MountOp::UnshareMountNs {
                        flags: libc::CLONE_NEWNS as u64,
                    },
                    facts: Vec::new(),
                    outcome: Outcome {
                        result: Ok(0),
                        table: copied(copies.clone()),
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
            state
        };
        let stopped = |reply: MountReply, why: &str| match reply {
            MountReply::Diverged { detail } => assert!(detail.contains(why), "{detail}"),
            other => panic!("{why}: not stopped: {other:?}"),
        };
        // (a) The hidden copy, which no later call showed, named or
        // consulted: a lookup reaches it, so a stop, nothing followed.
        let mut state = unshared();
        stopped(
            handle(
                &mut state,
                caller,
                MountRpc::Reconcile {
                    table: copied(without(&copies, 204)),
                    operands: Vec::new(),
                },
            ),
            "a guest path lookup reaches its location",
        );
        assert!(state.followed_host_mounts().is_empty());
        // (a) Its original, seen from the namespace the copy was made from:
        // a stop too.
        let mut state = unshared();
        stopped(
            handle(
                &mut state,
                stayer,
                MountRpc::Reconcile {
                    table: launch(without(&base, 104)),
                    operands: Vec::new(),
                },
            ),
            "a guest path lookup reaches its location",
        );
        assert!(state.followed_host_mounts().is_empty());
        // (b) The copy of the shown /srv: a stop.
        let mut state = unshared();
        stopped(
            handle(
                &mut state,
                caller,
                MountRpc::Reconcile {
                    table: copied(without(&copies, 205)),
                    operands: Vec::new(),
                },
            ),
            "shown",
        );
        // (b) The hidden copy, once a later guest call has named it: a stop.
        let mut state = unshared();
        let private = MountOp::Mount {
            source: None,
            target: b"/data/x".to_vec(),
            fstype: None,
            flags: nsm::MS_PRIVATE,
            data: None,
        };
        let names_the_copy = || {
            vec![Ok(WireFact {
                kernel_mount_id: 204,
                path: b"/data/x".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })]
        };
        let reply = handle(
            &mut state,
            caller,
            MountRpc::Decide {
                op: private.clone(),
                facts: names_the_copy(),
            },
        );
        assert!(matches!(reply, MountReply::Admit { .. }), "{reply:?}");
        let reply = handle(
            &mut state,
            caller,
            MountRpc::Commit {
                op: private,
                facts: names_the_copy(),
                outcome: Outcome {
                    result: Ok(0),
                    table: copied(copies.clone()),
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        stopped(
            handle(
                &mut state,
                caller,
                MountRpc::Reconcile {
                    table: copied(without(&copies, 204)),
                    operands: Vec::new(),
                },
            ),
            "named or consulted",
        );
    }

    /// setns into a mount namespace (`mntns_install`): the model holds the
    /// launch namespace and every one a call it followed made. A setns into
    /// one it holds is followed: the task is placed there, at its root, and
    /// its mountinfo is that namespace's. One into a namespace it does not
    /// hold is refused by name before the call is made.
    #[test]
    fn a_setns_into_a_mount_namespace_the_model_holds_moves_the_task_there() {
        let base = vec![km(100, 99, 10, "/", 1), km(105, 100, 15, "/srv", 6)];
        let copies = vec![km(200, 199, 20, "/", 1), km(205, 200, 25, "/srv", 6)];
        let view = shown_view(&[10, 15]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let (maker, joiner) = (DetTid::from_raw(3), DetTid::from_raw(4));
        let handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let mut state = GuestMountState::default();
        assert_eq!(
            handle(
                &mut state,
                maker,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: base.clone(),
                    },
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        for task in [maker, joiner] {
            handle(
                &mut state,
                task,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
        }
        // The maker makes namespace 88 and unmounts its copy of /srv there.
        let reply = handle(
            &mut state,
            maker,
            MountRpc::Commit {
                op: MountOp::UnshareMountNs {
                    flags: libc::CLONE_NEWNS as u64,
                },
                facts: Vec::new(),
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 88,
                        mounts: copies.clone(),
                    },
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        let umount = MountOp::Umount {
            target: b"/srv".to_vec(),
            flags: 0,
        };
        let srv_copy = || {
            vec![Ok(WireFact {
                kernel_mount_id: 205,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })]
        };
        let reply = handle(
            &mut state,
            maker,
            MountRpc::Decide {
                op: umount.clone(),
                facts: srv_copy(),
            },
        );
        assert!(matches!(reply, MountReply::Admit { .. }), "{reply:?}");
        let reply = handle(
            &mut state,
            maker,
            MountRpc::Commit {
                op: umount,
                facts: srv_copy(),
                outcome: Outcome {
                    result: Ok(0),
                    table: KernelTable {
                        ns_id: 88,
                        mounts: vec![copies[0].clone()],
                    },
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        let shows_srv = |state: &mut GuestMountState| {
            let text = state
                .render(joiner, false)
                .expect("rendered")
                .expect("a namespace");
            String::from_utf8(text).unwrap().contains(" /srv ")
        };
        assert!(shows_srv(&mut state), "the joiner starts in 77");
        // A namespace the model does not hold: refused by name.
        match handle(
            &mut state,
            joiner,
            MountRpc::CanEnterMountNs { kernel_ns: 999 },
        ) {
            MountReply::Refuse {
                unsupported: true,
                reason,
                ..
            } => assert!(reason.contains("does not hold"), "{reason}"),
            other => panic!("not refused: {other:?}"),
        }
        // Namespace 88, which the model holds: followed.
        assert_eq!(
            handle(
                &mut state,
                joiner,
                MountRpc::CanEnterMountNs { kernel_ns: 88 }
            ),
            MountReply::Seeded
        );
        assert_eq!(
            handle(
                &mut state,
                joiner,
                MountRpc::EnteredMountNs { kernel_ns: 88 }
            ),
            MountReply::Seeded
        );
        assert!(!shows_srv(&mut state), "the joiner now reads 88's table");
    }

    /// A bind made in another mount namespace propagates into the caller's
    /// (fs_bind_cloneNS01: `mount --bind` run through `nsenter` in a
    /// namespace whose `/srv` is a peer of the caller's). The call reads back
    /// only its own namespace, so the model makes the copy here with no
    /// kernel ID, and binds it at this namespace's next reading: the caller's
    /// umount of the copy is then decided. The host may have detached a mount
    /// below a locked cover meanwhile (a login manager removing
    /// `/run/user/<uid>`): the reading is checked with that detach applied,
    /// which is applied without being followed, as it is with no copy to
    /// bind.
    #[test]
    fn a_peer_copy_of_a_bind_made_in_another_namespace_is_bound_at_the_next_reading() {
        let shared = |mut m: KernelMount, group: u64| {
            m.propagation = MS_SHARED;
            m.peer_group = group;
            m
        };
        let base = vec![
            km(100, 99, 10, "/", 1),
            km(101, 100, 11, "/run", 2),
            km(102, 101, 12, "/run/user/7", 3),
            km(107, 101, 17, "/run", 8),
            shared(km(105, 100, 15, "/srv", 6), 9),
            km(106, 100, 16, "/disk3", 7),
        ];
        let copies = vec![
            km(200, 199, 20, "/", 1),
            km(201, 200, 21, "/run", 2),
            km(202, 201, 22, "/run/user/7", 3),
            km(207, 201, 27, "/run", 8),
            shared(km(205, 200, 25, "/srv", 6), 9),
            km(206, 200, 26, "/disk3", 7),
        ];
        // The bind of /disk3 at /srv/b in 88 (not of /, whose locked children
        // refuse a bind that is not recursive: `do_loopback`), and its copy
        // in 77: a mount attached on a shared parent is made shared, and its
        // copies join its new group (`attach_recursive_mnt`, fs/namespace.c;
        // `propagate_one`, fs/pnode.c).
        let bound = shared(km(210, 205, 30, "/srv/b", 7), 11);
        let copy = shared(km(211, 105, 31, "/srv/b", 7), 11);
        let view = StaticView {
            mounts_locked: true,
            ..shown_view(&[10, 15, 16, 17])
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let (maker, stayer) = (DetTid::from_raw(3), DetTid::from_raw(4));
        let handle = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let fact = |kernel: u64, path: &str, root: bool| {
            Ok(WireFact {
                kernel_mount_id: kernel,
                path: path.as_bytes().to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: root,
                final_is_symlink: false,
            })
        };
        let committed = |reply: MountReply| {
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
        };
        for host_detach in [false, true] {
            let mut state = GuestMountState::default();
            assert_eq!(
                handle(
                    &mut state,
                    maker,
                    MountRpc::Seed {
                        table: KernelTable {
                            ns_id: 77,
                            mounts: base.clone(),
                        },
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            for task in [maker, stayer] {
                handle(
                    &mut state,
                    task,
                    MountRpc::Prepare {
                        kernel_ns: 77,
                        cap_sys_admin: true,
                    },
                );
            }
            // The maker makes namespace 88, a peer copy in the guest's own
            // user namespace, and binds /disk3 at /srv/b there.
            committed(handle(
                &mut state,
                maker,
                MountRpc::Commit {
                    op: MountOp::UnshareMountNs {
                        flags: nsm::CLONE_NEWNS,
                    },
                    facts: Vec::new(),
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable {
                            ns_id: 88,
                            mounts: copies.clone(),
                        },
                    },
                    now: (0, 0),
                },
            ));
            handle(
                &mut state,
                maker,
                MountRpc::Prepare {
                    kernel_ns: 88,
                    cap_sys_admin: true,
                },
            );
            let mut after = copies.clone();
            after.push(bound.clone());
            committed(handle(
                &mut state,
                maker,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(b"/disk3".to_vec()),
                        target: b"/srv/b".to_vec(),
                        fstype: None,
                        flags: nsm::MS_BIND,
                        data: None,
                    },
                    facts: vec![fact(206, "/disk3", true), fact(205, "/srv/b", false)],
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable {
                            ns_id: 88,
                            mounts: after,
                        },
                    },
                    now: (0, 0),
                },
            ));
            assert_eq!(state.model.mount_by_kernel(211), None);
            // The stayer, still in 77, unmounts the copy.
            let mut reading: Vec<KernelMount> = base
                .iter()
                .filter(|m| !(host_detach && m.unique_id == 102))
                .cloned()
                .collect();
            reading.push(copy.clone());
            assert_eq!(
                handle(
                    &mut state,
                    stayer,
                    MountRpc::Reconcile {
                        table: KernelTable {
                            ns_id: 77,
                            mounts: reading,
                        },
                        operands: vec![211],
                    }
                ),
                MountReply::Seeded,
                "host detach: {host_detach}"
            );
            assert!(
                state.model.mount_by_kernel(211).is_some(),
                "host detach: {host_detach}"
            );
            let reply = handle(
                &mut state,
                stayer,
                MountRpc::Decide {
                    op: MountOp::Umount {
                        target: b"/srv/b".to_vec(),
                        flags: 0,
                    },
                    facts: vec![fact(211, "/srv/b", true)],
                },
            );
            assert!(
                matches!(reply, MountReply::Admit { .. }),
                "host detach: {host_detach}: {reply:?}"
            );
            assert_eq!(state.followed_host_mounts(), Vec::new());
        }
    }

    /// The A4 rule's later-call stops (third review seat, finding 3, case b,
    /// with an unlocked parent): a guest's recursive bind of `/sys` holds an
    /// unlocked root (only a bind's root is unlocked) over a copy of a hidden
    /// host submount, and the guest covers that copy with a bind of its own.
    /// The host detaches the copy; no lookup reaches it, so it is followed.
    /// A non-lazy umount of the bind's root is then busy in one run and not
    /// in another; an umount of the cover uncovers the changed place; a
    /// non-recursive bind and a move of the root read what it holds: each
    /// stops by name. A lazy umount of the root neither reads its children
    /// nor uncovers anything, and the locked original's umount is EINVAL for
    /// its lock, confirmed by the kernel: neither stops.
    #[test]
    fn an_umount_that_a_host_detach_decides_stops_the_run_by_name() {
        let mut sys = km(101, 100, 11, "/sys", 2);
        sys.fs_type = b"sysfs".to_vec();
        let mut security = km(102, 101, 12, "/sys/kernel/security", 3);
        security.fs_type = b"securityfs".to_vec();
        let work = km(105, 100, 15, "/tmp/w", 5);
        let before = vec![
            km(100, 99, 10, "/", 1),
            sys.clone(),
            security.clone(),
            work.clone(),
        ];
        let view = shown_view(&[10, 11, 15]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let handle = |state: &mut GuestMountState, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let root_fact = |kernel: u64| {
            Ok(WireFact {
                kernel_mount_id: kernel,
                path: b"/".to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: true,
                final_is_symlink: false,
            })
        };
        let dir_fact = |kernel: u64, path: &str| {
            Ok(WireFact {
                kernel_mount_id: kernel,
                path: path.as_bytes().to_vec(),
                file_type: WireFileType::Directory,
                is_mount_root: false,
                final_is_symlink: false,
            })
        };
        let mut state = GuestMountState::default();
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Seed {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: before.clone(),
                    },
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        handle(
            &mut state,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        let commit = |state: &mut GuestMountState,
                      source: &str,
                      target: &str,
                      flags: u64,
                      facts: Vec<Result<WireFact, i32>>,
                      mounts: Vec<KernelMount>| {
            let reply = handle(
                state,
                MountRpc::Commit {
                    op: MountOp::Mount {
                        source: Some(source.as_bytes().to_vec()),
                        target: target.as_bytes().to_vec(),
                        fstype: None,
                        flags,
                        data: None,
                    },
                    facts,
                    outcome: Outcome {
                        result: Ok(0),
                        table: KernelTable { ns_id: 77, mounts },
                    },
                    now: (0, 0),
                },
            );
            assert!(
                matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                "{reply:?}"
            );
        };
        // mount --rbind /sys /mnt/sys: the root copy (unlocked) and a copy of
        // the hidden submount (locked).
        let mut sys_copy = km(103, 100, 13, "/mnt/sys", 2);
        sys_copy.fs_type = b"sysfs".to_vec();
        let mut security_copy = km(104, 103, 14, "/mnt/sys/kernel/security", 3);
        security_copy.fs_type = b"securityfs".to_vec();
        let mut after_rbind = before.clone();
        after_rbind.extend([sys_copy.clone(), security_copy]);
        commit(
            &mut state,
            "/sys",
            "/mnt/sys",
            nsm::MS_BIND | nsm::MS_REC,
            vec![root_fact(101), dir_fact(100, "/mnt/sys")],
            after_rbind.clone(),
        );
        // mount --bind /tmp/w /mnt/sys/kernel: a cover over the copy.
        let mut cover = km(106, 103, 16, "/mnt/sys/kernel", 5);
        cover.fs_type = work.fs_type.clone();
        let mut after_cover = after_rbind;
        after_cover.push(cover.clone());
        commit(
            &mut state,
            "/tmp/w",
            "/mnt/sys/kernel",
            nsm::MS_BIND,
            vec![root_fact(105), dir_fact(103, "/mnt/sys/kernel")],
            after_cover.clone(),
        );
        // The host detaches the covered copy: followed.
        let without: Vec<KernelMount> = after_cover
            .into_iter()
            .filter(|m| m.unique_id != 104)
            .collect();
        assert_eq!(
            handle(
                &mut state,
                MountRpc::Reconcile {
                    table: KernelTable {
                        ns_id: 77,
                        mounts: without,
                    },
                    operands: Vec::new(),
                }
            ),
            MountReply::Seeded
        );
        let umount = |kernel: u64, target: &str, flags: u64| MountRpc::Decide {
            op: MountOp::Umount {
                target: target.as_bytes().to_vec(),
                flags,
            },
            facts: vec![root_fact(kernel)],
        };
        let stopped = |reply: MountReply, why: &str| match reply {
            MountReply::Diverged { detail } => assert!(detail.contains(why), "{detail}"),
            other => panic!("{why}: not stopped: {other:?}"),
        };
        stopped(handle(&mut state, umount(103, "/mnt/sys", 0)), "busy");
        stopped(
            handle(&mut state, umount(106, "/mnt/sys/kernel", 0)),
            "uncovers",
        );
        for (flags, what) in [
            (nsm::MS_BIND, "locked children"),
            (nsm::MS_MOVE, "unbindable"),
        ] {
            let call = MountRpc::Decide {
                op: MountOp::Mount {
                    source: Some(b"/mnt/sys".to_vec()),
                    target: b"/mnt/b".to_vec(),
                    fstype: None,
                    flags,
                    data: None,
                },
                facts: vec![root_fact(103), dir_fact(100, "/mnt/b")],
            };
            stopped(handle(&mut state, call), what);
        }
        match handle(&mut state, umount(103, "/mnt/sys", nsm::MNT_DETACH)) {
            MountReply::Admit { .. } => {}
            other => panic!("a lazy umount should be admitted, got {other:?}"),
        }
        match handle(&mut state, umount(101, "/sys", 0)) {
            MountReply::ConfirmRefusal {
                errno: libc::EINVAL,
                ..
            } => {}
            other => panic!("expected the kernel-confirmed EINVAL of a lock, got {other:?}"),
        }
    }

    #[test]
    fn overlay_temporary_names_come_from_one_sequence_for_the_run() {
        let view = StaticView {
            shown: None,
            device_rewrites: BTreeMap::new(),
            mountpoint_rewrites: Vec::new(),
            mounts_locked: false,
            pid_and_ipc_owned_above: (false, false),
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let reserve = |state: &mut GuestMountState, count, taken: Vec<u64>| match state.handle(
            task,
            MountRpc::ReserveOverlayTempNames { count, taken },
            &mut Pool(0),
            &mut Devs(0),
            &view,
            &presentation,
        ) {
            MountReply::OverlayTempNames { numbers } => numbers,
            other => panic!("{other:?}"),
        };
        let mut state = GuestMountState::default();
        // Two unmounts, each leaving one temporary file, show two names: the
        // sequence does not restart.
        assert_eq!(reserve(&mut state, 1, vec![]), vec![0x8000_0000]);
        assert_eq!(reserve(&mut state, 1, vec![]), vec![0x8000_0001]);
        // A number whose name the directory already holds is passed over.
        assert_eq!(
            reserve(&mut state, 2, vec![0x8000_0003, 0x369]),
            vec![0x8000_0002, 0x8000_0004]
        );
        assert_eq!(reserve(&mut state, 0, vec![]), Vec::<u64>::new());
        assert_eq!(reserve(&mut state, 1, vec![]), vec![0x8000_0005]);
        // The sequence ends with the widest name a kernel writes.
        let mut state = GuestMountState {
            overlay_temp_names: OVERLAY_TEMP_NAME_LAST - OVERLAY_TEMP_NAME_BASE,
            ..GuestMountState::default()
        };
        assert_eq!(reserve(&mut state, 2, vec![]), vec![OVERLAY_TEMP_NAME_LAST]);
        assert_eq!(reserve(&mut state, 1, vec![]), Vec::<u64>::new());
    }

    /// A guest overlay's `work` directory is guarded from its mount until
    /// the model sees it released and its names presented. The model, not
    /// host state, decides the release: a plain unmount of its last mount
    /// releases it; with a bind of it, only the unmount of the last mount
    /// does; a lazy unmount does when the expiry probe found the detached
    /// mount unheld, and otherwise leaves its lifetime unknown for good, as
    /// do a copy in a namespace the model does not hold and a stacked
    /// overlay. The work directory is found from the caller's own root, as
    /// the mounter located it (a caller whose root `chroot` moved reaches it
    /// below that root, or not at all), never by resolving the mount's
    /// `workdir=` option again.
    #[test]
    fn a_guest_overlay_is_released_as_the_model_decides() {
        // Every mount shown, so none is a locked copy.
        let view = shown_view(&[10, 11, 15, 16, 17, 18, 19]);
        let presentation = DetPresentation { memory: 1 << 30 };
        let mounter = DetTid::from_raw(3);
        let jailed = DetTid::from_raw(4);
        let outside = DetTid::from_raw(5);
        let overlay_row = |unique: u64, classic: u32, point: &str| {
            let mut row = km(unique, 100, classic, point, 9);
            row.fs_type = b"overlay".to_vec();
            row
        };
        let base = [km(100, 99, 10, "/", 1), km(103, 100, 11, "/data", 4)];
        let table = |extra: &[KernelMount]| KernelTable {
            ns_id: 77,
            mounts: base.iter().chain(extra).cloned().collect(),
        };
        let work = DirIdentity {
            dev: 0x0801,
            ino: 4242,
            btime: Some((1_700_000_000, 5)),
        };
        let root_fact = |kernel_mount_id: u64| WireFact {
            kernel_mount_id,
            path: b"/".to_vec(),
            file_type: WireFileType::Directory,
            is_mount_root: true,
            final_is_symlink: false,
        };
        let dir = |kernel_mount_id: u64, path: &[u8]| WireFact {
            kernel_mount_id,
            path: path.to_vec(),
            file_type: WireFileType::Directory,
            is_mount_root: false,
            final_is_symlink: false,
        };
        // A state with the overlay mounted at /t/m (kernel 105), tracked.
        let mounted = || {
            let mut state = GuestMountState::default();
            let mut handle = |task: DetTid, rpc: MountRpc| {
                state.handle(task, rpc, &mut Pool(0), &mut Devs(0), &view, &presentation)
            };
            assert_eq!(
                handle(
                    mounter,
                    MountRpc::Seed {
                        table: table(&[overlay_row(105, 15, "/t/m")]),
                        now: (0, 0),
                    }
                ),
                MountReply::Seeded
            );
            assert_eq!(
                handle(
                    mounter,
                    MountRpc::TrackOverlay {
                        kernel_mount_id: 105,
                        work,
                        path: b"/t/w/work".to_vec(),
                        layers: vec![100],
                    }
                ),
                MountReply::Seeded
            );
            handle(
                mounter,
                MountRpc::Prepare {
                    kernel_ns: 77,
                    cap_sys_admin: true,
                },
            );
            state
        };
        let rpc = |state: &mut GuestMountState, task: DetTid, rpc: MountRpc| {
            state.handle(
                task,
                rpc,
                &mut Pool(100),
                &mut Devs(100),
                &view,
                &presentation,
            )
        };
        let umount =
            |state: &mut GuestMountState, target: u64, flags: u64, after: &[KernelMount]| {
                let reply = rpc(
                    state,
                    mounter,
                    MountRpc::Commit {
                        op: MountOp::Umount {
                            target: b"/t/m".to_vec(),
                            flags,
                        },
                        facts: vec![Ok(root_fact(target))],
                        outcome: Outcome {
                            result: Ok(0),
                            table: table(after),
                        },
                        now: (0, 0),
                    },
                );
                assert!(
                    matches!(reply, MountReply::Committed { result: Ok(0), .. }),
                    "{reply:?}"
                );
            };
        let guard =
            |state: &mut GuestMountState| match rpc(state, mounter, MountRpc::GuardedWorkDirs) {
                MountReply::GuardedWorkDirs(guarded) => guarded,
                other => panic!("{other:?}"),
            };
        let sb_of = |state: &GuestMountState| {
            state
                .model
                .mount(state.model.mount_by_kernel(105).expect("mounted"))
                .expect("held")
                .sb
                .0
        };

        // Mounted: guarded, said so; a plain unmount of it is affected, with
        // nothing to probe; a lazy one probes the mount itself.
        let mut state = mounted();
        let sb = sb_of(&state);
        let guarded = guard(&mut state);
        assert_eq!(guarded.len(), 1);
        assert_eq!(guarded[0].0, work);
        assert!(guarded[0].1.contains("mounted"), "{guarded:?}");
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlayUnmountCandidates {
                    target: root_fact(105),
                    detach: false,
                }
            ),
            MountReply::OverlayUnmountCandidates {
                affected: true,
                probes: vec![],
            }
        );
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlayUnmountCandidates {
                    target: root_fact(105),
                    detach: true,
                }
            ),
            MountReply::OverlayUnmountCandidates {
                affected: true,
                probes: vec![(b"/t/m".to_vec(), 105)],
            }
        );
        // An unmount of another mount affects no guest overlay.
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlayUnmountCandidates {
                    target: root_fact(103),
                    detach: true,
                }
            ),
            MountReply::OverlayUnmountCandidates {
                affected: false,
                probes: vec![],
            }
        );
        // A plain unmount of its only mount releases it, found from the
        // caller's root.
        umount(&mut state, 105, 0, &[]);
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![(sb, work, Some(b"/t/w/work".to_vec()))])
        );
        // From a root chroot moved to /t, at /w/work; from /data, nowhere.
        rpc(
            &mut state,
            jailed,
            MountRpc::Chroot {
                root: Some(dir(100, b"/t")),
            },
        );
        rpc(
            &mut state,
            outside,
            MountRpc::Chroot {
                root: Some(root_fact(103)),
            },
        );
        state.overlays_attached_before = vec![nsm::SbId(sb)];
        assert_eq!(
            rpc(
                &mut state,
                jailed,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![(sb, work, Some(b"/w/work".to_vec()))])
        );
        state.overlays_attached_before = vec![nsm::SbId(sb)];
        assert_eq!(
            rpc(
                &mut state,
                outside,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![(sb, work, None)])
        );
        // Not presentable: it stays guarded, saying why; presented: forgotten.
        rpc(
            &mut state,
            outside,
            MountRpc::OverlayPresentation {
                sb,
                outcome: Err("its work directory lies outside the unmounting task's root".into()),
            },
        );
        assert!(
            guard(&mut state)[0]
                .1
                .contains("outside the unmounting task's root")
        );
        rpc(
            &mut state,
            mounter,
            MountRpc::OverlayPresentation {
                sb,
                outcome: Ok(()),
            },
        );
        assert_eq!(guard(&mut state), vec![]);

        // With a bind of it at /t/m2 (kernel 106), the first unmount releases
        // nothing; the second does.
        let mut state = mounted();
        let reply = rpc(
            &mut state,
            mounter,
            MountRpc::Commit {
                op: MountOp::Mount {
                    source: Some(b"/t/m".to_vec()),
                    target: b"/t/m2".to_vec(),
                    fstype: None,
                    flags: nsm::MS_BIND,
                    data: None,
                },
                facts: vec![Ok(root_fact(105)), Ok(dir(100, b"/t/m2"))],
                outcome: Outcome {
                    result: Ok(0),
                    table: table(&[overlay_row(105, 15, "/t/m"), overlay_row(106, 16, "/t/m2")]),
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        umount(&mut state, 105, 0, &[overlay_row(106, 16, "/t/m2")]);
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![])
        );
        assert!(guard(&mut state)[0].1.contains("mounted"));
        umount(&mut state, 106, 0, &[]);
        match rpc(
            &mut state,
            mounter,
            MountRpc::OverlaysUnmounted { freed: vec![] },
        ) {
            MountReply::OverlaysToPresent(found) => assert_eq!(found.len(), 1, "{found:?}"),
            other => panic!("{other:?}"),
        }

        // A lazy unmount: released when the probe found the mount unheld...
        let mut state = mounted();
        umount(&mut state, 105, linux_ns_model::MNT_DETACH, &[]);
        match rpc(
            &mut state,
            mounter,
            MountRpc::OverlaysUnmounted { freed: vec![105] },
        ) {
            MountReply::OverlaysToPresent(found) => assert_eq!(found.len(), 1, "{found:?}"),
            other => panic!("{other:?}"),
        }
        // A lazy unmount of a tmpfs it is mounted on detaches it too: released
        // when the probe found it unheld, though the model names only the
        // tmpfs as the unmount's victim.
        let mut state = GuestMountState::default();
        let tmpfs = km(108, 100, 18, "/t/tm", 7);
        let mut below = overlay_row(109, 19, "/t/tm/m");
        below.parent_unique_id = 108;
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::Seed {
                    table: table(&[tmpfs.clone(), below]),
                    now: (0, 0),
                }
            ),
            MountReply::Seeded
        );
        rpc(
            &mut state,
            mounter,
            MountRpc::TrackOverlay {
                kernel_mount_id: 109,
                work,
                path: b"/t/w/work".to_vec(),
                layers: vec![100],
            },
        );
        rpc(
            &mut state,
            mounter,
            MountRpc::Prepare {
                kernel_ns: 77,
                cap_sys_admin: true,
            },
        );
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlayUnmountCandidates {
                    target: root_fact(108),
                    detach: true,
                }
            ),
            MountReply::OverlayUnmountCandidates {
                affected: true,
                probes: vec![(b"/t/tm/m".to_vec(), 109)],
            }
        );
        let reply = rpc(
            &mut state,
            mounter,
            MountRpc::Commit {
                op: MountOp::Umount {
                    target: b"/t/tm".to_vec(),
                    flags: linux_ns_model::MNT_DETACH,
                },
                facts: vec![Ok(root_fact(108))],
                outcome: Outcome {
                    result: Ok(0),
                    table: table(&[]),
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        match rpc(
            &mut state,
            mounter,
            MountRpc::OverlaysUnmounted { freed: vec![109] },
        ) {
            MountReply::OverlaysToPresent(found) => assert_eq!(found.len(), 1, "{found:?}"),
            other => panic!("{other:?}"),
        }
        // ... and otherwise its lifetime is unknown for good.
        let mut state = mounted();
        umount(&mut state, 105, linux_ns_model::MNT_DETACH, &[]);
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![])
        );
        let guarded = guard(&mut state);
        assert!(guarded[0].1.contains("cannot tell") && guarded[0].1.contains("lazy unmount"));

        // A copy in a namespace the model does not hold, and a stacked
        // overlay, make its lifetime unknown too.
        let mut state = mounted();
        state.fork(mounter, DetTid::from_raw(9), true);
        assert!(
            guard(&mut state)[0]
                .1
                .contains("a clone copied a mount of it")
        );
        let mut state = mounted();
        let mut stacked = overlay_row(107, 17, "/t/s");
        stacked.dev_minor = 12;
        let reply = rpc(
            &mut state,
            mounter,
            MountRpc::Commit {
                op: MountOp::Mount {
                    source: Some(b"overlay".to_vec()),
                    target: b"/t/s".to_vec(),
                    fstype: Some(b"overlay".to_vec()),
                    flags: 0,
                    data: Some(b"lowerdir=/t/m,upperdir=/t/u2,workdir=/t/w2".to_vec()),
                },
                facts: vec![Ok(dir(100, b"/t/s"))],
                outcome: Outcome {
                    result: Ok(0),
                    table: table(&[overlay_row(105, 15, "/t/m"), stacked]),
                },
                now: (0, 0),
            },
        );
        assert!(
            matches!(reply, MountReply::Committed { result: Ok(0), .. }),
            "{reply:?}"
        );
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::TrackOverlay {
                    kernel_mount_id: 107,
                    work: DirIdentity { ino: 4343, ..work },
                    path: b"/t/w2/work".to_vec(),
                    layers: vec![105, 100],
                }
            ),
            MountReply::Seeded
        );
        let guarded = guard(&mut state);
        assert_eq!(guarded.len(), 2);
        assert!(
            guarded
                .iter()
                .any(|(id, why)| *id == work && why.contains("uses it as a layer")),
            "{guarded:?}"
        );
        umount(&mut state, 105, 0, &[overlay_row(107, 17, "/t/s")]);
        assert_eq!(
            rpc(
                &mut state,
                mounter,
                MountRpc::OverlaysUnmounted { freed: vec![] }
            ),
            MountReply::OverlaysToPresent(vec![])
        );
    }
}
