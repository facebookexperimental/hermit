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
//! Nothing here runs for a guest that never makes a mount-family call: the
//! state is created lazily by the first seed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use detcore_model::pid::DetTid;
use linux_ns_model as nsm;
use serde::Deserialize;
use serde::Serialize;

/// `statmount(2)` propagation bits (`mnt_propagation`), as `mount(2)` names
/// them.
const MS_UNBINDABLE: u64 = 1 << 17;
const MS_PRIVATE: u64 = 1 << 18;
const MS_SLAVE: u64 = 1 << 19;
const MS_SHARED: u64 = 1 << 20;

/// `statmount(2)` `mnt_attr` bits (`MOUNT_ATTR_*`).
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NODEV: u64 = 0x4;
const MOUNT_ATTR_NOEXEC: u64 = 0x8;
const MOUNT_ATTR_ATIME: u64 = 0x70;
const MOUNT_ATTR_NOATIME: u64 = 0x10;
const MOUNT_ATTR_RELATIME: u64 = 0x00;
const MOUNT_ATTR_NODIRATIME: u64 = 0x80;
const MOUNT_ATTR_IDMAP: u64 = 0x10_0000;
const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x20_0000;

/// `statmount(2)` `sb_flags` bits (`SB_*`).
const SB_RDONLY: u32 = 0x1;
const SB_SYNCHRONOUS: u32 = 0x10;
const SB_MANDLOCK: u32 = 0x40;
const SB_DIRSYNC: u32 = 0x80;
const SB_LAZYTIME: u32 = 0x200_0000;

/// Model mount IDs of mounts the guest is never shown sit at and above this
/// base, so they can never collide with a number the pool hands out.
pub(crate) const HIDDEN_MOUNT_ID_BASE: u64 = 1 << 56;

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

    /// The per-mount options as Linux's `show_mountinfo` writes them
    /// (`show_mnt_opts`, fs/proc_namespace.c).
    fn mount_options(&self) -> Vec<u8> {
        let mut out: Vec<u8> = if self.mnt_attr & MOUNT_ATTR_RDONLY != 0 {
            b"ro".to_vec()
        } else {
            b"rw".to_vec()
        };
        let mut push = |flag: bool, text: &[u8]| {
            if flag {
                out.push(b',');
                out.extend_from_slice(text);
            }
        };
        push(self.mnt_attr & MOUNT_ATTR_NOSUID != 0, b"nosuid");
        push(self.mnt_attr & MOUNT_ATTR_NODEV != 0, b"nodev");
        push(self.mnt_attr & MOUNT_ATTR_NOEXEC != 0, b"noexec");
        let atime = self.mnt_attr & MOUNT_ATTR_ATIME;
        push(atime == MOUNT_ATTR_NOATIME, b"noatime");
        push(self.mnt_attr & MOUNT_ATTR_NODIRATIME != 0, b"nodiratime");
        push(atime == MOUNT_ATTR_RELATIME, b"relatime");
        push(self.mnt_attr & MOUNT_ATTR_NOSYMFOLLOW != 0, b"nosymfollow");
        push(self.mnt_attr & MOUNT_ATTR_IDMAP != 0, b"idmapped");
        out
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

    fn propagation(&self) -> nsm::Propagation {
        let shared = self.propagation & MS_SHARED != 0;
        let slave = self.propagation & MS_SLAVE != 0;
        let master = (self.master != 0).then_some(self.master);
        match (shared, slave) {
            (true, true) => nsm::Propagation::SharedSlave {
                peer: self.peer_group,
                master,
            },
            (true, false) => nsm::Propagation::Shared(self.peer_group),
            (false, true) => nsm::Propagation::Slave(master),
            (false, false) if self.propagation & MS_UNBINDABLE != 0 => {
                nsm::Propagation::Unbindable
            }
            (false, false) => {
                let _ = MS_PRIVATE;
                nsm::Propagation::Private
            }
        }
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
        /// The mount flags, `MS_MGC_VAL` already stripped.
        flags: u64,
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
}

impl MountOp {
    /// The call's name, for refusal lines and log events.
    pub fn call_name(&self) -> &'static str {
        match self {
            Self::Mount { .. } => "mount",
            Self::Umount { .. } => "umount2",
            Self::PivotRoot { .. } => "pivot_root",
            Self::UnshareMountNs { .. } => "unshare",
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

/// What the model does not cover yet, by name: a refusal of a request Linux
/// would accept (step M1).
fn unmodeled(op: &MountOp) -> Option<&'static str> {
    match op {
        MountOp::Mount { flags, .. } => {
            let flags = *flags;
            if flags & nsm::MS_REMOUNT != 0 {
                // Bind-remounts of the same object reach the model, which
                // refuses them by name itself (`remount-bind`) or answers
                // Linux's EINVAL for distinct objects.
                if flags & nsm::MS_BIND != 0 {
                    None
                } else {
                    Some("remount")
                }
            } else if flags & nsm::MS_BIND != 0 {
                None
            } else if flags & (nsm::MS_SHARED | nsm::MS_PRIVATE | nsm::MS_SLAVE | nsm::MS_UNBINDABLE)
                != 0
            {
                Some("propagation-change")
            } else if flags & nsm::MS_MOVE != 0 {
                Some("move-mount")
            } else {
                Some("new-filesystem")
            }
        }
        MountOp::Umount { .. } => None,
        MountOp::PivotRoot { .. } => Some("pivot-root"),
        MountOp::UnshareMountNs { .. } => Some("unshare-mount-namespace"),
    }
}

/// The model request for an op the model covers.
fn request_of(op: &MountOp) -> Option<nsm::Request> {
    match op {
        MountOp::Mount {
            source,
            target,
            flags,
            ..
        } if flags & nsm::MS_BIND != 0 => Some(nsm::Request::Bind(nsm::BindRequest {
            source: source.clone().unwrap_or_default(),
            target: target.clone(),
            flags: *flags,
        })),
        MountOp::Umount { target, flags } => Some(nsm::Request::Umount(nsm::UmountRequest {
            target: target.clone(),
            flags: *flags,
        })),
        _ => None,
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
    /// records the caller as a member of it.
    Prepare {
        /// The kernel's ID of the caller's mount namespace.
        kernel_ns: u64,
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
        /// Its identified operands, in the model's order.
        facts: Vec<WireFact>,
    },
    /// Admit the same call again on the same inputs and commit the observed
    /// effect.
    Commit {
        /// The call.
        op: MountOp,
        /// Its identified operands, as given to `Decide`.
        facts: Vec<WireFact>,
        /// What the kernel did.
        outcome: Outcome,
        /// The caller's virtual time, as a realtime timestamp.
        now: (i64, i32),
    },
    /// A clone: `child` starts in the caller's mount namespace, or, with
    /// `CLONE_NEWNS`, in a new one modeled at its first mount-family call.
    Fork {
        /// The new task.
        child: DetTid,
        /// Whether the clone asked for a new mount namespace.
        new_mount_ns: bool,
    },
    /// The caller exited.
    Forget,
    /// `/proc/<task>/mountinfo` (or `mounts`) of `task`, when its namespace
    /// is modeled.
    Render {
        /// The task the path names.
        task: DetTid,
        /// `mounts` rather than `mountinfo`.
        mounts: bool,
    },
}

/// Answers to [`MountRpc`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountReply {
    /// [`MountRpc::Prepare`]: whether the namespace is modeled.
    Prepared {
        /// Whether a seed is needed first.
        needs_seed: bool,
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
    /// [`MountRpc::Fork`], [`MountRpc::Forget`]: done.
    Done,
    /// [`MountRpc::Render`]: the rendered bytes, or `None` when the task's
    /// namespace is not modeled (the static container table answers).
    Rendered(Option<Vec<u8>>),
}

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
    /// Reserve the next number for a mount whose classic ID is known only
    /// after the model commits it. `None` where the pool cannot.
    fn reserve(&mut self) -> Option<u64>;
    /// Bind a reserved number to the classic ID it turned out to be.
    fn bind_reserved(&mut self, number: u64, raw: u64);
}

/// The run's device numbering (`DevicePool`), for the superblocks the guest
/// is shown.
pub(crate) trait DeviceNumbering {
    /// The presented device for raw device `raw`.
    fn number(&mut self, raw: u64) -> u64;
}

/// The `IdSource` Detcore injects: planned values for a seed (mount IDs and
/// device minors decided by the pools above, in seed order), reserved pool
/// numbers for mounts a commit creates, and plain counters otherwise.
struct DetIds<'a> {
    counters: &'a mut Counters,
    planned_mounts: VecDeque<u64>,
    planned_minors: VecDeque<u64>,
    numbering: &'a mut dyn MountNumbering,
    reserved: Vec<u64>,
}

impl nsm::IdSource for DetIds<'_> {
    fn next_id(&mut self, kind: nsm::IdKind) -> u64 {
        match kind {
            nsm::IdKind::Mount => {
                if let Some(planned) = self.planned_mounts.pop_front() {
                    return planned;
                }
                match self.numbering.reserve() {
                    Some(number) => {
                        self.reserved.push(number);
                        number
                    }
                    None => {
                        self.counters.mount += 1;
                        HIDDEN_MOUNT_ID_BASE / 2 + self.counters.mount
                    }
                }
            }
            nsm::IdKind::DeviceMinor => self.planned_minors.pop_front().unwrap_or_else(|| {
                self.counters.device_minor += 1;
                // Above the device pool's small numbers: a superblock the
                // guest creates gets its own presented minor.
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
}

/// What the static container table presents for one mount it shows.
#[derive(Clone, Debug)]
pub(crate) struct ShownRow {
    /// Field 4, after Detcore's proven root rewrite.
    pub root: Vec<u8>,
    /// Field 6.
    pub mount_options: Vec<u8>,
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
    /// The namespace a task without a recorded membership is in: the first
    /// namespace seeded from the launch namespace.
    default_ns: Option<nsm::NsId>,
    /// Model mounts the guest is never shown.
    hidden: BTreeSet<nsm::MountId>,
    /// Kernel unique ID to classic ID, for every mount the model holds.
    classic_of: BTreeMap<u64, u32>,
}

fn timespec((sec, nsec): (i64, i32)) -> nsm::Timespec {
    nsm::Timespec { sec, nsec }
}

/// `child` relative to `parent` (both absolute): `Some("")` when equal,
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

impl GuestMountState {
    /// The model, for rendering and tests.
    #[cfg(test)]
    pub(crate) fn model(&self) -> &nsm::Model {
        &self.model
    }

    fn task_key(task: DetTid) -> nsm::TaskKey {
        nsm::TaskKey(task.as_raw() as u64)
    }

    /// The modeled namespace `task` is in.
    fn ns_of(&self, task: DetTid) -> Option<nsm::NsId> {
        self.model
            .task_mount_ns(Self::task_key(task))
            .or(self.default_ns)
    }

    /// The caller's context, in model terms. Its root is its namespace's
    /// root: a root changed by `chroot` is not modeled yet, and a caller with
    /// a changed root is refused by name before it gets here.
    fn caller(&self, task: DetTid, ns: nsm::NsId) -> Option<nsm::CallerContext> {
        let root_mount = self.model.namespace(ns)?.root_mount?;
        let root = nsm::PathInNs {
            mount: root_mount,
            below_root: Vec::new(),
        };
        Some(nsm::CallerContext {
            task: Self::task_key(task),
            mount_ns: ns,
            cwd: root.clone(),
            root,
            // The guest is root in the user namespace that owns its mount
            // namespaces (Hermit's container), so it holds CAP_SYS_ADMIN
            // there; Detcore presents that identity.
            cap_sys_admin_in_owner: true,
        })
    }

    /// Answer one request from the guest half.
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
            MountRpc::Prepare { kernel_ns } => match self.ns_by_kernel.get(&kernel_ns) {
                Some(ns) => {
                    let key = Self::task_key(task);
                    if self.model.task_mount_ns(key) != Some(*ns) && self.default_ns != Some(*ns) {
                        self.model.register_task(key, *ns);
                    }
                    MountReply::Prepared { needs_seed: false }
                }
                None => MountReply::Prepared { needs_seed: true },
            },
            MountRpc::Seed { table, now } => {
                match self.seed(task, &table, now, numbering, devices, view) {
                    Ok(()) => MountReply::Seeded,
                    Err(detail) => MountReply::Diverged { detail },
                }
            }
            MountRpc::Decide { op, facts } => self.decide(task, &op, &facts),
            MountRpc::Commit {
                op,
                facts,
                outcome,
                now,
            } => self.commit(task, &op, &facts, outcome, now, numbering),
            MountRpc::Fork {
                child,
                new_mount_ns,
            } => {
                // A child with a new mount namespace is placed by its first
                // mount-family call (`Prepare`, by the kernel's namespace
                // ID); until then it is shown its parent's (open problem:
                // seed it at its first stop).
                if let Some(ns) = self.ns_of(task)
                    && !new_mount_ns
                    && self.default_ns != Some(ns)
                {
                    self.model
                        .fork_task(Self::task_key(child), Self::task_key(task));
                    if self.model.task_mount_ns(Self::task_key(child)).is_none() {
                        self.model.register_task(Self::task_key(child), ns);
                    }
                }
                MountReply::Done
            }
            MountRpc::Forget => {
                self.model.forget_task(Self::task_key(task));
                MountReply::Done
            }
            MountRpc::Render { task, mounts } => {
                MountReply::Rendered(self.render(task, mounts, presentation))
            }
        }
    }

    /// Seed the caller's namespace (step C of the brief): every mount of the
    /// read-back, the ones the static container table hides marked hidden.
    fn seed(
        &mut self,
        task: DetTid,
        table: &KernelTable,
        now: (i64, i32),
        numbering: &mut dyn MountNumbering,
        devices: &mut dyn DeviceNumbering,
        view: &StaticView,
    ) -> Result<(), String> {
        if self.ns_by_kernel.contains_key(&table.ns_id) {
            return Ok(());
        }
        let in_table: BTreeSet<u64> = table.mounts.iter().map(|m| m.unique_id).collect();
        let by_unique: BTreeMap<u64, &KernelMount> =
            table.mounts.iter().map(|m| (m.unique_id, m)).collect();
        // Whether this is the launch namespace: it holds the static table's
        // rows (classic IDs are the kernel's in the namespace the table was
        // read from).
        let is_launch = match &view.shown {
            Some(rows) => table
                .mounts
                .iter()
                .any(|m| rows.contains_key(&u64::from(m.classic_id))),
            None => self.default_ns.is_none(),
        };
        let mut seeds = Vec::with_capacity(table.mounts.len());
        let mut planned_mounts = VecDeque::new();
        let mut planned_minors = VecDeque::new();
        let mut hidden_kernel: BTreeSet<u64> = BTreeSet::new();
        // Superblock facts are per superblock: the first mount seen for a
        // device decides them, a shown one taking precedence.
        let mut sb_facts: BTreeMap<u64, nsm::FsFacts> = BTreeMap::new();
        let mut sb_order: Vec<u64> = Vec::new();
        let shown_of = |m: &KernelMount| -> Option<&ShownRow> {
            if !is_launch {
                return None;
            }
            view.shown
                .as_ref()
                .and_then(|rows| rows.get(&u64::from(m.classic_id)))
        };
        for m in &table.mounts {
            let shown = is_launch && view.shows(u64::from(m.classic_id), m);
            let raw_dev = m.raw_device();
            if !sb_facts.contains_key(&raw_dev) || (shown && shown_of(m).is_some()) {
                let row = shown_of(m);
                let facts = nsm::FsFacts {
                    fs_type: row.map_or_else(|| m.fs_type.clone(), |r| r.fstype.clone()),
                    source: row.map_or_else(|| m.source.clone(), |r| r.source.clone()),
                    super_options: row.map_or_else(|| m.super_options(), |r| r.super_options.clone()),
                    magic: m.magic,
                    dev_major: 0,
                    block_size: PRESENTED_BLOCK_SIZE,
                    name_max: PRESENTED_NAME_MAX,
                };
                if !sb_facts.contains_key(&raw_dev) {
                    sb_order.push(raw_dev);
                }
                sb_facts.insert(raw_dev, facts);
            }
        }
        // Presented device numbers: the run's device pool for superblocks
        // the guest is shown, in row order (as the static renderer numbers
        // them); a high private minor for the rest, which are never shown.
        let mut presented_dev: BTreeMap<u64, (u32, u32)> = BTreeMap::new();
        for m in &table.mounts {
            let raw_dev = m.raw_device();
            if presented_dev.contains_key(&raw_dev) {
                continue;
            }
            let shown = is_launch && view.shows(u64::from(m.classic_id), m);
            if shown {
                let metadata = view.device_rewrites.get(&raw_dev).copied().unwrap_or(raw_dev);
                let dev = devices.number(metadata);
                presented_dev.insert(raw_dev, (libc::major(dev), libc::minor(dev)));
            }
        }
        for raw_dev in &sb_order {
            let (major, minor) = presented_dev.get(raw_dev).copied().unwrap_or_else(|| {
                self.counters.device_minor += 1;
                (0, (1 << 19) + self.counters.device_minor as u32)
            });
            if let Some(facts) = sb_facts.get_mut(raw_dev) {
                facts.dev_major = major;
            }
            planned_minors.push_back(u64::from(minor));
        }
        let mut roots = 0usize;
        for m in &table.mounts {
            let shown = is_launch && view.shows(u64::from(m.classic_id), m);
            let parent = (m.parent_unique_id != m.unique_id && in_table.contains(&m.parent_unique_id))
                .then_some(m.parent_unique_id);
            let mountpoint_in_parent = match parent {
                None => {
                    roots += 1;
                    Vec::new()
                }
                Some(p) => {
                    let parent_point = &by_unique[&p].mount_point;
                    below(&m.mount_point, parent_point).ok_or_else(|| {
                        format!(
                            "a mount's point is not below its parent's (kernel ids {} under {p})",
                            m.unique_id
                        )
                    })?
                }
            };
            let row = shown.then(|| shown_of(m)).flatten();
            let id = if shown {
                numbering.number(u64::from(m.classic_id)).unwrap_or_else(|| {
                    self.counters.mount += 1;
                    HIDDEN_MOUNT_ID_BASE / 2 + self.counters.mount
                })
            } else {
                hidden_kernel.insert(m.unique_id);
                HIDDEN_MOUNT_ID_BASE + (m.unique_id & ((1 << 48) - 1))
            };
            planned_mounts.push_back(id);
            seeds.push(nsm::SeedMount {
                kernel_mount_id: m.unique_id,
                parent_kernel_mount_id: parent,
                mountpoint_in_parent,
                root: row.map_or_else(|| m.root.clone(), |r| r.root.clone()),
                mount_options: row.map_or_else(|| m.mount_options(), |r| r.mount_options.clone()),
                propagation: m.propagation(),
                superblock: m.raw_device(),
                fs: sb_facts[&m.raw_device()].clone(),
                created: timespec(now),
            });
        }
        if roots != 1 {
            return Err(format!(
                "the read-back namespace has {roots} roots, not one"
            ));
        }
        let mut ids = DetIds {
            counters: &mut self.counters,
            planned_mounts,
            planned_minors,
            numbering,
            reserved: Vec::new(),
        };
        let ns = self
            .model
            .add_namespace(nsm::NsKind::Mount, None, None, &mut ids);
        self.model
            .seed_mounts(ns, &seeds, &mut ids)
            .map_err(|error| error.to_string())?;
        for m in &table.mounts {
            self.classic_of.insert(m.unique_id, m.classic_id);
            if hidden_kernel.contains(&m.unique_id)
                && let Some(id) = self.model.mount_by_kernel(m.unique_id)
            {
                self.hidden.insert(id);
            }
        }
        self.ns_by_kernel.insert(table.ns_id, ns);
        if is_launch && self.default_ns.is_none() {
            self.default_ns = Some(ns);
        } else {
            self.model.register_task(Self::task_key(task), ns);
        }
        crate::detlog!(
            "[mounts] seeded mount namespace {} with {} mounts ({} shown)",
            ns.0,
            table.mounts.len(),
            table.mounts.len() - hidden_kernel.len()
        );
        Ok(())
    }

    /// Convert the guest half's facts into the model's, relative to the
    /// model's view of the caller's namespace.
    fn identified(
        &self,
        caller: &nsm::CallerContext,
        facts: &[WireFact],
    ) -> Result<Vec<nsm::IdentifiedPath>, String> {
        let root_visible = self
            .model
            .path_visible(&caller.root)
            .ok_or("the caller's root is not visible in its namespace")?;
        facts
            .iter()
            .map(|fact| {
                let mount = self.model.mount_by_kernel(fact.kernel_mount_id).ok_or_else(|| {
                    "an operand resolved on a mount the model does not hold".to_owned()
                })?;
                let mount_visible = self
                    .model
                    .visible_path(mount)
                    .ok_or("an operand resolved on a detached mount")?;
                // The path the kernel named is from the caller's root.
                let absolute = match below(&fact.path, b"/") {
                    Some(rel) => nsm_join(&root_visible, &rel),
                    None => return Err("an operand's kernel path is not absolute".to_owned()),
                };
                let below_mount_root = if fact.is_mount_root {
                    Vec::new()
                } else {
                    below(&absolute, &mount_visible).ok_or_else(|| {
                        "an operand's path is not below the mount it resolved on".to_owned()
                    })?
                };
                Ok(nsm::IdentifiedPath {
                    kernel_mount_id: fact.kernel_mount_id,
                    below_mount_root,
                    file_type: fact.file_type.model(),
                    is_mount_root: fact.is_mount_root,
                    final_is_symlink: fact.final_is_symlink,
                })
            })
            .collect()
    }

    fn decide(&mut self, task: DetTid, op: &MountOp, facts: &[WireFact]) -> MountReply {
        if let Some(what) = unmodeled(op) {
            return MountReply::Refuse {
                errno: libc::EPERM,
                reason: what.to_owned(),
                unsupported: true,
            };
        }
        let Some(request) = request_of(op) else {
            return MountReply::Refuse {
                errno: libc::EPERM,
                reason: "unmodeled".to_owned(),
                unsupported: true,
            };
        };
        let Some(ns) = self.ns_of(task) else {
            return MountReply::Diverged {
                detail: "the caller's mount namespace is not modeled".to_owned(),
            };
        };
        let Some(caller) = self.caller(task, ns) else {
            return MountReply::Diverged {
                detail: "the caller's mount namespace has no root".to_owned(),
            };
        };
        let facts = match self.identified(&caller, facts) {
            Ok(facts) => facts,
            Err(detail) => return MountReply::Diverged { detail },
        };
        match self.model.admit(&caller, &request, &facts) {
            Err(divergence) => MountReply::Diverged {
                detail: divergence.detail,
            },
            Ok(nsm::Decision::Refuse(refusal)) => MountReply::Refuse {
                errno: refusal.errno.code(),
                reason: refusal.reason.name().to_owned(),
                unsupported: refusal.reason.is_unsupported(),
            },
            // Dropping the pending transition aborts it: the model is
            // unchanged until the commit re-admits the same inputs.
            Ok(nsm::Decision::Admit(_pending)) => MountReply::Admit {
                effective_data: None,
            },
        }
    }

    /// The model's `Observed` for `request` from the kernel's whole table
    /// after the call.
    fn observed(
        &self,
        ns: nsm::NsId,
        request: &nsm::Request,
        outcome: &Outcome,
    ) -> Result<nsm::Observed, String> {
        if let Err(errno) = outcome.result {
            return Ok(nsm::Observed::Failed(nsm::Errno::from_raw(errno)));
        }
        let after: BTreeSet<u64> = outcome.table.mounts.iter().map(|m| m.unique_id).collect();
        let before: BTreeSet<u64> = self
            .model
            .mounts_in(ns)
            .into_iter()
            .filter(|m| m.state == nsm::MountState::Visible)
            .map(|m| m.kernel_id)
            .collect();
        let created: Vec<&KernelMount> = outcome
            .table
            .mounts
            .iter()
            .filter(|m| self.model.mount_by_kernel(m.unique_id).is_none())
            .collect();
        let removed: Vec<u64> = before.difference(&after).copied().collect();
        match request {
            nsm::Request::Bind(_) => {
                if !removed.is_empty() {
                    return Err(format!(
                        "a bind removed {} mounts the model held",
                        removed.len()
                    ));
                }
                Ok(nsm::Observed::Bind {
                    created: created
                        .iter()
                        .map(|m| nsm::ObservedMount {
                            kernel_mount_id: m.unique_id,
                            parent_kernel_mount_id: m.parent_unique_id,
                            root: m.root.clone(),
                            mount_point: m.mount_point.clone(),
                        })
                        .collect(),
                })
            }
            nsm::Request::Umount(_) => {
                if !created.is_empty() {
                    return Err(format!(
                        "an unmount created {} mounts the model does not hold",
                        created.len()
                    ));
                }
                Ok(nsm::Observed::Umount {
                    removed_kernel_ids: removed,
                })
            }
        }
    }

    fn commit(
        &mut self,
        task: DetTid,
        op: &MountOp,
        facts: &[WireFact],
        outcome: Outcome,
        now: (i64, i32),
        numbering: &mut dyn MountNumbering,
    ) -> MountReply {
        let diverged = |detail: String| MountReply::Diverged { detail };
        let Some(request) = request_of(op) else {
            return diverged("a commit for a call the model does not cover".to_owned());
        };
        let Some(ns) = self.ns_of(task) else {
            return diverged("the caller's mount namespace is not modeled".to_owned());
        };
        match self.ns_by_kernel.get(&outcome.table.ns_id) {
            Some(observed_ns) if *observed_ns == ns => {}
            _ => {
                return diverged(
                    "the read-back is of another mount namespace than the caller's".to_owned(),
                );
            }
        }
        let Some(caller) = self.caller(task, ns) else {
            return diverged("the caller's mount namespace has no root".to_owned());
        };
        let model_facts = match self.identified(&caller, facts) {
            Ok(facts) => facts,
            Err(detail) => return diverged(detail),
        };
        let observed = match self.observed(ns, &request, &outcome) {
            Ok(observed) => observed,
            Err(detail) => return diverged(detail),
        };
        let classic: BTreeMap<u64, u32> = outcome
            .table
            .mounts
            .iter()
            .map(|m| (m.unique_id, m.classic_id))
            .collect();
        let mut ids = DetIds {
            counters: &mut self.counters,
            planned_mounts: VecDeque::new(),
            planned_minors: VecDeque::new(),
            numbering,
            reserved: Vec::new(),
        };
        let mut clock = VirtualClock(timespec(now));
        let committed = match self.model.admit(&caller, &request, &model_facts) {
            Err(divergence) => return diverged(divergence.detail),
            Ok(nsm::Decision::Refuse(refusal)) => {
                return diverged(format!(
                    "admission changed between decision and commit: now refused ({})",
                    refusal.reason.name()
                ));
            }
            Ok(nsm::Decision::Admit(pending)) => match pending.commit(observed, &mut ids, &mut clock)
            {
                Ok(committed) => committed,
                Err(divergence) => return diverged(divergence.detail),
            },
        };
        let reserved = std::mem::take(&mut ids.reserved);
        drop(ids);
        // Bind each reserved pool number to the classic ID its mount turned
        // out to have, so fdinfo and statx number it as mountinfo does.
        for created in &committed.created {
            let Some(mount) = self.model.mount(*created) else {
                continue;
            };
            let kernel = mount.kernel_id;
            if let Some(classic_id) = classic.get(&kernel) {
                self.classic_of.insert(kernel, *classic_id);
                if reserved.contains(&created.0) {
                    numbering.bind_reserved(created.0, u64::from(*classic_id));
                }
            }
        }
        let summary = format!(
            "{} -> {}; created {:?}; removed {:?}",
            op.describe(),
            match committed.guest {
                Ok(()) => "0".to_owned(),
                Err(errno) => format!("-{}", errno.code()),
            },
            committed.created.iter().map(|id| id.0).collect::<Vec<_>>(),
            committed.removed.iter().map(|id| id.0).collect::<Vec<_>>()
        );
        MountReply::Committed {
            result: match committed.guest {
                Ok(()) => outcome.result,
                Err(errno) => Err(errno.code()),
            },
            summary,
        }
    }

    /// The nearest mount above `id` the guest is shown.
    fn shown_ancestor(&self, mut id: nsm::MountId) -> Option<nsm::MountId> {
        for _ in 0..=self.hidden.len() + 1 {
            let mount = self.model.mount(id)?;
            if mount.parent == id {
                return None;
            }
            id = mount.parent;
            if !self.hidden.contains(&id) {
                return Some(id);
            }
        }
        None
    }

    /// `/proc/<task>/mountinfo` or `mounts`, rendered by the model for the
    /// task's namespace and root, without the mounts the guest is never
    /// shown.
    fn render(
        &self,
        task: DetTid,
        mounts: bool,
        _presentation: &DetPresentation,
    ) -> Option<Vec<u8>> {
        let ns = self.ns_of(task)?;
        let root_mount = self.model.namespace(ns)?.root_mount?;
        let viewer_root = nsm::PathInNs {
            mount: root_mount,
            below_root: Vec::new(),
        };
        let info = self.model.render_mountinfo(ns, &viewer_root);
        let listing = self.model.render_mounts(ns, &viewer_root);
        let mut out = Vec::new();
        let info_lines = info.split_inclusive(|b| *b == b'\n');
        let listing_lines: Vec<&[u8]> = listing.split_inclusive(|b| *b == b'\n').collect();
        for (index, line) in info_lines.enumerate() {
            let mut fields = line.splitn(3, |b| *b == b' ');
            let id = fields
                .next()
                .and_then(|f| std::str::from_utf8(f).ok()?.parse::<u64>().ok())
                .map(nsm::MountId)?;
            let parent = fields
                .next()
                .and_then(|f| std::str::from_utf8(f).ok()?.parse::<u64>().ok())
                .map(nsm::MountId)?;
            let rest = fields.next()?;
            if self.hidden.contains(&id) {
                continue;
            }
            if mounts {
                out.extend_from_slice(listing_lines.get(index)?);
                continue;
            }
            let shown_parent = if self.hidden.contains(&parent) {
                self.shown_ancestor(id).unwrap_or(parent)
            } else {
                parent
            };
            out.extend_from_slice(format!("{} {} ", id.0, shown_parent.0).as_bytes());
            out.extend_from_slice(rest);
        }
        Some(out)
    }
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
        fn reserve(&mut self) -> Option<u64> {
            self.0 += 1;
            Some(self.0)
        }
        fn bind_reserved(&mut self, _number: u64, _raw: u64) {}
    }
    struct Devs(u64);
    impl DeviceNumbering for Devs {
        fn number(&mut self, _raw: u64) -> u64 {
            self.0 += 1;
            self.0
        }
    }

    fn km(unique: u64, parent: u64, classic: u32, point: &str, minor: u32) -> KernelMount {
        KernelMount {
            unique_id: unique,
            parent_unique_id: parent,
            classic_id: classic,
            dev_major: 0,
            dev_minor: minor,
            magic: 0x9123683e,
            sb_flags: 0,
            mnt_attr: 0,
            propagation: MS_PRIVATE,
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
                    mount_options: b"rw,relatime".to_vec(),
                    fstype: b"btrfs".to_vec(),
                    source: b"none".to_vec(),
                    super_options: b"rw".to_vec(),
                },
            );
        }
        let view = StaticView {
            shown: Some(shown),
            device_rewrites: BTreeMap::new(),
        };
        let presentation = DetPresentation { memory: 1 << 30 };
        let task = DetTid::from_raw(3);
        let reply = state.handle(
            task,
            MountRpc::Seed {
                table,
                now: (0, 0),
            },
            &mut Pool(0),
            &mut Devs(0),
            &view,
            &presentation,
        );
        assert_eq!(reply, MountReply::Seeded);
        let MountReply::Rendered(Some(text)) = state.handle(
            task,
            MountRpc::Render { task, mounts: false },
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
}
