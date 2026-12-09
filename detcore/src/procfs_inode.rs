/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Keys for numbering the procfs entries that the host renumbers.
//!
//! Linux numbers most procfs inodes when it builds their dentries: every
//! per-process entry (`/proc/<pid>`, `/proc/<pid>/fd/<n>`, ...) and every
//! `/proc/sys` entry takes the next value of one host-wide counter
//! (`get_next_ino`). An unused dentry can be evicted at any time by memory
//! pressure on the host, or dropped by a failed lookup, and the next lookup
//! or `readdir` builds it again under a new number. The inode pool numbers a
//! host `(device, inode)` it has not seen as a new file, so the guest saw a
//! number that depended on whether the host had rebuilt the entry since the
//! guest last saw it: a second `lsof` listing of `/proc/3/fd` after the host
//! rebuilt its entries got new numbers in one `--verify` run and the old ones
//! in the other.
//!
//! So a procfs sighting also names the entry ([`ProcfsName`]): the key of its
//! path within procfs ([`path_inode`]), which does not depend on where procfs
//! is mounted, and the task IDs that path names. The pool numbers an entry by
//! its host inode first: a host inode it already knows keeps its number, so
//! aliases (one entry listed in `/proc/<pid>/net` and reached as
//! `/proc/<pid>/task/<pid>/net/tcp`) share it. Only a host inode the pool has
//! never seen, reached by a path it has seen, is that path's entry rebuilt,
//! and takes the path's number. A path key only ever leads to a host key; it
//! numbers nothing itself. A task ID that a new thread reuses names a new
//! task, whose entries are new files ([`with_incarnation`]), and an entry a
//! directory snapshot lists names the tasks that held its IDs when the
//! snapshot was taken ([`ProcfsName::in_snapshot`]).
//!
//! Detcore names an entry only once the guest's mount table says its device
//! is a procfs mount ([`procfs_mounts`]), and reads its canonical path from a
//! magic link in the guest thread's `/proc/<tid>` ([`inspect_link`]): the
//! link of the descriptor or working directory the call described, or, for a
//! call that named a path, the link of an `O_PATH` descriptor that Detcore
//! opens with the guest's own path, directory and root, and closes again
//! ([`read_open`], [`read_close`]). The mount the object was reached through,
//! which `statx` names, gives the mount point to take off that path and the
//! directory of procfs it shows, once that mount point, resolved without
//! following a link, leads to the root of the same mount ([`path_within`],
//! [`mount_root`]). When it cannot name a procfs entry (the mount table cannot
//! be read, the guest has no descriptor left or no longer holds the path it
//! named, the call named a path while the guest's threads are not
//! sequentialized, an injected call had no effect in every attempt, the
//! object found is not the one the guest saw, or was reached through a mount
//! the table does not list at a mount point that holds it) it numbers
//! the entry by its host inode and records a determinism loss, so the run is
//! not compared.
//!
//! Each of these numbers the entry as Detcore did before:
//!
//! - An entry rebuilt before Detcore first saw its path gets a new number,
//!   which that path then leads to.
//! - A path lookup crosses every mount on the guest's path again, and the
//!   check of a mount point every mount above it, so a mount on a FUSE file
//!   system whose server is a guest Detcore holds could stall it.
//! - `get_next_ino` wraps at 2^32, so a directory other than a procfs root can
//!   have inode 1, and has its link count reported as 1.
//! - Under a backend whose guest thread IDs do not name host tasks, there is
//!   no `/proc/<tid>` to read, and procfs entries keep their host keys: KVM's
//!   guest threads are not host tasks, and DBT's thread IDs are its
//!   scheduler's virtual IDs, in no PID namespace that gives its host tasks
//!   those IDs.

use std::collections::HashMap;
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use detcore_model::fd::RawInode;
use reverie::BackendCapabilities;
use reverie::syscalls::Errno;
use serde::Deserialize;
use serde::Serialize;

use crate::util::describe_io_error;

/// The inode number of every procfs root (`PROC_ROOT_INO` in Linux).
pub(crate) const PROC_ROOT_INO: u64 = 1;

/// The block size procfs reports (`s_blocksize` is 1024).
pub(crate) const PROC_BLOCK_SIZE: i64 = 1024;

/// The device every procfs file reports to the guest, on every backend:
/// Detcore's own number (major 0, minor 4095), never a host device. The
/// device pool maps the guest's procfs device to it and never mints it for
/// another device (<https://github.com/rrnewton/hermit/issues/4213>).
pub(crate) const VIRTUAL_PROC_DEVICE: u64 = 0x00f0_00ff;

/// The inode number a procfs file Detcore renders reports, on every backend:
/// a function of its path alone, so that no other observation of the run can
/// change it. It is in a range Detcore's inode pool, which counts up from a
/// few thousand, never reaches.
///
/// A per-process file's path carries the task it belongs to
/// (`procfs::per_process_name`), and its number is that task's
/// ([`per_process_inode`]) rather than a hash of its text, so that no two
/// tasks' files can share one.
pub(crate) fn rendered_inode(path: &Path) -> u64 {
    const RENDERED_INODE_BASE: u64 = 0xf000_0000;
    if let Some(name) = crate::procfs::per_process_name(path) {
        return per_process_inode(name);
    }
    RENDERED_INODE_BASE | (fnv1a(FNV_OFFSET_BASIS, path.as_os_str().as_bytes()) & 0x0fff_ffff)
}

/// The most incarnations an inode number of a per-process file tells apart,
/// for its process and for its thread each: how many tasks of one run may
/// hold one number ([`per_process_inode`]). The 256th task to hold a number
/// (the 255th reuse of it) has no inode number of its own; Detcore refuses to
/// name its per-process files, by name (`Detcore::bind_task_identity`),
/// rather than give them another task's number.
pub(crate) const MAX_INCARNATION: u32 = (1 << INCARNATION_BITS) - 1;

/// Bits of a per-process inode number for each incarnation.
const INCARNATION_BITS: u32 = 8;

/// Bits of a per-process inode number for a pid or a tid: Linux numbers
/// tasks below `PID_MAX_LIMIT`, 2^22.
const PID_BITS: u32 = 22;

/// Bits of a per-process inode number for the file's tag among the
/// per-process files Detcore renders ([`per_process_tag`]), from 1: the top
/// four bits of the number.
const TAG_BITS: u32 = 4;

/// How many per-process files kept the inode numbers they had when the field
/// above the pid was a set bit 63 and a 3-bit index from 1 (`cgroup` to
/// `comm`, the first seven of `PER_PROCESS_NAMES`): each takes tag 8 + its
/// old index, whose bits are those two fields'.
const FIRST_LAYOUT_FILES: usize = 7;

const _: () = assert!(
    crate::procfs::ProcfsFile::PER_PROCESS_NAMES.len() < 1 << TAG_BITS,
    "every per-process file needs a tag in its inode number"
);
const _: () = assert!(TAG_BITS + 2 * PID_BITS + 2 * INCARNATION_BITS == 64);

/// The tag of the per-process file at `index` in `PER_PROCESS_NAMES`, which
/// the top [`TAG_BITS`] bits of its inode number hold. The first
/// [`FIRST_LAYOUT_FILES`] files take 9 to 15, the bits of the set bit 63 and
/// the 3-bit index from 1 that their numbers had before the field grew, so
/// their numbers are unchanged; the next seven take 1 to 7. Tag 8 (bit 63
/// with index 0) is every fdinfo's ([`fdinfo_inode`]). A tag of 1 or more
/// puts a per-process number at 2^60 or above, out of the range of a
/// system-wide rendered file's number (below 2^32) and of every number
/// Detcore's inode pool mints (counting up from a few thousand). A
/// fifteenth file would take the one tag left, 0: its number would be its
/// task's fields alone, at 2^38 or above (a task's pid is at least 1), out
/// of both ranges too, and below every other per-process number.
/// (`environ` (package K item 2b slice 2b-3) was that fifteenth file
/// until the no-NUMA policy removed `numa_maps`; it is the fourteenth
/// now and takes tag 7.)
fn per_process_tag(index: usize) -> u64 {
    const SECOND_LAYOUT_FILES: usize = 7;
    if index < FIRST_LAYOUT_FILES {
        8 + index as u64 + 1
    } else if index < FIRST_LAYOUT_FILES + SECOND_LAYOUT_FILES {
        (index - FIRST_LAYOUT_FILES) as u64 + 1
    } else {
        assert_eq!(
            index,
            FIRST_LAYOUT_FILES + SECOND_LAYOUT_FILES,
            "no tag is left for another per-process file"
        );
        0
    }
}

/// Whether a per-process file of the task with identity `incarnation` has an
/// inode number of its own ([`MAX_INCARNATION`]).
pub(crate) fn incarnation_fits(incarnation: crate::procfs::TaskIncarnation) -> bool {
    incarnation.process <= MAX_INCARNATION
        && incarnation
            .thread
            .is_none_or(|thread| thread <= MAX_INCARNATION)
}

/// The inode number of the per-process file `name`, on every backend: the
/// fields of its identity laid out in 64 bits, so that two files share a
/// number only if they are the same file of the same task. From the high
/// bits: the file's tag among the per-process files Detcore renders (4 bits,
/// from 1, [`per_process_tag`]), the process (22 bits) and the thread below
/// its `task` (22 bits, 0 for none), and the incarnation of each (8 bits
/// each, from 1; 0 for no thread). Linux numbers tasks below
/// `PID_MAX_LIMIT`, 2^22, so 22 bits hold every pid and tid, and a task Linux
/// could not number has no file (its lookup is ENOENT first). An incarnation
/// holds up to [`MAX_INCARNATION`], 255: 254 reuses of one number in a run.
/// A greater one is refused by name before a file is named
/// (`Detcore::bind_task_identity`); a value outside a field here is a
/// Detcore defect, and panics rather than wraps into another file's number.
pub(crate) fn per_process_inode(name: crate::procfs::PerProcessName) -> u64 {
    if let Some(fd) = name.filename.strip_prefix("fdinfo/") {
        return fdinfo_inode(name, fd);
    }
    // The files Detcore answers from its per-process records (`limits`, the
    // `oom_score_adj` files) came after the tags were full: each is hashed
    // under the fdinfo tag by its name, whose letters no descriptor's digits
    // spell, so no tagged file's number and no fdinfo's moves.
    if crate::procfs::ProcfsFile::RECORD_PER_PROCESS_NAMES.contains(&name.filename) {
        return hashed_per_process_inode(name, name.filename.as_bytes());
    }
    let index = crate::procfs::ProcfsFile::PER_PROCESS_NAMES
        .iter()
        .position(|candidate| *candidate == name.filename)
        .expect("a per-process file Detcore renders has an index");
    let field = |value: i64, bits: u32, what: &str| -> u64 {
        assert!(
            (0..1_i64 << bits).contains(&value),
            "{what} {value} of {} does not fit the {bits}-bit field of its inode number",
            name.task.process
        );
        value as u64
    };
    let tag = field(per_process_tag(index) as i64, TAG_BITS, "file tag");
    let process = field(name.task.process.into(), PID_BITS, "pid");
    let thread = field(name.task.thread.unwrap_or(0).into(), PID_BITS, "tid");
    let incarnation = name.incarnation.unwrap_or(crate::procfs::TaskIncarnation {
        process: 0,
        thread: None,
    });
    let process_incarnation = field(
        incarnation.process.into(),
        INCARNATION_BITS,
        "pid incarnation",
    );
    let thread_incarnation = field(
        incarnation.thread.unwrap_or(0).into(),
        INCARNATION_BITS,
        "tid incarnation",
    );
    tag << (PID_BITS * 2 + INCARNATION_BITS * 2)
        | process << (PID_BITS + INCARNATION_BITS * 2)
        | thread << (INCARNATION_BITS * 2)
        | process_incarnation << INCARNATION_BITS
        | thread_incarnation
}

/// The inode number of the fdinfo of descriptor `fd` (its name's digits) of
/// the task `name` describes (package K slice K8-h), on every backend that
/// renders one: bit 63 set and the file-index field 0, which no other
/// per-process file takes ([`per_process_inode`] numbers those from 1), then
/// the 64-bit FNV-1a hash of the task's numbers, their incarnations and the
/// descriptor's digits, cut to its low 60 bits. A descriptor number has no
/// room beside the task's fields in [`per_process_inode`]'s layout, which
/// `comm` filled. Two fdinfo files share a number only where their hashes
/// collide in 60 bits; Linux numbers each from a host-wide counter at its
/// lookup (`get_next_ino`).
fn fdinfo_inode(name: crate::procfs::PerProcessName, fd: &str) -> u64 {
    hashed_per_process_inode(name, fd.as_bytes())
}

/// The inode number of a per-process file with no tag of its own: bit 63
/// set and the file-index field 0, then the low 60 bits of the 64-bit FNV-1a
/// hash of the task's numbers, their incarnations and `tail`, the file's
/// part of its name (a descriptor's digits for an fdinfo, the file's name
/// for one Detcore answers from its per-process records). Two such files
/// share a number only where their hashes collide in 60 bits.
fn hashed_per_process_inode(name: crate::procfs::PerProcessName, tail: &[u8]) -> u64 {
    let incarnation = name.incarnation.unwrap_or(crate::procfs::TaskIncarnation {
        process: 0,
        thread: None,
    });
    let fields = [
        u64::from(name.task.process as u32),
        u64::from(name.task.thread.unwrap_or(0) as u32),
        u64::from(incarnation.process),
        u64::from(incarnation.thread.unwrap_or(0)),
    ];
    let hash = fields.iter().fold(FNV_OFFSET_BASIS, |hash, field| {
        fnv1a(hash, &field.to_le_bytes())
    });
    let hash = fnv1a(hash, tail);
    // The low 60 bits: the width below bit 63 and the 3-bit file-index
    // field this number's layout had when `fdinfo_inode` was added (the
    // field is `TAG_BITS` wide now, and this hash takes none of it).
    1 << 63 | (hash & ((1 << 60) - 1))
}

/// The bit every path key sets, which no 32-bit procfs inode number has.
const PATH_KEY_BIT: u64 = 1 << 63;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Continues a 64-bit FNV-1a hash from `hash` over `bytes`.
fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    })
}

/// The device of the run's own procfs: the procfs mounted at `/proc` in the
/// host root Detcore started in (`crate::host_fs`), read once. A bind mount
/// of it, and a mount namespace's copy, have the same device; each new
/// `mount -t proc` makes an instance with a device of its own (fs/proc/root.c,
/// `proc_get_tree`: `get_tree_nodev`). `None` where `/proc` there is no
/// procfs, or cannot be read.
pub(crate) fn run_procfs_device() -> Option<u64> {
    static DEVICE: OnceLock<Option<u64>> = OnceLock::new();
    *DEVICE.get_or_init(|| {
        let on_procfs = crate::host_fs::statfs("/proc").is_ok_and(|filesystem| {
            filesystem.f_type as u64 == reverie::syscalls::linux_abi::PROC_SUPER_MAGIC as u64
        });
        if !on_procfs {
            return None;
        }
        crate::host_fs::stat("/proc").ok().map(|stat| stat.st_dev)
    })
}

/// Whether a guest has identified the root of a mount of the run's own
/// procfs as a mount operand (`syscalls::guest_mounts`): from then on a
/// guest path can reach that procfs through a mount other than `/proc`, a
/// bind it made ([`respelled_below_procfs_bind`]). Until then no path can,
/// and no lookup pays for asking.
static PROCFS_BIND_OPERANDS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Records that a guest identified the root of a mount of the run's own
/// procfs as a mount operand ([`PROCFS_BIND_OPERANDS`]).
pub(crate) fn note_procfs_bind_operand() {
    PROCFS_BIND_OPERANDS.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The raw devices of the procfs instances that guest tasks in nested PID
/// namespaces mounted and this tool process recorded with the global
/// registry (`syscalls::guest_mounts`,
/// `PidNamespaces::record_procfs_instance`). Only a gate: an object on one
/// of these devices may be one of a recorded instance, which the registry
/// confirms with the namespace the instance numbers its tasks in
/// (`tool_global::procfs_instance_view`); an object on any other device
/// costs no question. A device recorded and later reused by another
/// superblock stays here, and the registry decides for it.
static PROCFS_INSTANCES: Mutex<std::collections::BTreeSet<u64>> =
    Mutex::new(std::collections::BTreeSet::new());

/// Records that this tool process recorded the procfs instance on raw device
/// `device` ([`PROCFS_INSTANCES`]).
pub(crate) fn note_procfs_instance(device: u64) {
    PROCFS_INSTANCES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(device);
}

/// Whether raw device `device` is one of a procfs instance this tool process
/// recorded ([`PROCFS_INSTANCES`]).
pub(crate) fn noted_procfs_instance(device: u64) -> bool {
    PROCFS_INSTANCES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&device)
}

/// Whether this tool process recorded any procfs instance
/// ([`PROCFS_INSTANCES`]).
pub(crate) fn procfs_instances_noted() -> bool {
    !PROCFS_INSTANCES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty()
}

/// The raw devices of the procfs instances this tool process recorded
/// ([`PROCFS_INSTANCES`]).
fn noted_procfs_instances() -> Vec<u64> {
    PROCFS_INSTANCES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .copied()
        .collect()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a name below a
// recorded procfs instance, found by the instance's mounts.
/// The procfs instance this tool process recorded ([`PROCFS_INSTANCES`])
/// whose mount the absolute path `path`, in the tool's view of the guest's
/// mount namespace (`rendered_procfs::GuestProcfs`), is at or below, with
/// the path's name within procfs: that mount's root within procfs joined to
/// the path below its mount point, as [`respelled_below_procfs_bind`] names a
/// path below a bind of the run's procfs. The mount is the instance mount
/// whose mount point is the longest one at or above `path`, by the calling
/// thread's own mount table (`/proc/thread-self`, [`procfs_mounts_at`]), read
/// again once where the table read before places the path below none; the
/// mount point must be the root of a mount of the instance, as the kernel's
/// lookup of it finds (so a mount over it, or a mount point that moved, is
/// none). `None` for any other path, and for one with a `..` component,
/// which the kernel walks through the names before it.
pub(crate) fn below_procfs_instance(path: &Path) -> Option<(u64, PathBuf)> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    let task = Path::new("/proc/thread-self");
    let devices = noted_procfs_instances();
    let longest = |reread: bool| {
        devices
            .iter()
            .filter_map(|&device| {
                let mounts = procfs_mounts_at(task, device, reread).ok()??;
                let mount = mounts
                    .iter()
                    .filter(|mount| path.starts_with(&mount.mount_point))
                    .max_by_key(|mount| mount.mount_point.components().count())?
                    .clone();
                Some((device, mount))
            })
            .max_by_key(|(_, mount)| mount.mount_point.components().count())
    };
    let (device, mount) = longest(false).or_else(|| longest(true))?;
    if kernel_stat_followed(&mount.mount_point).ok()?.st_dev != device
        || mount_root(&mount.mount_point).ok()?? != mount.id
    {
        return None;
    }
    let below = path.strip_prefix(&mount.mount_point).ok()?;
    Some((device, mount.root.join(below)))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-procfs-instance): where a directory of
// a procfs instance is now.
/// The path, in the calling thread's view (its own mount table and root,
/// `/proc/thread-self`), at which a mount of the procfs instance on raw device
/// `device` shows the directory `within` it (`/`, `/sys`): the mount whose
/// root within the instance is the longest one at or above `within`, its
/// mount point joined to the rest, as Linux names a directory by a mount it
/// is reached through from the reader's root (`d_path`). The table is read
/// again once where the one read before shows no such mount. `None` where no
/// mount of the instance shows the directory any more.
pub(crate) fn instance_directory_now(device: u64, within: &Path) -> Option<PathBuf> {
    let task = Path::new("/proc/thread-self");
    let placed = |reread: bool| {
        let mounts = procfs_mounts_at(task, device, reread).ok()??;
        let mount = mounts
            .iter()
            .filter(|mount| within.starts_with(&mount.root))
            .max_by_key(|mount| mount.root.components().count())?;
        let rest = within.strip_prefix(&mount.root).ok()?;
        Some(if rest.as_os_str().is_empty() {
            mount.mount_point.clone()
        } else {
            mount.mount_point.join(rest)
        })
    };
    placed(false).or_else(|| placed(true))
}

/// Whether the calling thread's current call serves a name below a recorded
/// procfs instance as the same name below the run's `/proc`, which the
/// call's handler respelled it to (`syscalls::files::procfs_instance`): Detcore
/// then serves that call as one whose `/proc` is the run's procfs
/// (`Detcore::proc_is_run_procfs`). Set by that handler for the rest of the
/// call and cleared at every call's entry, so it never outlives one; a new or
/// copied thread state serves no call.
#[derive(Debug, Default)]
pub(crate) struct InstanceCall(std::sync::atomic::AtomicBool);

impl Clone for InstanceCall {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl InstanceCall {
    /// The current call serves a name below a recorded procfs instance.
    pub(crate) fn enter(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// A new call serves none yet.
    pub(crate) fn clear(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the current call serves one.
    pub(crate) fn active(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The `/proc` spelling of the absolute guest path `path`, where it reaches
/// an object on the run's own procfs ([`run_procfs_device`]) through a mount
/// of it other than `/proc`: a bind of `/proc`, or of a directory below it,
/// that the guest made. Detcore then decides about it as it decides about
/// that object reached at `/proc` (the files it renders, the `--proc` level),
/// so a bind of `/proc` reads as `/proc` does, as on Linux. The spelling is
/// the root of that mount within procfs joined to the path below its mount
/// point. The mount is the procfs mount whose mount point is the longest
/// one at or above `path`. Its row comes from the calling thread's own
/// mount table (`/proc/thread-self`, [`procfs_mounts_at`]), which is the
/// guest's: the tool shares the guest's mount namespace and root
/// (`rendered_procfs::GuestProcfs`).
///
/// It is `None`:
/// - for a path already spelled at or below `/proc`;
/// - before any guest identified such a bind's source
///   ([`note_procfs_bind_operand`]);
/// - for a path whose object the kernel's lookup does not find on that
///   procfs (another mount covers it, or it does not exist);
/// - where the mount table places the path below no other procfs mount.
///
/// The caller does not ask after the guest thread changed its root with
/// `chroot`, where the two roots differ.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-slice-A): a path through a guest's
// bind of the run's procfs, decided about as its /proc spelling.
pub(crate) fn respelled_below_procfs_bind(path: &Path) -> Option<PathBuf> {
    if !PROCFS_BIND_OPERANDS.load(std::sync::atomic::Ordering::SeqCst)
        || !path.is_absolute()
        || path.starts_with("/proc")
    {
        return None;
    }
    let device = run_procfs_device()?;
    if kernel_stat_followed(path).ok()?.st_dev != device {
        return None;
    }
    // The table this thread's namespace had when it was last read, and read
    // again where that places the path below no other procfs mount: a bind
    // made since then is not in it.
    let task = Path::new("/proc/thread-self");
    if let Some(respelled) =
        respelled_through_mounts(path, &procfs_mounts_at(task, device, false).ok()??)
    {
        return Some(respelled);
    }
    respelled_through_mounts(path, &procfs_mounts_at(task, device, true).ok()??)
}

/// The `/proc` spelling of the absolute path `path` through the procfs mount
/// among `mounts` whose mount point is the longest one at or above it, other
/// than `/proc` itself: that mount's root within procfs joined to the path
/// below its mount point ([`respelled_below_procfs_bind`]).
fn respelled_through_mounts(path: &Path, mounts: &[ProcfsMount]) -> Option<PathBuf> {
    let mount = mounts
        .iter()
        .filter(|mount| {
            path.starts_with(&mount.mount_point) && mount.mount_point != Path::new("/proc")
        })
        .max_by_key(|mount| mount.mount_point.components().count())?;
    let below = path.strip_prefix(&mount.mount_point).ok()?;
    let root = mount.root.strip_prefix("/").unwrap_or(&mount.root);
    let respelled = Path::new("/proc").join(root);
    Some(if below.as_os_str().is_empty() {
        respelled
    } else {
        respelled.join(below)
    })
}

/// The kernel's `stat` of the absolute guest path `path` in the guest's
/// mount namespace and root, which the tool shares
/// (`rendered_procfs::GuestProcfs`), following every link and triggering no
/// automount.
pub(crate) fn kernel_stat_followed(path: &Path) -> io::Result<libc::stat> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: the path is NUL-terminated and `stat` is writable.
    crate::util::raw_result(unsafe {
        crate::util::raw_syscall(
            libc::SYS_newfstatat,
            [
                libc::AT_FDCWD as u64,
                path.as_ptr() as u64,
                stat.as_mut_ptr() as u64,
                libc::AT_NO_AUTOMOUNT as u64,
                0,
                0,
            ],
        )
    })?;
    // SAFETY: the call succeeded and initialized the structure.
    Ok(unsafe { stat.assume_init() })
}

/// Whether a stat result can describe a procfs file: procfs has an anonymous
/// device (major 0) and a 1024-byte block size. Other file systems match too
/// (devpts does), so a match only means the caller should ask the kernel.
pub(crate) fn may_be_procfs(device: u64, block_size: i64) -> bool {
    libc::major(device) == 0 && block_size == PROC_BLOCK_SIZE
}

/// The device of the regular procfs files the KVM backend's executor still
/// synthesizes (`/proc/locks`, `/proc/self/status` and `/proc/self/maps`):
/// reverie-linuxemu's `synthetic_dev(SYNTHETIC_PROC_DEV_MINOR)`, which it
/// reports with 4096-byte blocks. It keys the inode numbers of the `/proc`
/// directories Detcore serves on KVM
/// (`Detcore::procfs_key_device`), so that they are the numbers they were
/// when the executor's own `/proc` directory reported this device; the
/// executor serves no procfs directory since package K slice P2.
pub(crate) const KVM_SYNTHETIC_PROC_DEVICE: u64 = libc::makedev(0, 0xff01);

/// Whether a stat result must be taken as procfs although Detcore cannot
/// prove it: where guest thread IDs do not name host tasks
/// ([`guest_tids_name_host_tasks`]), Detcore names no procfs entries, but
/// where the tool still shares the kernel's procfs with the guest
/// ([`tool_can_name_guest_descriptors`]: DBT), a file with procfs's stat
/// fields ([`may_be_procfs`]) may be procfs. Taking it as an ordinary file
/// turned `/proc`'s size 0 and SEEK_END 0 into 4096 and EINVAL there (Codex
/// re-check of https://github.com/rrnewton/hermit/pull/4369), so it keeps
/// what it had before; so does a FUSE directory reporting 1024-byte blocks,
/// until Detcore names procfs entries there
/// (https://github.com/rrnewton/hermit/issues/4395).
pub(crate) fn unprovable_procfs_signature(
    backend: &BackendCapabilities,
    physical_tid: Option<i32>,
    device: u64,
    block_size: i64,
) -> bool {
    tool_can_name_guest_descriptors(backend)
        && !guest_tids_name_host_tasks(backend, physical_tid)
        && may_be_procfs(device, block_size)
}

/// Whether the thread IDs of a guest that `backend` runs name host tasks,
/// whose `/proc/<tid>` the tracer can read, for a guest thread whose host
/// thread ID is `physical_tid` when the backend supplies one beside its own.
/// Not under KVM, the backend that owns process signal control, whose guest
/// threads are not host tasks, nor under DBT, which supplies `physical_tid`
/// as its thread IDs are its scheduler's virtual IDs, in no PID namespace
/// that gives its host tasks those IDs: `/proc/<tid>` would describe an
/// unrelated host task, if any.
pub(crate) fn guest_tids_name_host_tasks(
    backend: &BackendCapabilities,
    physical_tid: Option<i32>,
) -> bool {
    !backend.provides_process_signal_control && physical_tid.is_none()
}

/// Whether the tool can look up a guest's open descriptors through host
/// procfs at all: wherever guest threads are host tasks, so a host task's
/// `/proc/<pid>/fd` or the tool's own `/proc/thread-self/fd` is the guest's
/// table (ptrace and in-guest LiteInst through the guest's IDs; DBT and SaBRe,
/// which share the guest's table, through their host process ID or their own
/// thread). Not where the backend owns signal delivery because guest threads
/// are not host tasks (`provides_process_signal_control`, KVM): there
/// `/proc/<pid>` is whatever host task has that ID, if any. Keyed on that one
/// fact rather than on the table-sharing or thread-ID flags, which a DBT run
/// started without its configuration leaves at ptrace's values.
pub(crate) fn tool_can_name_guest_descriptors(backend: &BackendCapabilities) -> bool {
    !backend.provides_process_signal_control
}

/// Whether the tool can read a guest process's working directory and root
/// from host procfs, as `/proc/<pid>/cwd` and `/proc/<pid>/root` by the
/// guest's process ID: the fact [`tool_can_name_guest_descriptors`] keys on,
/// wherever guest threads are host tasks. Where the backend owns signal
/// delivery because they are not (`provides_process_signal_control`, KVM),
/// the guest's process ID names whatever host task holds it in the run's PID
/// namespace, one of the supervisor's own threads
/// (<https://github.com/rrnewton/hermit/issues/4541>), so Detcore reads the
/// working directory from the guest instead, with an injected `getcwd`
/// (`Detcore::read_guest_cwd_for_syscall`). A helper of its own over the
/// same fact, so that each decision names what it reads from procfs.
pub(crate) fn tool_can_read_guest_cwd(backend: &BackendCapabilities) -> bool {
    tool_can_name_guest_descriptors(backend)
}

/// The key for the procfs entry at `path` within procfs on `device`: the
/// 64-bit FNV-1a hash of the path's bytes, with [`PATH_KEY_BIT`] set.
pub(crate) fn path_inode(device: u64, path: &Path) -> RawInode {
    RawInode::new(
        device,
        PATH_KEY_BIT | fnv1a(FNV_OFFSET_BASIS, path.as_os_str().as_bytes()),
    )
}

/// The path key `key` of an entry that names task ID `task`, for the
/// `incarnation`th thread created under that ID: the hash continued over
/// both, with [`PATH_KEY_BIT`] set.
pub(crate) fn with_incarnation(key: RawInode, task: i32, incarnation: u32) -> RawInode {
    let hash = fnv1a(
        fnv1a(key.ino, &task.to_le_bytes()),
        &incarnation.to_le_bytes(),
    );
    RawInode::new(key.dev, PATH_KEY_BIT | hash)
}

/// A procfs entry's name: the key of its path within procfs, and the task IDs
/// that path names, a process and then a thread in its `task` directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcfsName {
    pub path: RawInode,
    pub tasks: Vec<i32>,
    /// For an entry of a directory snapshot, how many guest threads Detcore
    /// had counted when the snapshot was taken (`InodePool::count_incarnation`):
    /// the entry names the tasks that held its task IDs then, though one may
    /// since have exited and a new thread taken its ID. `None` for an entry
    /// the guest reaches as it asks.
    pub threads_counted: Option<u64>,
}

impl ProcfsName {
    /// The name of the entry at `within`, its path within procfs on `device`.
    pub(crate) fn new(device: u64, within: &Path) -> Self {
        Self {
            path: path_inode(device, within),
            tasks: tasks_named(within),
            threads_counted: None,
        }
    }

    /// This name, for an entry of a directory snapshot taken when Detcore had
    /// counted `threads_counted` guest threads.
    pub(crate) fn in_snapshot(self, threads_counted: u64) -> Self {
        Self {
            threads_counted: Some(threads_counted),
            ..self
        }
    }
}

/// The task ID a path component names, if it is one.
fn task_id(component: Option<Component<'_>>) -> Option<i32> {
    match component {
        Some(Component::Normal(name)) => name
            .to_str()?
            .parse::<i32>()
            .ok()
            .filter(|id| *id > 0 && name.as_bytes()[0] != b'+'),
        _ => None,
    }
}

/// The task IDs a path within procfs names: the process of `/<pid>/...`, and
/// then the thread of `/<pid>/task/<tid>/...`.
fn tasks_named(within: &Path) -> Vec<i32> {
    let mut components = within
        .components()
        .skip_while(|component| *component == Component::RootDir);
    let Some(pid) = task_id(components.next()) else {
        return Vec::new();
    };
    let mut tasks = vec![pid];
    if components.next() == Some(Component::Normal(OsStr::new("task")))
        && let Some(tid) = task_id(components.next())
    {
        tasks.push(tid);
    }
    tasks
}

/// A procfs mount in a guest's mount table: its ID, the directory of procfs it
/// shows (`/` unless a subtree is bind-mounted) and where it is mounted, below
/// the path the guest's root reads as (see [`procfs_mounts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcfsMount {
    id: u64,
    root: PathBuf,
    mount_point: PathBuf,
}

/// The procfs mounts of `device` in the mount namespace of the guest thread
/// `tid`, by its `/proc/<tid>/mountinfo`, which Linux writes without touching
/// any mounted file system: `Ok(None)` when `device` is not procfs there, and
/// an error when the tracer cannot tell, or when the descriptor that read the
/// table did not close (see [`read_checking_close`]).
///
/// The table gives each mount point relative to the guest thread's root,
/// while a magic link reads as a path relative to the root of the thread
/// that reads it (the tracer's, or, under SaBRe, the guest's own) when it
/// leads below that root, and from the root of the mount namespace when it
/// does not. So each mount point is put below the path the guest thread's
/// root reads as, from its `/proc/<tid>/root`, which the same thread reads.
/// That puts a mount point and a link in one frame when the guest's root is
/// below the reader's, but not always when it is not, so [`path_within`]
/// uses a mount point only where the reader finds the mount.
///
/// Detcore refuses `mount`, `unshare` and `setns` once it starts, so a guest's
/// procfs mount stays one: the mounts of a device found to be procfs are
/// remembered with its mount namespace and the guest thread's root, which a
/// `chroot` changes, by its mount, device and inode, and the path it reads
/// as. Any other device is looked up again, as it may yet become one. A
/// rename of a directory above a mount point moves the mount and changes
/// none of these, so [`path_within`] asks for the table again (`reread`),
/// which reads it and remembers what it finds, or forgets the device when it
/// is no longer procfs there. A guest thread that changes the root while
/// Detcore reads for another thread that shares it, which thread
/// sequentialization rules out, can leave the two paths in different frames.
pub(crate) fn procfs_mounts(
    tid: i32,
    device: u64,
    reread: bool,
) -> io::Result<Option<Arc<[ProcfsMount]>>> {
    procfs_mounts_at(Path::new(&format!("/proc/{tid}")), device, reread)
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-procfs-fd): the run's procfs instance
// through the tool's own mount table.
/// The procfs mounts on `device` in the tool's own mount table
/// ([`procfs_mounts`] for the tool's task): where `device` is the run's
/// procfs instance ([`run_procfs_device`]), the tool's `/proc`, a file on it
/// is named there even when the guest task that reached it has moved to a
/// mount namespace that no longer lists the instance (a descriptor kept
/// across `setns` or a pivot, as crun's exec keeps one to `/proc`). Only
/// where the tool runs in its own process; elsewhere `/proc/self` is the
/// guest's.
pub(crate) fn tool_procfs_mounts(
    device: u64,
    reread: bool,
) -> io::Result<Option<Arc<[ProcfsMount]>>> {
    procfs_mounts_at(Path::new("/proc/self"), device, reread)
}

/// How many changes to the guests' mount tables this process has seen
/// ([`note_mount_change`]), part of the key of the procfs mount cache.
static MOUNT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-C): the procfs mount cache is keyed
// past the reuse of the numbers it holds.
/// A guest-mount model transition (a mount-family call's commit, a new mount
/// namespace, a host detach followed): later lookups of procfs mounts read
/// the tables again. A procfs instance or a mount namespace that went away
/// can leave its device, mount ID or nsfs inode to a later one, and that
/// later one is made by such a transition; the cache keyed by those numbers
/// must not answer for it with the old one's mounts. In-guest tools, whose
/// cache lives in each guest process, see only their own process's calls.
pub(crate) fn note_mount_change() {
    MOUNT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// The same mount identity lookup through an already-selected task view.
/// In-process tools use their own thread-self view rather than interpreting
/// scheduler IDs as kernel task numbers.
fn procfs_mounts_at(
    task: &Path,
    device: u64,
    reread: bool,
) -> io::Result<Option<Arc<[ProcfsMount]>>> {
    // The mount namespace, the root's mount, device, inode and path, the
    // device, and the generation of the guests' mount tables
    // ([`note_mount_change`]): the namespace's nsfs inode, the mount ID and
    // the devices are numbers Linux reuses, each only after a change every
    // one of which passes through the guest-mount model.
    type Key = (u64, Option<u64>, u64, u64, PathBuf, u64, u64);
    static PROCFS_DEVICES: OnceLock<Mutex<HashMap<Key, Arc<[ProcfsMount]>>>> = OnceLock::new();
    let namespace = crate::host_fs::stat(task.join("ns/mnt"))?;
    let root_link = task.join("root");
    let root = identify(&root_link, true)?;
    let root_path = crate::host_fs::read_link(&root_link)?;
    let key = (
        namespace.st_ino,
        root.mount_id,
        root.device,
        root.inode,
        root_path.clone(),
        device,
        MOUNT_GENERATION.load(std::sync::atomic::Ordering::SeqCst),
    );
    let known = PROCFS_DEVICES.get_or_init(Default::default);
    if !reread && let Some(mounts) = known.lock().unwrap().get(&key) {
        return Ok(Some(mounts.clone()));
    }
    let mountinfo_path = task.join("mountinfo");
    let mountinfo = read_checking_close(mountinfo_path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-UTF8 task procfs directory",
        )
    })?)?;
    let mounts = procfs_mounts_in(&mountinfo, device, &root_path);
    if mounts.is_empty() {
        known.lock().unwrap().remove(&key);
        return Ok(None);
    }
    let mounts: Arc<[ProcfsMount]> = mounts.into();
    known.lock().unwrap().insert(key, mounts.clone());
    Ok(Some(mounts))
}

/// Authenticate an open descriptor through one coherent task/root/mount view.
/// `None` proves an ordinary filesystem object; an unavailable identity is an
/// error, never permission to treat a possible procfs file as ordinary data.
pub(crate) fn descriptor_procfs_path(
    task: &Path,
    fd: i32,
    device: u64,
    inode: u64,
) -> Result<Option<PathBuf>, String> {
    let link = task.join("fd").join(fd.to_string());
    if !is_on_procfs(&link, device, inode)? {
        return Ok(None);
    }
    let mounts = procfs_mounts_at(task, device, false)
        .map_err(|error| {
            format!(
                "cannot read task mount table: {}",
                describe_io_error(&error)
            )
        })?
        .ok_or_else(|| "procfs descriptor is outside the task's procfs mounts".to_owned())?;
    let (canonical, mount_id) = inspect_link(&link, device, inode)?;
    path_within(
        &mounts,
        mount_id,
        &canonical,
        || procfs_mounts_at(task, device, true),
        |point| mount_root_in(task, point),
    )
    .map(Some)
}

/// [`mount_root`] for a mount point in the frame of `task`'s mount table
/// (below the path its root reads as, see [`procfs_mounts`]), resolved from
/// the task's own root (`<task>/root`) rather than the reader's. A guest
/// that made its own mount namespace (an `unshare(CLONE_NEWNS)` the mount
/// model admitted) has copies of the launch namespace's mounts with other
/// IDs, which only a walk in its namespace finds. A point outside that
/// frame is resolved as before.
pub(crate) fn mount_root_in(task: &Path, point: &Path) -> io::Result<Option<u64>> {
    let root_link = task.join("root");
    let root_path = crate::host_fs::read_link(&root_link)?;
    let Ok(rel) = point.strip_prefix(&root_path) else {
        return mount_root(point);
    };
    // The task's root through its procfs link, a host path
    // (`crate::host_fs`); the walk below it is in the task's own frame.
    let (start, root) = crate::host_fs::at(&root_link)?;
    // SAFETY: `root` is NUL-terminated; the call only opens a descriptor.
    let dirfd = unsafe {
        libc::openat(
            start,
            root.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY,
        )
    };
    if dirfd < 0 {
        return Err(io::Error::last_os_error());
    }
    let rel = if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    };
    let result = c_path(rel).and_then(|rel| {
        // SAFETY: `open_how` holds only integers, and zero is the value the
        // kernel requires of every field this call does not set.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: `rel` is NUL-terminated, `dirfd` is open, and `how` is an
        // `open_how` of the size passed.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dirfd,
                rel.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = RawFd::try_from(fd).map_err(|_| {
            io::Error::other(format!("openat2 returned {fd}, which is no descriptor"))
        })?;
        let found = identify_at(fd, c"", libc::AT_EMPTY_PATH | libc::AT_NO_AUTOMOUNT);
        // SAFETY: `fd` is the descriptor openat2 opened, and nothing else
        // uses it.
        unsafe { libc::close(fd) };
        let found = found?;
        match (found.mount_root, found.mount_id) {
            (Some(false), _) => Ok(None),
            (Some(true), Some(id)) => Ok(Some(id)),
            _ => Err(io::Error::other(
                "the kernel does not report the root of a mount",
            )),
        }
    });
    // SAFETY: `dirfd` is the descriptor opened above, used by nothing else.
    unsafe { libc::close(dirfd) };
    result
}

/// How many times Detcore makes a call of its own to read the guest's mount
/// table that was interrupted (`EINTR`) before it gives up. Under SaBRe the
/// call runs in the guest's process, under the guest's seccomp filters, and
/// a filter can return `EINTR` every time without running it.
const INTERRUPTED_ATTEMPTS: usize = 8;

/// The contents of the file at `path`, read through a descriptor that must
/// close. Under SaBRe, Detcore runs in the guest's process, so its
/// descriptors are in the guest's descriptor table. A `close` that a seccomp
/// filter refuses leaves the descriptor open there, where the guest sees it
/// and its later descriptors get other numbers, and `File` ignores that
/// error when it drops. So a failed close is an error, as it is for the
/// descriptors Detcore opens in the guest to name a path.
///
/// The open and each read are tried again when interrupted, but only as
/// [`retrying_interrupted`] allows, where `File::open` and `read_to_end`
/// would try again without end. The close is not: Linux releases the
/// descriptor before anything that can interrupt it.
fn read_checking_close(path: &str) -> io::Result<Vec<u8>> {
    // A task's procfs file, a host path (`crate::host_fs`).
    let (start, c_path) = crate::host_fs::at(path)?;
    let fd = retrying_interrupted("open", path, || {
        // SAFETY: `c_path` is NUL-terminated.
        let fd = unsafe { libc::openat(start, c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    })?;
    let read = read_to_end(fd, path);
    // SAFETY: `fd` is the descriptor open returned, and nothing else uses it.
    if unsafe { libc::close(fd) } != 0 {
        return Err(io::Error::other(format!(
            "cannot close descriptor {fd} of {path}: {}",
            describe_io_error(&io::Error::last_os_error())
        )));
    }
    read
}

/// Everything left to read from the descriptor `fd` of `path`, one `read` at
/// a time, each tried again when interrupted only as [`retrying_interrupted`]
/// allows.
fn read_to_end(fd: RawFd, path: &str) -> io::Result<Vec<u8>> {
    let mut contents = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = retrying_interrupted("read", path, || {
            // SAFETY: `chunk` is writable for its whole length.
            let count = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            usize::try_from(count).map_err(|_| io::Error::last_os_error())
        })?;
        if count == 0 {
            return Ok(contents);
        }
        contents.extend_from_slice(&chunk[..count]);
    }
}

/// The result of `call`, the `name` call on `path`, which is made again
/// while it fails with `EINTR`, but at most [`INTERRUPTED_ATTEMPTS`] times.
/// Running out is an error of another kind, so that no caller tries again.
fn retrying_interrupted<T>(
    name: &str,
    path: &str,
    mut call: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for _ in 0..INTERRUPTED_ATTEMPTS {
        match call() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            done => return done,
        }
    }
    Err(io::Error::other(format!(
        "the {name} of {path} was interrupted in each of {INTERRUPTED_ATTEMPTS} attempts"
    )))
}

/// The procfs mounts of `device` a `mountinfo` table lists: lines whose third
/// field is the device's `major:minor` and whose file system type, the field
/// after the `-` separator that ends the optional fields, is `proc`. Each
/// mount point, which the table gives relative to the root of the thread it
/// describes, is put below `guest_root`, the path that root reads as.
fn procfs_mounts_in(mountinfo: &[u8], device: u64, guest_root: &Path) -> Vec<ProcfsMount> {
    let wanted = format!("{}:{}", libc::major(device), libc::minor(device));
    mountinfo
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
            if fields.get(2).copied() != Some(wanted.as_bytes()) {
                return None;
            }
            let separator = 6 + fields.get(6..)?.iter().position(|field| *field == b"-")?;
            if fields.get(separator + 1).copied() != Some(b"proc".as_slice()) {
                return None;
            }
            let mount_point = unescape(fields[4]);
            Some(ProcfsMount {
                id: std::str::from_utf8(fields[0]).ok()?.parse().ok()?,
                root: unescape(fields[3]),
                mount_point: guest_root.join(mount_point.strip_prefix("/").unwrap_or(&mount_point)),
            })
        })
        .collect()
}

/// The path within its procfs mount of the object at `canonical`, reached
/// through the mount `mount_id` of the device `device`, as one `mountinfo`
/// table names them: the table's one row for that mount, whose device and
/// `proc` file system type must agree, gives the mount's root within
/// procfs and its mount point, and the object's path below the mount point
/// is carried below the root, as in [`path_within`]. `None` where the
/// table has no such row or `canonical` is not at or below the row's mount
/// point. Every name here is in the guest's view, which is the view a
/// recorded descriptor link and a recorded mount table share, so a caller
/// under record and replay, which can read neither the guest's own table
/// through a task view of its own nor a live mount root, still names the
/// object by its recording alone.
pub(crate) fn mount_internal_path(
    canonical: &Path,
    mount_id: u64,
    device: u64,
    mountinfo: &[u8],
) -> Option<PathBuf> {
    let canonical = canonical.as_os_str().as_bytes();
    if !canonical.starts_with(b"/") {
        return None;
    }
    let wanted_device = format!("{}:{}", libc::major(device), libc::minor(device));
    let line = mountinfo.split(|byte| *byte == b'\n').find(|line| {
        line.split(|byte| *byte == b' ')
            .next()
            .and_then(|id| std::str::from_utf8(id).ok())
            .and_then(|id| id.parse::<u64>().ok())
            == Some(mount_id)
    })?;
    let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
    if fields.get(2).copied() != Some(wanted_device.as_bytes()) {
        return None;
    }
    let separator = 6 + fields.get(6..)?.iter().position(|field| *field == b"-")?;
    if fields.get(separator + 1).copied() != Some(b"proc".as_slice()) {
        return None;
    }
    let root = unescape(fields.get(3).copied()?);
    let point = unescape(fields.get(4).copied()?);
    if !root.as_os_str().as_bytes().starts_with(b"/")
        || !point.as_os_str().as_bytes().starts_with(b"/")
    {
        return None;
    }
    let root = root.as_os_str().as_bytes();
    let point = point.as_os_str().as_bytes();
    let suffix = if point == b"/" {
        canonical
    } else {
        let suffix = canonical.strip_prefix(point)?;
        if !suffix.is_empty() && !suffix.starts_with(b"/") {
            return None;
        }
        suffix
    };
    let mut internal = root.to_vec();
    if internal.ends_with(b"/") && suffix.starts_with(b"/") {
        internal.pop();
    }
    internal.extend_from_slice(suffix);
    Some(PathBuf::from(OsString::from_vec(internal)))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-procfs-alias): which procfs mount, by
// its place in the guest's tree, an object was reached through.
/// A procfs object reached through a procfs mount other than the guest
/// thread's own `/proc` ([`procfs_alias`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcfsAlias {
    /// Where that mount is, relative to the guest thread's root.
    pub(crate) mount_point: PathBuf,
    /// The object's path within procfs (`/11/status`).
    pub(crate) within: PathBuf,
}

/// Whether the object behind the magic link `link` (a descriptor link of the
/// guest thread `tid`, which must lead to inode `inode` on `device`) was
/// reached through a procfs mount that is not the thread's own `/proc`: a
/// procfs mounted or bound elsewhere in its tree (`mount -t proc proc DIR`,
/// `mount --bind /proc DIR`), and if so where that mount is and the object's
/// path within procfs. The mount is the one the kernel reports for the
/// object, placed by the thread's own `mountinfo`, which gives mount points
/// relative to the thread's root, so this is decided by the object and the
/// thread's tree, not by any spelling, and holds after `chroot` and
/// `pivot_root`. `Ok(None)` when the object was reached through the thread's
/// `/proc`, or is not on procfs. An error when the link, the thread's root
/// or its table cannot be read, when the object is on a procfs mount the
/// thread's table does not list (another mount namespace's, reached through
/// a task's `root` link), or when it cannot be placed within its mount.
pub(crate) fn procfs_alias(
    tid: i32,
    link: &Path,
    device: u64,
    inode: u64,
) -> Result<Option<ProcfsAlias>, String> {
    let (canonical, mount_id) = inspect_link(link, device, inode)?;
    let root_link = format!("/proc/{tid}/root");
    let root_path = crate::host_fs::read_link(&root_link)
        .map_err(|error| format!("cannot read {root_link}: {}", describe_io_error(&error)))?;
    let table = format!("/proc/{tid}/mountinfo");
    let mountinfo = read_checking_close(&table)
        .map_err(|error| format!("cannot read {table}: {}", describe_io_error(&error)))?;
    match procfs_placement_in(&mountinfo, mount_id, device, &canonical, &root_path)? {
        ProcfsPlacement::Proc | ProcfsPlacement::NotProcfs => Ok(None),
        ProcfsPlacement::Alias(alias) => Ok(Some(alias)),
        ProcfsPlacement::Unlisted => {
            if is_on_procfs(link, device, inode)? {
                Err(format!(
                    "{} is on the procfs mount {mount_id}, which the thread's mount table does \
                     not list",
                    canonical.display()
                ))
            } else {
                Ok(None)
            }
        }
    }
}

/// Where a `mountinfo` table places an object ([`procfs_placement_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProcfsPlacement {
    /// On the thread's own `/proc`.
    Proc,
    /// On another procfs mount of the thread's tree.
    Alias(ProcfsAlias),
    /// On a mount of another file system, or of another device.
    NotProcfs,
    /// On a mount the table does not list.
    Unlisted,
}

/// [`procfs_alias`] from one `mountinfo` table: the object at `canonical`
/// (the link's reading, below `root_path`, the path the thread's root reads
/// as) was reached through the mount `mount_id` of `device`.
fn procfs_placement_in(
    mountinfo: &[u8],
    mount_id: u64,
    device: u64,
    canonical: &Path,
    root_path: &Path,
) -> Result<ProcfsPlacement, String> {
    let Some(row) = mount_row_in(mountinfo, mount_id) else {
        return Ok(ProcfsPlacement::Unlisted);
    };
    let wanted = format!("{}:{}", libc::major(device), libc::minor(device));
    if row.device != wanted.as_bytes() || row.fstype != b"proc" {
        return Ok(ProcfsPlacement::NotProcfs);
    }
    if row.mount_point == Path::new("/proc") {
        return Ok(ProcfsPlacement::Proc);
    }
    // The object's path in the thread's own frame, the frame of the table.
    let in_view = match canonical.strip_prefix(root_path) {
        Ok(rest) if root_path != Path::new("/") => Path::new("/").join(rest),
        _ => canonical.to_path_buf(),
    };
    let within = mount_internal_path(&in_view, mount_id, device, mountinfo).ok_or_else(|| {
        format!(
            "{} was reached through the procfs mount {mount_id} at {}, and is not below it",
            canonical.display(),
            row.mount_point.display()
        )
    })?;
    Ok(ProcfsPlacement::Alias(ProcfsAlias {
        mount_point: row.mount_point,
        within,
    }))
}

/// A `mountinfo` row's device (`major:minor`), file system type and mount
/// point (relative to the root of the thread the table describes).
struct MountRow<'a> {
    device: &'a [u8],
    fstype: &'a [u8],
    mount_point: PathBuf,
}

/// The row of mount `mount_id` in a `mountinfo` table, if it lists it.
fn mount_row_in(mountinfo: &[u8], mount_id: u64) -> Option<MountRow<'_>> {
    mountinfo.split(|byte| *byte == b'\n').find_map(|line| {
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
        let id: u64 = std::str::from_utf8(fields.first()?).ok()?.parse().ok()?;
        if id != mount_id {
            return None;
        }
        let separator = 6 + fields.get(6..)?.iter().position(|field| *field == b"-")?;
        Some(MountRow {
            device: fields.get(2)?,
            fstype: fields.get(separator + 1)?,
            mount_point: unescape(fields.get(4)?),
        })
    })
}

/// A `mountinfo` path with its octal escapes (`\040` for a space) decoded.
fn unescape(field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        let octal = field
            .get(index + 1..index + 4)
            .filter(|digits| field[index] == b'\\' && digits.iter().all(u8::is_ascii_digit))
            .filter(|digits| digits.iter().all(|digit| *digit < b'8'));
        match octal {
            Some(digits) => {
                path.push(digits.iter().fold(0u8, |value, digit| {
                    value.wrapping_mul(8).wrapping_add(digit - b'0')
                }));
                index += 4;
            }
            None => {
                path.push(field[index]);
                index += 1;
            }
        }
    }
    PathBuf::from(OsString::from_vec(path))
}

/// The path within procfs of the object at the canonical path `canonical`,
/// reached through the mount `mount_id`: its path below that mount's mount
/// point, joined to the mount's root. The mount point must be where the
/// reader finds the root of that mount: `mount_root` gives the mount whose
/// root a path leads to, as the thread that read `canonical` resolves it
/// (see [`mount_root`]).
///
/// That check makes the name the object's, whichever table the mount point
/// came from. Along a path that follows no link, which `mount_root` resolves
/// the mount point as, the reader reaches the root of a mount only through
/// its one mount point, and `canonical` reads, from the same root, through
/// that mount point and then the object's path within the mount. So a prefix of
/// `canonical` where the reader finds the mount is that mount point, and the
/// rest is the path within. Without it, a mount point remembered from before
/// a rename of a directory above it, or one read in another frame than the
/// link (see [`procfs_mounts`]), can be another prefix of `canonical`, and
/// give the entry another name with no loss.
///
/// When the check fails with `mounts`, `reread` gives the guest's table read
/// again, which is tried once more. An error is the reason no name was found.
pub(crate) fn path_within(
    mounts: &[ProcfsMount],
    mount_id: u64,
    canonical: &Path,
    reread: impl FnOnce() -> io::Result<Option<Arc<[ProcfsMount]>>>,
    mount_root: impl Fn(&Path) -> io::Result<Option<u64>>,
) -> Result<PathBuf, String> {
    path_within_table(
        "the guest's mount table",
        mounts,
        mount_id,
        canonical,
        reread,
        mount_root,
    )
}

/// [`path_within`] in the mount table `table` names (as "the guest's mount
/// table"), which `mounts` and `reread` read, for its reasons.
pub(crate) fn path_within_table(
    table: &str,
    mounts: &[ProcfsMount],
    mount_id: u64,
    canonical: &Path,
    reread: impl FnOnce() -> io::Result<Option<Arc<[ProcfsMount]>>>,
    mount_root: impl Fn(&Path) -> io::Result<Option<u64>>,
) -> Result<PathBuf, String> {
    if let Ok(within) = within_table(table, mounts, mount_id, canonical, &mount_root) {
        return Ok(within);
    }
    match reread() {
        Ok(Some(mounts)) => within_table(table, &mounts, mount_id, canonical, &mount_root),
        Ok(None) => Err(format!(
            "{} was reached through mount {mount_id}, and {table}, read again, lists no procfs mount of its device",
            canonical.display()
        )),
        Err(error) => Err(format!(
            "{} was reached through mount {mount_id}, and {table} cannot be read again: {}",
            canonical.display(),
            describe_io_error(&error)
        )),
    }
}

/// [`path_within_table`] with the mounts of one table.
fn within_table(
    table: &str,
    mounts: &[ProcfsMount],
    mount_id: u64,
    canonical: &Path,
    mount_root: &impl Fn(&Path) -> io::Result<Option<u64>>,
) -> Result<PathBuf, String> {
    let reached = format!(
        "{} was reached through mount {mount_id}",
        canonical.display()
    );
    let mount = mounts
        .iter()
        .find(|mount| mount.id == mount_id)
        .ok_or_else(|| format!("{reached}, which {table} does not list as a procfs mount"))?;
    let point = mount.mount_point.display();
    let rest = canonical
        .strip_prefix(&mount.mount_point)
        .map_err(|_| format!("{reached}, which {table} lists at {point}, not above it"))?;
    match mount_root(&mount.mount_point) {
        Ok(Some(found)) if found == mount_id => {}
        Ok(Some(found)) => {
            return Err(format!(
                "{reached}, and {point}, where {table} lists it, is the root of mount {found}"
            ));
        }
        Ok(None) => {
            return Err(format!(
                "{reached}, and {point}, where {table} lists it, is the root of no mount"
            ));
        }
        Err(error) => {
            return Err(format!(
                "{reached}, and cannot tell whether {point}, where {table} lists it, holds it: {}",
                describe_io_error(&error)
            ));
        }
    }
    if rest.as_os_str().is_empty() {
        Ok(mount.root.clone())
    } else {
        Ok(mount.root.join(rest))
    }
}

/// The canonical path of the procfs object behind the magic link `link` (a
/// `/proc/<tid>/fd/<n>` or `/proc/<tid>/cwd`), which must be inode `inode` on
/// `device`, and the ID of the mount it was reached through, which places the
/// path in the guest's mount table (see [`path_within`]). Following such a
/// link touches only procfs and the object, which is on procfs.
///
/// Once a task is reaped, a stat through a link to one of its entries fails,
/// and the link reads as the entry's path with ` (deleted)` appended, as for
/// a removed file. The task can be reaped between the two, so such a path is
/// refused too (see [`refuse_deleted`]).
pub(crate) fn inspect_link(link: &Path, device: u64, inode: u64) -> Result<(PathBuf, u64), String> {
    let mount_id = check_link_object(link, device, inode)?
        .ok_or_else(|| format!("the kernel does not report the mount of {}", link.display()))?;
    let canonical = crate::host_fs::read_link(link).map_err(|error| {
        format!(
            "cannot read the link {}: {}",
            link.display(),
            describe_io_error(&error)
        )
    })?;
    Ok((refuse_deleted(link, canonical)?, mount_id))
}

/// `canonical`, read from the magic link `link`, unless it ends in
/// ` (deleted)`, as the path of an entry of a reaped task does. No procfs
/// name ends that way, so such a path names nothing.
fn refuse_deleted(link: &Path, canonical: PathBuf) -> Result<PathBuf, String> {
    if canonical.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return Err(format!(
            "{} leads to {}, an entry of a task that has exited",
            link.display(),
            canonical.display()
        ));
    }
    Ok(canonical)
}

/// Whether the object behind the magic link `link`, which must be inode
/// `inode` on `device`, is on a procfs filesystem, whatever mount it was
/// reached through.
pub(crate) fn is_on_procfs(link: &Path, device: u64, inode: u64) -> Result<bool, String> {
    check_link_object(link, device, inode)?;
    let filesystem = crate::host_fs::statfs(link).map_err(|error| {
        format!(
            "cannot statfs {}: {}",
            link.display(),
            describe_io_error(&error)
        )
    })?;
    Ok(filesystem.f_type as u64 == reverie::syscalls::linux_abi::PROC_SUPER_MAGIC as u64)
}

/// Requires that the magic link `link` lead to inode `inode` on `device`, and
/// returns the ID of the mount the object was reached through, when the
/// kernel reports one.
fn check_link_object(link: &Path, device: u64, inode: u64) -> Result<Option<u64>, String> {
    let found = identify(link, true).map_err(|error| {
        format!(
            "cannot stat {}: {}",
            link.display(),
            describe_io_error(&error)
        )
    })?;
    if found.device != device || found.inode != inode {
        return Err(format!(
            "{} is not the object the guest saw",
            link.display()
        ));
    }
    Ok(found.mount_id)
}

/// The device, inode and mount of a file, by `statx`.
struct FileIdentity {
    device: u64,
    inode: u64,
    /// The ID of the mount the file was reached through, the first field of
    /// its line in `mountinfo`, when the kernel reports it (`STATX_MNT_ID`,
    /// from Linux 5.8).
    mount_id: Option<u64>,
    /// Whether the file is the root of that mount, when the kernel reports it
    /// (`STATX_ATTR_MOUNT_ROOT`, from Linux 5.8).
    mount_root: Option<bool>,
}

/// The identity of the file at the host path `path` (`crate::host_fs`, a
/// task's procfs link), following a final link when `follow` is set, as a
/// magic link is followed: to the object it leads to, through the mount it
/// was reached through.
fn identify(path: &Path, follow: bool) -> io::Result<FileIdentity> {
    // `AT_NO_AUTOMOUNT`, which `stat` implies, so that looking does not
    // trigger an automount at the path's last component.
    let mut flags = libc::AT_NO_AUTOMOUNT;
    if !follow {
        flags |= libc::AT_SYMLINK_NOFOLLOW;
    }
    let (start, path) = crate::host_fs::at(path)?;
    identify_at(start, &path, flags)
}

/// `path` as a C string.
fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other(format!("{} contains a NUL byte", path.display())))
}

/// The identity of the file at `path`, looked up from the directory `dirfd`
/// with the statx flags `flags`.
fn identify_at(dirfd: RawFd, path: &CStr, flags: i32) -> io::Result<FileIdentity> {
    let mut buf = std::mem::MaybeUninit::<reverie::syscalls::linux_abi::Statx>::zeroed();
    let mask = reverie::syscalls::linux_abi::STATX_INO | reverie::syscalls::linux_abi::STATX_MNT_ID;
    // SAFETY: `path` is NUL-terminated and `buf` is large enough for statx.
    if unsafe {
        reverie::syscalls::linux_abi::statx(dirfd, path.as_ptr(), flags, mask, buf.as_mut_ptr())
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx succeeded, so it filled `buf`.
    let found = unsafe { buf.assume_init() };
    if found.stx_mask & reverie::syscalls::linux_abi::STATX_INO == 0 {
        return Err(io::Error::other("statx reported no inode number"));
    }
    let mount_root = reverie::syscalls::linux_abi::STATX_ATTR_MOUNT_ROOT as u64;
    Ok(FileIdentity {
        device: libc::makedev(found.stx_dev_major, found.stx_dev_minor),
        inode: found.stx_ino,
        mount_id: (found.stx_mask & reverie::syscalls::linux_abi::STATX_MNT_ID != 0)
            .then_some(found.stx_mnt_id),
        mount_root: (found.stx_attributes_mask & mount_root != 0)
            .then_some(found.stx_attributes & mount_root != 0),
    })
}

/// The ID of the mount whose root the path `path` leads to, as the calling
/// thread resolves it, without following a link anywhere in the path: `None`
/// when it leads to no mount's root, and an error when the path holds a link,
/// or the kernel does not report mount roots.
///
/// The path is resolved with `openat2`'s `RESOLVE_NO_SYMLINKS`, which refuses
/// every link, a magic link included. A path that follows no link and holds
/// no `..` reaches the root of a mount only through that mount's one mount
/// point, which [`path_within`] relies on; a link can lead to the same
/// directory along another path. The descriptor is opened `O_PATH`, which,
/// like `stat`, does not trigger an automount at the path's last component
/// (the lookup of an earlier component can, as any lookup's can), and must
/// close, as for [`read_checking_close`].
pub(crate) fn mount_root(path: &Path) -> io::Result<Option<u64>> {
    let path = c_path(path)?;
    // SAFETY: `open_how` holds only integers, and zero is the value the
    // kernel requires of every field this call does not set.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: `path` is NUL-terminated, and `how` is an `open_how` of the
    // size passed. glibc has no wrapper for openat2.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = RawFd::try_from(fd)
        .map_err(|_| io::Error::other(format!("openat2 returned {fd}, which is no descriptor")))?;
    let found = identify_at(fd, c"", libc::AT_EMPTY_PATH | libc::AT_NO_AUTOMOUNT);
    // SAFETY: `fd` is the descriptor openat2 opened, and nothing else uses it.
    if unsafe { libc::close(fd) } != 0 {
        return Err(io::Error::other(format!(
            "cannot close descriptor {fd}: {}",
            describe_io_error(&io::Error::last_os_error())
        )));
    }
    let found = found?;
    match (found.mount_root, found.mount_id) {
        (Some(false), _) => Ok(None),
        (Some(true), Some(id)) => Ok(Some(id)),
        _ => Err(io::Error::other(
            "the kernel does not report the root of a mount",
        )),
    }
}

/// What a system call Detcore injected into a guest did, read from its
/// result: it ran, and returned this; it had no effect, as the result
/// reports (`NotRun`), and may be injected again; or it failed, for this
/// reason.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Injected<T> {
    Ran(T),
    NotRun(String),
    Failed(String),
}

/// What an `openat` Detcore injected into the guest to open an `O_PATH`
/// descriptor did, from its result.
///
/// Reverie reports an injection that a signal stopped before it ran as a
/// restart (`ERESTARTSYS`). An open that returns a restart or `EINTR` opened
/// no descriptor, whether it ran or not (a signal can interrupt a lookup, as
/// on FUSE), so it is tried again. Any other result is the call's own: a
/// descriptor, or the error that refused the open.
pub(crate) fn read_open(result: Result<i64, Errno>) -> Injected<RawFd> {
    match result {
        Ok(fd) => RawFd::try_from(fd).map_or_else(
            |_| Injected::Failed(format!("openat returned {fd}, which is no descriptor")),
            Injected::Ran,
        ),
        Err(
            errno @ (Errno::EINTR
            | Errno::ERESTARTSYS
            | Errno::ERESTARTNOINTR
            | Errno::ERESTARTNOHAND
            | Errno::ERESTART_RESTARTBLOCK),
        ) => Injected::NotRun(errno.to_string()),
        Err(errno) => Injected::Failed(format!("cannot open the guest's path again: {errno}")),
    }
}

/// What a `close` Detcore injected into the guest to close the `O_PATH`
/// descriptor it opened did, from its result.
///
/// Linux's close releases the descriptor before anything that can fail, and
/// an `O_PATH` descriptor has nothing to flush, so a close that runs returns
/// 0, and the descriptor is gone. A restart means that the close did not run,
/// as for [`read_open`]. Any other error, `EINTR` and `EBADF` among them, is
/// a seccomp filter the guest inherited refusing the close (or a descriptor
/// that was not open), which leaves the descriptor open.
pub(crate) fn read_close(result: Result<i64, Errno>) -> Injected<()> {
    match result {
        Ok(0) => Injected::Ran(()),
        Ok(other) => Injected::Failed(format!(
            "close of the guest's O_PATH descriptor returned {other}, which close never returns"
        )),
        Err(
            errno @ (Errno::ERESTARTSYS
            | Errno::ERESTARTNOINTR
            | Errno::ERESTARTNOHAND
            | Errno::ERESTART_RESTARTBLOCK),
        ) => Injected::NotRun(errno.to_string()),
        Err(errno) => Injected::Failed(format!(
            "close of the guest's O_PATH descriptor returned {errno:?}"
        )),
    }
}

/// A procfs directory being listed, by its path within procfs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcfsDirectory {
    path: PathBuf,
}

impl ProcfsDirectory {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The path within procfs of the entry named `name` in this directory.
    /// The `..` of procfs's root is the root itself.
    fn entry_path(&self, name: &[u8]) -> PathBuf {
        match name {
            b"." => self.path.clone(),
            b".." => self.path.parent().unwrap_or(&self.path).to_path_buf(),
            name => self.path.join(OsStr::from_bytes(name)),
        }
    }
}

/// How to key the inode numbers of the entries of one directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectoryInodes {
    /// The host device of the directory, which every entry shares.
    device: u64,
    /// The directory, when it is on procfs and its entries name their paths.
    procfs: Option<ProcfsDirectory>,
}

impl DirectoryInodes {
    pub(crate) fn new(device: u64, procfs: Option<ProcfsDirectory>) -> Self {
        Self { device, procfs }
    }

    /// The host device of the directory, which every entry shares.
    pub(crate) fn device(&self) -> u64 {
        self.device
    }

    /// The inode number of the entry named `name` if it is a procfs file
    /// Detcore renders in this session (`files`), which names it by its path
    /// alone ([`rendered_inode`]).
    ///
    /// Not a per-process file, whose number depends on the task holding its
    /// numbers (`Detcore::rendered_listed_inode`).
    pub(crate) fn rendered_entry_inode(
        &self,
        name: &[u8],
        files: crate::procfs::RenderedFiles,
    ) -> Option<u64> {
        let path = self.entry_procfs_path(name)?;
        crate::procfs::ProcfsFile::from_path(&path)
            .filter(|file| file.per_process_name().is_none())?
            .rendered_path(files)
            .map(rendered_inode)
    }

    /// The absolute path, as `/proc/...`, of the entry named `name` in this
    /// directory, when the directory is on procfs.
    pub(crate) fn entry_procfs_path(&self, name: &[u8]) -> Option<PathBuf> {
        let within = self.procfs.as_ref()?.entry_path(name);
        let relative = within.strip_prefix("/").unwrap_or(&within);
        Some(Path::new("/proc").join(relative))
    }

    /// The keys for the entry named `name`, which the host listed with inode
    /// number `host_ino`: its host key, and its name when the directory is on
    /// procfs.
    pub(crate) fn entry_inode(&self, name: &[u8], host_ino: u64) -> (RawInode, Option<ProcfsName>) {
        let procfs = self
            .procfs
            .as_ref()
            .map(|directory| ProcfsName::new(self.device, &directory.entry_path(name)));
        (RawInode::new(self.device, host_ino), procfs)
    }
}

/// Runs `work`, and then puts back the calling thread's `errno` as it was.
/// Under SaBRe, Detcore shares libc, and so `errno`, with the guest thread
/// whose call it handles, so a host call of its own that fails, such as a
/// descriptor lookup that finds nothing, would otherwise change the `errno`
/// the guest reads after its call returns.
pub(crate) async fn preserving_errno<F: std::future::Future>(work: F) -> F::Output {
    let saved = nix::errno::Errno::last_raw();
    let output = work.await;
    nix::errno::Errno::set_raw(saved);
    output
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// A recorded mount table names a bind-mounted task directory by its
    /// root within procfs: the bind's own row, matched by mount ID and
    /// device, carries a task opened at the bind or below it to its
    /// procfs-internal path, while another mount's ID, another device, a
    /// non-proc row and a merely prefixed path name nothing.
    /// A path through a procfs bind is spelled at `/proc` through the
    /// longest mount point above it that is not `/proc`: the bind's root
    /// within procfs, then the path below its mount point. No such mount, or
    /// only `/proc`, gives none.
    #[test]
    fn a_path_through_a_procfs_bind_is_spelled_at_proc() {
        let mount = |root: &str, point: &str| ProcfsMount {
            id: 1,
            root: PathBuf::from(root),
            mount_point: PathBuf::from(point),
        };
        let mounts = [
            mount("/", "/proc"),
            mount("/", "/tmp/rootfs/proc"),
            mount("/sys", "/tmp/rootfs/proc/sys"),
            mount("/sys/net", "/tmp/netdir"),
        ];
        let spelled = |path: &str| respelled_through_mounts(Path::new(path), &mounts);
        assert_eq!(
            spelled("/tmp/rootfs/proc/uptime"),
            Some(PathBuf::from("/proc/uptime"))
        );
        assert_eq!(spelled("/tmp/rootfs/proc"), Some(PathBuf::from("/proc")));
        assert_eq!(
            spelled("/tmp/rootfs/proc/sys/kernel/ostype"),
            Some(PathBuf::from("/proc/sys/kernel/ostype"))
        );
        assert_eq!(
            spelled("/tmp/rootfs/proc/sys"),
            Some(PathBuf::from("/proc/sys"))
        );
        assert_eq!(
            spelled("/tmp/netdir/core"),
            Some(PathBuf::from("/proc/sys/net/core"))
        );
        assert_eq!(spelled("/tmp/rootfs/process"), None);
        assert_eq!(spelled("/proc/uptime"), None);
        assert_eq!(spelled("/etc/passwd"), None);
    }

    #[test]
    fn a_mount_internal_path_follows_the_mounts_root() {
        let device = libc::makedev(0, 23);
        let mountinfo = b"26 25 0:23 / /proc rw - proc proc rw\n\
            42 26 0:23 /1 /ordinary/task\\040bind rw - proc proc rw\n\
            43 26 0:23 /sys /ordinary/sys-bind rw - proc proc rw\n"
            .as_slice();
        let at = |path: &str, id, dev| mount_internal_path(Path::new(path), id, dev, mountinfo);
        assert_eq!(
            at("/ordinary/task bind", 42, device),
            Some(PathBuf::from("/1"))
        );
        assert_eq!(
            at("/ordinary/task bind/fd", 42, device),
            Some(PathBuf::from("/1/fd"))
        );
        assert_eq!(
            at("/proc/self/stat", 26, device),
            Some(PathBuf::from("/self/stat"))
        );
        assert_eq!(at("/ordinary/task bind", 26, device), None);
        assert_eq!(at("/ordinary/task bind", 42, libc::makedev(0, 24)), None);
        assert_eq!(at("/ordinary/task bind", 99, device), None);
        assert_eq!(at("/ordinary/task binder", 42, device), None);
        assert_eq!(at("ordinary/task bind", 42, device), None);
        let not_proc = b"42 26 0:23 /1 /ordinary/task\\040bind rw - tmpfs tmpfs rw\n".as_slice();
        assert_eq!(
            mount_internal_path(Path::new("/ordinary/task bind"), 42, device, not_proc),
            None
        );
    }

    /// A procfs object is an alias's when the mount it was reached through,
    /// placed by the thread's own table (mount points relative to its root),
    /// is not the thread's `/proc`: a new procfs instance or a bind of
    /// `/proc` elsewhere names the object's path within procfs and the mount
    /// point; the thread's `/proc` itself, another file system's mount and a
    /// mount the table does not list are told apart. After a `chroot`, the
    /// link reads below the path the root reads as, and the table's `/proc`
    /// is the new root's.
    #[test]
    fn a_procfs_object_reached_outside_proc_names_its_mount() {
        let proc_device = libc::makedev(0, 23);
        let instance = libc::makedev(0, 61);
        let mountinfo = b"26 25 0:23 / /proc rw - proc proc rw\n\
            70 25 0:61 / /tmp/np rw - proc proc rw\n\
            71 25 0:23 / /tmp/bound\\040proc rw - proc proc rw\n\
            72 25 0:62 / /tmp/t rw - tmpfs tmpfs rw\n"
            .as_slice();
        let place = |id, device, canonical: &str| {
            procfs_placement_in(mountinfo, id, device, Path::new(canonical), Path::new("/"))
        };
        assert_eq!(
            place(26, proc_device, "/proc/11/status"),
            Ok(ProcfsPlacement::Proc)
        );
        assert_eq!(
            place(70, instance, "/tmp/np/11/status"),
            Ok(ProcfsPlacement::Alias(ProcfsAlias {
                mount_point: PathBuf::from("/tmp/np"),
                within: PathBuf::from("/11/status"),
            }))
        );
        assert_eq!(
            place(71, proc_device, "/tmp/bound proc/11/fd/1"),
            Ok(ProcfsPlacement::Alias(ProcfsAlias {
                mount_point: PathBuf::from("/tmp/bound proc"),
                within: PathBuf::from("/11/fd/1"),
            }))
        );
        assert_eq!(
            place(72, libc::makedev(0, 62), "/tmp/t/x"),
            Ok(ProcfsPlacement::NotProcfs)
        );
        assert_eq!(
            place(70, proc_device, "/tmp/np/11/status"),
            Ok(ProcfsPlacement::NotProcfs)
        );
        assert_eq!(
            place(99, instance, "/tmp/np/11/status"),
            Ok(ProcfsPlacement::Unlisted)
        );
        assert!(place(70, instance, "/elsewhere/11/status").is_err());
        // After a chroot into /rootfs, whose /proc is a bind of /proc: the
        // table is the new root's, and the link reads below /rootfs.
        let chrooted = b"80 79 0:23 / /proc rw - proc proc rw\n\
            81 79 0:61 / /np rw - proc proc rw\n"
            .as_slice();
        let root = Path::new("/rootfs");
        assert_eq!(
            procfs_placement_in(
                chrooted,
                80,
                proc_device,
                Path::new("/rootfs/proc/1/stat"),
                root
            ),
            Ok(ProcfsPlacement::Proc)
        );
        assert_eq!(
            procfs_placement_in(chrooted, 81, instance, Path::new("/rootfs/np/1/stat"), root),
            Ok(ProcfsPlacement::Alias(ProcfsAlias {
                mount_point: PathBuf::from("/np"),
                within: PathBuf::from("/1/stat"),
            }))
        );
    }

    /// A rendered fdinfo's inode number (package K slice K8-h) is a
    /// per-process file's (bit 63) whose file index is 0, which no other
    /// per-process file takes, so it is no other file's number; two fdinfo
    /// files differ by descriptor, task, thread or incarnation.
    #[test]
    fn an_fdinfo_inode_is_its_own_per_process_number() {
        use crate::procfs::BoundTask;
        use crate::procfs::PerProcessName;
        use crate::procfs::TaskIncarnation;
        let name = |process, thread, incarnation, filename| PerProcessName {
            task: BoundTask { process, thread },
            incarnation: Some(TaskIncarnation {
                process: incarnation,
                thread: thread.map(|_| 1),
            }),
            filename,
        };
        let index = |inode: u64| (inode >> (PID_BITS * 2 + INCARNATION_BITS * 2)) & 0b111;
        let fdinfo = per_process_inode(name(3, None, 1, "fdinfo/3"));
        assert_eq!(fdinfo >> 63, 1);
        assert_eq!(index(fdinfo), 0);
        let others = [
            per_process_inode(name(3, None, 1, "fdinfo/4")),
            per_process_inode(name(4, None, 1, "fdinfo/3")),
            per_process_inode(name(3, Some(3), 1, "fdinfo/3")),
            per_process_inode(name(3, None, 2, "fdinfo/3")),
        ];
        assert!(
            others
                .iter()
                .all(|other| *other != fdinfo && index(*other) == 0)
        );
        // Every other per-process file's tag is not fdinfo's 8 (bit 63 with
        // index 0): `environ`'s is 0, without bit 63.
        for filename in crate::procfs::ProcfsFile::PER_PROCESS_NAMES {
            let inode = per_process_inode(name(3, None, 1, filename));
            assert!(inode >> 63 == 0 || index(inode) != 0, "{filename}");
            assert_ne!(inode, fdinfo, "{filename}");
        }
        // The same file is the same number.
        assert_eq!(per_process_inode(name(3, None, 1, "fdinfo/3")), fdinfo);
        // A pinned fdinfo number: hashing the files Detcore answers from its
        // per-process records beside it moved no fdinfo's number.
        assert_eq!(fdinfo, pinned_fdinfo_number());
    }

    /// The fdinfo number of descriptor 3 of process 3 (incarnation 1),
    /// computed by the layout as `fdinfo_inode` had it before the files
    /// Detcore answers from its records joined its hash.
    fn pinned_fdinfo_number() -> u64 {
        let hash = [3_u64, 0, 1, 0]
            .iter()
            .fold(FNV_OFFSET_BASIS, |hash, field| {
                fnv1a(hash, &field.to_le_bytes())
            });
        1 << 63 | (fnv1a(hash, b"3") & ((1 << 60) - 1))
    }

    /// The files Detcore answers from its per-process records (`limits`, the
    /// `oom_score_adj` files) take hashed numbers under the fdinfo tag: bit
    /// 63 with file index 0, distinct from each other, from every tagged
    /// file and from the task's fdinfo files, per task and incarnation; and
    /// every tagged file keeps its number.
    #[test]
    fn the_record_files_take_hashed_numbers_and_move_no_other() {
        use crate::procfs::BoundTask;
        use crate::procfs::PerProcessName;
        use crate::procfs::TaskIncarnation;
        let name = |process, incarnation, filename| PerProcessName {
            task: BoundTask {
                process,
                thread: None,
            },
            incarnation: Some(TaskIncarnation {
                process: incarnation,
                thread: None,
            }),
            filename,
        };
        let index = |inode: u64| (inode >> (PID_BITS * 2 + INCARNATION_BITS * 2)) & 0b111;
        let mut seen = std::collections::BTreeSet::new();
        for filename in crate::procfs::ProcfsFile::RECORD_PER_PROCESS_NAMES {
            let inode = per_process_inode(name(3, 1, filename));
            assert_eq!((inode >> 63, index(inode)), (1, 0), "{filename}");
            assert!(seen.insert(inode), "{filename}");
            assert_ne!(inode, per_process_inode(name(4, 1, filename)), "{filename}");
            assert_ne!(inode, per_process_inode(name(3, 2, filename)), "{filename}");
        }
        for filename in crate::procfs::ProcfsFile::PER_PROCESS_NAMES {
            assert!(
                seen.insert(per_process_inode(name(3, 1, filename))),
                "{filename}"
            );
        }
        for fd in ["0", "1", "2", "3", "10", "255"] {
            let fdinfo = crate::procfs::fdinfo_name(fd.parse().unwrap());
            assert!(
                seen.insert(per_process_inode(name(3, 1, fdinfo))),
                "{fdinfo}"
            );
        }
        // A tagged file's number is its fields: `cgroup`, tag 9.
        assert_eq!(
            per_process_inode(name(3, 1, "cgroup")),
            9 << (PID_BITS * 2 + INCARNATION_BITS * 2)
                | 3 << (PID_BITS + INCARNATION_BITS * 2)
                | 1 << INCARNATION_BITS
        );
    }

    /// An inode number of a per-process file tells apart 255 incarnations of
    /// a number, for the process and for the thread each: the 255th task to
    /// hold one fits, the 256th does not (and is refused by name, not
    /// numbered as another task's file).
    #[test]
    fn a_task_generation_fits_its_inode_field_up_to_its_bound() {
        use crate::procfs::TaskIncarnation;
        let identity = |process, thread| TaskIncarnation { process, thread };
        assert_eq!(MAX_INCARNATION, 255);
        assert!(incarnation_fits(identity(1, None)));
        assert!(incarnation_fits(identity(255, None)));
        assert!(incarnation_fits(identity(255, Some(255))));
        assert!(!incarnation_fits(identity(256, None)));
        assert!(!incarnation_fits(identity(1, Some(256))));
        assert!(!incarnation_fits(identity(u32::MAX, Some(1))));
    }

    /// The first seven per-process files keep the numbers they had when the
    /// field above the pid was bit 63 and a 3-bit index from 1 (tags 9 to
    /// 15); the next seven take tags 1 to 7 below them, below fdinfo's 8;
    /// and every file of one task has a number of its own, at 2^60 or above.
    /// (`environ` took tag 0 as the fifteenth file until the no-NUMA policy
    /// removed `numa_maps` ahead of it.)
    #[test]
    fn per_process_files_take_tags_that_keep_the_first_seven_numbers() {
        assert_eq!(
            (0..crate::procfs::ProcfsFile::PER_PROCESS_NAMES.len())
                .map(per_process_tag)
                .collect::<Vec<_>>(),
            [9, 10, 11, 12, 13, 14, 15, 1, 2, 3, 4, 5, 6, 7]
        );
        let task = 3 << (PID_BITS + 2 * INCARNATION_BITS) | 1 << INCARNATION_BITS;
        let inode = |name: &str| {
            let mut file =
                crate::procfs::ProcfsFile::from_path(Path::new(&format!("/proc/self/{name}")))
                    .unwrap();
            file.bind_task(3, 3);
            file.set_task_incarnation(crate::procfs::TaskIncarnation {
                process: 1,
                thread: None,
            });
            rendered_inode(file.into_rendered().opened_path().unwrap())
        };
        // As before the field grew: bit 63, then index 1 for `cgroup` and 7
        // for `comm`.
        assert_eq!(inode("cgroup"), 1 << 63 | 1 << 60 | task);
        assert_eq!(inode("comm"), 1 << 63 | 7 << 60 | task);
        assert_eq!(inode("statm"), 1 << 60 | task);
        assert_eq!(inode("io"), 2 << 60 | task);
        assert_eq!(inode("arch_status"), 3 << 60 | task);
        assert_eq!(inode("smaps"), 4 << 60 | task);
        assert_eq!(inode("smaps_rollup"), 5 << 60 | task);
        // `numa_maps` held tag 6 until the no-NUMA policy removed the file;
        // the names after it take the next tags in order.
        assert_eq!(inode("status"), 6 << 60 | task);
        assert_eq!(inode("environ"), 7 << 60 | task);
        let numbers = crate::procfs::ProcfsFile::PER_PROCESS_NAMES
            .iter()
            .map(|name| inode(name))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            numbers.len(),
            crate::procfs::ProcfsFile::PER_PROCESS_NAMES.len()
        );
        assert!(
            numbers
                .iter()
                .all(|number| *number >= 1 << 60 || *number == inode("environ"))
        );
        assert!(inode("environ") >= 1 << 38);
    }

    /// A host call that fails inside `preserving_errno` leaves the caller's
    /// `errno`, which under SaBRe is the guest's, as it was.
    #[test]
    fn a_failed_host_call_leaves_the_callers_errno() {
        const SENTINEL: i32 = 4242;
        nix::errno::Errno::set_raw(SENTINEL);
        let inside = futures::executor::block_on(preserving_errno(async {
            let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
            // SAFETY: the path is NUL-terminated and stat is writable output
            // storage. The failed call's output is never read.
            assert_eq!(
                unsafe { libc::lstat(c"/proc/self/fd/-1".as_ptr(), stat.as_mut_ptr()) },
                -1
            );
            nix::errno::Errno::last_raw()
        }));
        assert_eq!(inside, libc::ENOENT, "the failed call set errno");
        assert_eq!(nix::errno::Errno::last_raw(), SENTINEL);
    }

    /// Make every call of the calling thread to one of `syscalls` fail with
    /// `errno` without running, as a seccomp filter can. The filter binds this
    /// thread and what it starts afterwards, and no other thread.
    #[cfg(target_arch = "x86_64")]
    fn deny_in_this_thread(syscalls: &[i64], errno: i32) {
        const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
        let load = |offset: u32| libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: offset,
        };
        let jump_if = |value: u32, jt: u8, jf: u8| libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt,
            jf,
            k: value,
        };
        let ret = |action: u32| libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: action,
        };
        // seccomp_data: nr at 0, arch at 4. Each match jumps over the
        // matches after it and the allow, to the denial.
        let mut program = vec![
            load(4),
            jump_if(AUDIT_ARCH_X86_64, 1, 0),
            ret(libc::SECCOMP_RET_ALLOW),
            load(0),
        ];
        for (index, syscall) in syscalls.iter().enumerate() {
            let over = u8::try_from(syscalls.len() - index).unwrap();
            program.push(jump_if(u32::try_from(*syscall).unwrap(), over, 0));
        }
        program.push(ret(libc::SECCOMP_RET_ALLOW));
        program.push(ret(libc::SECCOMP_RET_ERRNO | errno as u32));
        let fprog = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_mut_ptr(),
        };
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
            0
        );
        let installed = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &fprog as *const libc::sock_fprog,
            )
        };
        assert_eq!(installed, 0, "seccomp: {}", io::Error::last_os_error());
    }

    /// The error of a read of this thread's mount table, for the device of
    /// `/`, with `syscalls` denied as [`deny_in_this_thread`] denies them.
    #[cfg(target_arch = "x86_64")]
    fn mount_table_error_with_denied(syscalls: &'static [i64], errno: i32) -> String {
        let root = std::fs::metadata("/").unwrap().dev();
        std::thread::spawn(move || {
            deny_in_this_thread(syscalls, errno);
            let tid = unsafe { libc::gettid() };
            let error = procfs_mounts(tid, root, false).unwrap_err();
            format!("{tid} {}", describe_io_error(&error))
        })
        .join()
        .unwrap()
    }

    /// Under SaBRe, Detcore reads a guest's mount table through a descriptor
    /// in the guest's own descriptor table. It reads the table again for any
    /// device it has not found to be procfs, such as that of `/`, and when a
    /// filter refuses that descriptor's close, the read is an error, which
    /// records a determinism loss. The descriptor is still open, as the
    /// guest would see it. The error names the errno without the C library's
    /// message, which can allocate on the guest's heap (see
    /// [`describe_io_error`]).
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_mount_table_read_whose_close_is_refused_is_an_error() {
        let error = mount_table_error_with_denied(&[libc::SYS_close], libc::EPERM);
        let (_, error) = error.split_once(' ').unwrap();
        let fd: i32 = error
            .strip_prefix("cannot close descriptor ")
            .and_then(|rest| rest.split_once(' '))
            .and_then(|(fd, _)| fd.parse().ok())
            .unwrap_or_else(|| panic!("not a refused close: {error}"));
        assert!(error.ends_with(": PermissionDenied (errno 1)"), "{error}");
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0, "{error}");
        assert_eq!(unsafe { libc::close(fd) }, 0);
    }

    /// A filter that interrupts every read of the mount table ends the read
    /// with an error after a bounded number of attempts, which records a
    /// determinism loss, where `read_to_end` would try again without end.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_mount_table_read_that_is_always_interrupted_is_an_error() {
        let error = mount_table_error_with_denied(&[libc::SYS_read], libc::EINTR);
        let (tid, error) = error.split_once(' ').unwrap();
        assert_eq!(
            error,
            format!(
                "the read of /proc/{tid}/mountinfo was interrupted in each of {INTERRUPTED_ATTEMPTS} attempts"
            )
        );
    }

    /// The same for a filter that interrupts every open of the mount table,
    /// where `File::open` would try again without end.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_mount_table_open_that_is_always_interrupted_is_an_error() {
        let error = mount_table_error_with_denied(&[libc::SYS_open, libc::SYS_openat], libc::EINTR);
        let (tid, error) = error.split_once(' ').unwrap();
        assert_eq!(
            error,
            format!(
                "the open of /proc/{tid}/mountinfo was interrupted in each of {INTERRUPTED_ATTEMPTS} attempts"
            )
        );
    }

    /// An interrupted call is made again, up to [`INTERRUPTED_ATTEMPTS`]
    /// times in all; any other result ends the attempts.
    #[test]
    fn an_interrupted_call_is_made_again_a_bounded_number_of_times() {
        let interrupted = || io::Error::from_raw_os_error(libc::EINTR);
        let mut calls = 0;
        let error = retrying_interrupted("read", "/x", || -> io::Result<()> {
            calls += 1;
            Err(interrupted())
        })
        .unwrap_err();
        assert_eq!(calls, INTERRUPTED_ATTEMPTS);
        assert_ne!(error.kind(), io::ErrorKind::Interrupted);
        let mut calls = 0;
        let read = retrying_interrupted("read", "/x", || {
            calls += 1;
            if calls < 3 { Err(interrupted()) } else { Ok(7) }
        });
        assert_eq!((read.unwrap(), calls), (7, 3));
        let mut calls = 0;
        let error = retrying_interrupted("open", "/x", || -> io::Result<()> {
            calls += 1;
            Err(io::Error::from_raw_os_error(libc::EACCES))
        })
        .unwrap_err();
        assert_eq!((error.raw_os_error(), calls), (Some(libc::EACCES), 1));
    }

    /// The whole of a file longer than one read is read.
    #[test]
    fn a_file_longer_than_one_read_is_read_whole() {
        let path = std::env::current_exe().unwrap();
        let path = path.to_str().unwrap();
        let expected = std::fs::read(path).unwrap();
        assert!(expected.len() > 2 * 4096, "too short to need several reads");
        assert!(read_checking_close(path).unwrap() == expected);
    }

    const PROC_DEVICE: u64 = libc::makedev(0, 23);

    fn proc_fd_listing() -> DirectoryInodes {
        DirectoryInodes::new(
            PROC_DEVICE,
            Some(ProcfsDirectory::new(PathBuf::from("/3/fd"))),
        )
    }

    fn name(path: &str) -> Option<ProcfsName> {
        Some(ProcfsName::new(PROC_DEVICE, Path::new(path)))
    }

    #[test]
    fn a_procfs_entry_names_its_path_whatever_its_host_inode() {
        let listing = proc_fd_listing();
        let (host, before) = listing.entry_inode(b"0", 4_123_456);
        let (rebuilt_host, rebuilt) = listing.entry_inode(b"0", 4_987_654);
        assert_eq!(host, RawInode::new(PROC_DEVICE, 4_123_456));
        assert_eq!(rebuilt_host, RawInode::new(PROC_DEVICE, 4_987_654));
        assert_eq!(before, rebuilt);
        // `stat` names the same entry by the same path.
        assert_eq!(before, name("/3/fd/0"));
        assert_eq!(before.unwrap().tasks, vec![3]);
        assert_ne!(listing.entry_inode(b"1", 4_123_456).1, name("/3/fd/0"));
    }

    #[test]
    fn other_directories_keep_host_keys() {
        let device = libc::makedev(8, 1);
        let listing = DirectoryInodes::new(device, None);
        assert_eq!(
            listing.entry_inode(b"a", 77),
            (RawInode::new(device, 77), None)
        );
        assert_ne!(listing.entry_inode(b"a", 77), listing.entry_inode(b"a", 78));
    }

    #[test]
    fn dot_entries_name_the_directory_and_its_parent() {
        let listing = proc_fd_listing();
        assert_eq!(listing.entry_inode(b".", 9).1, name("/3/fd"));
        assert_eq!(listing.entry_inode(b"..", 9).1, name("/3"));
        let root =
            DirectoryInodes::new(PROC_DEVICE, Some(ProcfsDirectory::new(PathBuf::from("/"))));
        assert_eq!(root.entry_inode(b".", PROC_ROOT_INO).1, name("/"));
        assert_eq!(root.entry_inode(b"..", PROC_ROOT_INO).1, name("/"));
        assert_eq!(root.entry_inode(b"self", 4_026_531_841).1, name("/self"));
        assert_eq!(
            root.entry_inode(b"self", 4_026_531_841).1.unwrap().tasks,
            Vec::<i32>::new()
        );
    }

    #[test]
    fn path_keys_cannot_equal_procfs_inodes() {
        let paths = ["/", "/1", "/3/fd/0", "/sys/kernel/pid_max"];
        let mut keys: Vec<RawInode> = paths
            .iter()
            .map(|path| path_inode(PROC_DEVICE, Path::new(path)))
            .collect();
        keys.push(with_incarnation(keys[1], 1, 2));
        keys.push(with_incarnation(keys[1], 1, 3));
        for key in &keys {
            assert_eq!(key.dev, PROC_DEVICE);
            assert!(key.ino > u64::from(u32::MAX), "{key:?}");
        }
        for (index, key) in keys.iter().enumerate() {
            assert!(!keys[index + 1..].contains(key), "{key:?}");
        }
        let other_mount = libc::makedev(0, 24);
        assert_ne!(
            path_inode(PROC_DEVICE, Path::new("/1")),
            path_inode(other_mount, Path::new("/1"))
        );
    }

    #[test]
    fn a_path_names_its_process_and_thread() {
        let tasks = |path: &str| tasks_named(Path::new(path));
        assert_eq!(tasks("/3"), vec![3]);
        assert_eq!(tasks("/3/fd/0"), vec![3]);
        assert_eq!(tasks("/3/task/7/fd/0"), vec![3, 7]);
        assert_eq!(tasks("/3/task"), vec![3]);
        assert_eq!(tasks("/3/task/self"), vec![3]);
        for path in [
            "/",
            "/self",
            "/sys/kernel/pid_max",
            "/0",
            "/-3",
            "/+3",
            "/3 (deleted)",
        ] {
            assert_eq!(tasks(path), Vec::<i32>::new(), "{path}");
        }
    }

    #[test]
    fn only_a_backend_that_names_no_entries_but_shares_procfs_keeps_its_signature() {
        // DBT: guest thread IDs are its scheduler's virtual IDs.
        assert!(unprovable_procfs_signature(
            &BackendCapabilities::DBT,
            Some(4242),
            PROC_DEVICE,
            1024
        ));
        assert!(!unprovable_procfs_signature(
            &BackendCapabilities::DBT,
            Some(4242),
            PROC_DEVICE,
            4096
        ));
        assert!(!unprovable_procfs_signature(
            &BackendCapabilities::DBT,
            Some(4242),
            libc::makedev(8, 1),
            1024
        ));
        // ptrace names entries; KVM's procfs is its own.
        assert!(!unprovable_procfs_signature(
            &BackendCapabilities::PTRACE,
            None,
            PROC_DEVICE,
            1024
        ));
        assert!(!unprovable_procfs_signature(
            &BackendCapabilities::KVM,
            None,
            PROC_DEVICE,
            1024
        ));
    }

    #[test]
    fn only_anonymous_devices_with_1024_byte_blocks_may_be_procfs() {
        assert!(may_be_procfs(PROC_DEVICE, 1024));
        assert!(!may_be_procfs(libc::makedev(8, 1), 1024));
        assert!(!may_be_procfs(PROC_DEVICE, 4096));
    }

    const MOUNTINFO: &[u8] = b"\
22 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
23 1 0:22 / /dev/pts rw,nosuid,noexec,relatime shared:2 - devpts devpts rw,mode=620
24 1 0:23 / /mnt/a\\040b rw,relatime - fuse.squashfuse_ll squashfuse_ll rw,user_id=0
25 22 0:24 / /proc/sys/fs/binfmt_misc rw,relatime shared:7 - autofs systemd-1 rw
26 1 0:25 / /srv/proc rw - proc proc rw
27 1 0:21 /sys /srv/my\\040sys rw master:3 - proc proc rw
";

    /// Detcore names procfs entries only where the guest's thread IDs are the
    /// host tasks' IDs. Under KVM and DBT they are not, so procfs entries keep
    /// their host keys there, rather than being named from whatever host task
    /// has the guest thread's ID.
    #[test]
    fn procfs_entries_are_named_only_where_thread_ids_are_host_ids() {
        assert!(guest_tids_name_host_tasks(
            &BackendCapabilities::PTRACE,
            None
        ));
        assert!(guest_tids_name_host_tasks(
            &BackendCapabilities::SABRE,
            None
        ));
        assert!(guest_tids_name_host_tasks(
            &BackendCapabilities::LITEINST_IN_GUEST,
            None
        ));
        assert!(!guest_tids_name_host_tasks(&BackendCapabilities::KVM, None));
        // DBT supplies each thread's host ID beside its virtual one
        // (detcore-dbt's `init_dbt_thread_state`), as would any backend whose
        // thread IDs are virtual.
        assert!(!guest_tids_name_host_tasks(
            &BackendCapabilities::DBT,
            Some(4_321)
        ));
        assert!(!guest_tids_name_host_tasks(
            &BackendCapabilities::PTRACE,
            Some(4_321)
        ));
        // Descriptor lookups work wherever guest threads are host tasks
        // (a DBT run without its configuration keeps PTRACE's facts), and
        // never under KVM.
        for backend in [
            BackendCapabilities::PTRACE,
            BackendCapabilities::LITEINST_IN_GUEST,
            BackendCapabilities::SABRE,
            BackendCapabilities::DBT,
        ] {
            assert!(tool_can_name_guest_descriptors(&backend));
        }
        assert!(!tool_can_name_guest_descriptors(&BackendCapabilities::KVM));
    }

    /// The working directory is read from host procfs wherever descriptors
    /// are, and from the guest (an injected `getcwd`) under KVM, whose guest
    /// process IDs name the supervisor's own threads
    /// (<https://github.com/rrnewton/hermit/issues/4541>): one fact keys both,
    /// never the backend's name.
    #[test]
    fn the_working_directory_is_read_from_procfs_where_descriptors_are() {
        for backend in [
            BackendCapabilities::PTRACE,
            BackendCapabilities::LITEINST_IN_GUEST,
            BackendCapabilities::SABRE,
            BackendCapabilities::DBT,
            BackendCapabilities::KVM,
        ] {
            assert_eq!(
                tool_can_read_guest_cwd(&backend),
                tool_can_name_guest_descriptors(&backend)
            );
            assert_eq!(
                tool_can_read_guest_cwd(&backend),
                !backend.provides_process_signal_control
            );
        }
        assert!(tool_can_read_guest_cwd(&BackendCapabilities::PTRACE));
        assert!(tool_can_read_guest_cwd(&BackendCapabilities::DBT));
        assert!(!tool_can_read_guest_cwd(&BackendCapabilities::KVM));
    }

    /// Once its task has exited, an entry is not named: following the link
    /// fails, and the link's path, read in the moment before, names nothing.
    /// While the task runs, the same link names the entry.
    #[test]
    fn an_entry_of_a_task_that_has_exited_is_not_named() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            sender.send(unsafe { libc::gettid() }).unwrap();
            finished.recv().unwrap();
        });
        let tid = receiver.recv().unwrap();
        let fds = File::open(format!("/proc/self/task/{tid}/fd")).unwrap();
        let metadata = fds.metadata().unwrap();
        let link = PathBuf::from(format!("/proc/self/fd/{}", fds.as_raw_fd()));
        let inspect = || inspect_link(&link, metadata.dev(), metadata.ino()).map(|(path, _)| path);
        let expected = format!("/proc/{}/task/{tid}/fd", std::process::id());
        assert_eq!(inspect(), Ok(PathBuf::from(expected)));
        finish.send(()).unwrap();
        thread.join().unwrap();
        // The join returns when the thread clears its ID, before Linux reaps
        // it.
        let start = std::time::Instant::now();
        let refused = loop {
            match inspect() {
                Err(reason) => break reason,
                Ok(path) => assert!(
                    start.elapsed() < std::time::Duration::from_secs(10),
                    "{} still names {} after its task exited",
                    link.display(),
                    path.display()
                ),
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert!(
            refused.starts_with("cannot stat ")
                || refused.ends_with("an entry of a task that has exited"),
            "{refused}"
        );
    }

    /// Linux spells the path of an entry of a reaped task with ` (deleted)`
    /// appended, which is no procfs name.
    #[test]
    fn a_path_linux_marks_deleted_names_nothing() {
        let link = Path::new("/proc/self/fd/3");
        let live = PathBuf::from("/proc/12/task/13/fd");
        assert_eq!(refuse_deleted(link, live.clone()), Ok(live));
        let deleted = PathBuf::from("/proc/12/task/13/fd (deleted)");
        assert_eq!(
            refuse_deleted(link, deleted),
            Err(
                "/proc/self/fd/3 leads to /proc/12/task/13/fd (deleted), an entry of a task \
                 that has exited"
                    .to_string()
            )
        );
    }

    /// The filesystem type is read from the object itself, so a procfs file
    /// is told from others wherever it is mounted, and only for the object the
    /// guest saw.
    #[test]
    fn a_procfs_object_is_told_by_its_filesystem_type() {
        let stat = File::open("/proc/self/stat").unwrap();
        let null = File::open("/dev/null").unwrap();
        let link = |file: &File| PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let (stat_metadata, null_metadata) = (stat.metadata().unwrap(), null.metadata().unwrap());
        assert_eq!(
            is_on_procfs(&link(&stat), stat_metadata.dev(), stat_metadata.ino()),
            Ok(true)
        );
        assert_eq!(
            is_on_procfs(&link(&null), null_metadata.dev(), null_metadata.ino()),
            Ok(false)
        );
        let other = is_on_procfs(&link(&null), stat_metadata.dev(), stat_metadata.ino());
        assert!(
            other
                .as_ref()
                .is_err_and(|reason| reason.ends_with("is not the object the guest saw")),
            "{other:?}"
        );
    }

    #[test]
    fn mountinfo_names_procfs_mounts_by_type() {
        let mounts = |minor| procfs_mounts_in(MOUNTINFO, libc::makedev(0, minor), Path::new("/"));
        let mount = |id: u64, root: &str, mount_point: &str| ProcfsMount {
            id,
            root: PathBuf::from(root),
            mount_point: PathBuf::from(mount_point),
        };
        assert_eq!(
            mounts(21),
            vec![mount(22, "/", "/proc"), mount(27, "/sys", "/srv/my sys")]
        );
        assert_eq!(
            mounts(25),
            vec![mount(26, "/", "/srv/proc")],
            "a mount with no optional fields"
        );
        for minor in [22, 23, 24, 26] {
            assert!(mounts(minor).is_empty(), "0:{minor}");
        }
        assert!(procfs_mounts_in(MOUNTINFO, libc::makedev(8, 21), Path::new("/")).is_empty());
    }

    /// The table gives mount points relative to the guest's root, so they
    /// are put below the path that root reads as.
    #[test]
    fn mount_points_are_read_in_the_frame_of_the_guests_root() {
        let mounts = procfs_mounts_in(MOUNTINFO, libc::makedev(0, 21), Path::new("/box"));
        let points: Vec<&Path> = mounts
            .iter()
            .map(|mount| mount.mount_point.as_path())
            .collect();
        assert_eq!(
            points,
            [Path::new("/box/proc"), Path::new("/box/srv/my sys")]
        );
    }

    /// A `mount_root` for a tree whose only mount root is that of mount `id`
    /// at `point`.
    fn only_root(point: &'static str, id: u64) -> impl Fn(&Path) -> io::Result<Option<u64>> + Copy {
        move |path| Ok((path == Path::new(point)).then_some(id))
    }

    /// [`path_within`] in a tree that does not change, whose mount table is
    /// `mounts`, read again too, and where each mount is found at the mount
    /// point the table lists.
    fn named_in(mounts: &Arc<[ProcfsMount]>, mount_id: u64, canonical: &str) -> Option<PathBuf> {
        path_within(
            mounts,
            mount_id,
            Path::new(canonical),
            || Ok(Some(mounts.clone())),
            |path| {
                let mount = mounts.iter().find(|mount| mount.mount_point == path);
                Ok(mount.map(|mount| mount.id))
            },
        )
        .ok()
    }

    #[test]
    fn a_path_within_procfs_does_not_depend_on_the_mount() {
        let mounts: Arc<[ProcfsMount]> =
            procfs_mounts_in(MOUNTINFO, libc::makedev(0, 21), Path::new("/")).into();
        let within = |id: u64, path: &str| named_in(&mounts, id, path);
        let named = |path: &str| Some(PathBuf::from(path));
        assert_eq!(within(22, "/proc"), named("/"));
        assert_eq!(within(22, "/proc/3/fd/0"), named("/3/fd/0"));
        assert_eq!(within(27, "/srv/my sys/kernel"), named("/sys/kernel"));
        assert_eq!(within(22, "/proc/sys/kernel"), named("/sys/kernel"));
        // A path that the mount it was reached through does not hold, or a
        // mount the table does not list for the device, names nothing.
        assert_eq!(within(22, "/procfs/3"), None);
        assert_eq!(within(22, "/elsewhere/3"), None);
        assert_eq!(within(27, "/proc/3"), None);
        assert_eq!(within(26, "/srv/proc/3"), None);
    }

    /// A table read before the guest changed its root lists mount points in
    /// the old frame. The path a link reads as in the new frame can lie under
    /// another mount there, here one that shows all of procfs where the guest
    /// reached a bind mount of `/proc/sys`. Matching the mount the guest
    /// reached the file through names nothing with that table, rather than
    /// another entry, and the table read again in the new frame names the
    /// entry.
    #[test]
    fn a_stale_table_names_nothing_rather_than_another_entry() {
        let device = libc::makedev(0, 21);
        let before: Arc<[ProcfsMount]> = procfs_mounts_in(
            b"\
22 1 0:21 / /proc rw - proc proc rw
30 1 0:21 /sys /box/proc rw - proc proc rw
",
            device,
            Path::new("/"),
        )
        .into();
        let sysctl = Some(PathBuf::from("/sys/kernel"));
        assert_eq!(named_in(&before, 30, "/box/proc/kernel"), sysctl);
        // After chroot("/box"), a guest that reads its own links, as under
        // SaBRe, reads this one as /proc/kernel, and finds mount 30 at /proc.
        let after = b"\
30 1 0:21 /sys /proc rw - proc proc rw
";
        let own: Arc<[ProcfsMount]> = procfs_mounts_in(after, device, Path::new("/")).into();
        let in_box = only_root("/proc", 30);
        let kernel = Path::new("/proc/kernel");
        assert_eq!(
            path_within(&before, 30, kernel, || Ok(Some(before.clone())), in_box),
            Err("/proc/kernel was reached through mount 30, which the guest's mount table lists at /box/proc, not above it".into())
        );
        assert_eq!(
            path_within(&before, 30, kernel, || Ok(Some(own.clone())), in_box).ok(),
            sysctl
        );
        // The tracer, whose root is still /, reads the guest's root as /box.
        let traced: Arc<[ProcfsMount]> = procfs_mounts_in(after, device, Path::new("/box")).into();
        assert_eq!(named_in(&traced, 30, "/box/proc/kernel"), sysctl);
    }

    /// A rename of a directory above procfs's mount point moves the mount,
    /// and changes nothing a table is remembered by. Here the guest renames
    /// `/a` to `/b`, makes a new `/a/proc`, and renames `/b` to
    /// `/a/proc/moved`, so that the mount point the table remembered from
    /// before lists is still a prefix of the path the entry reads as. The
    /// reader does not find the mount there, so the table is read again,
    /// which names the entry as before the renames, rather than
    /// `/moved/proc/1/stat`.
    #[test]
    fn a_mount_moved_by_a_rename_is_found_where_it_moved() {
        let device = libc::makedev(0, 21);
        let table = |mount_point: &str| -> Arc<[ProcfsMount]> {
            let line = format!("30 1 0:21 / {mount_point} rw - proc proc rw\n");
            procfs_mounts_in(line.as_bytes(), device, Path::new("/")).into()
        };
        let remembered = table("/a/proc");
        let moved = table("/a/proc/moved/proc");
        let found = only_root("/a/proc/moved/proc", 30);
        let stat = Path::new("/a/proc/moved/proc/1/stat");
        let named = Ok(PathBuf::from("/1/stat"));
        assert_eq!(
            path_within(&remembered, 30, stat, || Ok(Some(moved.clone())), found),
            named
        );
        assert_eq!(
            path_within(&moved, 30, stat, || panic!("read again"), found),
            named
        );
        // A table that still lists the mount where the reader finds no mount,
        // or another one, names nothing.
        let reached = "/a/proc/moved/proc/1/stat was reached through mount 30, and /a/proc";
        assert_eq!(
            path_within(
                &remembered,
                30,
                stat,
                || Ok(Some(remembered.clone())),
                found
            ),
            Err(format!(
                "{reached}, where the guest's mount table lists it, is the root of no mount"
            ))
        );
        let covered = only_root("/a/proc", 31);
        assert_eq!(
            path_within(
                &remembered,
                30,
                stat,
                || Ok(Some(remembered.clone())),
                covered
            ),
            Err(format!(
                "{reached}, where the guest's mount table lists it, is the root of mount 31"
            ))
        );
        let unknown = |_: &Path| Err(io::Error::other("no statx"));
        assert_eq!(
            path_within(
                &remembered,
                30,
                stat,
                || Ok(Some(remembered.clone())),
                unknown
            ),
            Err(
                "/a/proc/moved/proc/1/stat was reached through mount 30, and cannot tell whether /a/proc, where the guest's mount table lists it, holds it: no statx"
                    .to_string()
            )
        );
        // Nor does a table that cannot be read again, or lists no procfs
        // mount of the device.
        assert_eq!(
            path_within(&remembered, 30, stat, || Ok(None), found),
            Err("/a/proc/moved/proc/1/stat was reached through mount 30, and the guest's mount table, read again, lists no procfs mount of its device".into())
        );
        assert_eq!(
            path_within(&remembered, 30, stat, || Err(io::Error::other("gone")), found),
            Err("/a/proc/moved/proc/1/stat was reached through mount 30, and the guest's mount table cannot be read again: gone".into())
        );
        // The tool's table, for the run's own instance, names the entry the
        // same way, and its reasons name the table they read.
        assert_eq!(
            path_within_table(
                "the tool's mount table",
                &remembered,
                30,
                stat,
                || Ok(Some(moved.clone())),
                found
            ),
            named
        );
        assert_eq!(
            path_within_table(
                "the tool's mount table",
                &remembered,
                30,
                stat,
                || Ok(None),
                found
            ),
            Err("/a/proc/moved/proc/1/stat was reached through mount 30, and the tool's mount table, read again, lists no procfs mount of its device".into())
        );
        assert_eq!(
            path_within_table(
                "the tool's mount table",
                &remembered,
                30,
                stat,
                || Ok(Some(remembered.clone())),
                found
            ),
            Err(format!(
                "{reached}, where the tool's mount table lists it, is the root of no mount"
            ))
        );
    }

    /// The table gives mount points relative to the guest's root, which reads
    /// from the root of the mount namespace when the reader cannot reach it,
    /// while a link to a file the reader can reach reads from the reader's
    /// root. Here the tracer's root is `/sys`, the guest's is `/`, and
    /// procfs is mounted at `/sys/sys`. The tracer reads procfs's
    /// `/sys/kernel/hostname` as `/sys/sys/kernel/hostname`, and the mount
    /// point as `/sys`, while the table lists it at `/sys/sys`, a directory
    /// of procfs there. The entry goes unnamed, rather than named
    /// `/kernel/hostname`.
    #[test]
    fn a_mount_point_read_in_another_frame_names_nothing() {
        let table: Arc<[ProcfsMount]> = procfs_mounts_in(
            b"22 1 0:21 / /sys/sys rw - proc proc rw\n",
            libc::makedev(0, 21),
            Path::new("/"),
        )
        .into();
        let tracer = only_root("/sys", 22);
        assert_eq!(
            path_within(
                &table,
                22,
                Path::new("/sys/sys/kernel/hostname"),
                || Ok(Some(table.clone())),
                tracer
            ),
            Err("/sys/sys/kernel/hostname was reached through mount 22, and /sys/sys, where the guest's mount table lists it, is the root of no mount".into())
        );
    }

    /// A descriptor is the open's, whatever its number, `openat`'s own
    /// system call number included; a restart, or `EINTR`, is an open that
    /// opened nothing; and any other error refused the open.
    #[test]
    fn an_open_ran_unless_it_reports_a_restart() {
        let own = libc::SYS_openat;
        for fd in [0, 3, own - 1, own, own + 1] {
            assert_eq!(read_open(Ok(fd)), Injected::Ran(fd as RawFd));
        }
        assert_eq!(
            read_open(Ok(1 << 40)),
            Injected::Failed(format!(
                "openat returned {}, which is no descriptor",
                1i64 << 40
            ))
        );
        for errno in [
            Errno::EINTR,
            Errno::ERESTARTSYS,
            Errno::ERESTARTNOINTR,
            Errno::ERESTARTNOHAND,
            Errno::ERESTART_RESTARTBLOCK,
        ] {
            assert_eq!(read_open(Err(errno)), Injected::NotRun(errno.to_string()));
        }
        assert_eq!(
            read_open(Err(Errno::EPERM)),
            Injected::Failed(format!(
                "cannot open the guest's path again: {}",
                Errno::EPERM
            ))
        );
    }

    /// A close that runs returns 0, and a restart reports one that did not
    /// run. Any other number, `close`'s own system call number included, is
    /// one close never returns.
    #[test]
    fn only_a_close_returning_0_ran() {
        assert_eq!(read_close(Ok(0)), Injected::Ran(()));
        assert_eq!(
            read_close(Ok(libc::SYS_close)),
            Injected::Failed(format!(
                "close of the guest's O_PATH descriptor returned {}, which close never returns",
                libc::SYS_close
            ))
        );
        assert_eq!(
            read_close(Ok(5)),
            Injected::Failed(
                "close of the guest's O_PATH descriptor returned 5, which close never returns"
                    .into()
            )
        );
        assert_eq!(
            read_close(Err(Errno::ERESTARTSYS)),
            Injected::NotRun(Errno::ERESTARTSYS.to_string())
        );
        for (errno, name) in [(Errno::EPERM, "EPERM"), (Errno::EINTR, "EINTR")] {
            assert_eq!(
                read_close(Err(errno)),
                Injected::Failed(format!(
                    "close of the guest's O_PATH descriptor returned {name}"
                ))
            );
        }
    }

    #[test]
    fn this_process_reads_its_own_procfs_entries() {
        let pid = std::process::id() as i32;
        let proc = std::fs::metadata("/proc").unwrap();
        let mounts = procfs_mounts(pid, proc.dev(), false).unwrap().unwrap();
        assert!(
            procfs_mounts(pid, proc.dev(), false).unwrap().is_some(),
            "once remembered"
        );
        assert!(
            procfs_mounts(pid, proc.dev(), true).unwrap().is_some(),
            "read again"
        );
        assert!(
            procfs_mounts(pid, std::fs::metadata("/").unwrap().dev(), false)
                .unwrap()
                .is_none()
        );
        assert!(
            procfs_mounts(-1, proc.dev(), false).is_err(),
            "no such thread"
        );

        let stat = std::fs::metadata(format!("/proc/{pid}/stat")).unwrap();
        let file = File::open("/proc/self/stat").unwrap();
        let link = PathBuf::from(format!("/proc/{pid}/fd/{}", file.as_raw_fd()));
        let (canonical, mount_id) = inspect_link(&link, stat.dev(), stat.ino()).unwrap();
        assert_eq!(
            path_within(
                &mounts,
                mount_id,
                &canonical,
                || panic!("read again"),
                mount_root
            ),
            Ok(PathBuf::from(format!("/{pid}/stat")))
        );
        let mount = mounts.iter().find(|mount| mount.id == mount_id).unwrap();
        assert_eq!(mount_root(&mount.mount_point).unwrap(), Some(mount_id));
        let directory = mount.mount_point.join(pid.to_string());
        assert_eq!(mount_root(&directory).unwrap(), None);
        // A path that holds a link: a final one, and a magic link to this
        // process's root, which leads to the same mount's root along another
        // path. A lookup that follows it finds that root there.
        let refused = |path: &Path| mount_root(path).map_err(|error| error.raw_os_error());
        assert_eq!(
            refused(&mount.mount_point.join("self")),
            Err(Some(libc::ELOOP))
        );
        let through_root = mount
            .mount_point
            .join(format!("{pid}/root"))
            .join(mount.mount_point.strip_prefix("/").unwrap());
        let followed = identify(&through_root, false).unwrap();
        assert_eq!(
            (followed.mount_root, followed.mount_id),
            (Some(true), Some(mount_id))
        );
        assert_eq!(refused(&through_root), Err(Some(libc::ELOOP)));
        assert!(inspect_link(&link, stat.dev(), stat.ino() + 1).is_err());
        assert!(inspect_link(&link, stat.dev() + 1, stat.ino()).is_err());
        let cwd = PathBuf::from(format!("/proc/{pid}/cwd"));
        let here = std::fs::metadata(".").unwrap();
        assert_eq!(
            inspect_link(&cwd, here.dev(), here.ino()).unwrap().0,
            std::env::current_dir().unwrap()
        );
    }
}
