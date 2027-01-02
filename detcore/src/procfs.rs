/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Deterministic snapshots for volatile procfs and sysfs files.

use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use chrono::DateTime;
use chrono::Utc;
use detcore_model::config::MountInfoRootRewrite;
use detcore_model::procfs::Bitmap;
use detcore_model::procfs::Fdinfo;
use detcore_model::procfs::FdinfoKind;
use detcore_model::procfs::MOUNT_PEER_PREFIXES;
use detcore_model::procfs::MountInfoRow;
use detcore_model::procfs::ProcessIo;
use detcore_model::procfs::SchedEntry;
use detcore_model::procfs::SchedValue;
use detcore_model::procfs::Stat;
use detcore_model::procfs::Statm;
use detcore_model::procfs::StatusLabel;
use detcore_model::procfs::StatusLine;
use detcore_model::procfs::StatusValue;
pub(crate) use detcore_model::procfs::exclude_ephemeral_host_seed_mounts;
use detcore_model::procfs::mount_ids_are_ordered_subset;
use detcore_model::procfs::parse_bitmap_token;
use detcore_model::procfs::parse_fdinfo;
pub(crate) use detcore_model::procfs::parse_mountinfo;
use detcore_model::procfs::parse_process_io;
use detcore_model::procfs::parse_range_list_token;
use detcore_model::procfs::parse_sched;
use detcore_model::procfs::parse_stat;
use detcore_model::procfs::parse_statm;
use detcore_model::procfs::parse_status_preserving_unknown;
use detcore_model::procfs::render_fdinfo;
use detcore_model::procfs::render_process_io;
use detcore_model::procfs::render_sched;
use detcore_model::procfs::render_stat as render_stat_snapshot;
use detcore_model::procfs::render_statm;
use detcore_model::procfs::render_status as render_status_snapshot;
pub(crate) use fixed::FixedProcfsFile;
use serde::Deserialize;
use serde::Serialize;

use crate::cpu_set::CpuSet;
use crate::machine::MachineDescription;
use crate::syscalls::VIRTUAL_CPUSET_BYTES;
use crate::types::DetTid;
use crate::types::LogicalTime;

pub(crate) mod fd_directory;
pub(crate) mod fdinfo;
mod fixed;
pub(crate) mod ids;
pub(crate) mod levels;
pub(crate) mod listing;
pub(crate) mod locks;
pub(crate) mod memory_map;
pub(crate) mod private_maps;
pub(crate) mod seq_file;
pub(crate) mod task_stat;
pub(crate) mod task_status;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum ProcfsKind {
    Stat,
    Status,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-964): Review thread-self procfs identity normalization.
    ThreadStat,
    ThreadStatus,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-843): Review process and system accounting snapshots.
    ProcessStat,
    /// `/proc/<pid>/statm`, by every spelling of a task's directory: seven
    /// zeros, the kernel's file with every page count zeroed. Rendered with no
    /// kernel object; a file the kernel opened (under record and replay, after
    /// `chroot`, through `..`) keeps the kernel's bytes, sanitized to the same
    /// zeros.
    Statm,
    ProcessStatus,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-2150): Review Linux-compatible timer-slack
    // path recognition, open-time target binding, and snapshot behavior.
    /// Linux exposes timer slack only at top-level `/proc/<tid>/timerslack_ns`
    /// (and `/proc/self/timerslack_ns` for the process leader).  The nested
    /// `task/<tid>` and `thread-self` spellings do not exist. `None` is the
    /// unresolved `self` alias, bound to the opener's process at open time.
    TimerSlack(Option<i32>),
    SystemStat,
    Cpuinfo,
    /// `/proc/diskstats`: the block devices the host's kernel lists, which
    /// `/sys/block` also shows the guest, each with the fixed counters of
    /// [`sanitize_diskstats`]. Rendered with no kernel object behind the
    /// guest's descriptor, from the host's file as the run first read it
    /// (`tool_global::host_diskstats`, the coordinator's read); a file the
    /// kernel opened keeps the kernel's bytes, sanitized the same way.
    Diskstats,
    /// `/proc/<pid>/io`, by every spelling of a task's directory: the seven
    /// I/O accounting counters, each 0. Rendered with no kernel object; a
    /// file the kernel opened keeps the kernel's bytes, sanitized to the same
    /// zeros.
    ProcessIo,
    Uptime,
    BlockStat,
    /// A node's `meminfo`. Classified for record mode, which leaves sysfs
    /// lookups alone; in run mode the node directory is absent
    /// (https://github.com/rrnewton/hermit/issues/5269), so no lookup
    /// reaches it.
    NodeMeminfo,
    /// A node's `numastat`, classified as [`Self::NodeMeminfo`] is.
    NodeNumastat,
    HwmonInput,
    ScalingCurFreq,
    Sockstat,
    PtyNr,
    SelfSched,
    Fdinfo,
    /// `/proc/<pid>/numa_maps`, from when Detcore presented one virtual
    /// NUMA node. No path is classified as it now: the kernel Detcore
    /// presents is built without NUMA and registers no such file
    /// (https://github.com/rrnewton/hermit/issues/5269). Retained so every
    /// other kind keeps its serialized number.
    NumaMaps,
    SmapsRollup,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-944): Review AVX-512 elapsed-time normalization.
    /// `/proc/<pid>/arch_status`, by every spelling of a task's directory:
    /// Linux's `AVX512_elapsed_ms` line, with the sanitized value 0, exactly
    /// when the CPU the guest's CPUID instruction reports has AVX-512F, else
    /// nothing. Rendered where Detcore answers that instruction from its own
    /// table ([`RenderedFiles::cpuinfo`]), from that table; elsewhere the
    /// kernel opens it and its bytes are sanitized, as before.
    ArchStatus,
    /// `/proc/<pid>/cgroup`: every line's path becomes `/`, as for a process
    /// in the root cgroup (https://github.com/rrnewton/hermit/issues/4378).
    ProcessCgroup,
    /// `/proc/<pid>/auxv`: the auxiliary vector on the process's initial stack
    /// when its image was exec'd, as Detcore read it there
    /// (`Detcore::record_process_auxv`): Linux's `saved_auxv`, binary pairs
    /// through `AT_NULL`. Only rendered; a file the kernel opens keeps the
    /// kernel's bytes, unclassified (`ProcfsFile::kernel_served`).
    ProcessAuxv,
    /// `/proc/<pid>/cmdline`: the process's argument area, read from its
    /// memory at every read by Linux's `get_mm_cmdline` rule
    /// ([`read_cmdline`]), at the area Detcore recorded from the image's
    /// initial stack (`Detcore::record_process_auxv`). Only rendered, and
    /// only for the reader's own process, and, where the tool cannot read
    /// another process's memory (KVM), for another process from the strings
    /// its `execve` passed (`Detcore::read_rendered_cmdline`, package K item
    /// 2b slice 2b-3); a file the kernel opens keeps the kernel's bytes,
    /// unclassified (`ProcfsFile::kernel_served`).
    ProcessCmdline,
    /// `/proc/<pid>/environ`: the process's environment area, read at every
    /// read by Linux's `environ_read` rule ([`read_environ`]). Rendered only
    /// where the tool cannot read another process's host task (KVM, whose
    /// provider refuses the file): the reader's own from its memory, another
    /// process's from the strings its `execve` passed (package K item 2b
    /// slice 2b-3). Everywhere else every spelling is the kernel's file,
    /// unclassified (`ProcfsFile::kernel_served`).
    ProcessEnviron,
    CpuidleCounter,
    Smaps,
    /// `/proc/*/maps`. Its per-mapping line carries a DEVICE and an INODE for
    /// the backing file -- the same two fields `determinize_stat` sanitizes --
    /// so leaving it raw lets a guest read two different identities for one
    /// file depending on which route it asks through.
    Maps,
    Pressure,
    /// A task's `schedstat` (`proc_pid_schedstat`, fs/proc/base.c:511-523
    /// at v6.16, prints the one task its path names, a process's leader for
    /// `/proc/<pid>`), by the path it was opened through.
    TaskSchedstat,
    SoftnetStat,
    Protocols,
    BtrfsBytesReserved,
    BtrfsBytesPinned,
    Rtc,
    /// `/proc/<pid>/mountinfo`. Where the run has a container mount table
    /// (`Config::container_mount_table`), its bytes are that table's, on every
    /// backend and under record and replay; otherwise the kernel's, sanitized.
    Mountinfo,
    /// `/proc/<pid>/mounts`, and `/proc/mounts`, the link to the caller's.
    /// Where the run has a container mount table, its bytes are that table's,
    /// as `mountinfo`'s are; otherwise the kernel's, unchanged
    /// (<https://github.com/rrnewton/hermit/issues/3719>).
    ProcessMounts,
    RandomUuid,
    Locks,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-941): Review transparent-hugepage counter normalization.
    ThpCounter,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-939): Review NUMA node VM accounting normalization.
    NodeVmstat,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-950): Review ACPI CPPC feedback normalization.
    CppcFeedback,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-967): Review Unix socket identity normalization.
    UnixSockets,
    /// `/proc/net/tcp`, `tcp6`, `udp`, `udp6`. The binary view of this same
    /// table is normalized in `crate::sock_diag`. Both views zero the socket
    /// inode; this text view also zeroes the kernel pointer; the binary view
    /// leaves `AF_INET` and `AF_INET6` cookies untouched; and they differ in
    /// failure policy: this text view refuses an unknown shape, while the
    /// binary view (fail-open) passes it through.
    InetSockets,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-966): Review Btrfs commit telemetry normalization.
    BtrfsCommitStats,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-963): Review sysfs RTC clock normalization.
    SysfsRtcDate,
    SysfsRtcTime,
    SysfsRtcEpoch,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-961): Review proc netlink identity normalization.
    NetlinkSockets,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-960): Review per-CPU host interrupt normalization.
    IrqPerCpuCount,
    /// `/sys/module/<name>/refcnt`. Carries the module name so the value can be
    /// derived from the SAME module table that `/proc/modules` shows
    /// (`FixedProcfsFile::Modules`).
    ModuleRefcnt(String),
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-958): Review host-global uevent sequence normalization.
    UeventSeqnum,
    /// A CPU list in `/sys` (`/sys/devices/system/cpu/{online,possible,
    /// present,enabled}`, a CPU's topology lists and cache sharing lists,
    /// the node lists), reported for the virtual CPUs it names.
    CpuList(CpuFileSet),
    /// A CPU mask in `/sys` (a CPU's topology and cache sharing masks,
    /// `node0/cpumap`), reported for the virtual CPUs it names.
    CpuMask(CpuFileSet),
    /// A CPU or node file whose contents are fixed for the virtual CPUs on a
    /// single node (see [`CpuConstantFile`]).
    CpuConstant(CpuConstantFile),
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-957): Review Btrfs reservation normalization.
    BtrfsBytesMayUse,
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-956): Review host block queue-depth normalization.
    BlockInflight,
    /// A system-wide file with one fixed value, rendered by Detcore (see
    /// [`FixedProcfsFile`]).
    Fixed(FixedProcfsFile),
    /// `/proc/<pid>/comm`, by every spelling of a task's directory: the
    /// task's name and a newline (`procfs::task_stat::render_comm`). Only
    /// rendered, from Detcore's record, where that record is the name's
    /// source (package K slice A+), and only for reading; a file the kernel
    /// opens keeps the kernel's bytes, unclassified
    /// (`ProcfsFile::kernel_served`), as before. Appended last, so every
    /// other kind keeps its serialized number.
    ProcessComm,
    /// A device's NUMA attribute in `/sys` that the kernel without NUMA
    /// Detcore presents registers with contents of its own
    /// ([`device_node_attribute`]). Classified by the object the kernel
    /// opened, in run mode, where the same rule leaves the absent ones out;
    /// never by a path alone. Appended last, so every other kind keeps its
    /// serialized number.
    DeviceNode(DeviceNodeFile),
    /// A process's `uid_map` or `gid_map`, by every spelling of a task's
    /// directory, with the view its open bound ([`IdMapView`]). The kernel
    /// opens it, so its writes stay the kernel's (Linux refuses a second write
    /// to a map with EPERM); Detcore serves its bytes with the host's id
    /// dropped from the container namespace's own map, read from inside that
    /// namespace ([`sanitize_id_map`]). Appended last, so every other kind
    /// keeps its serialized number. The view is this variant's own payload,
    /// not a field of [`ProcfsFile`], so the positional bincode encoding of
    /// every other procfs file, which global RPC messages carry
    /// (`ExecFdState` in `PrepareExec`), is unchanged.
    IdMap(IdMapFile, IdMapView),
}

/// Which bytes a process's `uid_map` or `gid_map` shows, bound at the open
/// ([`ProcfsFile::bind_id_map_view`]): Linux prints a map for the
/// credentials that opened the file, whoever reads it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum IdMapView {
    /// The kernel's bytes: any map but the container namespace's own read
    /// from inside it, and any open that could not tell.
    #[default]
    Kernel,
    /// The container namespace's own map, opened from inside that
    /// namespace, in a run whose namespaces Hermit made: the one map whose
    /// outside ids are the host's ([`sanitize_id_map`]).
    ContainerOwn,
}

/// Which of a process's id maps a [`ProcfsKind::IdMap`] file is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum IdMapFile {
    /// `uid_map`.
    Uid,
    /// `gid_map`.
    Gid,
}

impl IdMapFile {
    /// The file's name in a task's directory.
    fn name(self) -> &'static str {
        match self {
            Self::Uid => "uid_map",
            Self::Gid => "gid_map",
        }
    }

    /// The id map a path names, by any spelling of a task's directory.
    fn of_path(path: &str) -> Option<Self> {
        [Self::Uid, Self::Gid]
            .into_iter()
            .find(|map| is_process_file_path(path, map.name()))
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-950): Review ACPI CPPC feedback path recognition.
fn is_cppc_feedback_path(path: &Path) -> bool {
    let mut components = path.iter().rev();
    let Some("feedback_ctrs") = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some("acpi_cppc") = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(cpu) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(cpu_number) = cpu.strip_prefix("cpu") else {
        return false;
    };

    !cpu_number.is_empty() && cpu_number.bytes().all(|byte| byte.is_ascii_digit())
}

const THP_COUNTERS: &[&str] = &[
    "anon_fault_alloc",
    "anon_fault_fallback",
    "anon_fault_fallback_charge",
    "nr_anon",
    "nr_anon_partially_mapped",
    "shmem_alloc",
    "shmem_fallback",
    "shmem_fallback_charge",
    "split",
    "split_deferred",
    "split_failed",
    "swpin",
    "swpin_fallback",
    "swpin_fallback_charge",
    "swpout",
    "swpout_fallback",
    "zswpout",
];

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-941): Review transparent-hugepage counter path recognition.
fn is_thp_counter_path(path: &Path) -> bool {
    let mut components = path.iter().rev();
    let Some(counter) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(stats) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(size_dir) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };

    let Some(size_kb) = size_dir
        .strip_prefix("hugepages-")
        .and_then(|value| value.strip_suffix("kB"))
    else {
        return false;
    };
    stats == "stats"
        && !size_kb.is_empty()
        && size_kb.bytes().all(|byte| byte.is_ascii_digit())
        && THP_COUNTERS.contains(&counter)
}

fn is_btrfs_bytes_reserved_path(path: &Path) -> bool {
    is_btrfs_allocation_gauge_path(path, "bytes_reserved")
}

// TODO-HUMAN-REVIEW(PR-971): Review Btrfs pinned-space path recognition.
fn is_btrfs_bytes_pinned_path(path: &Path) -> bool {
    is_btrfs_allocation_gauge_path(path, "bytes_pinned")
}

fn is_btrfs_allocation_gauge_path(path: &Path, gauge: &str) -> bool {
    let Ok(relative) = path.strip_prefix("/sys/fs/btrfs") else {
        return false;
    };
    let mut components = relative.iter();
    let (Some(uuid), Some("allocation"), Some(class), Some(candidate_gauge), None) = (
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next(),
    ) else {
        return false;
    };

    candidate_gauge == gauge
        && is_btrfs_uuid(uuid)
        && matches!(class, "data" | "metadata" | "system")
}

fn is_btrfs_bytes_may_use_path(path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix("/sys/fs/btrfs") else {
        return false;
    };
    let mut components = relative.iter();
    let (Some(uuid), Some("allocation"), Some(class), Some("bytes_may_use"), None) = (
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next().and_then(|part| part.to_str()),
        components.next(),
    ) else {
        return false;
    };

    is_btrfs_uuid(uuid) && matches!(class, "data" | "metadata" | "system")
}

fn is_btrfs_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn is_cpuidle_counter_path(path: &Path) -> bool {
    let mut components = path.iter().rev();
    let Some(counter) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(state) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };
    let Some(cpuidle) = components.next().and_then(|part| part.to_str()) else {
        return false;
    };

    let Some(state_index) = state.strip_prefix("state") else {
        return false;
    };
    cpuidle == "cpuidle"
        && !state_index.is_empty()
        && state_index.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(counter, "time" | "usage" | "above" | "below" | "rejected")
}

/// The module name for `/sys/module/<name>/refcnt`, or `None` for any other
/// shape.
fn module_refcnt_name(path: &Path) -> Option<String> {
    let relative = path.strip_prefix("/sys/module").ok()?;
    let mut components = relative.iter();
    let module = components.next().and_then(|part| part.to_str())?;
    if module.is_empty() || components.next().and_then(|part| part.to_str()) != Some("refcnt") {
        return None;
    }
    components.next().is_none().then(|| module.to_owned())
}

fn sysfs_rtc_kind(path: &Path) -> Option<ProcfsKind> {
    let relative = path.strip_prefix("/sys/class/rtc").ok()?;
    let mut components = relative.iter();
    let rtc = components.next()?.to_str()?;
    let leaf = components.next()?.to_str()?;
    if components.next().is_some() {
        return None;
    }
    let rtc_index = rtc.strip_prefix("rtc")?;
    if rtc_index.is_empty() || !rtc_index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    match leaf {
        "date" => Some(ProcfsKind::SysfsRtcDate),
        "time" => Some(ProcfsKind::SysfsRtcTime),
        "since_epoch" => Some(ProcfsKind::SysfsRtcEpoch),
        _ => None,
    }
}

/// Whether the procfs file at `path`, one Detcore renders, is a `seq_file`, as
/// every procfs file outside `/proc/sys` is, rather than a sysctl file. Linux
/// opens a `seq_file` without `FMODE_PWRITE` (so `pwrite` is `ESPIPE`), seeks
/// it only from its start or position (`seq_lseek`), and maps it through
/// `proc_reg_mmap`, which has no method behind it (`EIO`); a sysctl file has
/// none of these, so a mapping is `ENODEV` and `SEEK_END` lands at its size, 0.
pub(crate) fn rendered_path_is_seq_file(path: &Path) -> bool {
    // A process's `auxv` is a plain file of the memory map's `saved_auxv`
    // (`auxv_read`, `generic_file_llseek` on size 0), and its `cmdline` one
    // of its argument area (`proc_pid_cmdline_read`, the same seek).
    !path.starts_with("/proc/sys")
        && !per_process_name(path).is_some_and(|name| matches!(name.filename, "auxv" | "cmdline"))
}

/// The most bytes a process's `auxv` holds: Linux's `saved_auxv` is
/// `AT_VECTOR_SIZE` words, 52 on x86_64 (`2 * (AT_VECTOR_SIZE_ARCH 3 +
/// AT_VECTOR_SIZE_BASE 22 + 1)`), 26 pairs with the `AT_NULL` that ends them.
pub(crate) const MAX_AUXV_BYTES: usize = 52 * 8;

/// The auxiliary vector on a new image's initial stack at `stack`, its stack
/// pointer before its first instruction, read with `read` (a guest memory
/// word at an address): past `argc`, the `argc` argument pointers and their
/// NULL, and the environment pointers and their NULL, the key and value
/// pairs through the `AT_NULL` pair, which Linux's `/proc/<pid>/auxv`
/// includes, as native-endian bytes. `None` where a word cannot be read, the
/// layout is implausible (more than 2^20 arguments or environment entries),
/// no `AT_NULL` comes within [`MAX_AUXV_BYTES`], or the vector has no
/// `AT_PAGESZ`, which Linux always gives an image: a walk from an address
/// that is not an image's initial stack pointer is refused, not served.
pub(crate) fn initial_stack_auxv(
    stack: u64,
    mut read: impl FnMut(u64) -> Option<u64>,
) -> Option<Vec<u8>> {
    const MAX_ENTRIES: u64 = 1 << 20;
    let argc = read(stack)?;
    if argc > MAX_ENTRIES {
        return None;
    }
    let mut at = stack.checked_add(8 * (argc + 2))?;
    let mut environment = 0;
    while read(at)? != 0 {
        environment += 1;
        if environment > MAX_ENTRIES {
            return None;
        }
        at = at.checked_add(8)?;
    }
    at = at.checked_add(8)?;
    let mut bytes = Vec::new();
    let mut page_size = false;
    while bytes.len() < MAX_AUXV_BYTES {
        let key = read(at)?;
        let value = read(at.checked_add(8)?)?;
        bytes.extend_from_slice(&key.to_ne_bytes());
        bytes.extend_from_slice(&value.to_ne_bytes());
        if key == libc::AT_NULL {
            return page_size.then_some(bytes);
        }
        page_size |= key == libc::AT_PAGESZ;
        at = at.checked_add(16)?;
    }
    None
}

/// A process's argument and environment areas, as Linux keeps them in its
/// memory map (`mm->arg_start`, `arg_end`, `env_start`, `env_end`), which
/// its `/proc/<pid>/cmdline` reads ([`read_cmdline`]). `create_elf_tables`
/// sets them when it lays out the new image's strings: the argument strings
/// from `arg_start` (`argv[0]`) to `arg_end`, just past the last one's NUL,
/// and the environment strings from `env_start`, equal to `arg_end`, to
/// `env_end`, just past the last one's NUL.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize
)]
pub struct CmdlineArea {
    /// The first argument string's first byte (`argv[0]`).
    pub arg_start: u64,
    /// Just past the last argument string's NUL.
    pub arg_end: u64,
    /// The first environment string's first byte.
    pub env_start: u64,
    /// Just past the last environment string's NUL.
    pub env_end: u64,
}

/// The most bytes one argument or environment string takes, its NUL
/// included: Linux's `MAX_ARG_STRLEN` (32 pages, include/uapi/linux/binfmts.h),
/// past which an exec fails.
fn max_arg_strlen() -> u64 {
    32 * crate::page::page_size()
}

/// The page size `get_mm_cmdline` reads in, and which bounds a
/// `setproctitle` title (`get_mm_proctitle`): the host's.
fn cmdline_page() -> u64 {
    crate::page::page_size()
}

/// How much [`string_length`] reads at a time. 4096 divides every page
/// size, so a read never crosses a page boundary.
const STRING_CHUNK: u64 = 4096;

/// The argument and environment areas of a new image whose initial stack
/// pointer is `stack`, found as `create_elf_tables` makes them: from
/// `argv[0]`, each of the `argc` argument strings in turn, then each
/// environment string, every one through its NUL. `read_word` reads a guest
/// memory word and `read_bytes` reads guest bytes at an address into a
/// buffer, returning how many it could read from its start.
///
/// `None` where a word or string cannot be read, a string has no NUL within
/// `MAX_ARG_STRLEN`, the layout is implausible (more than 2^20 arguments or
/// environment entries), or a pointer in `argv` or `envp` is not where the
/// previous string ended: strings packed so are what Linux's loader makes,
/// and KVM's, and a stack laid out otherwise is not taken for one.
pub(crate) fn initial_stack_cmdline_area(
    stack: u64,
    mut read_word: impl FnMut(u64) -> Option<u64>,
    mut read_bytes: impl FnMut(u64, &mut [u8]) -> usize,
) -> Option<CmdlineArea> {
    const MAX_ENTRIES: u64 = 1 << 20;
    let argc = read_word(stack)?;
    if argc > MAX_ENTRIES {
        return None;
    }
    let mut arguments = Vec::new();
    for index in 0..argc {
        arguments.push(read_word(stack.checked_add(8 * (1 + index))?)?);
    }
    let mut at = stack.checked_add(8 * (1 + argc))?;
    if read_word(at)? != 0 {
        return None;
    }
    let mut environment = Vec::new();
    loop {
        at = at.checked_add(8)?;
        let pointer = read_word(at)?;
        if pointer == 0 {
            break;
        }
        if environment.len() as u64 >= MAX_ENTRIES {
            return None;
        }
        environment.push(pointer);
    }
    // Where there are no strings at all (no argument: Linux gives every image
    // at least an empty `argv[0]`, so only another loader's), every bound is
    // zero and the file is empty.
    let Some(&first) = arguments.first().or(environment.first()) else {
        return Some(CmdlineArea::default());
    };
    let mut end_of = |pointers: &[u64], mut cursor: u64| -> Option<u64> {
        for &pointer in pointers {
            if pointer != cursor {
                return None;
            }
            cursor = cursor.checked_add(string_length(cursor, &mut read_bytes)? + 1)?;
        }
        Some(cursor)
    };
    let arg_end = end_of(&arguments, first)?;
    let env_end = end_of(&environment, arg_end)?;
    Some(CmdlineArea {
        arg_start: first,
        arg_end,
        env_start: arg_end,
        env_end,
    })
}

/// The length of the NUL-terminated string at `at`, without its NUL, as
/// `strnlen_user` bounded by `MAX_ARG_STRLEN`; `None` where its bytes cannot
/// be read or no NUL comes within that bound.
fn string_length(at: u64, read: &mut impl FnMut(u64, &mut [u8]) -> usize) -> Option<u64> {
    let mut length = 0;
    let mut chunk = [0_u8; STRING_CHUNK as usize];
    let max_arg_strlen = max_arg_strlen();
    while length < max_arg_strlen {
        let address = at.checked_add(length)?;
        // Up to the next page boundary, so that a read stops where the
        // mapped bytes do.
        let size = (STRING_CHUNK - address % STRING_CHUNK).min(max_arg_strlen - length) as usize;
        let got = read(address, &mut chunk[..size]);
        if got == 0 {
            return None;
        }
        if let Some(nul) = chunk[..got].iter().position(|byte| *byte == 0) {
            return Some(length + nul as u64);
        }
        length += got as u64;
    }
    None
}

/// The process memory a read of `/proc/<pid>/cmdline` reads, and the
/// caller's buffer it copies to ([`read_cmdline`]).
pub(crate) trait CmdlineMemory {
    /// Read the process's bytes at `at` into `buffer` as Linux's
    /// `access_remote_vm` does, respecting page protection: from `at` up to
    /// the first byte that cannot be read. Returns how many it read.
    fn read(&mut self, at: u64, buffer: &mut [u8]) -> usize;
    /// Copy `bytes` to the caller's buffer at `offset` from its start, as
    /// `copy_to_user` does: up to the first byte that cannot be written.
    /// Returns how many it copied.
    fn copy_out(&mut self, offset: usize, bytes: &[u8]) -> usize;
}

/// One plain read of `count` bytes at position `pos` of a process's
/// `/proc/<pid>/cmdline`, by Linux's `get_mm_cmdline` (fs/proc/base.c,
/// Linux 6.17), from the process's argument and environment areas `area`:
/// the bytes go to the caller's buffer through `memory` as Linux copies
/// them, page by page, each page read just before it is copied out, so a
/// buffer that overlaps the argument area sees the bytes Linux would.
/// `Ok` is the bytes copied; `Err(EFAULT)` where the first copy out copied
/// nothing. The rules, in Linux's order:
///
/// 1. A memory map whose image is not yet laid out (`env_end` 0), or whose
///    argument area is empty (`arg_start` not below `arg_end`), reads
///    nothing.
/// 2. The environment area counts only where it starts at `arg_end` and is
///    not reversed; otherwise it is empty, at `arg_end`. The file's length is
///    then `env_end - arg_start`; a read at or past it reads nothing, and a
///    read is cut to it.
/// 3. Where the argument area's last byte (`arg_end - 1`) can be read and is
///    not NUL, the process has overwritten its arguments (`setproctitle`):
///    the file is the string at `arg_start`, through its NUL if one comes
///    within one page of what can be read there, at most one page
///    (`get_mm_proctitle`). It may run on into the environment area.
/// 4. Otherwise the file is exactly the argument area, `arg_start` to
///    `arg_end`, read from `pos` a page at a time and copied out after each
///    page, until a byte cannot be read or copied.
///
/// What Linux decides around this function: a task without a memory map (a
/// zombie, a thread group whose leader has exited for its top-level file, a
/// kernel thread) reads nothing (`get_task_mm`), and a task that is gone
/// fails with ESRCH (`proc_pid_cmdline_read`).
pub(crate) fn read_cmdline(
    area: &CmdlineArea,
    pos: u64,
    count: usize,
    memory: &mut impl CmdlineMemory,
) -> Result<usize, reverie::syscalls::Errno> {
    let CmdlineArea {
        arg_start,
        arg_end,
        env_start,
        env_end,
    } = *area;
    if env_end == 0 || arg_start >= arg_end {
        return Ok(0);
    }
    let env_end = if env_start != arg_end || env_end < env_start {
        arg_end
    } else {
        env_end
    };
    let len = env_end - arg_start;
    if pos >= len {
        return Ok(0);
    }
    let count = (count as u64).min(len - pos);
    if count == 0 {
        return Ok(0);
    }
    let mut last = [0_u8];
    if memory.read(arg_end - 1, &mut last) == 1 && last[0] != 0 {
        if pos >= cmdline_page() {
            return Ok(0);
        }
        let mut page = vec![0_u8; cmdline_page() as usize];
        let got = memory.read(arg_start, &mut page);
        if got == 0 {
            return Ok(0);
        }
        let mut length = page[..got]
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(got);
        // The NUL is included where one was found.
        if length < got {
            length += 1;
        }
        let pos = pos as usize;
        if length <= pos {
            return Ok(0);
        }
        let end = pos + (length - pos).min(count as usize);
        return match memory.copy_out(0, &page[pos..end]) {
            0 => Err(reverie::syscalls::Errno::EFAULT),
            copied => Ok(copied),
        };
    }
    let Some(mut at) = arg_start.checked_add(pos).filter(|at| *at < arg_end) else {
        return Ok(0);
    };
    let mut remaining = count.min(arg_end - at);
    let mut copied = 0;
    let mut page = vec![0_u8; cmdline_page() as usize];
    while remaining > 0 {
        let size = remaining.min(cmdline_page()) as usize;
        let got = memory.read(at, &mut page[..size]);
        if got == 0 {
            break;
        }
        let out = memory.copy_out(copied, &page[..got]);
        if out == 0 {
            if copied == 0 {
                return Err(reverie::syscalls::Errno::EFAULT);
            }
            break;
        }
        at += out as u64;
        copied += out;
        remaining -= out as u64;
    }
    Ok(copied)
}

/// One plain read of `count` bytes at position `pos` of a process's
/// `/proc/<pid>/environ`, by Linux's `environ_read` (fs/proc/base.c:1006-1067,
/// Linux 6.17), from the process's environment area in `area`, through
/// `memory` as [`read_cmdline`] reads: nothing where the image is not yet
/// laid out (`env_end` 0) or the position is at or past the area's length;
/// otherwise the area from `env_start + pos`, a page at a time, each page
/// read and then copied out, until `count` bytes are copied or a read reads
/// nothing. As Linux's, a read that reads nothing ends the call with 0 even
/// after earlier pages were copied (`ret = retval`), and a copy that copies
/// short fails it with EFAULT. The bounds are unsigned, as Linux's are.
///
/// What Linux decides around this function: the open checks
/// `ptrace_may_access(PTRACE_MODE_READ_FSCREDS)` and pins the memory map
/// (`environ_open`, `__mem_open`), and a map that is gone (the process
/// exited) reads nothing (`mmget_not_zero`).
pub(crate) fn read_environ(
    area: &CmdlineArea,
    pos: u64,
    count: usize,
    memory: &mut impl CmdlineMemory,
) -> Result<usize, reverie::syscalls::Errno> {
    let CmdlineArea {
        env_start, env_end, ..
    } = *area;
    if env_end == 0 {
        return Ok(0);
    }
    let length = env_end.wrapping_sub(env_start);
    let mut src = pos;
    let mut count = count as u64;
    let mut copied = 0;
    let mut page = vec![0_u8; cmdline_page() as usize];
    while count > 0 {
        if src >= length {
            break;
        }
        let this_len = env_end
            .wrapping_sub(env_start.wrapping_add(src))
            .min(cmdline_page().min(count)) as usize;
        let got = memory.read(env_start.wrapping_add(src), &mut page[..this_len]);
        if got == 0 {
            return Ok(0);
        }
        if memory.copy_out(copied, &page[..got]) != got {
            return Err(reverie::syscalls::Errno::EFAULT);
        }
        copied += got;
        src += got as u64;
        count -= got as u64;
    }
    Ok(copied)
}

/// One read of a process's `environ` ([`read_environ`]) where `environ`,
/// else of its `cmdline` ([`read_cmdline`]).
pub(crate) fn read_exec_strings(
    environ: bool,
    area: &CmdlineArea,
    pos: u64,
    count: usize,
    memory: &mut impl CmdlineMemory,
) -> Result<usize, reverie::syscalls::Errno> {
    if environ {
        read_environ(area, pos, count, memory)
    } else {
        read_cmdline(area, pos, count, memory)
    }
}

/// Where [`RecordedStrings`] lays out a record's argument strings, so that
/// every bound of its area is above 0 (an `env_end` of 0 means an image not
/// yet laid out).
const RECORDED_STRINGS_BASE: u64 = 1 << 12;

/// A process image's argument and environment strings as its `execve`
/// passed them (`tool_global::ExecStrings`), as the memory a read of its
/// `cmdline` or `environ` reads ([`read_cmdline`], [`read_environ`]) where
/// Detcore cannot read the process's own memory (package K item 2b slice
/// 2b-3): the argument area at [`RECORDED_STRINGS_BASE`], the environment
/// area just after it, as Linux's loader lays them out
/// ([`initial_stack_cmdline_area`]), and every byte outside them unreadable.
/// `copy_out` copies to the caller's buffer at an offset from its start, as
/// [`CmdlineMemory::copy_out`] does.
pub(crate) struct RecordedStrings<'a, C> {
    /// The argument area's bytes.
    pub(crate) argv: &'a [u8],
    /// The environment area's bytes.
    pub(crate) envp: &'a [u8],
    /// The copy to the caller's buffer.
    pub(crate) copy_out: C,
}

impl<C> RecordedStrings<'_, C> {
    /// The argument and environment areas the record lays out.
    pub(crate) fn area(&self) -> CmdlineArea {
        let arg_start = RECORDED_STRINGS_BASE;
        let arg_end = arg_start + self.argv.len() as u64;
        CmdlineArea {
            arg_start,
            arg_end,
            env_start: arg_end,
            env_end: arg_end + self.envp.len() as u64,
        }
    }
}

impl<C: FnMut(usize, &[u8]) -> usize> CmdlineMemory for RecordedStrings<'_, C> {
    fn read(&mut self, at: u64, buffer: &mut [u8]) -> usize {
        let Some(offset) = at
            .checked_sub(RECORDED_STRINGS_BASE)
            .and_then(|offset| usize::try_from(offset).ok())
        else {
            return 0;
        };
        let mut read = 0;
        for (area, start) in [(self.argv, 0), (self.envp, self.argv.len())] {
            let Some(from) = (offset + read).checked_sub(start) else {
                continue;
            };
            let Some(bytes) = area.get(from..) else {
                continue;
            };
            let length = bytes.len().min(buffer.len() - read);
            buffer[read..read + length].copy_from_slice(&bytes[..length]);
            read += length;
        }
        read
    }

    fn copy_out(&mut self, offset: usize, bytes: &[u8]) -> usize {
        (self.copy_out)(offset, bytes)
    }
}

/// A task's `io` as Linux's `do_io_accounting` prints it with every counter
/// zero: the rendering template of a rendered `io`, which the sanitizer keeps.
const PROCESS_IO_TEMPLATE: &[u8] = b"rchar: 0\n\
    wchar: 0\n\
    syscr: 0\n\
    syscw: 0\n\
    read_bytes: 0\n\
    write_bytes: 0\n\
    cancelled_write_bytes: 0\n";

/// What the name of the memfd standing in for a procfs file Detcore renders
/// starts with (`syscalls::files::rendered_procfs`); the file's path follows.
/// Linux shows a memfd named `N` as `/memfd:N (deleted)` in descriptor links.
pub(crate) const PLACEHOLDER_NAME_PREFIX: &str = "hermit-procfs:";

/// The procfs path a descriptor link names, if it names a placeholder for a
/// procfs file Detcore renders in this session (`files`).
pub(crate) fn placeholder_link_path(link: &[u8], files: RenderedFiles) -> Option<&'static Path> {
    placeholder_link(link, files).map(|(path, _)| path)
}

/// The most bytes a placeholder's link (`/memfd:<name> (deleted)`) takes.
pub(crate) const PLACEHOLDER_LINK_CAPACITY: usize = 288;

/// The memfd name of a placeholder for the rendered file `path` holding the
/// snapshot `snapshot`: `PLACEHOLDER_NAME_PREFIX`, the path, `@`, and the
/// snapshot in hexadecimal. The name carries the snapshot across `exec` to a
/// backend that rediscovers its descriptors; the file itself stays empty. A
/// placeholder for a file whose every snapshot is the same carries none
/// (`ProcfsFile::snapshot_is_rerendered`): the new image renders the same
/// bytes, which for a table would not fit.
///
/// A per-process file's name also carries the identity of its task
/// ([`TaskIncarnation`]) after a `#`, its process's incarnation and, for a
/// thread's file, `.` and the thread's: `/proc/3/cgroup#1@`. A backend that
/// rediscovers the placeholder after `exec` so finds the same file of the
/// same task (`placeholder_link`).
pub(crate) fn placeholder_name(path: &Path, snapshot: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut name = format!("{PLACEHOLDER_NAME_PREFIX}{}", path.display());
    if let Some(PerProcessName {
        incarnation: Some(incarnation),
        ..
    }) = per_process_name(path)
    {
        let _ = write!(name, "#{}", incarnation.process);
        if let Some(thread) = incarnation.thread {
            let _ = write!(name, ".{thread}");
        }
    }
    name.push('@');
    for byte in snapshot {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

/// The rendered file, and the snapshot, that a placeholder's link names, if
/// it names a file Detcore renders in this session (`files`).
///
/// A name is only a claim: a guest can name a memfd anything. Detcore makes a
/// placeholder only for a file it renders, so in a session that does not
/// render `/proc/cpuinfo` (`RenderedFiles::cpuinfo`) a memfd named for it is
/// not one, and stays the ordinary memfd it is.
pub(crate) fn placeholder_link(
    link: &[u8],
    files: RenderedFiles,
) -> Option<(&'static Path, Vec<u8>)> {
    let name = link
        .strip_prefix(b"/memfd:")?
        .strip_prefix(PLACEHOLDER_NAME_PREFIX.as_bytes())?
        .strip_suffix(b" (deleted)")?;
    let at = name.iter().rposition(|byte| *byte == b'@')?;
    let (path, hex) = (&name[..at], &name[at + 1..]);
    if hex.len() % 2 != 0 {
        return None;
    }
    if !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let snapshot = hex
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    // A per-process file's task identity follows its path after `#`.
    let (path, identity) = match path.iter().rposition(|byte| *byte == b'#') {
        Some(hash) => (&path[..hash], Some(&path[hash + 1..])),
        None => (path, None),
    };
    let path = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
    // A descriptor's fdinfo is a per-process file only as Detcore renders it
    // (`ProcfsFile::rendered_fdinfo_at`), which its placeholder's identity
    // says.
    let mut file = match identity {
        Some(_) => ProcfsFile::rendered_fdinfo_at(path).or_else(|| ProcfsFile::from_path(path))?,
        None => ProcfsFile::from_path(path)?,
    };
    match (file.per_process_name().is_some(), identity) {
        (true, Some(identity)) => {
            let identity = std::str::from_utf8(identity).ok()?;
            let (process, thread) = match identity.split_once('.') {
                Some((process, thread)) => (process, Some(thread.parse().ok()?)),
                None => (identity, None),
            };
            let incarnation = TaskIncarnation {
                process: process.parse().ok()?,
                thread,
            };
            // A name no placeholder Detcore made carries: an incarnation that
            // has no inode number (`procfs_inode::incarnation_fits`), or a
            // thread's where the path names none.
            if incarnation.thread.is_some() != file.bound_task()?.thread.is_some()
                || !crate::procfs_inode::incarnation_fits(incarnation)
            {
                return None;
            }
            file.set_task_incarnation(incarnation);
        }
        (false, None) => {}
        // A per-process file's placeholder always carries its task's
        // identity, and no other file's carries one.
        _ => return None,
    }
    // A file whose every rendering is made again after `exec` carries no
    // snapshot (`ProcfsFile::snapshot_is_rerendered`), so a name that carries
    // one is not a placeholder Detcore made.
    if file.snapshot_is_rerendered() && !snapshot.is_empty() {
        return None;
    }
    let path = file.rendered_path(files)?;
    Some((path, snapshot))
}

/// Which of the files Detcore can render it renders in one session: all of
/// them, and `/proc/cpuinfo` exactly where it answers the guest's CPUID
/// instruction from its own table, which is where CPUID is virtualized and the
/// backend delivers the instruction to Detcore
/// (`Detcore::rendered_files`). Rendering the virtual CPU's table where the
/// guest's instruction sees the host's CPU would make the two disagree
/// (<https://github.com/rrnewton/hermit/issues/4161>), so there the kernel
/// opens the file and Detcore reads it as before.
///
/// Not process-wide state: each lookup takes the session's answer from its
/// own configuration and the guest's backend (one capability read, no
/// injected call), and passes it to the tables that name rendered files by
/// path or kernel identity. Two sessions in one process, one after the
/// other or at once, so each see their own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RenderedFiles {
    /// Whether Detcore renders `/proc/cpuinfo`.
    pub(crate) cpuinfo: bool,
    /// Whether Detcore renders every process's `mountinfo` and `mounts` from
    /// the run's container mount table: exactly where the run has one
    /// (`Config::container_mount_table`, which hermit-cli builds for a run in
    /// its container).
    pub(crate) mounts: bool,
    /// Whether Detcore renders `/proc/locks` from its lock ledger
    /// (`locks::LockLedger::rendered_rows`, package K slice K8-h): exactly
    /// where the guest's procfs is not the kernel's
    /// (`procfs_inode::tool_can_name_guest_descriptors`, KVM), so there is no
    /// kernel file to keep the guest's rows of.
    pub(crate) locks: bool,
    /// Whether Detcore renders every process's `smaps` and `smaps_rollup`
    /// from the backend's memory map (`memory_map::smaps`, package K slice
    /// N4): exactly where the guest's procfs is not the kernel's (KVM), so
    /// there is no kernel file to sanitize.
    pub(crate) address_space: bool,
    /// Whether Detcore renders every process's `maps` from the backend's
    /// memory map (`memory_map::render`, package K slice K10): exactly
    /// where the guest's procfs is not the kernel's (KVM), so no read of
    /// the file reaches the executor's synthetic maps file.
    pub(crate) maps: bool,
}

impl RenderedFiles {
    /// Every file Detcore can render, `/proc/cpuinfo` and the mount table's
    /// files too.
    pub(crate) const ALL: Self = Self {
        cpuinfo: true,
        mounts: true,
        locks: true,
        address_space: true,
        maps: true,
    };

    /// The files Detcore renders in every session, without `/proc/cpuinfo`
    /// and the mount table's files.
    pub(crate) const WITHOUT_CPUINFO: Self = Self {
        cpuinfo: false,
        mounts: false,
        locks: false,
        address_space: false,
        maps: false,
    };

    /// The files a session renders whose configuration virtualizes CPUID
    /// (`virtualize_cpuid`) and whose backend delivers the guest's CPUID
    /// instruction to Detcore (`cpuid_interception`), with a container mount
    /// table or without one (`mount_table`), on a backend whose procfs is its
    /// own rather than the kernel's (`backend_procfs`) or not.
    pub(crate) fn of(
        virtualize_cpuid: bool,
        cpuid_interception: bool,
        mount_table: bool,
        backend_procfs: bool,
    ) -> Self {
        Self {
            cpuinfo: virtualize_cpuid && cpuid_interception,
            mounts: mount_table,
            locks: backend_procfs,
            address_space: backend_procfs,
            maps: backend_procfs,
        }
    }
}

/// A process's files that list its address space beside `maps`, which
/// Detcore renders from the backend's memory map where the guest's procfs is
/// not the kernel's ([`RenderedFiles::address_space`], `memory_map::smaps`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AddressSpaceFile {
    /// `/proc/<pid>/smaps`.
    Smaps,
    /// `/proc/<pid>/smaps_rollup`.
    SmapsRollup,
    /// `/proc/<pid>/maps` (package K slice K10).
    Maps,
}

impl AddressSpaceFile {
    /// The file's name in a process's directory.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Smaps => "smaps",
            Self::SmapsRollup => "smaps_rollup",
            Self::Maps => "maps",
        }
    }
}

/// The two renderings of the container mount table
/// (`detcore_model::container_mounts`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MountTableRendering {
    /// `/proc/<pid>/mountinfo`.
    Mountinfo,
    /// `/proc/<pid>/mounts` and `/proc/mounts`.
    Mounts,
}

/// How a `/proc` path names the process or thread a per-process file belongs
/// to: the caller (`self` for its process, `thread-self` for its thread), a
/// number, or something that names no task (a number with a leading zero, or
/// one too large, which Linux's `name_to_int` refuses).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum TaskName {
    Caller,
    Number(i32),
    Nothing,
}

impl TaskName {
    fn parse(name: &str) -> Self {
        match name.parse::<i32>() {
            Ok(number) if number > 0 && !name.starts_with('0') => TaskName::Number(number),
            _ => TaskName::Nothing,
        }
    }
}

/// The task a per-process procfs file's path names, before and after Detcore
/// binds the caller's spellings to numbers: `/proc/<process>/<file>` or
/// `/proc/<process>/task/<thread>/<file>`, where `thread-self` is the caller's
/// process and thread (<https://github.com/rrnewton/hermit/issues/4213>).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProcfsTask {
    process: TaskName,
    thread: Option<TaskName>,
}

/// The task a per-process procfs file belongs to, as the guest numbers it:
/// the process (or, at `/proc/<tid>`, the thread) named at the top of
/// `/proc`, and the thread named below its `task` directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub(crate) struct BoundTask {
    pub(crate) process: i32,
    pub(crate) thread: Option<i32>,
}

/// Proven launch-time mount identity for a bind-mounted container procfs
/// directory observed directly from `container_mount_table` with no chroot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(
    dead_code,
    reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
)]
pub(crate) struct BoundProcfsMount {
    /// Raw kernel mount ID (`statx.stx_mnt_id` / `ContainerMount::raw_mount_id`)
    /// re-checked (along with `STATX_ATTR_MOUNT_ROOT`) before trusting
    /// `mountpoint`, so a renamed or replaced ancestor fails closed.
    pub(crate) mount_id: u64,
    /// Guest mountpoint path where the procfs bind was mounted at launch.
    pub(crate) mountpoint: PathBuf,
    /// Internal procfs root path (`ContainerMount::root`) exposed at `mountpoint`.
    pub(crate) mount_root: PathBuf,
}

impl BoundProcfsMount {
    /// Map an internal procfs path inside this bind mount to its guest path
    /// below `mountpoint` (`mountpoint + (internal - mount_root)`), or `None`
    /// if `internal` does not lie at or below `mount_root`.
    #[allow(
        dead_code,
        reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
    )]
    pub(crate) fn guest_path_for(&self, internal: &Path) -> Option<PathBuf> {
        let rel = internal.strip_prefix(&self.mount_root).ok()?;
        Some(if rel.as_os_str().is_empty() {
            self.mountpoint.clone()
        } else {
            self.mountpoint.join(rel)
        })
    }
}

/// Where a component-wise walk proved an object is, as the foreign-task
/// boundary needs it (`syscalls::files::foreign_walk`): not on procfs at
/// all, or at one internal procfs path (`/` for its root, `/1/task` below
/// it, with the guest's task numbers). A descriptor, a working directory
/// and a root each carry the identity the walk proved when the guest
/// acquired them, so a later lookup, listing or read decides by the
/// object itself rather than by the spelling that reached it, the
/// caller's current root, or a path a received descriptor never had
/// (<https://github.com/rrnewton/hermit/issues/4071>). `None` wherever
/// this is held means the walk has not proved the object yet, which the
/// boundary treats as unproven and refuses where it cannot prove it,
/// never as ordinary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(
    dead_code,
    reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
)]
pub(crate) enum WalkedIdentity {
    Ordinary,
    /// An object on the container's canonical top-level `/proc` mount
    /// (`mountpoint == "/proc"`, `root == "/"`, reached without a chroot).
    Procfs(PathBuf),
    /// An object on the container's `proc` superblock reached through a bind
    /// mount (e.g. `/proc/sys/net` bound outside `/proc`, or `/proc/sys/vm`
    /// bound over `/proc/sys/kernel`), after a chroot, or from an unproved
    /// mount id. `mount` carries the proven launch-time [`BoundProcfsMount`]
    /// when observed directly from `container_mount_table` with no chroot, so
    /// logical `..` at `mount_root` verifies `mount_id` at `mountpoint` before
    /// climbing to its parent; when `mount` is `None` (hidden/unlisted mount,
    /// chroot, or missing mount id), logical `..` fails closed.
    BoundProcfs {
        internal: PathBuf,
        mount: Option<BoundProcfsMount>,
    },
    /// An object on a pre-existing outer (non-container) `proc` superblock
    /// bind-mounted before Hermit launched (`dev == outer_proc_root_dev`),
    /// carrying its superblock device and internal path so every walk step,
    /// stamp, descriptor authentication, and post-open backstop classifies it
    /// uniformly and refuses Hermit's own supervisor threads in that outer PID
    /// namespace.
    OuterProcfs {
        dev: u64,
        internal: PathBuf,
    },
}

#[allow(
    dead_code,
    reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
)]
impl WalkedIdentity {
    /// Construct a container procfs identity carrying whether its mount
    /// provenance was proved canonical top-level `/proc` (`canonical == true`)
    /// or bind-mounted / post-chroot / unproved (`canonical == false`).
    pub(crate) fn container_procfs(path: PathBuf, canonical: bool) -> Self {
        if canonical {
            WalkedIdentity::Procfs(path)
        } else {
            WalkedIdentity::BoundProcfs {
                internal: path,
                mount: None,
            }
        }
    }

    /// Construct a container procfs identity at `internal`, preserving only
    /// provenance already proved on `self` (when `!changed_root`). Unproved
    /// or non-container-procfs inputs (`Ordinary`, `OuterProcfs`) never mint
    /// canonical `Procfs`; they yield `BoundProcfs { internal, mount: None }`.
    pub(crate) fn with_container_internal(&self, internal: PathBuf, changed_root: bool) -> Self {
        if changed_root {
            return WalkedIdentity::BoundProcfs {
                internal,
                mount: None,
            };
        }
        match self {
            WalkedIdentity::Procfs(_) => WalkedIdentity::Procfs(internal),
            WalkedIdentity::BoundProcfs { mount, .. } => WalkedIdentity::BoundProcfs {
                internal,
                mount: mount.clone(),
            },
            WalkedIdentity::Ordinary | WalkedIdentity::OuterProcfs { .. } => {
                WalkedIdentity::BoundProcfs {
                    internal,
                    mount: None,
                }
            }
        }
    }

    /// The internal procfs path, where the object is on the container's procfs
    /// (whether canonical `/proc` or bind-mounted / post-chroot).
    pub(crate) fn procfs_path(&self) -> Option<&Path> {
        match self {
            WalkedIdentity::Ordinary | WalkedIdentity::OuterProcfs { .. } => None,
            WalkedIdentity::Procfs(path) | WalkedIdentity::BoundProcfs { internal: path, .. } => {
                Some(path)
            }
        }
    }

    /// Whether the object is proved to sit on canonical top-level `/proc`
    /// (`mountpoint == "/proc"`, `root == "/"` with no chroot).
    pub(crate) fn is_canonical_procfs(&self) -> bool {
        matches!(self, WalkedIdentity::Procfs(_))
    }

    /// The superblock device and internal path, where the object is on a
    /// pre-existing outer host procfs superblock.
    pub(crate) fn outer_procfs(&self) -> Option<(u64, &Path)> {
        match self {
            WalkedIdentity::OuterProcfs { dev, internal } => Some((*dev, internal)),
            WalkedIdentity::Ordinary
            | WalkedIdentity::Procfs(_)
            | WalkedIdentity::BoundProcfs { .. } => None,
        }
    }
}

/// The task a `/proc/self` or `/proc/thread-self` spelling named at an open,
/// which Linux resolves then (`proc_self_get_link`,
/// `proc_thread_self_get_link`), so that a file opened by it, or below a
/// directory opened by it, describes that task whichever task reads it: by
/// Detcore's own identity (the opener's process and thread), and by the
/// numbers its own `getpid`, `gettid` and `getppid` answered at the open.
/// A task keeps its pid and tid, which the file's pid fields show; its
/// parent may change, so a task's own `stat` shows the parent as it is at
/// each read instead (`ProcfsFile::kernel_stat_parent`), and `ppid` feeds
/// only the identity a thread's own files bind at the open
/// (`ProcfsFile::bind_thread_identity`), which `/proc/thread-self/status`
/// shows as its `PPid`, as it did before this record.
/// The one record of which task such an open named
/// (`ProcfsFile::bind_opener_process`, `ProcfsFile::bind_thread_identity`,
/// [`SelectorTask`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct OpenerTask {
    pub(crate) process: DetTid,
    pub(crate) thread: DetTid,
    pub(crate) pid: i32,
    pub(crate) tid: i32,
    pub(crate) ppid: i32,
}

/// The task a descriptor opened by a `/proc/self` or `/proc/thread-self`
/// spelling (`opener`) is the directory of, or is below, as Linux resolved
/// the selector at that open: a name looked up relative to the descriptor
/// afterwards, by whichever task, is below that task's directory, as long
/// as the lookup does not climb out of it. `thread_self` tells which
/// selector it was, and `depth` how many names below that task's directory
/// the descriptor is (`/proc/self` 0, `/proc/self/task` 1), so that a later
/// lookup's `..` is counted against it. Known in every mode, a nested PID
/// namespace and record and replay included, as it needs no procfs numbers
/// (`OpenFileDescription::procfs_selector_task`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SelectorTask {
    pub(crate) opener: OpenerTask,
    pub(crate) thread_self: bool,
    pub(crate) depth: usize,
}

impl SelectorTask {
    /// Which selector governs the absolute spelling `path`, as `thread_self`,
    /// and how many names below its task's directory the spelling is: the
    /// last `/proc/self` or `/proc/thread-self` in it that the rest of the
    /// spelling does not climb out of with `..`, counted lexically as Detcore
    /// classifies procfs spellings (`normalize_observed_path`). `None` for a
    /// relative spelling and for one no selector governs.
    pub(crate) fn governing(path: &Path) -> Option<(bool, usize)> {
        if !path.is_absolute() {
            return None;
        }
        let mut names: Vec<&std::ffi::OsStr> = Vec::new();
        // Whether the governing selector is `thread-self`, and how many
        // names deep it is.
        let mut governing: Option<(bool, usize)> = None;
        for component in path.components() {
            match component {
                Component::Prefix(_) => return None,
                Component::RootDir => {
                    names.clear();
                    governing = None;
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    names.pop();
                    if governing.is_some_and(|(_, at)| names.len() < at) {
                        governing = None;
                    }
                }
                Component::Normal(name) => {
                    names.push(name);
                    if names.len() == 2
                        && names[0] == "proc"
                        && (name == "self" || name == "thread-self")
                    {
                        governing = Some((name == "thread-self", 2));
                    }
                }
            }
        }
        governing.map(|(thread_self, at)| (thread_self, names.len() - at))
    }

    /// This selector task for a name `path` looked up relative to the
    /// descriptor it describes, where the lookup stays within the task's
    /// directory: `depth` moved by `path`'s names. `None` for an absolute
    /// path, and for one whose `..` climbs out of the task's directory,
    /// after which a selector it spells is resolved again, by the task that
    /// looks it up.
    pub(crate) fn below(self, path: &Path) -> Option<Self> {
        let mut depth = self.depth;
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => return None,
                Component::CurDir => {}
                Component::ParentDir => depth = depth.checked_sub(1)?,
                Component::Normal(_) => depth += 1,
            }
        }
        Some(Self { depth, ..self })
    }
}

/// Open-time target authority shared by every alias of a maps description.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct MapsTarget {
    pub(crate) task: BoundTask,
    pub(crate) incarnation: TaskIncarnation,
    pub(crate) mm: detcore_model::futex::MmId,
    pub(crate) private: reverie::RuntimePrivateMemorySnapshot,
}

impl MapsTarget {
    /// Both observations bracket the kernel open; an intervening exec or PID
    /// replacement cannot be rebound to the already-open description.
    pub(crate) fn from_open(
        task: BoundTask,
        before: &listing::ProcfsTaskAnswer,
        after: &listing::ProcfsTaskAnswer,
    ) -> Option<Self> {
        if !before.exists
            || !after.exists
            || before.without_mm
            || after.without_mm
            || before.incarnation() != after.incarnation()
            || before.mm != after.mm
            || before.runtime_private_memory != after.runtime_private_memory
        {
            return None;
        }
        let reverie::RuntimePrivateMemory::Ready(private) =
            after.runtime_private_memory.as_ref()?
        else {
            return None;
        };
        Some(Self {
            task,
            incarnation: after.incarnation(),
            mm: after.mm?,
            private: private.clone(),
        })
    }
}

/// The one task a `schedstat` opened at `path`, Detcore's spelling of it
/// (`Detcore::procfs_spelling_at`, which names a directory descriptor's task
/// as its open found it), describes, where the caller's process is `pid` and
/// the caller `tid` ([`ProcfsTask::described_task`]).
pub(crate) fn schedstat_task_at(path: &Path, pid: i32, tid: i32) -> Option<i32> {
    let normalized = normalize_observed_path(path)?;
    ProcfsTask::parse(normalized.to_str()?, "schedstat")?.described_task(pid, tid)
}

/// The task whose `uid_map` or `gid_map` the spelling `path` names, where
/// the caller's process is `pid` and the caller `tid`, as
/// [`schedstat_task_at`] finds a `schedstat`'s.
pub(crate) fn id_map_task_at(path: &Path, pid: i32, tid: i32) -> Option<i32> {
    let normalized = normalize_observed_path(path)?;
    let path = normalized.to_str()?;
    let map = IdMapFile::of_path(path)?;
    ProcfsTask::parse(path, map.name())?.described_task(pid, tid)
}

/// Whether the spelling `path` names the caller's own process's `uid_map` or
/// `gid_map`, through `self` or `thread-self`. That process lives in the
/// caller's user namespace, as every thread of it does: `unshare` and `setns`
/// into a user namespace need a single-threaded caller.
pub(crate) fn id_map_names_caller(path: &Path) -> bool {
    let Some(normalized) = normalize_observed_path(path) else {
        return false;
    };
    let Some(path) = normalized.to_str() else {
        return false;
    };
    IdMapFile::of_path(path)
        .and_then(|map| ProcfsTask::parse(path, map.name()))
        .is_some_and(|task| task.process == TaskName::Caller)
}

/// Whether `opened`, the link of the descriptor the kernel's open returned,
/// names the `uid_map` or `gid_map` that `path`, the open's spelling, named,
/// of the same task. The kernel prints that link from the file it opened
/// (`d_path`), whatever the spelling was: `/proc/<pid>/uid_map` for
/// `/proc/self/uid_map`, and `/proc/<pid>/task/<tid>/uid_map` for
/// `/proc/thread-self/uid_map`, numbered in the PID namespace of the procfs
/// mount, the container's, which numbers tasks as Detcore does (the caller
/// judges only a link whose numbers are Detcore's, as the kernel gives them
/// or translated: `Detcore::link_numbers_are_detcores`). A spelling read
/// before another thread moved the lookup's directory descriptor or working
/// directory can name a map the kernel never opened: an ordinary file called
/// `uid_map` there, or another task's map, has another link.
///
/// The task the spelling names, always by Detcore's numbers:
/// - through `self` or `thread-self`, the task the selector named,
///   `selector` (`Detcore::selector_opener`: below a selector directory, the
///   task that directory's open named, else the caller; `None` confirms
///   nothing), by its Detcore identity, `process` and `thread`. Never by the
///   injected `getpid` and `gettid` answers it also records, which are for
///   rendering only: a nested PID namespace numbers its tasks its own way, so
///   they name another task of Detcore's table, or none, as for a `stat` the
///   kernel opened ([`ProcfsFile::kernel_stat_task`]).
/// - by number, those numbers, which are Detcore's only where
///   `numbers_are_detcores`. In a nested PID namespace, whose numbers are its
///   own, a numbered spelling confirms nothing, as Detcore binds an fdinfo's
///   table by a numbered spelling only outside one
///   (`Detcore::procfs_caller_ids`).
///
/// The link names its task by its numbers alone. Nothing confirms the
/// spelling where the link names its task by a selector or by a number
/// procfs would refuse, names another file, the other map, another task's
/// map, or a thread's map for a process's (or the reverse), where there is
/// no link, and where the spelling names no id map.
pub(crate) fn id_map_link_confirms_spelling(
    path: &Path,
    opened: Option<&Path>,
    selector: Option<OpenerTask>,
    numbers_are_detcores: bool,
) -> bool {
    /// The id map `path` names, and the task it names it of.
    fn named(path: &Path) -> Option<(IdMapFile, ProcfsTask)> {
        let normalized = normalize_observed_path(path)?;
        let path = normalized.to_str()?;
        let map = IdMapFile::of_path(path)?;
        Some((map, ProcfsTask::parse(path, map.name())?))
    }
    let Some((map, spelled)) = named(path) else {
        return false;
    };
    let expected = if spelled.process == TaskName::Caller {
        let Some(opener) = selector else {
            return false;
        };
        spelled.bound_for(opener.process.as_raw(), opener.thread.as_raw())
    } else if numbers_are_detcores {
        spelled.bound()
    } else {
        return false;
    };
    let Some(expected) = expected else {
        return false;
    };
    opened
        .and_then(named)
        .filter(|(opened_map, _)| *opened_map == map)
        .and_then(|(_, task)| task.bound())
        == Some(expected)
}

/// Which task's user namespace decides whether a process's `uid_map` or
/// `gid_map`, classified by its spelling, is the map of the opener's own
/// namespace ([`id_map_task`], for the id-map guard of
/// `Detcore::handle_openat`, [`id_map_view_at_open`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdMapTask {
    /// The opener's own process, which lives in the opener's namespace by
    /// construction.
    OpenersOwn,
    /// Another task, whose namespace Detcore's record decides
    /// (`tool_global::user_namespace_relation`).
    Other(DetTid),
    /// No task Detcore can name: a numbered spelling in a nested PID
    /// namespace, whose numbers are its own.
    Unknown,
}

/// The task whose user namespace decides an id map's view ([`IdMapTask`])
/// for the open by `spelling` of the opener whose process is `caller`, by
/// Detcore's identity:
/// - through `self` or `thread-self`, the task the check of the descriptor's
///   link took the spelling to name (`selector`, from
///   `Detcore::selector_opener`): the opener's own process, or another
///   process, below a selector directory it opened. The opener's own where
///   no task was asked for, where the backend gave no link fact to check, as
///   before that check.
/// - by number, the task those numbers name where they are Detcore's
///   (`caller_ids`, `Detcore::procfs_caller_ids`), the opener's own included,
///   whose namespace its record answers too; none otherwise.
pub(crate) fn id_map_task(
    spelling: &Path,
    selector: Option<OpenerTask>,
    caller: DetTid,
    caller_ids: Option<(i32, i32)>,
) -> IdMapTask {
    if id_map_names_caller(spelling) {
        return match selector {
            Some(named) if named.process != caller => IdMapTask::Other(named.process),
            _ => IdMapTask::OpenersOwn,
        };
    }
    caller_ids
        .and_then(|(pid, tid)| id_map_task_at(spelling, pid, tid))
        .map_or(IdMapTask::Unknown, |task| {
            IdMapTask::Other(DetTid::from_raw(task))
        })
}

/// The view a process's `uid_map` or `gid_map` binds at its open
/// ([`IdMapView`]): the container namespace's own where `candidate` (its
/// spelling classified it, in a run whose namespaces Hermit made, and the
/// opener lives in the container's user namespace) and the map's task
/// (`task`, [`id_map_task`]) lives in the opener's namespace: the opener's
/// own process by construction, another task where Detcore's record says so
/// (`relation`, asked only for [`IdMapTask::Other`]). The kernel's otherwise,
/// so a map of a namespace a guest made, whose ids are the guest's own
/// choice, keeps its bytes.
pub(crate) fn id_map_view_at_open(
    candidate: bool,
    task: IdMapTask,
    relation: Option<crate::scheduler::user_namespaces::UserNamespaceRelation>,
) -> IdMapView {
    let own = candidate
        && match task {
            IdMapTask::OpenersOwn => true,
            IdMapTask::Other(_) => {
                relation == Some(crate::scheduler::user_namespaces::UserNamespaceRelation::Same)
            }
            IdMapTask::Unknown => false,
        };
    if own {
        IdMapView::ContainerOwn
    } else {
        IdMapView::Kernel
    }
}

pub(crate) fn maps_task_at(path: &Path, pid: i32, tid: i32) -> Option<BoundTask> {
    let normalized = normalize_observed_path(path)?;
    let path = normalized.to_str()?;
    ProcfsTask::parse(path, "maps")
        .or_else(|| ProcfsTask::parse(path, "smaps"))?
        .bound_to(pid, tid)
        .bound()
}

/// Which task holding a [`BoundTask`]'s numbers a per-process file belongs
/// to: for each number, how many tasks of the run have held it, the one
/// holding it now included (`InodePool::count_incarnation` in the global
/// tool). Linux reuses a pid once its last holder is gone, and Detcore
/// admits a task on a reused id (`Scheduler::forget_previous_process_exit`),
/// so a number alone does not name one task for the whole run; the number
/// and its incarnation do. 0 for an id no guest task has held (pid 1, the
/// namespace's init, when no guest holds it).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub(crate) struct TaskIncarnation {
    pub(crate) process: u32,
    pub(crate) thread: Option<u32>,
}

impl ProcfsTask {
    /// The task `path`, normalized, names for a per-process file called
    /// `filename`, if it names that file.
    fn parse(path: &str, filename: &str) -> Option<Self> {
        let relative = path.strip_prefix("/proc/")?;
        let components = relative.split('/').collect::<Vec<_>>();
        let name = |text: &str, caller: &str| {
            if text == caller {
                Some(TaskName::Caller)
            } else if is_numeric_id(text) {
                Some(TaskName::parse(text))
            } else {
                None
            }
        };
        match components.as_slice() {
            ["thread-self", candidate] if *candidate == filename => Some(Self {
                process: TaskName::Caller,
                thread: Some(TaskName::Caller),
            }),
            [process, candidate] if *candidate == filename => Some(Self {
                process: name(process, "self")?,
                thread: None,
            }),
            [process, "task", thread, candidate] if *candidate == filename => Some(Self {
                process: name(process, "self")?,
                thread: Some(name(thread, "")?),
            }),
            _ => None,
        }
    }

    /// This spelling with the caller's process `pid` and thread `tid` in
    /// place of `self` and `thread-self`, as Linux resolves them at lookup.
    fn bound_to(self, pid: i32, tid: i32) -> Self {
        let process = match self.process {
            TaskName::Caller => TaskName::Number(pid),
            other => other,
        };
        let thread = self.thread.map(|thread| match thread {
            TaskName::Caller => TaskName::Number(tid),
            other => other,
        });
        Self { process, thread }
    }

    /// The task this spelling names, by numbers, where the caller's process
    /// is `pid` and the caller `tid`; `None` for a spelling that names none.
    pub(crate) fn bound_for(self, pid: i32, tid: i32) -> Option<BoundTask> {
        self.bound_to(pid, tid).bound()
    }

    /// The one task this spelling names, by its number, where the caller's
    /// process is `pid` and the caller `tid`: the thread below `task/`, else
    /// the task at the top of `/proc` (a process's leader, or the thread a
    /// `/proc/<tid>` names). `None` for a spelling that names no task.
    pub(crate) fn described_task(self, pid: i32, tid: i32) -> Option<i32> {
        self.bound_to(pid, tid)
            .bound()
            .map(|task| task.thread.unwrap_or(task.process))
    }

    /// The task, once every name is a number; `None` while a name is the
    /// caller's, and for a spelling that names no task.
    fn bound(&self) -> Option<BoundTask> {
        let number = |name: TaskName| match name {
            TaskName::Number(number) => Some(number),
            TaskName::Caller | TaskName::Nothing => None,
        };
        Some(BoundTask {
            process: number(self.process)?,
            thread: match self.thread {
                Some(thread) => Some(number(thread)?),
                None => None,
            },
        })
    }
}

/// A per-process file Detcore renders, as its interned path names it: the
/// task it belongs to, the incarnation of that task's numbers when Detcore
/// bound it, and the file's name in the task's directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PerProcessName {
    pub(crate) task: BoundTask,
    pub(crate) incarnation: Option<TaskIncarnation>,
    pub(crate) filename: &'static str,
}

/// The interned names of the per-process files Detcore has rendered, by the
/// address and length of the path each was given (a prefix of one, such as
/// its parent directory, starts at the same address and is not that file).
static PER_PROCESS_NAMES_BY_PATH: std::sync::Mutex<
    std::collections::BTreeMap<(usize, usize), PerProcessName>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The interned path of a per-process file Detcore renders,
/// `/proc/<process>/<file>` or `/proc/<process>/task/<thread>/<file>`, for
/// one task identity (`incarnation`). Rendered files are named by
/// `&'static Path` throughout (the placeholder registry, descriptor links,
/// inode keys); each (path, identity) is given its own path, made once and
/// kept for the life of the tool process, so the path a descriptor holds
/// carries the identity of the
/// task its file belongs to ([`per_process_name`]), from which its inode
/// is numbered (`procfs_inode::rendered_inode`). Two tasks that held the
/// same pid have files with the same text but different paths. The table is
/// not pruned: a descriptor or directory of a reaped task can still name its
/// file, and a `&'static Path` cannot be taken back. It holds one path per
/// per-process file, task generations and spelling the guest named. A thread
/// group of N threads has N numbers that each name a `/proc/<n>` directory
/// (Linux keeps a non-leader thread's, unlisted), and each of those has a
/// `task` directory listing all N threads, so it can be named by up to N
/// process spellings and N² thread spellings (`/proc/<n>/task/<m>`): at most
/// `(N + N²) × PER_PROCESS_NAMES.len()` paths per group of task generations,
/// each a few dozen bytes, and only those the guest named.
fn per_process_path(
    task: BoundTask,
    filename: &'static str,
    incarnation: Option<TaskIncarnation>,
) -> &'static Path {
    type Key = (BoundTask, &'static str, Option<TaskIncarnation>);
    static PATHS: std::sync::Mutex<std::collections::BTreeMap<String, Vec<(Key, &'static str)>>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let text = match task.thread {
        Some(thread) => format!("/proc/{}/task/{thread}/{filename}", task.process),
        None => format!("/proc/{}/{filename}", task.process),
    };
    let key = (task, filename, incarnation);
    let mut paths = PATHS.lock().expect("per-process path table poisoned");
    let entries = paths.entry(text.clone()).or_default();
    if let Some(interned) = entries
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, interned)| *interned)
    {
        return Path::new(interned);
    }
    let leaked: &'static str = Box::leak(text.into_boxed_str());
    entries.push((key, leaked));
    PER_PROCESS_NAMES_BY_PATH
        .lock()
        .expect("per-process name table poisoned")
        .insert(
            (leaked.as_ptr() as usize, leaked.len()),
            PerProcessName {
                task,
                incarnation,
                filename,
            },
        );
    Path::new(leaked)
}

/// The per-process file a rendered path names, if Detcore gave it that path
/// ([`per_process_path`]).
pub(crate) fn per_process_name(path: &Path) -> Option<PerProcessName> {
    use std::os::unix::ffi::OsStrExt;
    PER_PROCESS_NAMES_BY_PATH
        .lock()
        .expect("per-process name table poisoned")
        .get(&(
            path.as_os_str().as_bytes().as_ptr() as usize,
            path.as_os_str().len(),
        ))
        .copied()
}

/// The name, within its task's directory, of the fdinfo of descriptor `fd`
/// (`fdinfo/<fd>`), which Detcore renders as a per-process file where the
/// guest's procfs is not the kernel's (package K slice K8-h): made once per
/// descriptor number and kept, as [`per_process_path`] keeps the paths it
/// names, so that a rendered fdinfo's path carries it like any per-process
/// file's name ([`PerProcessName::filename`]).
pub(crate) fn fdinfo_name(fd: i32) -> &'static str {
    static NAMES: std::sync::Mutex<BTreeMap<i32, &'static str>> =
        std::sync::Mutex::new(BTreeMap::new());
    let mut names = NAMES.lock().expect("fdinfo name table poisoned");
    names
        .entry(fd)
        .or_insert_with(|| Box::leak(format!("fdinfo/{fd}").into_boxed_str()))
}

/// The descriptor number a canonical fdinfo name holds, as Linux's
/// `name_to_int` accepts it: decimal digits with no leading zero (`0`
/// itself excepted) and no sign, at most `i32::MAX`. `None` for any other
/// name, which names no descriptor (`proc_lookupfd_common` fails it with
/// ENOENT).
fn canonical_descriptor_name(name: &str) -> Option<i32> {
    let canonical = !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_digit())
        && (name == "0" || !name.starts_with('0'));
    canonical.then(|| name.parse::<i32>().ok()).flatten()
}

/// Whether `path`, a rendered file's, is a per-process file's, which Linux
/// opens with the file operations of its `pid_entry` directly
/// (`proc_single_file_operations` and the like), not through `proc_reg`: it
/// has no `mmap` method, so a mapping is `ENODEV` as for a sysctl file, and
/// it belongs to its process's owner, not to global root.
pub(crate) fn rendered_path_is_per_process(path: &Path) -> bool {
    path.strip_prefix("/proc")
        .ok()
        .and_then(|rest| rest.components().next())
        .is_some_and(|first| first.as_os_str().to_str().is_some_and(is_numeric_id))
}

/// State for a procfs file whose volatile fields require normalization.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProcfsFile {
    kind: ProcfsKind,
    /// The task a per-process file Detcore renders belongs to
    /// ([`ProcfsFile::per_process_name`]), as its path named it; bound to
    /// numbers at open ([`ProcfsFile::bind_task`]).
    #[serde(default)]
    task: Option<ProcfsTask>,
    /// The identity of the task a per-process file belongs to
    /// ([`TaskIncarnation`]), learned from Detcore's process table when it
    /// was opened ([`ProcfsFile::set_task_incarnation`]).
    #[serde(default)]
    incarnation: Option<TaskIncarnation>,
    /// Independent of rendered per-process kinds: these bytes originate from
    /// an authenticated kernel object and retain its open-time mm.
    #[serde(default)]
    maps_target: Option<MapsTarget>,
    /// For a process's `maps` Detcore may render from the backend's memory
    /// map, the task its open found and the address space the file lists, the
    /// one that task held at the open, which was the opener's own
    /// ([`ProcfsFile::bind_memory_map`]). `None` where the open bound none;
    /// the file is then read from the kernel's, as before. For a process's
    /// `smaps` and `smaps_rollup` Detcore opened as rendered,
    /// the same; `None` there is a task of another process, or one that held
    /// no address space at the open (`Detcore::render_address_space_file`).
    #[serde(default)]
    memory_map: Option<memory_map::Binding>,
    /// Whether this `maps` file's snapshot was rendered from the backend's
    /// memory map ([`ProcfsFile::note_rendered_from_memory_map`]), so that
    /// the kernel's file was never read and its position is the one Detcore
    /// keeps there (`DetFd::procfs_keeps_kernel_position`).
    #[serde(default)]
    rendered_from_memory_map: bool,
    target_fd: Option<i32>,
    /// For an `fdinfo`, whose descriptor table its path names
    /// ([`FdinfoOwner`]); `None` for every other file.
    #[serde(default)]
    fdinfo_owner: Option<FdinfoOwner>,
    /// For an `fdinfo`, the task whose table it shows, bound at its open
    /// ([`ProcfsFile::bind_fdinfo_table`]); `None` where none was bound.
    #[serde(default)]
    fdinfo_table: Option<FdinfoTable>,
    bound_thread_identity: Option<(i32, i32, i32)>,
    /// For a thread's `stat` or `status` the kernel opened by
    /// `/proc/thread-self` (`ThreadStat`, `ThreadStatus`), the opener's
    /// task by Detcore's own identity, bound at the open with
    /// [`Self::bound_thread_identity`], whose numbers are the injected
    /// `getpid` and `gettid` answers, the opener's PID namespace's: in a
    /// nested namespace they name no task of Detcore's table, or another
    /// one. The task whose start the file shows
    /// ([`Self::kernel_stat_task`]). Positional in the global RPC's bincode
    /// (`ExecFdState`), at `GLOBAL_RPC_REVISION` 65.
    #[serde(default)]
    bound_thread_task: Option<DetTid>,
    /// For a process's `stat` opened by `/proc/self` (`Stat`), the process
    /// `self` named, bound at the open ([`Self::bind_opener_process`]): the
    /// opener's, or below a `/proc/self` directory the process that
    /// directory's open named. Linux resolves `self` at that lookup
    /// (`proc_self_get_link`, then `proc_pid_lookup`), so the file names that
    /// process whoever reads it first, a child that inherited the descriptor
    /// included: its start (field 22, [`Self::kernel_stat_task`]), pid
    /// (field 1, as numbered at the open) and parent (field 4, as it is at
    /// each read, [`Self::kernel_stat_parent`]) are that process's.
    /// Positional in the global RPC's bincode (`ExecFdState`), at
    /// `GLOBAL_RPC_REVISION` 65.
    #[serde(default)]
    bound_opener_process: Option<OpenerTask>,
    /// For a task's `schedstat`, the task it describes, found when it was
    /// opened ([`ProcfsFile::bind_schedstat_thread`]); `None` where none was.
    #[serde(default)]
    schedstat_thread: Option<DetTid>,
    #[serde(default)]
    timer_slack_identity: Option<(u64, u64)>,
    /// For a per-process file opened by a spelling of its task directory, the
    /// path `readlink` of its descriptor link gives, with the opener's
    /// `self` and `thread-self` resolved as the lookup resolved them
    /// ([`ProcfsFile::bind_link_name`]): the name of a file the backend keeps
    /// itself and does not name (`Detcore::readlink_own_descriptor_fact`).
    ///
    /// Never serialized, so the positional bincode encoding of every global
    /// RPC message that carries a `ProcfsFile` (`ExecFdState` in
    /// `PrepareExec` and `MarkPastFirstExecve`, through `ExecMapsFile` and
    /// `ExecProcfsRecord`) stays the one `GLOBAL_RPC_REVISION` names. Its
    /// only reader is the KVM route (`Detcore::reads_link_facts`), whose
    /// global RPC hands each message to the global state in memory
    /// (reverie-kvm's `send_rpc` calls `receive_rpc`), so the name crosses
    /// an exec there; a peer that encodes the message (an in-guest runtime,
    /// ptrace's debug round trip) never reads it.
    #[serde(skip)]
    link_name: Option<PathBuf>,
    /// For a process's `environ` Detcore opened as rendered, the number of
    /// the image whose strings Detcore recorded for the process at the open
    /// (`tool_global::ProcessAuxvTable::current_exec_strings`): Linux's open
    /// pins the process's memory map (`__mem_open`), so a read after the
    /// process has exec'd another image reads nothing
    /// (`Detcore::read_rendered_cmdline`). `None` where the open found no
    /// record. Never serialized, for the reason [`Self::link_name`] is not:
    /// only KVM renders an `environ`
    /// (`Detcore::serves_exec_strings`), and its global RPC hands an exec's
    /// descriptor state to the global state in memory.
    #[serde(skip)]
    exec_image: Option<u64>,
    /// Detcore renders this file without the backend opening it: the guest's
    /// descriptor is a placeholder and no kernel bytes exist to capture (see
    /// [`ProcfsFile::rendered_path`]).
    #[serde(default)]
    rendered: bool,
    /// The guest's number for each kernel process or thread number a
    /// process's `stat` or `status` holds, where the kernel numbers processes
    /// otherwise than Detcore (DBT; [`ProcfsFile::kernel_numbers_held`]).
    #[serde(default)]
    guest_numbers: Option<BTreeMap<i32, i32>>,
    /// For a process's `mountinfo` or `mounts` the kernel opened, whether it
    /// reads the kernel's view (its task's root had changed when it was
    /// opened) rather than the container mount table, pinned at the open, as
    /// Linux pins the task's root (`mounts_open_common`)
    /// ([`ProcfsFile::pin_mount_view`]). `None` where nothing pinned it.
    #[serde(default)]
    mount_view_kernel: Option<bool>,
    contents: Option<Vec<u8>>,
    /// Why this file's snapshot sanitize step refused, when it did
    /// (`Self::initialize`): the read path turns it into the named
    /// policy refusal (or, under `--allow-unsupported-syscalls`, an
    /// `EIO` for the guest) instead of serving the placeholder empty
    /// snapshot beside it. Never serialized for the reason
    /// [`Self::read_pos`] is not: a rebuilt description re-takes its
    /// snapshot and re-derives this.
    #[serde(skip)]
    sanitize_refusal: Option<String>,
    /// Why a capture of this file was refused for want of a rewind
    /// (`Detcore::drain_procfs`): the host cursor of the descriptor is left at
    /// the end of the file and cannot be put back, so every read through this
    /// description is refused again, by the same reason, instead of capturing
    /// nothing and reading as an empty file. Serialized, so that wherever the
    /// description is rebuilt it is still one that cannot be read.
    #[serde(default)]
    capture_refusal: Option<String>,
    offset: usize,
    /// For a file that follows its record's sequence
    /// ([`Self::follows_record_sequence`]), where the sequence is (Linux's
    /// `m->read_pos`) when it is elsewhere than the shared cursor (a
    /// positioned read, a traversal, a failed `show`); `None` where it is at
    /// the cursor ([`Self::sequence_position`]). It decides whether a read or
    /// a seek runs the record's `show` again
    /// ([`Self::drop_stale_task_snapshot`], [`Self::seek_task_record`]). Not
    /// serialized: a description rebuilt from its placeholder starts with
    /// `None` and no snapshot, so its next read renders; what carries it
    /// carries the whole [`ProcfsSequence`] (Detcore's global state, the exec
    /// handoff's `ExecProcfsRecord`). Where one tool
    /// process serves every guest (ptrace, KVM), every process that holds the
    /// description shares this state with the description itself. Where the
    /// tool runs in each guest process (DBT, SaBRe, LiteInst), a fork copies
    /// it with the rest of the tool's state, so from that fork on the state
    /// lives in Detcore's global state between operations
    /// ([`Self::sequence_is_shared`], [`ProcfsSequence`]).
    #[serde(skip)]
    read_pos: Option<usize>,
    /// For a file that follows its record's sequence, where the tool runs in
    /// each guest process: a fork has copied this description, so the
    /// sequence (the cursor, [`Self::read_pos`] and the buffered record)
    /// lives in Detcore's global state, keyed by the description's identity,
    /// and each read, positioned read and seek, in whichever process holds a
    /// copy, takes it from there first and stores it back after
    /// (`Detcore::take_procfs_sequence`), as Linux keeps it in the one
    /// `struct file` and `seq_file` every process shares
    /// (`ThreadState::share_procfs_sequences` marks it, before the fork).
    /// The same for a process's `uid_map` or `gid_map`, whose sequence is its
    /// iterator ([`Self::id_map_cursor`], [`Self::sequence`]).
    #[serde(default)]
    sequence_shared: bool,
    /// For a process's `uid_map` or `gid_map`: Linux's `seq_file` iterator
    /// for this description ([`seq_file::SeqCursor`]), apart from the file
    /// position, [`Self::offset`]. Every read and seek that traverses takes
    /// the map's records anew and runs the iterator over them
    /// (`Detcore::read_id_map`, `Detcore::seek_id_map`). Never serialized:
    /// an id map's description crosses no exec, and where a fork copies it
    /// where the tool runs in each guest process, the iterator travels as the
    /// record sequence the copies share ([`Self::sequence`]).
    #[serde(skip)]
    id_map_cursor: seq_file::SeqCursor,
    /// For a process's `uid_map` or `gid_map` that a fork copied, where the
    /// tool runs in each guest process, while its iterator was in the one
    /// state a shared record sequence cannot carry
    /// ([`seq_file::SeqCursor::shared_form`]): why every later read, seek and
    /// write of the description, in either process, is refused by name
    /// ([`Self::sanitize_refusal`]). Never serialized, as
    /// [`Self::id_map_cursor`] is not.
    #[serde(skip)]
    sequence_refusal: Option<String>,
}

/// The state of a per-process file's record sequence that Linux keeps in the
/// open file description, which every process that holds it shares: the
/// file's position (`f_pos`), where the sequence is (`m->read_pos`) and the
/// record its last `show` buffered. Where the tool runs in each guest process,
/// Detcore keeps it in its global state for a description a fork copied
/// (`ProcfsFile::sequence_is_shared`), and each operation takes it from
/// there and stores it back (`GlobalRequest::ProcfsSequence`,
/// `GlobalRequest::StoreProcfsSequence`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcfsSequence {
    offset: usize,
    read_pos: Option<usize>,
    contents: Option<Vec<u8>>,
}

impl ProcfsSequence {
    /// A sequence with these parts, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn for_test(offset: usize, read_pos: Option<usize>, contents: &[u8]) -> Self {
        Self {
            offset,
            read_pos,
            contents: Some(contents.to_vec()),
        }
    }
}

/// A non-mutating candidate for one sequential timer-slack read.
///
/// The snapshot and cursor are committed only after the guest-memory copy
/// succeeds. This mirrors seq_file: an `EFAULT` must leave both untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimerSlackReadPreview {
    pub(crate) bytes: Vec<u8>,
    snapshot: Vec<u8>,
    offset: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MountInfoSnapshot {
    pub(crate) rows: Vec<MountInfoRow>,
    pub(crate) mount_ids: BTreeMap<u64, u64>,
    pub(crate) devices: BTreeMap<u64, u64>,
    pub(crate) peer_groups: BTreeMap<u64, u64>,
    pub(crate) root_rewrites: BTreeMap<u64, Vec<u8>>,
    pub(crate) root_prefix_rewrites: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) mountpoint_prefix_rewrites: Vec<(Vec<u8>, Vec<u8>)>,
}

impl MountInfoSnapshot {
    /// Build namespace-local identities from one kernel snapshot.
    ///
    /// Visible mount IDs are assigned in row order before parent-only IDs.
    /// Thus a forward parent reference maps to the same identity as its later
    /// row, a self-parent stays self-parent, and a parent outside the visible
    /// snapshot still receives a stable distinct ID.  Mount and propagation
    /// IDs are intentionally scoped to this snapshot because Linux scopes both
    /// to a mount namespace; a run-global raw-ID pool can alias two namespaces.
    pub(crate) fn new(
        rows: Vec<MountInfoRow>,
        mount_id_order: &[u64],
        virtualize_metadata: bool,
        mut devices: BTreeMap<u64, u64>,
        rewrites: BTreeMap<u64, MountInfoRootRewrite>,
    ) -> Option<Self> {
        let visible_mount_order = rows.iter().map(|row| row.raw_mount_id).collect::<Vec<_>>();
        let visible_mounts = visible_mount_order
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        let supplied_mounts = mount_id_order
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        let rewrites_are_known = if mount_id_order.is_empty() {
            rewrites
                .keys()
                .all(|mount_id| visible_mounts.contains(mount_id))
        } else {
            rewrites
                .keys()
                .all(|mount_id| supplied_mounts.contains(mount_id))
        };
        if visible_mounts.len() != rows.len()
            || !rewrites_are_known
            || rewrites.values().any(|rewrite| {
                rewrite.deterministic_root.first() != Some(&b'/')
                    || rewrite
                        .deterministic_root
                        .iter()
                        .any(|byte| byte.is_ascii_control() || *byte == b' ')
                    || match (&rewrite.raw_root_prefix, &rewrite.deterministic_root_prefix) {
                        (None, None) => false,
                        (Some(raw), Some(deterministic)) => {
                            raw.first() != Some(&b'/')
                                || deterministic.first() != Some(&b'/')
                                || raw
                                    .iter()
                                    .any(|byte| *byte == b' ' || byte.is_ascii_control())
                                || deterministic
                                    .iter()
                                    .any(|byte| *byte == b' ' || byte.is_ascii_control())
                        }
                        _ => true,
                    }
                    || match (
                        &rewrite.raw_mountpoint_prefix,
                        &rewrite.deterministic_mountpoint_prefix,
                    ) {
                        (None, None) => false,
                        (Some(raw), Some(deterministic)) => {
                            raw.first() != Some(&b'/')
                                || deterministic.first() != Some(&b'/')
                                || raw
                                    .iter()
                                    .any(|byte| *byte == b' ' || byte.is_ascii_control())
                                || deterministic
                                    .iter()
                                    .any(|byte| *byte == b' ' || byte.is_ascii_control())
                        }
                        _ => true,
                    }
            })
        {
            return None;
        }

        let raw_devices = rows
            .iter()
            .map(|row| row.raw_device)
            .collect::<std::collections::BTreeSet<_>>();
        if virtualize_metadata {
            // The caller obtains these values from the same run-global
            // DevicePool used by stat/statx. Reading mountinfo therefore
            // intentionally pre-populates that pool in snapshot row order;
            // later metadata syscalls reuse the assigned identities. This is
            // a within-run consistency guarantee, not unconditional
            // cross-machine reproducibility: a different filesystem layout
            // can expose a different sequence of device equivalence classes.
            if devices.len() != raw_devices.len()
                || !raw_devices.iter().all(|raw| devices.contains_key(raw))
            {
                return None;
            }
        } else {
            // `--no-virtualize-metadata` promises native metadata. Keep the
            // kernel's device numbers so mountinfo agrees with stat/statx and
            // do not mutate the DevicePool as a hidden side effect.
            if !devices.is_empty() {
                return None;
            }
            devices = raw_devices.into_iter().map(|raw| (raw, raw)).collect();
        }

        let expected_mount_ids = rows
            .iter()
            .flat_map(|row| [row.raw_mount_id, row.raw_parent_id])
            .collect::<std::collections::BTreeSet<_>>();
        let derived_order = mountinfo_observation_order(&rows);
        let mount_ids = if mount_id_order.is_empty() {
            derived_order
                .into_iter()
                .enumerate()
                .map(|(index, raw)| (raw, index as u64 + 1))
                .collect()
        } else {
            if supplied_mounts.len() != mount_id_order.len()
                || !mount_ids_are_ordered_subset(&visible_mount_order, mount_id_order)
                || !expected_mount_ids
                    .iter()
                    .all(|raw| supplied_mounts.contains(raw))
            {
                return None;
            }
            mount_id_order
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, raw)| expected_mount_ids.contains(raw))
                .map(|(index, raw)| (raw, index as u64 + 1))
                .collect()
        };

        let mut peer_groups = BTreeMap::new();
        for row in &rows {
            for &raw in &row.raw_peer_groups {
                let next = peer_groups.len() as u64 + 1;
                peer_groups.entry(raw).or_insert(next);
            }
        }

        let root_rewrites = rewrites
            .iter()
            .filter(|(raw_mount_id, _)| visible_mounts.contains(raw_mount_id))
            .map(|(raw_mount_id, rewrite)| (*raw_mount_id, rewrite.deterministic_root.clone()))
            .collect();
        let mut root_prefix_rewrites = rewrites
            .values()
            .cloned()
            .filter_map(|rewrite| {
                rewrite
                    .raw_root_prefix
                    .zip(rewrite.deterministic_root_prefix)
            })
            .collect::<Vec<_>>();
        root_prefix_rewrites.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        let mut mountpoint_prefix_rewrites = rewrites
            .into_values()
            .filter_map(|rewrite| {
                rewrite
                    .raw_mountpoint_prefix
                    .zip(rewrite.deterministic_mountpoint_prefix)
            })
            .collect::<Vec<_>>();
        mountpoint_prefix_rewrites.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));

        Some(Self {
            rows,
            mount_ids,
            devices,
            peer_groups,
            root_rewrites,
            root_prefix_rewrites,
            mountpoint_prefix_rewrites,
        })
    }

    #[cfg(test)]
    pub(crate) fn canonical_mount_id(&self, raw_mount_id: u64) -> Option<u64> {
        self.mount_ids.get(&raw_mount_id).copied()
    }

    /// Replace this snapshot's positional mount IDs with run-global ones.
    ///
    /// `virtual_ids[i]` is the run-global ID of `raw_order[i]`, and `raw_order`
    /// must name exactly this snapshot's raw IDs. The positional numbering from
    /// [`Self::new`] only orders the entries for that request. Rendering uses
    /// the run-global numbers so mountinfo agrees with fdinfo and neither
    /// depends on rows the guest never observed. Returns false, leaving the
    /// snapshot unchanged, on a length, membership, or distinctness mismatch.
    pub(crate) fn use_run_mount_ids(&mut self, raw_order: &[u64], virtual_ids: &[u64]) -> bool {
        let mut distinct_raw = std::collections::BTreeSet::new();
        let mut distinct_virtual = std::collections::BTreeSet::new();
        if raw_order.len() != virtual_ids.len()
            || raw_order.len() != self.mount_ids.len()
            || !raw_order
                .iter()
                .all(|raw| self.mount_ids.contains_key(raw) && distinct_raw.insert(*raw))
            || !virtual_ids.iter().all(|id| distinct_virtual.insert(*id))
        {
            return false;
        }
        self.mount_ids = raw_order
            .iter()
            .copied()
            .zip(virtual_ids.iter().copied())
            .collect();
        true
    }

    /// Raw mount IDs in the order this view presents them to the guest: row
    /// IDs in row order, then parent-only IDs in row order.
    ///
    /// Unlike [`Self::raw_mount_id_order`], this never depends on the
    /// producer-captured namespace order, which can place a view's parent
    /// before or after its rows depending on mounts the guest cannot see. The
    /// run-global pool numbers unseen IDs in this order.
    pub(crate) fn raw_mount_id_observation_order(&self) -> Vec<u64> {
        mountinfo_observation_order(&self.rows)
    }

    /// Raw mount IDs in the canonical order assigned by this snapshot.
    ///
    /// When a captured order was supplied, this is that order restricted to
    /// the view, so it is used only to validate the view against the run's
    /// captured namespace, never to number it.
    pub(crate) fn raw_mount_id_order(&self) -> Vec<u64> {
        let mut ordered = self
            .mount_ids
            .iter()
            .map(|(raw, canonical)| (*canonical, *raw))
            .collect::<Vec<_>>();
        ordered.sort_unstable();
        ordered.into_iter().map(|(_, raw)| raw).collect()
    }
}

/// Row mount IDs in row order, then parent-only mount IDs in row order, each
/// raw ID once.
fn mountinfo_observation_order(rows: &[MountInfoRow]) -> Vec<u64> {
    let mut order = Vec::with_capacity(rows.len().saturating_mul(2));
    let mut seen = std::collections::BTreeSet::new();
    for row in rows {
        if seen.insert(row.raw_mount_id) {
            order.push(row.raw_mount_id);
        }
    }
    for row in rows {
        if seen.insert(row.raw_parent_id) {
            order.push(row.raw_parent_id);
        }
    }
    order
}

/// Guest-visible values used to normalize one procfs snapshot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProcfsSnapshotContext {
    /// The virtual uptime of the read that takes the snapshot, to the clock
    /// tick (centisecond), which `/proc/uptime` prints and `/proc/stat`'s
    /// CPU columns count in whole seconds.
    pub(crate) virtual_uptime: crate::syscalls::sysinfo::VirtualUptime,
    /// The start time (field 22) of the task a `stat` the kernel opened
    /// describes (`ProcfsFile::kernel_stat_task`), in clock ticks since the
    /// virtual boot (`Detcore::stat_start_ticks`): the start Detcore renders
    /// for the same task where it opens the file itself, or `Err` naming why
    /// Detcore cannot name that task, which refuses the snapshot by name.
    /// Present only for such a snapshot.
    pub(crate) kernel_stat_start_ticks: Option<Result<u64, String>>,
    /// The parent (field 4) of the task a `stat` the kernel opened by
    /// `/proc/self` or `/proc/thread-self` describes, where the reader is not
    /// of that task's process (`ProcfsFile::kernel_stat_parent`): the task's
    /// current parent, as the kernel took it from its `real_parent` at this
    /// read, numbered as the task's own `getppid` would answer now
    /// (`Detcore::kernel_stat_parent`), or `Err` naming why Detcore cannot
    /// number it, which refuses the snapshot by name. `None` where the reader
    /// is of that process, whose own parent at this read is `virtual_ppid`.
    pub(crate) kernel_stat_parent: Option<Result<i32, String>>,
    /// `/proc/stat` `btime`: the boot instant, independent of elapsed time.
    /// Present only for snapshots that render it (see `needs_boot_time`), so
    /// an unrepresentable boot instant refuses `/proc/stat` alone.
    pub(crate) virtual_boot_time_seconds: Option<i64>,
    pub(crate) virtual_realtime_seconds: i64,
    pub(crate) virtual_pid: i32,
    pub(crate) virtual_ppid: i32,
    pub(crate) virtual_pty_count: usize,
    pub(crate) fdinfo_identity: Option<(u64, i32, u64, u64)>,
    /// Raw `(device, inode)` -> determinized `(device, inode)` for every backed
    /// mapping in a `maps`/`smaps` snapshot.
    ///
    /// ⚠️ BUILT BY THE CALLER, NEVER HERE. The sanitizers in this module are
    /// pure functions of content and have no guest handle, so they cannot reach
    /// the global `InodePool`/`DevicePool`. Minting an identity locally would
    /// make the maps column stable and STILL DISAGREE with `stat` -- determin-
    /// istic, reproducible and wrong. The caller determinizes through the same
    /// `determinize_inode`/`determinize_device` that `determinize_stat` uses,
    /// exactly as `fdinfo_identity` above is built, and this table is only a
    /// lookup for rendering.
    pub(crate) mapping_identities: BTreeMap<(u64, u64), (u64, u64)>,
    pub(crate) mountinfo: Option<MountInfoSnapshot>,
    pub(crate) random_uuid: Option<[u8; 16]>,
    /// `/proc/cpuinfo` rendered from the table Detcore answers the guest's
    /// CPUID instruction from, when it does, so that the file describes that
    /// virtual CPU rather than the host's
    /// (<https://github.com/rrnewton/hermit/issues/4161>). Built by the caller
    /// from `Detcore::virtual_cpuid`, the instruction's own source.
    pub(crate) virtual_cpuinfo: Option<Vec<u8>>,
    /// A task's `arch_status` rendered from the same table
    /// (`InterceptedCpuid::arch_status`), where the session renders
    /// `/proc/cpuinfo`: for an `arch_status` Detcore opened as rendered, and
    /// for one the kernel opened, whose AVX-512 line would otherwise describe
    /// the host's CPU. Built by the caller.
    pub(crate) virtual_arch_status: Option<Vec<u8>>,
    /// The machine the fixed files describe.
    pub(crate) machine: MachineDescription,
    /// For a task's `schedstat`, its runtime, where it is a thread of the
    /// reader's own process; built by the caller from the reader's CPU
    /// accounting (`Detcore::same_process_task_runtime`).
    pub(crate) schedstat_runtime: Option<LogicalTime>,
    /// For a status snapshot, the guest's own signal mask that the thread it
    /// describes published while Detcore holds that thread under a private
    /// blocking mask (`Scheduler::published_guest_sigmask`): reported as
    /// `SigBlk` in place of the kernel's, which is Detcore's private mask
    /// (Codex review of R2b-2 stage 2, P2;
    /// https://github.com/rrnewton/hermit/issues/4273). Built by the caller.
    pub(crate) published_sigblk: Option<u64>,
    /// For a status snapshot under the in-guest delivery gate
    /// (`Config::in_guest_signal_delivery`; A5 step 3c.1d, design D37):
    /// leave out of `SigPnd` and `ShdPnd` the pending ignored signals that
    /// the thread's guest mask (`published_sigblk`, or the snapshot's own
    /// `SigBlk` when none was published) does not block, which Linux
    /// discarded when they were sent, though the in-guest runtime's mask
    /// holds them (`ignored_signals::hidden_from_status`). False keeps both
    /// fields as the kernel rendered them, as before.
    pub(crate) status_hides_ignored: bool,
    /// For a status snapshot under the in-guest delivery gate (A5 step 3c.1e
    /// A, D37's held masks): the ignored signals the thread keeps pending in
    /// its private and its shared queue from a masked call's entry while that
    /// call's temporary mask is published (`SigPnd_entry ∩ I ∩ own`,
    /// `ShdPnd_entry ∩ I ∩ own`). Linux keeps them, though the temporary mask
    /// does not block them, so each stays in its own queue's field
    /// (`hidden_from_status` with the published mask and that queue's held
    /// mask); one in the other queue, sent during the call, was discarded and
    /// is hidden. `(0, 0)` with no publication in force, and with the gate off.
    pub(crate) status_held_ignored: (u64, u64),
    /// For a status snapshot under `--virtual-cpus`, the CPU affinity of the
    /// thread it describes (`Scheduler::cpu_affinity`), reported as
    /// `Cpus_allowed` and `Cpus_allowed_list`. `None` reports Hermit's
    /// historical single CPU. Built by the caller.
    pub(crate) cpus_allowed: Option<CpuSet>,
    /// For `/proc/locks`, which of the kernel's rows, in order, the guest
    /// owns (`locks::guest_lock_rows`); the others are dropped before the
    /// sanitizer numbers identities. Built by the caller, which asks
    /// Detcore's global state. `None` keeps every row, which only a snapshot
    /// whose rows do not parse (refused whole by the sanitizer) or a unit
    /// test gives.
    pub(crate) lock_rows_kept: Option<Vec<bool>>,
    /// For a process's `stat` Detcore opened as rendered, the task's facts,
    /// its name and what the reader adds to them (`procfs::task_stat`).
    /// Built by the caller, which asks Detcore's global state.
    pub(crate) task_stat: Option<task_stat::TaskStat>,
    /// For a task's `status` Detcore opened as rendered, the task's facts
    /// and what the reader's queries answered (`procfs::task_status`, package
    /// K item 2b slice 2b-2). Built by the caller.
    pub(crate) task_status: Option<task_status::TaskStatus>,
    /// For a descriptor's fdinfo Detcore opened as rendered, its text
    /// (`procfs::fdinfo::render`). Built by the caller, from the descriptor's
    /// state at this read (`Detcore::render_own_fdinfo`).
    pub(crate) fdinfo_rendering: Option<Vec<u8>>,
    /// For a descriptor's fdinfo the kernel printed with `lock:` lines, what
    /// those lines show in place of the host's values ([`FdinfoLockLines`]).
    /// Built by the caller, which asks Detcore's global state. `None` refuses
    /// any lock line by name, which only a snapshot without the caller's
    /// account of them, or a unit test, gives.
    pub(crate) fdinfo_locks: Option<FdinfoLockLines>,
}

/// What the `lock:` lines of a descriptor's fdinfo the kernel printed show
/// to the guest. The kernel lists the locks held through the descriptor's
/// open file description, in an order the guest's own calls decide
/// (`show_fd_locks` in fs/locks.c), and the sanitizer keeps each line and
/// that order, with three host values replaced: the owner (`owners`), the
/// device (`device`) and the inode (the fdinfo's own virtual inode, which
/// every line names: `__show_fd_locks` lists only locks taken through this
/// description, so on its file). Of those it lists only the ones the shown
/// table or the description owns, skipping a lock whose `flc_owner` is
/// neither the shown task's `files_struct` nor the file: every OFD lock,
/// flock and lease, and only the POSIX locks the shown table took. So a
/// fdinfo's POSIX lines are its table's, which is why only a fdinfo of the
/// reader's own table is accounted for (`Detcore::kernel_fdinfo_locks`).
///
/// ⚠️ BUILT BY THE CALLER, NEVER HERE, as `ProcfsSnapshotContext::
/// mapping_identities` is: the owners come from Detcore's lock ledger, its
/// flock model and its process table (`LockLedger::fdinfo_owners`), and the
/// device from the pool `stat` determinizes devices through
/// (`Detcore::lock_line_device`), none of which a pure sanitizer can reach.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FdinfoLockLines {
    /// The kernel's `lock:` lines the caller decided on, in order
    /// (`locks::fdinfo_lock_rows` of the same snapshot): the sanitizer serves
    /// owners only for exactly these lines.
    pub(crate) rows: Vec<locks::LockRowFacts>,
    /// The owner each line shows, in order, or why Detcore cannot serve the
    /// lines, for which the read is refused by name.
    pub(crate) owners: Result<Vec<i64>, String>,
    /// The device major and minor every line's object shows: the file's
    /// device as the guest's `stat` numbers it.
    pub(crate) device: (u32, u32),
}

impl ProcfsFile {
    /// Whether taking this file's snapshot cannot wait interruptibly in the
    /// kernel: signal phase 1 admits reads of these from a process that
    /// handles SIGALRM (`sigalrm_phase1`). Exactly the kinds the phase's 6
    /// target cells read after installing their handler; their capture takes
    /// no interruptible lock (other kinds, such as the RTC files, do).
    pub(crate) fn capture_cannot_wait(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::Uptime
                | ProcfsKind::SystemStat
                | ProcfsKind::Fixed(FixedProcfsFile::Interrupts | FixedProcfsFile::Softirqs)
                | ProcfsKind::ProcessStat
                | ProcfsKind::ProcessStatus
                | ProcfsKind::TaskSchedstat
                | ProcfsKind::BlockStat
        )
    }

    /// Recognizes procfs files that contain observed volatile fields.
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        let path = normalize_observed_path(path)?;
        let path_text = path.to_str()?;
        let target_fd = parse_fdinfo_target(path_text);
        let kind = match path_text {
            other if let Some(file) = FixedProcfsFile::from_path(other) => ProcfsKind::Fixed(file),
            "/proc/self/stat" => ProcfsKind::Stat,
            "/proc/self/status" => ProcfsKind::Status,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-964): Review the thread-self aliases.
            "/proc/thread-self/stat" => ProcfsKind::ThreadStat,
            "/proc/thread-self/status" => ProcfsKind::ThreadStatus,
            "/proc/self/statm" | "/proc/thread-self/statm" => ProcfsKind::Statm,
            other if is_process_file_path(other, "stat") => ProcfsKind::ProcessStat,
            other if is_process_file_path(other, "statm") => ProcfsKind::Statm,
            other if is_process_file_path(other, "status") => ProcfsKind::ProcessStatus,
            other if let Some(target) = parse_timer_slack_target(other) => {
                ProcfsKind::TimerSlack(target)
            }
            "/proc/cpuinfo" => ProcfsKind::Cpuinfo,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-861): Review deterministic kernel I/O accounting.
            "/proc/diskstats" => ProcfsKind::Diskstats,
            "/proc/uptime" => ProcfsKind::Uptime,
            "/proc/stat" => ProcfsKind::SystemStat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-873): Review deterministic kernel pseudo-file snapshots.
            other if is_process_file_path(other, "mountinfo") => ProcfsKind::Mountinfo,
            "/proc/mounts" => ProcfsKind::ProcessMounts,
            other if is_process_file_path(other, "mounts") => ProcfsKind::ProcessMounts,
            "/proc/sys/kernel/random/uuid" => ProcfsKind::RandomUuid,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-927): Review host-global PTY count normalization.
            "/proc/sys/kernel/pty/nr" => ProcfsKind::PtyNr,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-866): Review host-global socket counter normalization.
            "/proc/net/sockstat" => ProcfsKind::Sockstat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-958): Review host-global uevent sequence normalization.
            "/sys/kernel/uevent_seqnum" => ProcfsKind::UeventSeqnum,
            other if let Some(set) = CpuFileSet::of_list(other) => ProcfsKind::CpuList(set),
            other if let Some(set) = CpuFileSet::of_mask(other) => ProcfsKind::CpuMask(set),
            other if let Some(file) = CpuConstantFile::from_path(other) => {
                ProcfsKind::CpuConstant(file)
            }
            // In run mode no lookup reaches a node file — the directory
            // itself is absent (is_absent_cpu_entry). These kinds serve
            // record mode, which leaves sysfs lookups alone by design, so
            // a recording's node accounting is sanitized and stable.
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-939): Review NUMA node VM accounting normalization.
            other if is_node_vmstat_path(other) => ProcfsKind::NodeVmstat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-928): Review per-process host scheduler normalization.
            other if is_process_file_path(other, "sched") => ProcfsKind::SelfSched,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-931): Review fdinfo backing-identity normalization.
            _ if target_fd.is_some() => ProcfsKind::Fdinfo,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-937): Review smaps rollup accounting normalization.
            other if is_process_file_path(other, "smaps_rollup") => ProcfsKind::SmapsRollup,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-944): Review AVX-512 elapsed-time normalization.
            other if is_process_file_path(other, "arch_status") => ProcfsKind::ArchStatus,
            other if is_process_file_path(other, "cgroup") => ProcfsKind::ProcessCgroup,
            other if is_process_file_path(other, "auxv") => ProcfsKind::ProcessAuxv,
            other if is_process_file_path(other, "cmdline") => ProcfsKind::ProcessCmdline,
            other if is_process_file_path(other, "environ") => ProcfsKind::ProcessEnviron,
            other if is_process_file_path(other, "comm") => ProcfsKind::ProcessComm,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-949): Review per-mapping memory accounting normalization.
            other if is_process_file_path(other, "smaps") => ProcfsKind::Smaps,
            other if is_process_file_path(other, "maps") => ProcfsKind::Maps,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-903): Review host pressure accounting normalization.
            "/proc/pressure/cpu" | "/proc/pressure/io" | "/proc/pressure/memory" => {
                ProcfsKind::Pressure
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-922): Review per-process host scheduler normalization.
            other if ProcfsTask::parse(other, "schedstat").is_some() => ProcfsKind::TaskSchedstat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-909): Review softnet counter normalization.
            "/proc/net/softnet_stat" => ProcfsKind::SoftnetStat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-865): Review deterministic NUMA and hwmon snapshots.
            other if is_numa_node_file(other, "meminfo") => ProcfsKind::NodeMeminfo,
            other if is_numa_node_file(other, "numastat") => ProcfsKind::NodeNumastat,
            other if is_hwmon_input_file(other) => ProcfsKind::HwmonInput,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-916): Review live protocol allocation counter normalization.
            "/proc/net/protocols" => ProcfsKind::Protocols,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-926): Review kernel lock identity normalization.
            "/proc/locks" => ProcfsKind::Locks,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-969): Review Btrfs reserved-byte normalization.
            other if is_btrfs_bytes_reserved_path(Path::new(other)) => {
                ProcfsKind::BtrfsBytesReserved
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-917): Review host RTC normalization.
            "/proc/driver/rtc" => ProcfsKind::Rtc,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-961): Review proc netlink identity normalization.
            "/proc/net/netlink" => ProcfsKind::NetlinkSockets,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-966): Review Btrfs commit telemetry normalization.
            _ if is_btrfs_commit_stats_path(&path) => ProcfsKind::BtrfsCommitStats,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-967): Review Unix socket identity normalization.
            "/proc/net/unix" => ProcfsKind::UnixSockets,
            "/proc/net/tcp" | "/proc/net/tcp6" | "/proc/net/udp" | "/proc/net/udp6" => {
                ProcfsKind::InetSockets
            }
            other if let Some(module) = module_refcnt_name(Path::new(other)) => {
                ProcfsKind::ModuleRefcnt(module)
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            other if is_cpufreq_policy_value_path(Path::new(other)) => ProcfsKind::ScalingCurFreq,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-950): Review ACPI CPPC feedback normalization.
            other if is_cppc_feedback_path(Path::new(other)) => ProcfsKind::CppcFeedback,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-932): Review average-frequency snapshot normalization.
            other if is_process_file_path(other, "io") => ProcfsKind::ProcessIo,
            other if is_block_stat_path(other) => ProcfsKind::BlockStat,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-971): Review Btrfs pinned-space normalization.
            other if is_btrfs_bytes_pinned_path(Path::new(other)) => ProcfsKind::BtrfsBytesPinned,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-935): Review cpuidle counter normalization.
            other if is_cpuidle_counter_path(Path::new(other)) => ProcfsKind::CpuidleCounter,
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-941): Review transparent-hugepage counter normalization.
            other if is_thp_counter_path(Path::new(other)) => ProcfsKind::ThpCounter,
            // TODO-HUMAN-REVIEW(PR-963): Review sysfs RTC clock normalization.
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-960): Review per-CPU host interrupt normalization.
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-957): Review Btrfs reservation normalization.
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-956): Review host block queue-depth normalization.
            _ if is_block_inflight_path(&path) => ProcfsKind::BlockInflight,
            _ if is_btrfs_bytes_may_use_path(&path) => ProcfsKind::BtrfsBytesMayUse,
            _ if is_irq_per_cpu_count_path(&path) => ProcfsKind::IrqPerCpuCount,
            other if let Some(map) = IdMapFile::of_path(other) => {
                ProcfsKind::IdMap(map, IdMapView::Kernel)
            }
            _ => sysfs_rtc_kind(&path)?,
        };
        // `/proc/mounts` is Linux's link to the caller's `self/mounts`.
        let task_path = match path_text {
            "/proc/mounts" => "/proc/self/mounts",
            other => other,
        };
        let task = Self::per_process_name_of(&kind)
            .and_then(|filename| ProcfsTask::parse(task_path, filename));
        let mut file = Self::of_kind(kind, task, target_fd);
        file.fdinfo_owner = target_fd.and_then(|_| parse_fdinfo_owner(path_text));
        Some(file)
    }

    /// A device's NUMA attribute the kernel opened, which reads `file`'s
    /// contents ([`ProcfsKind::DeviceNode`]).
    pub(crate) fn device_node(file: DeviceNodeFile) -> Self {
        Self::of_kind(ProcfsKind::DeviceNode(file), None, None)
    }

    /// A file of `kind`, of the task `task` names and, for an `fdinfo`, of
    /// the descriptor `target_fd`, as yet unopened.
    fn of_kind(kind: ProcfsKind, task: Option<ProcfsTask>, target_fd: Option<i32>) -> Self {
        Self {
            kind,
            task,
            incarnation: None,
            maps_target: None,
            memory_map: None,
            rendered_from_memory_map: false,
            target_fd,
            fdinfo_owner: None,
            fdinfo_table: None,
            bound_thread_identity: None,
            bound_thread_task: None,
            bound_opener_process: None,
            schedstat_thread: None,
            timer_slack_identity: None,
            link_name: None,
            exec_image: None,
            rendered: false,
            guest_numbers: None,
            mount_view_kernel: None,
            contents: None,
            sanitize_refusal: None,
            capture_refusal: None,
            offset: 0,
            read_pos: None,
            sequence_shared: false,
            id_map_cursor: seq_file::SeqCursor::default(),
            sequence_refusal: None,
        }
    }

    /// The path within procfs of a file whose every byte Detcore renders from
    /// its own state, so that Detcore decides that it exists and what it
    /// holds on every backend instead of the backend's `open`
    /// (<https://github.com/rrnewton/hermit/issues/4213>). `None` for the files
    /// whose bytes come from the kernel.
    ///
    /// `/proc/cpuinfo` is one only in a session that renders it (`files`),
    /// and always once Detcore opened it so.
    ///
    /// A per-process file ([`Self::per_process_name`]) is one once its path
    /// names its task by number ([`Self::bind_task`]); its path is then the
    /// task's, `/proc/<pid>/<file>` or `/proc/<pid>/task/<tid>/<file>`, as
    /// Linux names the file in descriptor links.
    pub(crate) fn rendered_path(&self, files: RenderedFiles) -> Option<&'static Path> {
        self.rendered_path_where(RenderedFiles {
            cpuinfo: self.rendered || files.cpuinfo,
            mounts: self.rendered || files.mounts,
            locks: self.rendered || files.locks,
            address_space: self.rendered || files.address_space,
            maps: self.rendered || files.maps,
        })
    }

    /// The path of this file where the reads of a descriptor open on it are
    /// served from Detcore's rendering ([`Self::rendered_path`]), whichever
    /// opened it. A per-process file only once Detcore opened it as rendered:
    /// one the kernel opened (under record and replay, after `chroot`, in a
    /// nested PID namespace, through `..`) keeps the kernel's bytes, sanitized,
    /// as before per-process files were rendered.
    pub(crate) fn served_rendered_path(&self, files: RenderedFiles) -> Option<&'static Path> {
        if self.task.is_some() && !self.rendered {
            return None;
        }
        self.rendered_path(files)
    }

    /// The name of a per-process file Detcore renders, as it appears in a
    /// process's and a thread's directory: one whose bytes depend on no
    /// kernel object, so Detcore decides that it exists, from its own process
    /// table, and what it holds, on every backend
    /// (<https://github.com/rrnewton/hermit/issues/4213>).
    pub(crate) fn per_process_name(&self) -> Option<&'static str> {
        self.task?;
        match self.kind {
            // Detcore's fdinfo of a descriptor, which only the rendering
            // path binds to a task ([`Self::rendered_fdinfo_at`]).
            ProcfsKind::Fdinfo => self.target_fd.map(fdinfo_name),
            ref kind => Self::per_process_name_of(kind),
        }
    }

    /// The descriptor fdinfo at `path`, `/proc/<pid>[/task/<tid>]/fdinfo/<fd>`
    /// (with `self` and `thread-self`), as a per-process file Detcore renders
    /// (package K slice K8-h): the task its path names, for the caller to
    /// bind, and the descriptor, named canonically as Linux's lookup requires
    /// ([`canonical_descriptor_name`]). [`Self::from_path`] keeps an fdinfo
    /// bound to no task, so that every descriptor the kernel opens is
    /// classified and sanitized as before; only where Detcore renders fdinfo
    /// does it build the file here (`Detcore::rendered_procfs_at`). `None`
    /// for any other path.
    pub(crate) fn rendered_fdinfo_at(path: &Path) -> Option<Self> {
        let normalized = normalize_observed_path(path)?;
        let text = normalized.to_str()?;
        let (directory, name) = text.rsplit_once('/')?;
        let fd = canonical_descriptor_name(name)?;
        let task = ProcfsTask::parse(directory, "fdinfo")?;
        let mut file = Self::from_path(&normalized)?;
        if file.kind != ProcfsKind::Fdinfo || file.target_fd != Some(fd) {
            return None;
        }
        file.task = Some(task);
        Some(file)
    }

    /// Whether this is a descriptor's fdinfo, by any spelling.
    pub(crate) fn is_fdinfo(&self) -> bool {
        self.kind == ProcfsKind::Fdinfo
    }

    /// The descriptor an fdinfo describes, for a rendered one.
    pub(crate) fn rendered_fdinfo_target(&self) -> Option<i32> {
        (self.is_fdinfo() && self.task.is_some())
            .then_some(self.target_fd)
            .flatten()
    }

    /// The per-process files Detcore renders, by their name in a process's
    /// directory. Every spelling of a process's `stat` names one file: the
    /// caller's `/proc/self/stat` and `/proc/thread-self/stat`, which the
    /// kernel's file is sanitized as when the kernel opens it (`Stat`,
    /// `ThreadStat`), are the `stat` of the task they bind to.
    fn per_process_name_of(kind: &ProcfsKind) -> Option<&'static str> {
        let kind = match kind {
            ProcfsKind::Stat | ProcfsKind::ThreadStat => &ProcfsKind::ProcessStat,
            ProcfsKind::Status | ProcfsKind::ThreadStatus => &ProcfsKind::ProcessStatus,
            other => other,
        };
        Self::PER_PROCESS_KINDS
            .iter()
            .find(|(candidate, _)| candidate == kind)
            .map(|(_, name)| *name)
    }

    /// The per-process files Detcore renders, and their names. `mountinfo`
    /// and `mounts` only in a session with a container mount table
    /// ([`RenderedFiles::mounts`]), `arch_status` only in a session that
    /// renders `/proc/cpuinfo` ([`RenderedFiles::cpuinfo`]), and `smaps`
    /// and `smaps_rollup` only where the guest's procfs is not the kernel's
    /// ([`RenderedFiles::address_space`]). A name's index
    /// numbers its files' inodes (`procfs_inode::per_process_inode`), so a new
    /// name goes last. A task's `status` (package K item 2b slice 2b-2) is
    /// rendered only where Detcore renders it
    /// (`Detcore::kernel_serves_every_status`, `kept_by_kernel`); every
    /// other open of one stays the kernel's. So is a process's `environ`
    /// (package K item 2b slice 2b-3: `Detcore::kernel_serves_every_environ`).
    const PER_PROCESS_KINDS: [(ProcfsKind, &'static str); 15] = [
        (ProcfsKind::ProcessCgroup, "cgroup"),
        (ProcfsKind::ProcessAuxv, "auxv"),
        (ProcfsKind::Mountinfo, "mountinfo"),
        (ProcfsKind::ProcessMounts, "mounts"),
        (ProcfsKind::ProcessCmdline, "cmdline"),
        (ProcfsKind::ProcessStat, "stat"),
        (ProcfsKind::ProcessComm, "comm"),
        (ProcfsKind::Statm, "statm"),
        (ProcfsKind::ProcessIo, "io"),
        (ProcfsKind::ArchStatus, "arch_status"),
        (ProcfsKind::Smaps, "smaps"),
        (ProcfsKind::SmapsRollup, "smaps_rollup"),
        (ProcfsKind::ProcessStatus, "status"),
        (ProcfsKind::ProcessEnviron, "environ"),
        (ProcfsKind::Maps, "maps"),
    ];

    /// The names of the per-process files Detcore renders.
    pub(crate) const PER_PROCESS_NAMES: [&'static str; 15] = [
        "cgroup",
        "auxv",
        "mountinfo",
        "mounts",
        "cmdline",
        "stat",
        "comm",
        "statm",
        "io",
        "arch_status",
        "smaps",
        "smaps_rollup",
        "status",
        "environ",
        "maps",
    ];

    /// Pin which view of the mounts this kernel-opened `mountinfo` or `mounts`
    /// reads: the kernel's (`kernel`, its task's root had changed when it was
    /// opened) or the container mount table. Linux takes the task's root at
    /// the open, so a later `chroot` changes nothing an open file reads.
    pub(crate) fn pin_mount_view(&mut self, kernel: bool) {
        self.mount_view_kernel = Some(kernel);
    }

    /// The view [`Self::pin_mount_view`] pinned, if any.
    pub(crate) fn pinned_mount_view(&self) -> Option<bool> {
        self.mount_view_kernel
    }

    /// Which rendering of the container mount table this file is, if it is
    /// one: a process's `mountinfo` or its `mounts`.
    pub(crate) fn mount_table_rendering(&self) -> Option<MountTableRendering> {
        match self.kind {
            ProcfsKind::Mountinfo => Some(MountTableRendering::Mountinfo),
            ProcfsKind::ProcessMounts => Some(MountTableRendering::Mounts),
            _ => None,
        }
    }

    /// Whether a descriptor the kernel opened on this file (under record and
    /// replay, after `chroot`, through `..`) is classified as this file, so
    /// that Detcore serves its bytes sanitized: every file but a process's
    /// `auxv`, whose bytes Detcore takes only from the guest's own stack, and
    /// which a descriptor the kernel opened keeps reading from the kernel, as
    /// before Detcore rendered it.
    ///
    /// Nor a process's `cmdline`, which Linux reads from the process's memory
    /// at every read: a descriptor the kernel opened keeps reading the
    /// kernel's file, as before Detcore rendered it.
    ///
    /// A process's `stat` the kernel opened is classified, and sanitized, as
    /// before Detcore rendered it.
    ///
    /// Nor a task's `comm`, which Detcore renders only from its record where
    /// that is the name's source: a descriptor the kernel opened (on ptrace
    /// and DBT every one, on KVM another process's) keeps the kernel's file,
    /// unclassified, as before Detcore rendered it.
    pub(crate) fn kernel_served(&self) -> bool {
        !self.is_plain_process_file() && !self.is_task_comm()
    }

    /// How Detcore classifies a file the kernel opened at `path`, on a
    /// machine of `cpus` virtual CPUs: as [`Self::from_path`] does, except a
    /// per-process file the kernel serves ([`Self::kernel_served`]) and a
    /// file of a CPU the machine does not have ([`Self::exists_on`]), which
    /// stay the kernel's.
    pub(crate) fn of_kernel_open(path: &Path, cpus: u32) -> Option<Self> {
        Self::from_path(path)
            .filter(Self::kernel_served)
            .filter(|file| file.exists_on(cpus))
    }

    /// Whether a machine of `cpus` virtual CPUs has this file: false only for
    /// a file in the directory of a CPU numbered `cpus` or more, which the
    /// listing leaves out ([`is_absent_cpu_entry`]).
    fn exists_on(&self, cpus: u32) -> bool {
        let cpu = match &self.kind {
            ProcfsKind::CpuList(set) | ProcfsKind::CpuMask(set) => set.cpu(),
            ProcfsKind::CpuConstant(file) => file.cpu(),
            _ => None,
        };
        cpu.is_none_or(|cpu| cpu < cpus)
    }

    /// Whether this is a per-process file Linux serves with a plain `read`
    /// and `generic_file_llseek` on size 0, not a `seq_file`: a process's
    /// `auxv` (`auxv_read`), `cmdline` (`proc_pid_cmdline_read`) and
    /// `environ` (`environ_read`).
    fn is_plain_process_file(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::ProcessAuxv | ProcfsKind::ProcessCmdline | ProcfsKind::ProcessEnviron
        )
    }

    /// Whether this is a per-process file whose `show` Linux runs when it is
    /// read (`single_open`: the first read, a rewind, a read at another
    /// position), which finds its task again: a process's `cgroup`. Not
    /// `auxv`, whose snapshot Linux takes at the open (`auxv_open` pins the
    /// memory map, and `auxv_read` reads its `saved_auxv`).
    ///
    /// Nor `mountinfo` or `mounts`, whose open takes the task's mount
    /// namespace and root (`mounts_open_common`) and whose reads show that
    /// namespace whatever became of the task since.
    ///
    /// Nor `cmdline`, whose every read reads the process's memory again
    /// ([`Self::renders_at_every_read`]).
    ///
    /// Nor `smaps` and `smaps_rollup`, whose snapshot Detcore
    /// takes at the first read and keeps, whether it renders the file
    /// (package K slice N4) or the kernel opened it, so that every backend
    /// serves them alike ([`Self::lists_address_space`]).
    ///
    /// Nor a task's `status` the kernel opened, which keeps the snapshot it
    /// had before Detcore rendered any (package K item 2b slice 2b-2); one
    /// Detcore opened as rendered shows at each read, as Linux's does.
    pub(crate) fn shows_at_read(&self) -> bool {
        self.per_process_name().is_some()
            && !self.is_plain_process_file()
            && self.mount_table_rendering().is_none()
            && !self.lists_rendered_address_space()
            && (self.rendered || !self.is_task_status())
    }

    /// Whether this is a process's `smaps` or `smaps_rollup`,
    /// the per-process files Detcore renders from the backend's memory map
    /// where it renders them (`RenderedFiles::address_space`).
    pub(crate) fn lists_rendered_address_space(&self) -> bool {
        self.address_space_file().is_some()
    }

    /// Which of a process's `smaps` and `smaps_rollup` this is, if it is
    /// one.
    pub(crate) fn address_space_file(&self) -> Option<AddressSpaceFile> {
        match self.kind {
            ProcfsKind::Smaps => Some(AddressSpaceFile::Smaps),
            ProcfsKind::SmapsRollup => Some(AddressSpaceFile::SmapsRollup),
            ProcfsKind::Maps => Some(AddressSpaceFile::Maps),
            _ => None,
        }
    }

    /// Whether this is a process's `auxv`.
    pub(crate) fn is_process_auxv(&self) -> bool {
        self.kind == ProcfsKind::ProcessAuxv
    }

    /// Whether this is a process's `cmdline`.
    pub(crate) fn is_process_cmdline(&self) -> bool {
        self.kind == ProcfsKind::ProcessCmdline
    }

    /// Whether this is a process's `environ`.
    pub(crate) fn is_process_environ(&self) -> bool {
        self.kind == ProcfsKind::ProcessEnviron
    }

    /// Whether this is a process's `cmdline` or `environ`, the two files
    /// Linux reads from the process's argument and environment areas.
    pub(crate) fn reads_exec_strings(&self) -> bool {
        self.is_process_cmdline() || self.is_process_environ()
    }

    /// Whether this is a task's `status`, by any spelling.
    pub(crate) fn is_task_status(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::Status | ProcfsKind::ThreadStatus | ProcfsKind::ProcessStatus
        )
    }

    /// Whether this is a process's `stat`, by any spelling.
    pub(crate) fn is_task_stat(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::Stat | ProcfsKind::ThreadStat | ProcfsKind::ProcessStat
        )
    }

    /// Whether this is a task's `comm`, by any spelling.
    pub(crate) fn is_task_comm(&self) -> bool {
        self.kind == ProcfsKind::ProcessComm
    }

    /// Whether this is a process's `stat`, or a task's `comm`, that Detcore
    /// opened as rendered, whose snapshot is rendered from the task's facts
    /// (`procfs::task_stat`) at the first read, and again whenever a read or
    /// a seek moves to a position other than where the last read left the
    /// sequence ([`Self::drop_stale_task_snapshot`]). Linux opens both with
    /// `single_open` and serves them with `seq_read` and `seq_lseek`
    /// (`proc_single_file_operations`, `proc_pid_set_comm_operations`,
    /// fs/proc/base.c:823-828 and 1772-1778 in 6.17), so both follow the same
    /// positioning. So does a descriptor's fdinfo Detcore opened as rendered
    /// (package K slice K8-h), rendered from the descriptor's state instead
    /// (`Detcore::render_own_fdinfo`): Linux opens it with `single_open` and
    /// serves it with `seq_read` and `seq_lseek` too
    /// (`proc_fdinfo_file_operations`, fs/proc/fd.c:108-113 in v7.1.3). And
    /// `/proc/locks` where Detcore renders it from its lock ledger (package K
    /// slice K8-h), a `seq_file` whose read from its start, or after a seek,
    /// walks the lock list again (`locks_start`, fs/locks.c).
    pub(crate) fn renders_task_record(&self) -> bool {
        self.rendered
            && (self.is_task_stat()
                || self.is_task_status()
                || self.is_task_comm()
                || self.is_fdinfo()
                || self.lists_locks())
    }

    /// Whether this is a per-process file whose `show` Linux runs as a
    /// `seq_file` of one record (`single_open`, served by `seq_read_iter` and
    /// `seq_lseek`): a process's `stat`, `statm`, `io`, `arch_status` and
    /// `cgroup`, and a task's `comm` (every file [`Self::shows_at_read`]
    /// names), whether Detcore opened it as rendered or the kernel opened it
    /// and Detcore serves the kernel's bytes, sanitized (through `..` or a
    /// symbolic link, after `chroot`, under record and replay, or where the
    /// session does not render it, as `arch_status` where the guest's CPUID
    /// instruction is not intercepted; a `comm` the kernel opened is never
    /// classified). It follows that record's sequence: `show` runs again at a
    /// read at 0 and at a read or seek to anywhere but where the sequence is,
    /// and never for a read that continues it
    /// ([`Self::drop_stale_task_snapshot`], [`Self::seek_task_record`]), so a
    /// task that is gone (ESRCH), or an `io` the reader may no longer read
    /// (EACCES), is found at each of those reads and only there. For a
    /// rendered file Detcore's checks find them
    /// (`Detcore::require_rendered_task`); `stat` and `comm` render the
    /// record anew from the task's facts ([`Self::renders_task_record`]),
    /// the others the same bytes. For one the kernel opened, the `show` is a
    /// new capture of the kernel's file, whose own `show` answers.
    pub(crate) fn follows_record_sequence(&self) -> bool {
        self.shows_at_read()
    }

    /// Where this file's sequence is (Linux's `m->read_pos`): the mark a
    /// positioned read or a traversal left, else the shared cursor.
    fn sequence_position(&self) -> usize {
        self.read_pos.unwrap_or(self.offset)
    }

    /// Whether Linux's `seq_read_iter` runs this file's `show` for a read at
    /// `position` (fs/seq_file.c:188-206 in 6.17): a read at 0, which resets
    /// the iterator, and a read that does not start where the sequence is
    /// (`m->read_pos`), which `traverse`s to `position`; and if so, drop its
    /// buffered record. The caller then runs the `show`'s checks, renders,
    /// and reports the outcome ([`Self::note_task_record_rendered`]) before
    /// it copies anything. A read that continues the sequence keeps the
    /// buffered record, and one at its end reads nothing, with no `show`
    /// (`single_start` has no record past the first). False, and nothing
    /// dropped, for a file that does not follow a record's sequence
    /// ([`Self::follows_record_sequence`]). Called only after the read's
    /// destination and range were validated, as `vfs_read` checks them before
    /// it reaches `seq_read_iter`.
    pub(crate) fn drop_stale_task_snapshot(&mut self, position: usize) -> bool {
        let shows = self.follows_record_sequence()
            && (position == 0 || self.sequence_position() != position);
        if shows {
            self.contents = None;
        }
        shows
    }

    /// The outcome of rendering this file's record for a read at
    /// `position`: where it succeeded (`rendered`), the sequence is there, as
    /// Linux sets `m->read_pos` once `traverse` succeeds, before the copy, so
    /// a copy that faults leaves the record buffered and a retry at the same
    /// position reads it, not a new one; where it failed (ESRCH, the named
    /// refusal), the sequence state is reset, as `seq_read_iter` resets
    /// `read_pos`, `index` and `count` after a failed traversal
    /// (fs/seq_file.c:196-201), and the file cursor stays where it was, so a
    /// later seek into the record traverses (and fails) again.
    pub(crate) fn note_task_record_rendered(&mut self, position: usize, rendered: bool) {
        if !self.follows_record_sequence() {
            return;
        }
        if rendered {
            self.read_pos = Some(position);
        } else {
            self.contents = None;
            self.read_pos = Some(0);
        }
    }

    /// Record where a positioned read of this file left the sequence
    /// (`m->read_pos`, which `seq_read_iter` advances by the bytes it copied
    /// for every read, positioned or not): `position`, the read's start plus
    /// the bytes it copied. For a file that follows its record's sequence.
    pub(crate) fn note_read_end(&mut self, position: usize) {
        if self.follows_record_sequence() {
            self.read_pos = Some(position);
        }
    }

    /// Whether this file's record sequence lives in Detcore's global state
    /// between operations, because a fork copied its description where the
    /// tool runs in each guest process ([`Self::sequence_shared`]).
    pub(crate) fn sequence_is_shared(&self) -> bool {
        self.sequence_shared
    }

    /// Before a fork copies this description where the tool runs in each
    /// guest process: from then on its record's sequence lives in Detcore's
    /// global state, if it follows one ([`Self::follows_record_sequence`]).
    /// A process's `uid_map` or `gid_map` shares its iterator so
    /// ([`Self::sequence`]), unless the iterator is in the one state the
    /// sequence cannot carry ([`seq_file::SeqCursor::shared_form`]): then
    /// the copies cannot follow one iterator, and every later operation on
    /// the description, in either process, is refused by name
    /// ([`Self::sequence_refusal`]). Whether the sequence is shared.
    pub(crate) fn share_sequence(&mut self) -> bool {
        if self.is_id_map() {
            let unshared = !self.sequence_shared && self.sequence_refusal.is_none();
            if unshared && self.id_map_cursor.shared_form().is_some() {
                self.sequence_shared = true;
            } else if unshared {
                self.sequence_refusal = Some(id_map_unshared_refusal(
                    "a read continued it before a fork copied the description",
                ));
            }
        } else if self.follows_record_sequence() {
            self.sequence_shared = true;
        }
        self.sequence_shared
    }

    /// This file's record sequence as Linux's open file description holds
    /// it ([`ProcfsSequence`]). For a process's `uid_map` or `gid_map`, the
    /// file position, and the iterator in the form the sequence carries
    /// ([`seq_file::SeqCursor::shared_form`]): `m->read_pos`, and the bytes
    /// it buffered, `None` while it has shown no record.
    pub(crate) fn sequence(&self) -> ProcfsSequence {
        if self.is_id_map() {
            let (read_pos, buffered) = self.id_map_cursor.shared_form().expect(
                "a shared id map's iterator stays in a form its sequence carries \
                 (Detcore::read_id_map refuses the read that would leave another)",
            );
            return ProcfsSequence {
                offset: self.offset,
                read_pos: Some(read_pos),
                contents: buffered,
            };
        }
        ProcfsSequence {
            offset: self.offset,
            read_pos: self.read_pos,
            contents: self.contents.clone(),
        }
    }

    /// Take `sequence`, as the last operation on this description, in
    /// whichever process, left it.
    pub(crate) fn adopt_sequence(&mut self, sequence: ProcfsSequence) {
        self.offset = sequence.offset;
        if self.is_id_map() {
            self.id_map_cursor =
                seq_file::SeqCursor::from_shared(sequence.read_pos.unwrap_or(0), sequence.contents);
            return;
        }
        self.read_pos = sequence.read_pos;
        self.contents = sequence.contents;
    }

    /// Whether every read of this file, Detcore having opened it as rendered,
    /// is served by reading the process's memory again, at the read's own
    /// position and count, with no snapshot: a process's `cmdline`, which
    /// Linux's `get_mm_cmdline` reads that way, so a guest that rewrites its
    /// arguments in place (`setproctitle`) reads the new bytes at its next
    /// read (`Detcore::read_rendered_cmdline`); and a process's `environ`,
    /// which Linux's `environ_read` reads the same way.
    pub(crate) fn reads_memory_at_every_read(&self) -> bool {
        self.rendered && self.reads_exec_strings()
    }

    /// Bind the caller's spellings (`self`, `thread-self`) of a per-process
    /// file's task to the caller's process `pid` and thread `tid`, as Linux
    /// resolves them when the path is looked up. Nothing for any other file.
    pub(crate) fn bind_task(&mut self, pid: i32, tid: i32) {
        if let Some(task) = self.task.as_mut() {
            *task = task.bound_to(pid, tid);
        }
    }

    /// The task a per-process file belongs to, once bound to numbers.
    pub(crate) fn bound_task(&self) -> Option<BoundTask> {
        self.task.as_ref().and_then(ProcfsTask::bound)
    }

    /// Record which task holding the bound numbers this per-process file
    /// belongs to ([`TaskIncarnation`]), as Detcore's process table answers.
    pub(crate) fn set_task_incarnation(&mut self, incarnation: TaskIncarnation) {
        self.incarnation = Some(incarnation);
    }

    /// The identity of the task a per-process file belongs to, once known.
    #[cfg(test)]
    pub(crate) fn task_incarnation(&self) -> Option<TaskIncarnation> {
        self.incarnation
    }

    /// This file as Detcore rendered it at `path`, one of its rendered paths:
    /// the file's kind and task from the path, and for a per-process file the
    /// task identity the path carries ([`per_process_name`]).
    pub(crate) fn from_rendered_path(path: &Path) -> Option<Self> {
        let name = per_process_name(path);
        let mut file = match name {
            Some(name) if name.filename.starts_with("fdinfo/") => Self::rendered_fdinfo_at(path)?,
            _ => Self::from_path(path)?,
        };
        if let Some(name) = name {
            file.incarnation = name.incarnation;
        }
        Some(file)
    }

    /// The path of this file if Detcore opened it without a kernel object
    /// behind it ([`Self::is_rendered`]).
    pub(crate) fn opened_path(&self) -> Option<&'static Path> {
        self.rendered
            .then(|| self.rendered_path_where(RenderedFiles::ALL))
            .flatten()
    }

    /// [`Self::rendered_path`], where Detcore renders the files `files`
    /// names: `/proc/cpuinfo`, a process's `mountinfo` and `mounts`, and
    /// `/proc/locks`, exactly where it says so.
    fn rendered_path_where(&self, files: RenderedFiles) -> Option<&'static Path> {
        match self.kind {
            ProcfsKind::RandomUuid => Some(Path::new("/proc/sys/kernel/random/uuid")),
            ProcfsKind::PtyNr => Some(Path::new("/proc/sys/kernel/pty/nr")),
            ProcfsKind::Uptime => Some(Path::new("/proc/uptime")),
            ProcfsKind::SystemStat => Some(Path::new("/proc/stat")),
            ProcfsKind::Cpuinfo if files.cpuinfo => Some(Path::new("/proc/cpuinfo")),
            ProcfsKind::Locks if files.locks => Some(Path::new("/proc/locks")),
            ProcfsKind::Diskstats => Some(Path::new("/proc/diskstats")),
            ProcfsKind::Fixed(file) => Some(file.path()),
            ProcfsKind::Mountinfo | ProcfsKind::ProcessMounts if !files.mounts => None,
            // A process's `smaps` and `smaps_rollup`, rendered from the
            // backend's memory map where there is no kernel file to
            // sanitize (`memory_map::smaps`).
            ProcfsKind::Smaps | ProcfsKind::SmapsRollup if !files.address_space => None,
            // A process's `maps`, rendered from the backend's memory map
            // where there is no kernel file (package K slice K10).
            ProcfsKind::Maps if !files.maps => None,
            // A task's `arch_status` describes the CPU the guest's CPUID
            // instruction reports, so Detcore renders it exactly where it
            // renders `/proc/cpuinfo`, from the same table.
            ProcfsKind::ArchStatus if !files.cpuinfo => None,
            ProcfsKind::Fdinfo => Some(per_process_path(
                self.bound_task()?,
                fdinfo_name(self.rendered_fdinfo_target()?),
                self.incarnation,
            )),
            _ if let Some(name) = Self::per_process_name_of(&self.kind) => {
                Some(per_process_path(self.bound_task()?, name, self.incarnation))
            }
            _ => None,
        }
    }

    /// This file, opened by Detcore without a kernel object behind it. It
    /// must be one Detcore can render ([`RenderedFiles::ALL`]); the caller
    /// decided that this session renders it.
    pub(crate) fn into_rendered(self) -> Self {
        assert!(
            self.rendered_path_where(RenderedFiles::ALL).is_some(),
            "{:?} is not rendered",
            self.kind
        );
        Self {
            rendered: true,
            ..self
        }
    }

    /// Whether Detcore opened this file without a kernel object behind it.
    pub(crate) fn is_rendered(&self) -> bool {
        self.rendered
    }

    /// The snapshot of this rendered file, once taken: at its open, or at its
    /// first read for a file Linux renders when it is read
    /// ([`Self::snapshot_at_first_read`]).
    pub(crate) fn rendered_snapshot(&self) -> Option<&[u8]> {
        self.contents.as_deref().filter(|_| self.rendered)
    }

    /// This rendered file, with the snapshot an earlier image of the process
    /// took, which its placeholder carried across `exec`.
    pub(crate) fn with_rendered_snapshot(self, snapshot: Vec<u8>) -> Self {
        assert!(self.rendered, "{:?} is not rendered", self.kind);
        Self {
            contents: Some(snapshot),
            ..self
        }
    }

    /// Whether Linux reads this file through `read_iter`
    /// (`FixedProcfsFile::has_read_iter`), which decides the `RWF_` flags a
    /// vectored read of it accepts.
    pub(crate) fn has_read_iter(&self) -> bool {
        match self.kind {
            ProcfsKind::Fixed(file) => file.has_read_iter(),
            // `auxv_read`, `proc_pid_cmdline_read` and `environ_read` are
            // plain `read`s (RWF_NOWAIT is EOPNOTSUPP).
            ProcfsKind::ProcessAuxv | ProcfsKind::ProcessCmdline | ProcfsKind::ProcessEnviron => {
                false
            }
            // A process's `stat` and `cgroup` are `ONE()` entries, served by
            // `proc_single_file_operations`, and a task's `comm` by
            // `proc_pid_set_comm_operations`: `.read = seq_read`, no
            // `.read_iter` (fs/proc/base.c:823-828 and 1772-1778 in 6.17), so
            // a vectored read of any of them goes through
            // `do_loop_readv_writev`, which refuses every flag but RWF_HIPRI.
            ProcfsKind::Stat
            | ProcfsKind::ThreadStat
            | ProcfsKind::ProcessStat
            | ProcfsKind::ProcessCgroup
            | ProcfsKind::ProcessComm => false,
            // An fdinfo is served by `seq_read` too, with no `.read_iter`
            // (`proc_fdinfo_file_operations`, fs/proc/fd.c in v7.1.3): so
            // for one Detcore renders. A descriptor the kernel opened keeps
            // the answer it had before Detcore rendered any (declared).
            ProcfsKind::Fdinfo => !self.rendered,
            // A task's `status` is a `ONE()` entry too (fs/proc/base.c), so
            // for one Detcore renders (package K item 2b slice 2b-2). A
            // descriptor the kernel opened keeps the answer it had before.
            ProcfsKind::Status | ProcfsKind::ThreadStatus | ProcfsKind::ProcessStatus => {
                !self.rendered
            }
            // A task's `statm`, `io` and `arch_status` are `ONE()` entries
            // too (fs/proc/base.c), served by `proc_single_file_operations`.
            ProcfsKind::Statm | ProcfsKind::ProcessIo | ProcfsKind::ArchStatus => false,
            // A process's `uid_map` and `gid_map` are `.read = seq_read` with
            // no `.read_iter` (`proc_uid_map_operations` and
            // `proc_gid_map_operations`, fs/proc/base.c in v7.3), as before
            // Detcore classified them, when the kernel served every read.
            ProcfsKind::IdMap(..) => false,
            _ => true,
        }
    }

    /// Whether a rendered open of this file takes no snapshot, leaving it to
    /// the first read, as for a captured file: Linux renders `/proc/uptime`
    /// (`uptime_proc_show`) and `/proc/stat` (`show_stat`) when they are
    /// read, and the time they show is the virtual time of that read, not of
    /// the open. Each snapshot is a function of the uptime of that read, to
    /// the clock tick, and of facts fixed for the run, so the first read
    /// records that uptime on the placeholder
    /// (`syscalls::files::rendered_procfs`), where a process that shares the
    /// open file, or the image after `exec`, finds it on a backend that keeps
    /// Detcore's state per process.
    ///
    /// A per-process file too: Linux's `single_open` file runs its `show`
    /// method at the first read, which finds the task again (ESRCH once it is
    /// gone), and again after a rewind (`set_offset`).
    ///
    /// And a process's `mountinfo` and `mounts`, whose snapshot numbers the
    /// table's mounts and devices through the run's pools, which an open does
    /// not reach (`Detcore::initialize_procfs_snapshot`).
    pub(crate) fn snapshot_at_first_read(&self) -> bool {
        self.snapshot_carries_uptime()
            || self.shows_at_read()
            || self.mount_table_rendering().is_some()
            || self.lists_locks()
            || self.lists_rendered_address_space()
    }

    /// Whether the snapshot of this file a first read takes is a function of
    /// that read's uptime, which its placeholder carries across `exec` and to
    /// other processes sharing the open file (`Detcore::first_read_uptime`).
    pub(crate) fn snapshot_carries_uptime(&self) -> bool {
        matches!(self.kind, ProcfsKind::Uptime | ProcfsKind::SystemStat)
    }

    /// Whether this file's every snapshot is the same, a fact of the run's
    /// [`MachineDescription`](crate::machine::MachineDescription), so that a
    /// placeholder need not carry it across `exec`: the new image renders it
    /// again (`placeholder_name`).
    pub(crate) fn snapshot_is_fixed(&self) -> bool {
        matches!(self.kind, ProcfsKind::Fixed(_))
    }

    /// Whether every snapshot of this rendered file is the same, so that its
    /// placeholder need not carry it across `exec`: the new image renders it
    /// again (`placeholder_name`). A fixed file ([`Self::snapshot_is_fixed`]),
    /// and `/proc/cpuinfo`, a function of the configuration alone
    /// (`Detcore::virtual_cpuid`), whose table would not fit a memfd name.
    ///
    /// `/proc/cpuinfo` is not fixed in the other sense: where the kernel opens
    /// it (through a symbolic link, after `chroot`, under record and replay, or
    /// where Detcore does not render it), its bytes come from the kernel's
    /// file unless CPUID is virtualized and intercepted.
    ///
    /// And `/proc/diskstats`, whose table of the host's block devices would
    /// not fit either: the new image asks the run's coordinator for the table
    /// again, which answers the bytes every open of the run started from
    /// (`tool_global::host_diskstats`).
    pub(crate) fn snapshot_is_rerendered(&self) -> bool {
        self.snapshot_is_fixed() || matches!(self.kind, ProcfsKind::Cpuinfo | ProcfsKind::Diskstats)
    }

    /// The kernel-shaped bytes a rendered file's snapshot starts from in place
    /// of a capture. Its sanitizer replaces every byte of them.
    pub(crate) fn rendering_template(&self) -> &'static [u8] {
        assert!(self.rendered, "{:?} is not rendered", self.kind);
        match self.kind {
            ProcfsKind::RandomUuid => b"00000000-0000-4000-8000-000000000000\n",
            ProcfsKind::PtyNr => b"0\n",
            ProcfsKind::Uptime => b"0.00 0.00\n",
            ProcfsKind::SystemStat => SYSTEM_STAT_TEMPLATE,
            ProcfsKind::Cpuinfo | ProcfsKind::Fixed(_) => b"",
            // Linux's `proc_cgroup_show` for a task in the root cgroup of
            // the cgroup v2 hierarchy, the only one Hermit's machine has
            // (`/proc/cgroups` lists every controller on the unified hierarchy, 0);
            // the sanitizer keeps it.
            ProcfsKind::ProcessCgroup => b"0::/\n",
            // Linux's `proc_pid_statm` with every page count zero; the
            // sanitizer keeps it.
            ProcfsKind::Statm => b"0 0 0 0 0 0 0\n",
            // Linux's `do_io_accounting` with every counter zero; the
            // sanitizer keeps it.
            ProcfsKind::ProcessIo => PROCESS_IO_TEMPLATE,
            // The bytes are the virtual CPU's (`InterceptedCpuid::arch_status`),
            // which the caller supplies; nothing else is rendered.
            ProcfsKind::ArchStatus => b"",
            // The bytes are the host's `/proc/diskstats` as the run first
            // read it, which the caller asks the coordinator for in place of
            // the template (`Self::renders_host_diskstats`) and the sanitizer
            // gives its fixed counters.
            ProcfsKind::Diskstats => b"",
            // The bytes are the process's recorded auxiliary vector, which the
            // open (or, for a descriptor rebuilt from its placeholder, its
            // exec generation) supplies; nothing else is rendered.
            ProcfsKind::ProcessAuxv => b"",
            // The bytes are the process's argument area, which each read
            // reads from the process's memory
            // (`Detcore::read_rendered_cmdline`); no snapshot is taken. So
            // for a process's environment area.
            ProcfsKind::ProcessCmdline | ProcfsKind::ProcessEnviron => b"",
            // The bytes are the task's facts in Detcore's process table,
            // which the first read supplies (`procfs::task_stat`).
            ProcfsKind::Stat
            | ProcfsKind::ThreadStat
            | ProcfsKind::ProcessStat
            | ProcfsKind::ProcessComm => b"",
            // The bytes are the task's facts in Detcore's process table and
            // what the reader's queries answer, which the first read supplies
            // (`procfs::task_status`).
            ProcfsKind::Status | ProcfsKind::ThreadStatus | ProcfsKind::ProcessStatus => b"",
            // The bytes are the session's container mount table, which the
            // first read supplies (`Detcore::mount_table_snapshot`).
            ProcfsKind::Mountinfo | ProcfsKind::ProcessMounts => b"",
            // The bytes are the descriptor's state as the first read finds it
            // (`Detcore::render_own_fdinfo`).
            ProcfsKind::Fdinfo => b"",
            // The rows are the lock ledger's as the first read finds it
            // (`Detcore::ledger_locks_text`).
            ProcfsKind::Locks => b"",
            // The text is the address space's mappings as the backend's
            // memory map lists them at the first read
            // (`Detcore::render_address_space_file`).
            ProcfsKind::Smaps | ProcfsKind::SmapsRollup | ProcfsKind::Maps => b"",
            _ => unreachable!("{:?} has no rendered path", self.kind),
        }
    }

    /// Returns true until the underlying procfs content has been captured.
    /// True when this snapshot contains `maps`-format mapping headers whose
    /// device and inode columns must be determinized by the caller.
    pub(crate) fn needs_mapping_identities(&self) -> bool {
        matches!(self.kind, ProcfsKind::Maps | ProcfsKind::Smaps)
    }

    pub(crate) fn is_maps(&self) -> bool {
        self.kind == ProcfsKind::Maps
    }

    pub(crate) fn private_mapping_format(&self) -> Option<private_maps::Format> {
        if self.is_maps() {
            Some(private_maps::Format::Maps)
        } else if self.kind == ProcfsKind::Smaps {
            Some(private_maps::Format::Smaps)
        } else {
            None
        }
    }

    pub(crate) fn bind_maps_target(&mut self, target: MapsTarget) {
        assert!(self.private_mapping_format().is_some());
        self.maps_target = Some(target);
    }

    pub(crate) fn maps_target(&self) -> Option<MapsTarget> {
        self.maps_target.clone()
    }

    /// Bind a process's `maps` to the task its open found and the address
    /// space that task held then, as Linux takes the task's memory map at the
    /// open (`proc_maps_open`). Only for a task of the opener's own process,
    /// whose address space is the opener's. So too a process's `smaps` and
    /// `smaps_rollup` Detcore opened as rendered (package K slice N4),
    /// whose opens take the memory map the same way (`pid_smaps_open`,
    /// `smaps_rollup_open`).
    pub(crate) fn bind_memory_map(&mut self, binding: memory_map::Binding) {
        assert!(
            self.is_maps() || self.lists_rendered_address_space(),
            "only a file that lists the address space binds one"
        );
        self.memory_map = Some(binding);
    }

    /// What a process's `maps` was bound to at its open
    /// ([`ProcfsFile::bind_memory_map`]), if anything.
    pub(crate) fn memory_map(&self) -> Option<memory_map::Binding> {
        self.memory_map
    }

    /// Note that this `maps` file's snapshot was rendered from the backend's
    /// memory map (`Detcore::maps_from_memory_map`) rather than read from the
    /// kernel's file, which the snapshot then left unread, at the position
    /// the open gave it.
    pub(crate) fn note_rendered_from_memory_map(&mut self) {
        assert!(self.is_maps(), "only a maps file renders from a memory map");
        self.rendered_from_memory_map = true;
    }

    /// Whether this file's snapshot was rendered from the backend's memory
    /// map ([`ProcfsFile::note_rendered_from_memory_map`]).
    pub(crate) fn snapshot_from_memory_map(&self) -> bool {
        self.rendered_from_memory_map
    }

    /// True when this file lists the reading process's own virtual memory
    /// areas, so a mapping created while capturing it would appear in it.
    pub(crate) fn lists_address_space(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::Maps | ProcfsKind::Smaps | ProcfsKind::SmapsRollup
        )
    }

    pub(crate) fn needs_mountinfo_identities(&self) -> bool {
        self.kind == ProcfsKind::Mountinfo
    }

    /// Whether this is `/proc/locks` (see [`locks`]).
    pub(crate) fn lists_locks(&self) -> bool {
        self.kind == ProcfsKind::Locks
    }

    pub(crate) fn needs_snapshot(&self) -> bool {
        !matches!(self.kind, ProcfsKind::TimerSlack(_)) && self.contents.is_none()
    }

    /// Why this file's snapshot sanitize step refused, when it did:
    /// every read path stops the run with this named reason (or
    /// fails the guest's read with `EIO` under
    /// `--allow-unsupported-syscalls`); no snapshot is held while
    /// refused, so there are no placeholder bytes to serve. Or, for a
    /// process's `uid_map` or `gid_map`, why its copies cannot follow one
    /// iterator ([`Self::sequence_refusal`]), which its reads, seeks and
    /// writes refuse by.
    pub(crate) fn sanitize_refusal(&self) -> Option<&str> {
        self.sanitize_refusal
            .as_deref()
            .or(self.sequence_refusal.as_deref())
    }

    /// Why a capture of this file was refused for want of a rewind, when it
    /// was ([`Self::note_capture_refusal`]).
    pub(crate) fn capture_refusal(&self) -> Option<&str> {
        self.capture_refusal.as_deref()
    }

    /// Remember that a capture of this file was refused for `reason`, a
    /// descriptor that cannot seek back to offset 0 having been read to its
    /// end: this description cannot be read again.
    pub(crate) fn note_capture_refusal(&mut self, reason: String) {
        self.capture_refusal = Some(reason);
    }

    /// The kernel process and thread numbers in `contents`, a process's
    /// `stat` or `status` named by number, where they name processes: the
    /// pid, parent, process group, session and terminal group of `stat`, and
    /// the `Tgid`, `Pid`, `PPid`, `NStgid` and `NSpid` of `status`. Empty for
    /// any other file. Where the kernel numbers processes otherwise than
    /// Detcore (DBT), the caller learns the guest's numbers for them
    /// ([`ProcfsFile::set_guest_numbers`]) before the snapshot is taken.
    pub(crate) fn kernel_numbers_held(&self, contents: &[u8]) -> Vec<i32> {
        // Grammar parses over bytes: a non-UTF-8 comm no longer hides
        // every held number (which made the renumber pass map them
        // all to 0 where numbers are translated, e.g. under DBT).
        let positive = |id: i32| (id > 0).then_some(id);
        match self.kind {
            ProcfsKind::ProcessStat => parse_stat(contents)
                .map(|stat| {
                    [stat.pid, stat.ppid, stat.pgrp, stat.session, stat.tpgid]
                        .into_iter()
                        .filter_map(positive)
                        .collect()
                })
                .unwrap_or_default(),
            ProcfsKind::ProcessStatus => parse_status_preserving_unknown(contents)
                .map(|status| {
                    status
                        .lines
                        .iter()
                        .filter_map(|line| match line {
                            StatusLine::Known { label, value }
                                if STATUS_NUMBER_LABELS.contains(&label.name()) =>
                            {
                                match value {
                                    StatusValue::Decimal(v) => Some(
                                        i32::try_from(*v)
                                            .ok()
                                            .and_then(positive)
                                            .into_iter()
                                            .collect::<Vec<_>>(),
                                    ),
                                    StatusValue::PidList(ids) => Some(
                                        ids.iter()
                                            .copied()
                                            .filter_map(positive)
                                            .collect::<Vec<_>>(),
                                    ),
                                    _ => None,
                                }
                            }
                            _ => None,
                        })
                        .flatten()
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Renumber the kernel's process numbers in this file's snapshot with
    /// `numbers`, the guest's number for each (see
    /// [`ProcfsFile::kernel_numbers_held`]); a number with none is shown as
    /// 0, as Linux shows a number from outside the reader's PID namespace.
    pub(crate) fn set_guest_numbers(&mut self, numbers: BTreeMap<i32, i32>) {
        self.guest_numbers = Some(numbers);
    }

    /// The guest thread whose signal mask this status snapshot reports as
    /// `SigBlk`: the thread its own `Pid:` line names, for every status view.
    /// A `/proc/<pid>` view maps that number to the guest's through
    /// `guest_numbers` when the caller filled it (a backend whose kernel
    /// numbers processes otherwise, DBT); the `/proc/self` and
    /// `/proc/thread-self` views get no table (`kernel_numbers_held` is empty
    /// for them), so their `Pid:` is taken as the kernel shows it, the guest's
    /// number under ptrace, the one backend that blocks in place. The kernel resolves
    /// `/proc/self` and `/proc/thread-self` when the file is opened, so the
    /// snapshot describes the opener's process or thread whoever reads it:
    /// a sibling through a shared descriptor, or a child through an inherited
    /// one. The reader's identity must not stand in for it (Codex and Claude
    /// re-checks of R2b-2 stage 2, P2). `None` for a file that is not a
    /// status. The status views are `/proc/self/status` (`Status`),
    /// `/proc/thread-self/status` (`ThreadStatus`) and
    /// `/proc/<pid>[/task/<tid>]/status` (`ProcessStatus`); `stat` renders no
    /// mask (`sanitize_stat` zeroes its signal fields).
    pub(crate) fn status_mask_thread(&self, contents: &[u8]) -> Option<i32> {
        if !matches!(
            self.kind,
            ProcfsKind::Status | ProcfsKind::ThreadStatus | ProcfsKind::ProcessStatus
        ) {
            return None;
        }
        let pid = contents
            .split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(b"Pid:"))
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(|value| value.trim().parse::<i32>().ok())?;
        Some(match &self.guest_numbers {
            Some(numbers) => numbers.get(&pid).copied().unwrap_or(pid),
            None => pid,
        })
    }

    /// The task, by Detcore's own identity (its `DetTid`'s raw value), a
    /// `stat` the kernel opened describes, so that its start time (field 22)
    /// is that task's, the task the open found, as Linux binds every
    /// spelling at the open, whoever reads the file first:
    ///
    /// - `/proc/self/stat` (`Stat`): the process `self` named, the opener's
    ///   or that of the `/proc/self` directory it was opened below, as its
    ///   open bound it ([`Self::bound_opener_process`]).
    /// - `/proc/thread-self/stat` (`ThreadStat`): the thread `thread-self`
    ///   named, likewise ([`Self::bound_thread_task`]).
    /// - `/proc/<pid>[/task/<tid>]/stat` (`ProcessStat`): the kernel's field
    ///   1, which the kernel's open resolved, numbered in the PID namespace of
    ///   the procfs mount, the container's. That is Detcore's numbering where
    ///   the backend's kernel numbers are Detcore's
    ///   (`kernel_numbers_are_detcores`: no backend registered the thread's
    ///   physical ids), or where the caller filled `guest_numbers` (0 for a
    ///   number with none, as the renumbered file shows it).
    ///
    /// Never the injected `getpid` and `gettid` answers field 1 of the first
    /// two shows: a nested PID namespace numbers its tasks its own way, so
    /// they name another task of Detcore's table, or none (Hermit's own init
    /// for its pid 1). `Err` names why Detcore cannot name the task: an open
    /// that bound no opener, or a kernel numbering that is not Detcore's and
    /// was not translated (no supported route reaches either: every open of
    /// those spellings binds its opener, and the routes whose kernel numbers
    /// are not Detcore's translate them or are refused before this). The
    /// caller makes it the snapshot's named refusal rather than a start time
    /// Detcore would have to make up ([`Self::initialize`]). `None` for any
    /// other file, for a `stat` Detcore renders itself (whose snapshot carries
    /// its task's facts), and for a line the grammar cannot parse, which the
    /// sanitizer refuses by its own reason.
    pub(crate) fn kernel_stat_task(
        &self,
        contents: &[u8],
        kernel_numbers_are_detcores: bool,
    ) -> Option<Result<i32, &'static str>> {
        if self.rendered {
            return None;
        }
        match &self.kind {
            ProcfsKind::Stat => Some(
                self.bound_opener_process
                    .map(|opener| opener.process.as_raw())
                    .ok_or("its open bound no opener process"),
            ),
            ProcfsKind::ThreadStat => Some(
                self.bound_thread_task
                    .map(|task| task.as_raw())
                    .ok_or("its open bound no opener thread"),
            ),
            ProcfsKind::ProcessStat => {
                let pid = parse_stat(contents).ok()?.pid;
                Some(match &self.guest_numbers {
                    Some(numbers) => Ok(renumbered_id(pid, numbers)),
                    None if kernel_numbers_are_detcores => Ok(pid),
                    None => Err(
                        "its field 1 is the kernel's number, which is not Detcore's numbering and \
                         was not translated",
                    ),
                })
            }
            _ => None,
        }
    }

    /// For a task's own `stat` the kernel opened, by `/proc/self` (`Stat`) or
    /// `/proc/thread-self` (`ThreadStat`): the task its open bound, by
    /// Detcore's identity (the process, or the thread), and that task's
    /// current parent, by Detcore's numbering, which its field 4 shows. The
    /// kernel took that parent from the task's `real_parent` (a thread's is
    /// its process's) when it generated `contents` for this read, numbered in
    /// the PID namespace of the procfs mount, the container's, which is
    /// Detcore's numbering where the backend's kernel numbers are Detcore's
    /// (`kernel_numbers_are_detcores`); `Err` names why otherwise. The caller
    /// uses it where another process reads the file, numbered as the bound
    /// task's own `getppid` would answer (`Detcore::kernel_stat_parent`); a
    /// reader of the bound task's own process has its current parent in its
    /// own `getppid` at the snapshot. `None` for any other file, one Detcore
    /// renders, one bound to nothing, and a line the grammar cannot parse,
    /// which the sanitizer refuses by its own reason.
    pub(crate) fn kernel_stat_parent(
        &self,
        contents: &[u8],
        kernel_numbers_are_detcores: bool,
    ) -> Option<(DetTid, Result<i32, &'static str>)> {
        if self.rendered {
            return None;
        }
        let task = match self.kind {
            ProcfsKind::Stat => self.bound_opener_process?.process,
            ProcfsKind::ThreadStat => self.bound_thread_task?,
            _ => return None,
        };
        let parent = parse_stat(contents).ok()?.ppid;
        Some((
            task,
            kernel_numbers_are_detcores.then_some(parent).ok_or(
                "its field 4 is the kernel's number, which is not Detcore's numbering and was \
                 not translated",
            ),
        ))
    }

    /// Whether this is a process's `stat` by `/proc/self`, which binds its
    /// opener's process at the open ([`Self::bind_opener_process`]).
    pub(crate) fn needs_bound_opener_process(&self) -> bool {
        self.kind == ProcfsKind::Stat
    }

    /// Bind a process's `stat` by `/proc/self` to the process `self` named at
    /// the open, `opener` ([`Self::bound_opener_process`]).
    pub(crate) fn bind_opener_process(&mut self, opener: OpenerTask) {
        assert!(
            self.needs_bound_opener_process(),
            "only a process's stat by /proc/self binds its opener process"
        );
        self.bound_opener_process = Some(opener);
    }

    /// Returns true when the procfs inode binds to the thread that opened it.
    pub(crate) fn needs_bound_thread_identity(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::ThreadStat | ProcfsKind::ThreadStatus | ProcfsKind::TimerSlack(None)
        )
    }

    /// Whether this file, classified by a `/proc/self` or `/proc/thread-self`
    /// spelling, binds at its open the task that selector named
    /// ([`Self::bind_opener_process`], [`Self::bind_thread_identity`]), so
    /// that its open is checked against the descriptor's own link first
    /// ([`Self::selector_link_confirms`]).
    pub(crate) fn binds_selector_task(&self) -> bool {
        self.needs_bound_opener_process() || self.needs_bound_thread_identity()
    }

    /// Whether `opened`, the link of the descriptor the kernel's open
    /// returned, in the guest's numbers, names this file of `selector`, the
    /// task the open's `self` or `thread-self` named, which the binding
    /// binds (`Detcore::selector_opener`): its process's
    /// `/proc/<pid>/stat` or `/proc/<pid>/timerslack_ns` for `/proc/self`,
    /// its thread's `/proc/<pid>/task/<tid>/stat` or `status` for
    /// `/proc/thread-self`. The kernel prints that link from the file it
    /// opened (`d_path`), whatever the spelling was, naming the task by its
    /// numbers in the PID namespace of the procfs mount, the container's,
    /// which numbers tasks as Detcore does (the caller judges only a link
    /// whose numbers are Detcore's, as the kernel gives them or translated:
    /// `Detcore::link_numbers_are_detcores`). So the task is compared by
    /// Detcore's identity, `selector.process` and `selector.thread`, never
    /// by the injected `getpid` and `gettid` answers the record also holds,
    /// which are for rendering only: a nested PID namespace numbers its tasks
    /// its own way, so they can name another task of Detcore's table.
    ///
    /// A spelling read before another thread moved the lookup's directory
    /// descriptor can name a file the kernel never opened: an ordinary file
    /// of that name has another link, and so has another task's file.
    /// Nothing confirms a link that names another file, another task, a
    /// thread's file for a process's (or the reverse), or its task by a
    /// selector, nor no link, nor a file that binds no selector's task.
    pub(crate) fn selector_link_confirms(
        &self,
        opened: Option<&Path>,
        selector: OpenerTask,
    ) -> bool {
        self.selector_link_confirms_against(opened, selector, |process, thread| {
            Some((process, thread))
        })
    }

    /// [`Self::selector_link_confirms`] where the link came from a
    /// recording, whose kernel numbered the caller otherwise than this run
    /// does: the task the selector named is put in the recording's numbers
    /// ([`RecordingCaller`]) before the comparison, and the comparison
    /// itself does not move.
    pub(crate) fn selector_link_confirms_in_recording_numbers(
        &self,
        opened: Option<&Path>,
        selector: OpenerTask,
        recording: &RecordingCaller,
    ) -> bool {
        self.selector_link_confirms_against(opened, selector, |process, thread| {
            recording.task(process, thread)
        })
    }

    fn selector_link_confirms_against(
        &self,
        opened: Option<&Path>,
        selector: OpenerTask,
        expected: impl FnOnce(i32, Option<i32>) -> Option<(i32, Option<i32>)>,
    ) -> bool {
        let (filename, thread) = match self.kind {
            ProcfsKind::Stat => ("stat", None),
            ProcfsKind::TimerSlack(None) => ("timerslack_ns", None),
            ProcfsKind::ThreadStat => ("stat", Some(selector.thread.as_raw())),
            ProcfsKind::ThreadStatus => ("status", Some(selector.thread.as_raw())),
            _ => return false,
        };
        let Some((process, thread)) = expected(selector.process.as_raw(), thread) else {
            return false;
        };
        let expected = BoundTask { process, thread };
        opened
            .and_then(normalize_observed_path)
            .and_then(|link| ProcfsTask::parse(link.to_str()?, filename)?.bound())
            == Some(expected)
    }

    /// Whether this is a task's `schedstat`.
    pub(crate) fn is_task_schedstat(&self) -> bool {
        self.kind == ProcfsKind::TaskSchedstat
    }

    /// Bind a task's `schedstat` to the task it describes, found when it was
    /// opened.
    pub(crate) fn bind_schedstat_thread(&mut self, thread: Option<DetTid>) {
        assert!(self.is_task_schedstat(), "only a schedstat binds a task");
        self.schedstat_thread = thread;
    }

    /// The task a `schedstat` describes, as its open found it.
    pub(crate) fn schedstat_thread(&self) -> Option<DetTid> {
        self.schedstat_thread
    }

    /// Whether this is a process's `uid_map` or `gid_map`.
    pub(crate) fn is_id_map(&self) -> bool {
        matches!(self.kind, ProcfsKind::IdMap(..))
    }

    /// Bind a process's `uid_map` or `gid_map` to the view its open found
    /// ([`IdMapView`]). Every later snapshot, a rebuilt one included, is for
    /// that opener.
    pub(crate) fn bind_id_map_view(&mut self, view: IdMapView) {
        match &mut self.kind {
            ProcfsKind::IdMap(_, bound) => *bound = view,
            _ => panic!("only an id map binds its view"),
        }
    }

    /// The view a process's `uid_map` or `gid_map` was bound to at its open,
    /// or `None` for any other file.
    #[allow(
        dead_code,
        reason = "the foreign-task walk layers above this one call it; the wiring layer removes this"
    )]
    pub(crate) fn id_map_view(&self) -> Option<IdMapView> {
        match self.kind {
            ProcfsKind::IdMap(_, view) => Some(view),
            _ => None,
        }
    }

    /// For a process's `uid_map` or `gid_map`: the map's records as its
    /// `show` renders them now, from the capture of the kernel's file a read
    /// or a seek just made (`Detcore::id_map_records`), which leaves the
    /// description holding no snapshot. `None` for any other file.
    pub(crate) fn take_id_map_records(&mut self) -> Option<Vec<u8>> {
        self.is_id_map()
            .then(|| self.contents.take().unwrap_or_default())
    }

    /// For a process's `uid_map` or `gid_map`: its iterator
    /// ([`Self::id_map_cursor`]), the file position, and whether a fork
    /// shares the iterator ([`Self::sequence_is_shared`]). `None` for any
    /// other file.
    pub(crate) fn id_map_read_state(&self) -> Option<(seq_file::SeqCursor, usize, bool)> {
        self.is_id_map().then(|| {
            (
                self.id_map_cursor.clone(),
                self.offset,
                self.sequence_shared,
            )
        })
    }

    /// Keep the iterator a read of a process's `uid_map` or `gid_map` left
    /// (`Detcore::read_id_map`), and, for a read at the file position, the
    /// position it reached, as `seq_read` sets `*ppos` (fs/seq_file.c:152-166
    /// at v7.3); a positioned read leaves the file position where it was.
    pub(crate) fn note_id_map_read(&mut self, cursor: seq_file::SeqCursor, offset: Option<usize>) {
        assert!(self.is_id_map(), "only an id map's read runs its iterator");
        self.id_map_cursor = cursor;
        if let Some(offset) = offset {
            self.offset = offset;
        }
    }

    /// Whether `seq_lseek` of a process's `uid_map` or `gid_map` to `offset`
    /// traverses ([`seq_file::SeqCursor::seek_traverses`]), which shows the
    /// map's records as they are now.
    pub(crate) fn id_map_seek_traverses(&self, offset: usize) -> bool {
        self.is_id_map() && self.id_map_cursor.seek_traverses(offset)
    }

    /// `seq_lseek` of a process's `uid_map` or `gid_map` to `offset`, over
    /// `rendered`, the records its `show` renders now: the iterator traverses
    /// there unless it is there already, and the file position is `offset`
    /// ([`seq_file::SeqCursor::seek`]).
    pub(crate) fn seek_id_map(&mut self, rendered: &[u8], offset: usize) {
        assert!(self.is_id_map(), "only an id map's seek runs its iterator");
        self.id_map_cursor.seek(rendered, offset);
        self.offset = offset;
    }

    /// Binds a thread-self procfs inode to its opener's process identity:
    /// `tgid`, `tid` and `ppid` as the opener's PID namespace numbers them,
    /// and `opener`, its task by Detcore's own identity
    /// ([`Self::bound_thread_task`]).
    // TODO-HUMAN-REVIEW(PR-964): Review open-time procfs thread binding.
    pub(crate) fn bind_thread_identity(&mut self, tgid: i32, tid: i32, ppid: i32, opener: DetTid) {
        assert!(
            self.needs_bound_thread_identity(),
            "only thread-self procfs files bind an opener identity"
        );
        match &mut self.kind {
            ProcfsKind::TimerSlack(target @ None) => *target = Some(tgid),
            ProcfsKind::ThreadStat | ProcfsKind::ThreadStatus => {
                self.bound_thread_identity = Some((tgid, tid, ppid));
                self.bound_thread_task = Some(opener);
            }
            _ => unreachable!("non-binding procfs kind requested an opener identity"),
        }
    }

    /// Record the path `readlink` of this file's descriptor link gives
    /// (`ProcfsFile::link_name`).
    pub(crate) fn bind_link_name(&mut self, name: PathBuf) {
        self.link_name = Some(name);
    }

    /// The path `readlink` of this file's descriptor link gives, if recorded
    /// at its open ([`Self::bind_link_name`]).
    pub(crate) fn link_name(&self) -> Option<&Path> {
        self.link_name.as_deref()
    }

    /// Pin the image a process's `environ` reads, the one the process held
    /// at the open (`ProcfsFile::exec_image`).
    pub(crate) fn pin_exec_image(&mut self, image: u64) {
        self.exec_image = Some(image);
    }

    /// The image a process's `environ` was pinned to at its open, if any
    /// ([`Self::pin_exec_image`]).
    pub(crate) fn pinned_exec_image(&self) -> Option<u64> {
        self.exec_image
    }

    /// Returns true when this snapshot consumes deterministic random bytes.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-955): Review deterministic kernel UUID generation.
    pub(crate) fn needs_random_uuid(&self) -> bool {
        self.kind == ProcfsKind::RandomUuid
    }

    /// Returns true for `/proc/cpuinfo`, which may be rendered from the
    /// virtual CPUID table instead of the host's file.
    pub(crate) fn is_cpuinfo(&self) -> bool {
        self.kind == ProcfsKind::Cpuinfo
    }

    /// Whether Linux answers a read of this file at a nonzero position with
    /// end of file: an integer sysctl (`proc_dointvec`,
    /// `proc_doulongvec_minmax`) formats its value only for a read from
    /// position 0, so a read that copied part of it is followed by end of
    /// file. Of the integer sysctls Detcore serves, only those whose every
    /// byte it renders follow this so far.
    fn reads_only_from_the_start(&self) -> bool {
        match self.kind {
            ProcfsKind::PtyNr => true,
            ProcfsKind::Fixed(file) => file.is_integer(),
            _ => false,
        }
    }

    /// Whether this is a process's cgroup file, which may be classified by
    /// the procfs entry a descriptor reaches as well as by its spelling: its
    /// rendering depends on no namespace, so it reads alike through any procfs
    /// mount. Kinds bound to the guest's own mounts, such as mountinfo, are
    /// not, as a file of another procfs mount fails their identity checks
    /// (Claude re-check of https://github.com/rrnewton/hermit/pull/4386).
    ///
    /// A task's `statm`, `io` and `arch_status` likewise: their bytes are the
    /// same for every task and every procfs mount.
    pub(crate) fn may_be_named_by_provenance(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::ProcessCgroup
                | ProcfsKind::Statm
                | ProcfsKind::ProcessIo
                | ProcfsKind::ArchStatus
        )
    }

    /// Whether a seek of this snapshot moves only from the start or the
    /// position, as the kernel's `seq_lseek` does, so that SEEK_END,
    /// SEEK_DATA and SEEK_HOLE are EINVAL before and after the snapshot is
    /// taken. `/proc/<pid>/cgroup` (Codex review of
    /// https://github.com/rrnewton/hermit/pull/4386), a process's mount
    /// tables, its `statm`, `io` and `arch_status`, and its `uid_map` and
    /// `gid_map` (`proc_uid_map_operations`' `.llseek = seq_lseek`,
    /// fs/proc/base.c in v7.3). The other process files served from a
    /// snapshot still seek as a memory file once read.
    pub(crate) fn seeks_only_from_start_or_position(&self) -> bool {
        matches!(
            self.kind,
            ProcfsKind::ProcessCgroup
                | ProcfsKind::Mountinfo
                | ProcfsKind::ProcessMounts
                | ProcfsKind::Statm
                | ProcfsKind::ProcessIo
                | ProcfsKind::ArchStatus
                | ProcfsKind::IdMap(..)
        )
    }

    /// Whether this is a `/proc/diskstats` Detcore opened as rendered, whose
    /// snapshot starts from the host's file as the run first read it, which
    /// the caller asks the coordinator for (`tool_global::host_diskstats`),
    /// in place of a template.
    pub(crate) fn renders_host_diskstats(&self) -> bool {
        self.rendered && self.kind == ProcfsKind::Diskstats
    }

    /// Whether this is a task's `arch_status`, which describes the CPU its
    /// task runs on: where the session renders `/proc/cpuinfo` the caller
    /// supplies its bytes from the virtual CPU's table
    /// (`ProcfsSnapshotContext::virtual_arch_status`), whether Detcore opened
    /// it as rendered or the kernel opened it.
    pub(crate) fn is_arch_status(&self) -> bool {
        self.kind == ProcfsKind::ArchStatus
    }

    /// Whether this is a task's `io`, whose every `show` asks Linux's
    /// `ptrace_may_access(task, PTRACE_MODE_READ_FSCREDS)` of the reader
    /// (`do_io_accounting`, fs/proc/base.c:3027-3041 in 6.17).
    pub(crate) fn is_process_io(&self) -> bool {
        self.kind == ProcfsKind::ProcessIo
    }

    /// Whether a read that cannot copy everything it formats fails with
    /// `EFAULT` and leaves the position where it was: a sysctl's
    /// `proc_sys_call_handler` copies its buffer in one `copy_to_iter` and
    /// reports any shortfall as a fault, where a `seq_file` returns the bytes
    /// it copied before the fault. Of the sysctls Detcore serves, only those
    /// whose every byte it renders follow this so far.
    pub(crate) fn faults_on_a_short_copy(&self) -> bool {
        match self.kind {
            ProcfsKind::RandomUuid | ProcfsKind::PtyNr => true,
            ProcfsKind::Fixed(file) => !file.is_seq_file(),
            _ => false,
        }
    }

    /// Returns true when this snapshot renders `btime`, the boot instant.
    pub(crate) fn needs_boot_time(&self) -> bool {
        self.kind == ProcfsKind::SystemStat
    }

    /// Normalizes and stores a complete snapshot captured from the kernel.
    // TODO-HUMAN-REVIEW(PR-723): Review procfs snapshot identity normalization.
    // TODO-HUMAN-REVIEW(PR-955): Review deterministic UUID snapshot input.
    pub(crate) fn initialize(&mut self, contents: Vec<u8>, context: ProcfsSnapshotContext) {
        let ProcfsSnapshotContext {
            virtual_uptime,
            kernel_stat_start_ticks,
            kernel_stat_parent,
            virtual_boot_time_seconds,
            virtual_realtime_seconds,
            virtual_pid,
            virtual_ppid,
            virtual_pty_count,
            fdinfo_identity,
            random_uuid,
            mapping_identities,
            mountinfo,
            virtual_cpuinfo,
            virtual_arch_status,
            machine,
            schedstat_runtime,
            published_sigblk,
            status_hides_ignored,
            status_held_ignored,
            cpus_allowed,
            lock_rows_kept,
            task_stat,
            task_status,
            fdinfo_rendering,
            fdinfo_locks,
        } = context;
        // Linux prints a task's `Cpus_allowed` with `nr_cpu_ids` bits.
        let cpus_allowed = cpus_allowed.map(|cpus| (cpus, machine.cpus));
        let mapping_identities = &mapping_identities;
        // A process's `stat`, or a task's `comm`, Detcore opened is rendered
        // from the task's facts, which the caller looked up for this read;
        // the template stands in for nothing.
        // A descriptor's fdinfo Detcore opened is its rendering, which the
        // caller made for this read.
        if self.rendered && self.is_fdinfo() {
            self.contents =
                Some(fdinfo_rendering.expect("a rendered fdinfo read without its rendering"));
            return;
        }
        if self.rendered && self.is_task_status() {
            let status = task_status.expect("a rendered status read without its task's facts");
            self.contents = Some(task_status::render_status(&status));
            return;
        }
        if self.renders_task_record() && !self.lists_locks() {
            let task_stat = task_stat.expect("a rendered stat read without its task's facts");
            self.contents = Some(if self.is_task_comm() {
                task_stat::render_comm(&task_stat.comm)
            } else {
                task_stat::render_stat(&task_stat)
            });
            return;
        }
        let mut sanitize_refusal: Option<String> = None;
        // A `stat` the kernel opened shows the start Detcore records for the
        // task it describes, as Detcore's own rendering does; 0 for a task
        // Detcore did not create (Hermit's own init). Where Detcore cannot
        // name that task, the snapshot is the sanitizer's named refusal (a
        // policy refusal under strict, EIO otherwise), never a start time
        // made up for it. A caller that supplies no start (`None`) gets 0, as
        // before starts were recorded.
        let stat_start = || {
            kernel_stat_start_ticks
                .clone()
                .unwrap_or(Ok(0))
                .map_err(|why| {
                    counted_refusal_reason(
                        "stat",
                        format!("Detcore cannot name the task whose start time (field 22) it shows: {why}"),
                    )
                })
        };
        // And its parent (field 4) as it is at this read, as Linux's
        // `do_task_stat` takes `real_parent` when it shows the file, so a task
        // whose parent exited after the open shows the parent that adopted
        // it: for a reader of the bound task's own process, its own `getppid`
        // at this read (`virtual_ppid`); for another reader, the one the
        // caller found for the bound task (`kernel_stat_parent`), or `Err`
        // naming why it could not, which refuses the snapshot by name.
        let current_parent = || match kernel_stat_parent.clone() {
            None => Ok(virtual_ppid),
            Some(Ok(parent)) => Ok(parent),
            Some(Err(why)) => Err(counted_refusal_reason(
                "stat",
                format!("Detcore cannot name the parent (field 4) of the task it shows: {why}"),
            )),
        };
        self.contents = Some(match &self.kind {
            // A process's own `stat` shows the process its open bound, not
            // the reader: its pid (field 1) as it was numbered at that open,
            // which a task keeps, and its parent (field 4) as it is now
            // (`current_parent`). Without a binding (a caller that binds
            // none), the snapshot's own identity, as before bindings.
            ProcfsKind::Stat => {
                let identity = match self.bound_opener_process {
                    None => Ok((virtual_pid, virtual_ppid)),
                    Some(opener) => current_parent().map(|parent| (opener.pid, parent)),
                };
                checked_or_refusal(
                    identity.and_then(|identity| {
                        stat_start().and_then(|start_ticks| {
                            sanitize_stat_checked(&contents, Some(identity), start_ticks)
                        })
                    }),
                    &mut sanitize_refusal,
                )
            }
            ProcfsKind::Status => checked_or_refusal(
                sanitize_status_held_checked(
                    &contents,
                    Some((virtual_pid, virtual_pid, virtual_ppid)),
                    published_sigblk,
                    status_hides_ignored,
                    status_held_ignored,
                    cpus_allowed,
                ),
                &mut sanitize_refusal,
            ),
            // A thread's own `stat` shows the thread its open bound: its tid
            // (field 1) as it was numbered at that open, and its process's
            // parent (field 4) as it is now (`current_parent`), not the parent
            // at the open its identity also holds. One whose open bound none
            // (no supported route opens one so) is the same named refusal as
            // a start Detcore cannot name, not a panic.
            ProcfsKind::ThreadStat => checked_or_refusal(
                self.bound_thread_identity
                    .ok_or_else(|| {
                        counted_refusal_reason(
                            "stat",
                            "Detcore cannot name the thread a /proc/thread-self/stat shows: its \
                             open bound no thread identity",
                        )
                    })
                    .and_then(|(_, tid, _)| current_parent().map(|parent| (tid, parent)))
                    .and_then(|identity| {
                        stat_start().and_then(|start_ticks| {
                            sanitize_stat_checked(&contents, Some(identity), start_ticks)
                        })
                    }),
                &mut sanitize_refusal,
            ),
            ProcfsKind::ThreadStatus => {
                let (tgid, tid, ppid) = self
                    .bound_thread_identity
                    .expect("thread-self status was not bound when opened");
                checked_or_refusal(
                    sanitize_status_held_checked(
                        &contents,
                        Some((tgid, tid, ppid)),
                        published_sigblk,
                        status_hides_ignored,
                        status_held_ignored,
                        cpus_allowed,
                    ),
                    &mut sanitize_refusal,
                )
            }
            ProcfsKind::ProcessStat => {
                let sanitized = checked_or_refusal(
                    stat_start().and_then(|start_ticks| {
                        sanitize_stat_checked(&contents, None, start_ticks)
                    }),
                    &mut sanitize_refusal,
                );
                match (&self.guest_numbers, sanitize_refusal.is_none()) {
                    (Some(numbers), true) => checked_or_refusal(
                        renumber_stat_checked(&sanitized, numbers),
                        &mut sanitize_refusal,
                    ),
                    _ => sanitized,
                }
            }
            ProcfsKind::Statm => {
                checked_or_refusal(sanitize_statm_checked(&contents), &mut sanitize_refusal)
            }
            ProcfsKind::ProcessStatus => {
                let sanitized = checked_or_refusal(
                    sanitize_status_held_checked(
                        &contents,
                        None,
                        published_sigblk,
                        status_hides_ignored,
                        status_held_ignored,
                        cpus_allowed,
                    ),
                    &mut sanitize_refusal,
                );
                match (&self.guest_numbers, sanitize_refusal.is_none()) {
                    (Some(numbers), true) => checked_or_refusal(
                        renumber_status_checked(&sanitized, numbers),
                        &mut sanitize_refusal,
                    ),
                    _ => sanitized,
                }
            }
            ProcfsKind::TimerSlack(_) => {
                unreachable!("timer-slack procfs content is generated from ThreadState")
            }
            ProcfsKind::SystemStat => sanitize_system_stat(
                &contents,
                virtual_uptime.whole_seconds(),
                virtual_boot_time_seconds.expect("system stat snapshot omitted its boot time"),
                machine.cpus,
            ),
            // Rendered only where CPUID is virtualized and intercepted, so a
            // rendered snapshot always has the virtual CPU's table; the
            // kernel's file, which the template stands in for, was never read.
            ProcfsKind::Cpuinfo if self.rendered => virtual_cpuinfo
                .expect("Detcore renders /proc/cpuinfo only from the virtual CPUID table"),
            ProcfsKind::Cpuinfo => {
                virtual_cpuinfo.unwrap_or_else(|| sanitize_cpuinfo(&contents, machine.cpus))
            }
            ProcfsKind::Diskstats => sanitize_diskstats(&contents),
            ProcfsKind::ProcessIo => checked_or_refusal(
                sanitize_process_io_checked(&contents),
                &mut sanitize_refusal,
            ),
            ProcfsKind::Uptime => sanitize_uptime(&contents, virtual_uptime),
            ProcfsKind::BlockStat => sanitize_block_stat(&contents),
            ProcfsKind::NodeMeminfo => sanitize_node_meminfo(&contents),
            ProcfsKind::NodeNumastat => sanitize_node_numastat(&contents),
            ProcfsKind::HwmonInput => sanitize_numeric_scalar(&contents),
            ProcfsKind::ScalingCurFreq => sanitize_scaling_cur_freq(&contents),
            ProcfsKind::Sockstat => sanitize_sockstat(&contents),
            ProcfsKind::UeventSeqnum => sanitize_uevent_seqnum(&contents),
            ProcfsKind::CpuList(set) => sanitize_cpu_list(&contents, set.cpus(machine.cpus)),
            ProcfsKind::CpuMask(set) => {
                sanitize_cpu_mask(&contents, set.cpus(machine.cpus), machine.cpus)
            }
            ProcfsKind::CpuConstant(file) => file.contents(),
            ProcfsKind::DeviceNode(file) => file.contents(&contents),
            ProcfsKind::IdMap(_, view) => sanitize_id_map(&contents, *view),
            ProcfsKind::Fixed(file) => file.contents(&machine),
            ProcfsKind::BtrfsBytesMayUse => sanitize_btrfs_bytes_may_use(&contents),
            ProcfsKind::BlockInflight => sanitize_block_inflight(&contents),
            ProcfsKind::IrqPerCpuCount => sanitize_irq_per_cpu_count(&contents),
            ProcfsKind::PtyNr => sanitize_pty_nr(&contents, virtual_pty_count),
            ProcfsKind::SelfSched => checked_or_refusal(
                sanitize_self_sched_checked(&contents),
                &mut sanitize_refusal,
            ),
            ProcfsKind::Fdinfo => checked_or_refusal(
                sanitize_fdinfo_checked(&contents, fdinfo_identity, fdinfo_locks.as_ref()),
                &mut sanitize_refusal,
            ),
            ProcfsKind::NumaMaps => sanitize_numa_maps(&contents),
            ProcfsKind::SmapsRollup => sanitize_smaps_rollup(&contents),
            // Rendered only where CPUID is virtualized and intercepted, from
            // the virtual CPU's table; the template stands in for nothing.
            ProcfsKind::ArchStatus if self.rendered => virtual_arch_status
                .expect("Detcore renders arch_status only from the virtual CPUID table"),
            // One the kernel opened (through `..`, after `chroot`, under
            // record and replay) is the virtual CPU's too where the session
            // renders `/proc/cpuinfo`, as a kernel-opened `/proc/cpuinfo` is:
            // the host's AVX-512 line would describe a CPU the guest's CPUID
            // instruction does not show. Elsewhere the guest sees the host's
            // CPU, and the host's file, sanitized.
            ProcfsKind::ArchStatus => {
                virtual_arch_status.unwrap_or_else(|| sanitize_arch_status(&contents))
            }
            ProcfsKind::ProcessCgroup => sanitize_process_cgroup(&contents),
            // Binary, and Detcore's own record: kept as it is. A `comm` the
            // kernel opened is never classified (`Self::kernel_served`), so
            // only a rendered one is initialized, above.
            ProcfsKind::ProcessAuxv
            | ProcfsKind::ProcessCmdline
            | ProcfsKind::ProcessEnviron
            | ProcfsKind::ProcessComm => contents.to_vec(),
            ProcfsKind::CpuidleCounter => sanitize_cpuidle_counter(&contents),
            ProcfsKind::Smaps => sanitize_smaps(&contents, mapping_identities),
            ProcfsKind::Maps => {
                let rendered = sanitize_maps(&contents, mapping_identities);
                // Retain the exact served vector when diagnosing a divergence,
                // without a second procfs read. DEBUG formatting can allocate
                // after capture; INFO runs do not format these bytes. Omission
                // is explicit rather than a misleading truncated snapshot.
                if rendered.len() <= 64 * 1024 {
                    tracing::debug!(
                        "PROCFS_MAPS_SNAPSHOT len={} bytes={:02x?}",
                        rendered.len(),
                        rendered.as_slice()
                    );
                } else {
                    tracing::debug!(
                        "PROCFS_MAPS_SNAPSHOT omitted=oversize len={}",
                        rendered.len()
                    );
                }
                rendered
            }
            ProcfsKind::Pressure => sanitize_pressure(&contents),
            ProcfsKind::TaskSchedstat => sanitize_task_schedstat(&contents, schedstat_runtime),
            ProcfsKind::SoftnetStat => sanitize_softnet_stat(machine.cpus),
            ProcfsKind::Protocols => sanitize_protocols(&contents),
            ProcfsKind::BtrfsBytesReserved => sanitize_btrfs_bytes_reserved(&contents),
            ProcfsKind::BtrfsBytesPinned => sanitize_btrfs_bytes_pinned(&contents),
            ProcfsKind::Rtc => sanitize_rtc(&contents, virtual_realtime_seconds),
            ProcfsKind::NetlinkSockets => checked_or_refusal(
                sanitize_netlink_sockets_checked(&contents),
                &mut sanitize_refusal,
            ),
            ProcfsKind::Locks => {
                sanitize_locks(&locks::keep_lock_rows(&contents, lock_rows_kept.as_deref()))
            }
            ProcfsKind::NodeVmstat => sanitize_node_vmstat(&contents),
            ProcfsKind::CppcFeedback => sanitize_cppc_feedback(&contents),
            ProcfsKind::UnixSockets => checked_or_refusal(
                sanitize_unix_sockets_checked(&contents),
                &mut sanitize_refusal,
            ),
            ProcfsKind::InetSockets => checked_or_refusal(
                sanitize_inet_sockets_checked(&contents),
                &mut sanitize_refusal,
            ),
            ProcfsKind::BtrfsCommitStats => sanitize_btrfs_commit_stats(&contents),
            ProcfsKind::SysfsRtcDate | ProcfsKind::SysfsRtcTime | ProcfsKind::SysfsRtcEpoch => {
                sanitize_sysfs_rtc_attribute(&contents, self.kind.clone(), virtual_realtime_seconds)
            }
            ProcfsKind::ThpCounter => sanitize_thp_counter(&contents),
            ProcfsKind::ModuleRefcnt(module) => sanitize_module_refcnt(&contents, module.as_str()),
            ProcfsKind::Mountinfo => sanitize_mountinfo(
                &contents,
                mountinfo
                    .as_ref()
                    .expect("mountinfo identities were not prepared"),
            ),
            // The container mount table's rendering, or the kernel's bytes
            // where the run has no table: neither carries an identity Detcore
            // numbers (no mount ID, device or peer group).
            ProcfsKind::ProcessMounts => contents,
            ProcfsKind::RandomUuid => sanitize_random_uuid(
                &contents,
                random_uuid.expect("random UUID snapshot omitted deterministic bytes"),
            ),
        });
        self.sanitize_refusal = sanitize_refusal;
        if self.sanitize_refusal.is_some() {
            // Hold no snapshot while refused: the placeholder bytes
            // must never be servable as an empty file, and
            // `needs_snapshot` staying true keeps every later read on
            // the refusal gate's path.
            self.contents = None;
        }
    }

    /// Returns the next bytes from the normalized snapshot, consuming them as
    /// a read that copies all of them would.
    #[cfg(test)]
    pub(crate) fn take(&mut self, maximum: usize) -> Option<Vec<u8>> {
        let offset = self.offset;
        let bytes = self.take_at(offset, maximum)?;
        self.commit_read(offset, bytes.len());
        Some(bytes)
    }

    /// Advance the shared cursor by the bytes a sequential read copied to the
    /// caller. Like a seq_file read, a read that faults before copying
    /// anything leaves the cursor where it was.
    pub(crate) fn commit_read(&mut self, offset: usize, copied: usize) {
        assert_eq!(
            self.offset, offset,
            "procfs cursor changed between preview and commit"
        );
        self.offset = self.offset.saturating_add(copied);
        self.read_pos = Some(self.offset);
    }

    /// Whether this is a timer-slack procfs file, including the `self` alias
    /// whose target is still unbound.
    pub(crate) fn is_timer_slack(&self) -> bool {
        matches!(self.kind, ProcfsKind::TimerSlack(_))
    }

    /// Return the task id bound to a top-level timer-slack procfs file.
    pub(crate) fn timer_slack_target(&self) -> Option<i32> {
        match self.kind {
            ProcfsKind::TimerSlack(Some(target)) => Some(target),
            ProcfsKind::TimerSlack(None) => {
                unreachable!("/proc/self/timerslack_ns was not bound at open time")
            }
            _ => None,
        }
    }

    /// Bind a timer-slack procfs file to the raw inode resolved by its open.
    pub(crate) fn bind_timer_slack_identity(&mut self, device: u64, inode: u64) {
        self.timer_slack_target()
            .expect("only timer-slack procfs files have task identities");
        self.timer_slack_identity = Some((device, inode));
    }

    /// Return the task and raw proc inode captured by the successful open.
    pub(crate) fn timer_slack_binding(&self) -> Option<(i32, u64, u64)> {
        let target = self.timer_slack_target()?;
        let (device, inode) = self
            .timer_slack_identity
            .expect("timer-slack procfs file lacks open-time inode identity");
        Some((target, device, inode))
    }

    /// Preview bytes from the open file description's timer-slack snapshot.
    /// Linux keeps a partial-read snapshot until the description is rewound,
    /// but does not create or consume that snapshot when copying to userspace
    /// fails.
    pub(crate) fn preview_timer_slack(
        &self,
        value: u64,
        maximum: usize,
    ) -> Option<TimerSlackReadPreview> {
        self.timer_slack_target()?;
        let snapshot = self
            .contents
            .clone()
            .unwrap_or_else(|| format!("{value}\n").into_bytes());
        let start = self.offset.min(snapshot.len());
        let end = start.saturating_add(maximum).min(snapshot.len());
        Some(TimerSlackReadPreview {
            bytes: snapshot[start..end].to_vec(),
            snapshot,
            offset: self.offset,
        })
    }

    /// Commit only bytes successfully copied from a sequential preview.
    pub(crate) fn commit_timer_slack_read(
        &mut self,
        preview: &TimerSlackReadPreview,
        copied: usize,
    ) {
        assert!(copied <= preview.bytes.len());
        if copied == 0 {
            return;
        }
        assert_eq!(
            self.offset, preview.offset,
            "timer-slack cursor changed between preview and commit"
        );
        match &self.contents {
            Some(contents) => assert_eq!(
                contents, &preview.snapshot,
                "timer-slack snapshot changed between preview and commit"
            ),
            None => self.contents = Some(preview.snapshot.clone()),
        }
        self.offset = self.offset.saturating_add(copied);
    }

    /// A positioned procfs read regenerates the scalar and does not change the
    /// shared cursor or its cached partial-read snapshot.
    pub(crate) fn take_timer_slack_at(
        &self,
        value: u64,
        offset: usize,
        maximum: usize,
    ) -> Option<Vec<u8>> {
        self.timer_slack_target()?;
        let contents = format!("{value}\n").into_bytes();
        let start = offset.min(contents.len());
        let end = start.saturating_add(maximum).min(contents.len());
        Some(contents[start..end].to_vec())
    }

    /// Returns bytes at an explicit offset without changing the shared cursor.
    pub(crate) fn take_at(&self, offset: usize, maximum: usize) -> Option<Vec<u8>> {
        let contents = self.contents.as_ref()?;
        if offset > 0 && self.reads_only_from_the_start() {
            return Some(Vec::new());
        }
        let start = offset.min(contents.len());
        let end = start.saturating_add(maximum).min(contents.len());
        Some(contents[start..end].to_vec())
    }

    /// Returns the shared cursor and initialized snapshot length.
    pub(crate) fn position(&self) -> (usize, Option<usize>) {
        (self.offset, self.contents.as_ref().map(Vec::len))
    }

    /// Updates the shared cursor used by all aliases of this open file. A
    /// process's `uid_map` or `gid_map` seeks through its iterator instead
    /// ([`Self::seek_id_map`]).
    pub(crate) fn set_offset(&mut self, offset: usize) {
        self.offset = offset;
        if matches!(
            self.kind,
            ProcfsKind::TimerSlack(_) | ProcfsKind::TaskSchedstat
        ) && offset == 0
        {
            // seq_file regenerates its single-record snapshot after rewind.
            self.contents = None;
        }
    }

    /// Drop the snapshot of a task's `schedstat` before a read at 0, by the
    /// cursor or positioned, so the read shows the task's runtime now.
    /// Nothing for any other file or position.
    pub(crate) fn drop_snapshot_for_read_at(&mut self, position: u64) {
        if self.kind == ProcfsKind::TaskSchedstat && position == 0 {
            self.contents = None;
        }
    }

    /// After a write to a process's `uid_map` or `gid_map` that the kernel
    /// took (`written` bytes, never none: a vector of no bytes reaches no
    /// `map_write`, `vfs_writev` returning 0 first, fs/read_write.c:1048-1050
    /// at v7.3, and leaves the position alone), the file position is the
    /// count written: Linux's `map_write` takes a write only at position 0
    /// and then sets `*ppos = count` (kernel/user_namespace.c:946-948 and
    /// 1104 at v7.3). The write leaves the iterator as it was
    /// ([`Self::id_map_cursor`]).
    pub(crate) fn note_id_map_written(&mut self, written: std::num::NonZeroUsize) {
        if self.is_id_map() {
            self.offset = written.get();
        }
    }

    /// Moves the shared cursor as the guest's `lseek` does: as
    /// [`Self::set_offset`], and a rewind of a rendered per-process file
    /// drops its snapshot, which the next read takes again, as Linux's
    /// `single_open` file runs its `show` again after a rewind (and finds the
    /// task gone, ESRCH, once it is). Adopting a position Detcore did not
    /// choose (a placeholder's, after a backend rediscovers the descriptor)
    /// is no rewind and keeps the snapshot.
    pub(crate) fn seek_to(&mut self, offset: usize) {
        if self.follows_record_sequence() {
            self.seek_task_record(offset);
            return;
        }
        self.set_offset(offset);
        if offset == 0 && self.rendered && self.shows_at_read() {
            self.contents = None;
        }
    }

    /// Moves the cursor of a file that follows its record's sequence
    /// ([`Self::follows_record_sequence`]) as Linux's `seq_lseek` does
    /// (fs/seq_file.c:308-340 in 6.17), and says whether the caller must run
    /// the record's `show` now: a seek to anywhere but where the sequence is
    /// `traverse`s there, which drops the buffered record and, for a positive
    /// position, runs `show` at the seek, not at the next read, so a rename
    /// between the seek and the read does not reach it, and a task gone or an
    /// `io` refused fails the seek. A traverse to 0 runs no `show` (the next
    /// read does). A seek to where the sequence is keeps the buffered record.
    pub(crate) fn seek_task_record(&mut self, offset: usize) -> bool {
        let traverses = self.sequence_position() != offset;
        self.offset = offset;
        if traverses {
            self.contents = None;
            self.read_pos = Some(offset);
        }
        traverses && offset > 0
    }

    /// Where a file whose record's `show` failed during a seek is left, as
    /// `seq_lseek` leaves it (fs/seq_file.c:327-332 in 6.17): the cursor and
    /// the sequence at 0, nothing buffered.
    pub(crate) fn reset_task_record(&mut self) {
        self.offset = 0;
        self.read_pos = Some(0);
        self.contents = None;
    }

    /// The descriptor a kernel-opened fdinfo describes, whose bytes the
    /// snapshot sanitizes (`sanitize_fdinfo`). None for one Detcore renders
    /// ([`Self::rendered_fdinfo_target`]), which has no kernel bytes.
    pub(crate) fn target_fd(&self) -> Option<i32> {
        self.target_fd.filter(|_| !self.rendered)
    }

    /// For an `fdinfo`, whose descriptor table its path names
    /// ([`FdinfoOwner`]).
    pub(crate) fn fdinfo_owner(&self) -> Option<FdinfoOwner> {
        self.fdinfo_owner
    }

    /// Bind an `fdinfo` to the task its path named at this open, for an
    /// opener that is thread `tid` of process `pid` (`opener`, in Detcore's
    /// numbers), as the kernel resolves `self` and `thread-self` at the open
    /// ([`FdinfoTable`]). `None` where the opener's numbers are not the
    /// path's (a nested PID namespace, a file not classified by its spelling,
    /// or a spelling the walk did not follow): nothing is bound, and the
    /// read gets no lock-line account (`fdinfo_names_callers_table` in
    /// syscalls/files.rs says what it shows instead).
    pub(crate) fn bind_fdinfo_table(&mut self, opener: Option<(i32, i32)>) {
        self.fdinfo_table = self
            .fdinfo_owner
            .zip(opener)
            .map(|(owner, (pid, tid))| owner.resolve(pid, tid));
    }

    /// For an `fdinfo`, the task whose table it shows, as its open bound it
    /// ([`ProcfsFile::bind_fdinfo_table`]).
    pub(crate) fn fdinfo_table(&self) -> Option<FdinfoTable> {
        self.fdinfo_table
    }

    /// Keep an `fdinfo`'s binding only if `opened`, the link of the
    /// descriptor the kernel's open returned, names the same task by number
    /// and the same descriptor: `/proc/<pid>/fdinfo/<fd>` names the process,
    /// and `/proc/<pid>/task/<tid>/fdinfo/<fd>` the thread. The kernel prints
    /// that link from the file it opened (`d_path`), whatever the spelling
    /// was, so it names the task whose table the file shows
    /// (`seq_fdinfo_open`) and the descriptor it describes. Any other link,
    /// or none, unbinds: the read's lock lines are then refused by name
    /// (`sanitize_fdinfo_checked`).
    pub(crate) fn confirm_fdinfo_table(&mut self, opened: Option<&Path>) {
        self.confirm_fdinfo_table_against(opened, self.fdinfo_table);
    }

    /// [`Self::confirm_fdinfo_table`] where the binding is expected in
    /// other numbers than this run's, as a recorded link needs
    /// ([`RecordingCaller`]), or where no expectation could be had at all:
    /// `expected` of `None` confirms nothing, so a bound table is unbound
    /// in recording and replay alike rather than compared against numbers
    /// the link was never written in. The binding kept stays in this run's
    /// numbers.
    pub(crate) fn confirm_fdinfo_table_against(
        &mut self,
        opened: Option<&Path>,
        expected: Option<FdinfoTable>,
    ) {
        let opened = opened.and_then(Path::to_str);
        let named = opened
            .and_then(parse_fdinfo_owner)
            .and_then(|owner| match owner {
                FdinfoOwner::Process(process) => Some(FdinfoTable {
                    process,
                    thread: None,
                }),
                FdinfoOwner::Thread {
                    process: Some(process),
                    thread,
                } => Some(FdinfoTable {
                    process,
                    thread: Some(thread),
                }),
                // A link names its task by number, never by a selector.
                FdinfoOwner::SelfProcess
                | FdinfoOwner::ThreadSelf
                | FdinfoOwner::Thread { process: None, .. } => None,
            });
        let same_descriptor = opened.and_then(parse_fdinfo_target) == self.target_fd;
        if self.fdinfo_table.is_some()
            && (expected.is_none() || named != expected || !same_descriptor)
        {
            self.fdinfo_table = None;
        }
    }
}

/// The task a `/proc/<pid>[/task/<tid>]/fdinfo/<name>` spelling (with `self`
/// and `thread-self`) names, whatever its last component is
/// (`Detcore::rendered_procfs_at`, for a name that is no descriptor number).
pub(crate) fn fdinfo_spelling_task(path: &Path) -> Option<ProcfsTask> {
    let normalized = normalize_observed_path(path)?;
    let (directory, name) = normalized.to_str()?.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    ProcfsTask::parse(directory, "fdinfo")
}

/// Whether `path` spells `/proc/mounts`, Linux's symbolic link to the
/// caller's `self/mounts`.
pub(crate) fn is_proc_mounts_link(path: &Path) -> bool {
    normalize_observed_path(path).as_deref() == Some(Path::new("/proc/mounts"))
}

fn normalize_observed_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => return None,
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Some(normalized)
}

fn is_process_file_path(path: &str, filename: &str) -> bool {
    let Some(relative) = path.strip_prefix("/proc/") else {
        return false;
    };
    let components = relative.split('/').collect::<Vec<_>>();
    match components.as_slice() {
        [task, candidate] => is_proc_task_name(task) && *candidate == filename,
        [process, "task", thread, candidate] => {
            is_proc_process_name(process) && is_numeric_id(thread) && *candidate == filename
        }
        _ => false,
    }
}

/// Parse only the spellings Linux actually exposes for timer slack.
///
/// The outer `Option` distinguishes "not this file" from `/proc/self`, whose
/// target is bound at open time. Numeric components are namespace-visible TIDs,
/// including non-leaders reachable through the top-level `/proc/<tid>` lookup.
fn parse_timer_slack_target(path: &str) -> Option<Option<i32>> {
    let relative = path.strip_prefix("/proc/")?;
    let components = relative.split('/').collect::<Vec<_>>();
    let [task, "timerslack_ns"] = components.as_slice() else {
        return None;
    };
    if *task == "self" {
        return Some(None);
    }
    let target = task.parse::<i32>().ok().filter(|target| *target > 0)?;
    Some(Some(target))
}

/// Whether `path` spells the opener's own process's `mem` file, by the
/// spellings Linux exposes: `/proc/self/mem`, `/proc/thread-self/mem`,
/// `/proc/<n>/mem` with `n` the opener's pid or tid as `/proc` spells them,
/// and `/proc/<self or the opener's pid>/task/<tid>/mem`. Every thread of a
/// process names the same memory: `proc_mem_open` takes the task's `mm`
/// (fs/proc/base.c). `own` is the opener's (pid, tid) as `/proc` spells
/// them, `None` in a nested PID namespace, where only the `self` and
/// `thread-self` spellings count. Another process's `mem` is not this.
pub(crate) fn is_own_process_mem_path(path: &Path, own: Option<(i32, i32)>) -> bool {
    let Some(path) = normalize_observed_path(path) else {
        return false;
    };
    let Some(relative) = path.to_str().and_then(|text| text.strip_prefix("/proc/")) else {
        return false;
    };
    let number = |name: &str| name.parse::<i32>().ok().filter(|n| *n > 0);
    let own_pid =
        |name: &str| name == "self" || own.is_some_and(|(pid, _)| number(name) == Some(pid));
    match relative.split('/').collect::<Vec<_>>().as_slice() {
        [task, "mem"] => {
            *task == "thread-self"
                || own_pid(task)
                || own.is_some_and(|(_, tid)| number(task) == Some(tid))
        }
        [process, "task", thread, "mem"] => own_pid(process) && number(thread).is_some(),
        _ => false,
    }
}

/// Whether `path` spells some task's `mem` file (`/proc/<task>/mem`,
/// `/proc/<process>/task/<thread>/mem`), the opener's own or not
/// ([`is_own_process_mem_path`] tells which).
pub(crate) fn is_process_mem_path(path: &Path) -> bool {
    normalize_observed_path(path)
        .and_then(|path| path.to_str().map(|text| is_process_file_path(text, "mem")))
        .unwrap_or(false)
}

/// The caller of an open in two numberings: this run's, which is what
/// bindings hold, and the recording's, which is what a recorded descriptor
/// link spells.
///
/// Ptrace does not virtualize pids, so a binding taken at an open carries
/// the host pid of the run that took it, while the link the recording read
/// for the same open carries the recording's pid. The CLI container gives
/// every run a fresh PID namespace with the same baseline and never shows
/// the difference; a library recording, whose guests draw pids from the
/// caller's namespace, does. Comparing the two by number unbinds in replay
/// a table recording served, so Detcore reads `/proc/thread-self` through
/// the recording (`Detcore::recorded_caller`) and puts the expectation in
/// the recording's numbers here.
///
/// Only the tasks the probe names move: the caller's process, the caller's
/// thread, and the leader's thread, since a leader's tid is its pid. A task
/// it doesn't name gets no expectation at all, in recording as much as in
/// replay, because an expectation built from two runs' numbers can equal a
/// real task of the recording where the numbers cross: a sibling whose
/// replay tid is the recording caller's pid would otherwise be expected as
/// the recording's leader, which is exactly what a directory swap puts in
/// front of the check. A sibling thread's table, opened by a thread that
/// isn't that sibling, therefore stays unconfirmed in both runs, and its
/// lock lines are refused by name rather than served in one run and
/// diverged on in the other (minibeads dh-8b4hxd).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecordingCaller {
    caller: (i32, i32),
    recorded: (i32, i32),
}

impl RecordingCaller {
    /// `None` where leader topology disagrees, which Linux procfs holds
    /// across every PID namespace: a crafted probe that makes a thread its
    /// own leader, or the reverse, would otherwise let two tasks share an
    /// expectation. Both runs read it from the same recorded bytes.
    pub(crate) fn new(caller: (i32, i32), recorded: (i32, i32)) -> Option<Self> {
        ((recorded.0 == recorded.1) == (caller.0 == caller.1)).then_some(Self { caller, recorded })
    }

    /// The numbers a `/proc/thread-self` link spells, `<pid>/task/<tid>`,
    /// where it spells that and nothing else.
    pub(crate) fn parse_thread_self(link: &[u8]) -> Option<(i32, i32)> {
        fn canonical(text: &str) -> Option<i32> {
            (!text.is_empty()
                && !text.starts_with('0')
                && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
        }
        let mut parts = std::str::from_utf8(link).ok()?.split('/');
        let pid = canonical(parts.next()?)?;
        if parts.next()? != "task" {
            return None;
        }
        let tid = canonical(parts.next()?)?;
        parts.next().is_none().then_some((pid, tid))
    }

    fn task(&self, process: i32, thread: Option<i32>) -> Option<(i32, Option<i32>)> {
        if process != self.caller.0 {
            return None;
        }
        let thread = match thread {
            None => None,
            Some(thread) if thread == self.caller.1 => Some(self.recorded.1),
            Some(thread) if thread == self.caller.0 => Some(self.recorded.0),
            Some(_) => return None,
        };
        Some((self.recorded.0, thread))
    }

    /// A bound fdinfo table in the recording's numbers, where the probe
    /// names its task at all.
    pub(crate) fn fdinfo_table(&self, table: FdinfoTable) -> Option<FdinfoTable> {
        self.task(table.process, table.thread)
            .map(|(process, thread)| FdinfoTable { process, thread })
    }
}

/// Whose descriptor table a `/proc/.../fdinfo/<fd>` path names, as its
/// spelling says once `..` is resolved: the opener's process (`self`), the
/// opener's thread (`thread-self`), a process's by its number, or a thread's
/// by its number below a process (`self` or a number, `None` for `self`).
/// The kernel resolves the spelling when the file is opened and keeps that
/// task's inode (`seq_fdinfo_open`, fs/proc/fd.c), so the file shows that
/// task's table to whoever reads it later ([`FdinfoTable`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum FdinfoOwner {
    SelfProcess,
    ThreadSelf,
    Process(i32),
    Thread { process: Option<i32>, thread: i32 },
}

/// The task whose descriptor table an opened fdinfo shows, resolved at its
/// open from the path's spelling ([`FdinfoOwner`]) and the opener's
/// numbers: a process, or a thread of one. It stays with the open file
/// description, through a fork and a descriptor's transfer, as the kernel's
/// file keeps its inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct FdinfoTable {
    pub(crate) process: i32,
    pub(crate) thread: Option<i32>,
}

impl FdinfoOwner {
    /// The task this spelling names for an opener that is thread `tid` of
    /// process `pid`.
    fn resolve(self, pid: i32, tid: i32) -> FdinfoTable {
        match self {
            Self::SelfProcess => FdinfoTable {
                process: pid,
                thread: None,
            },
            Self::ThreadSelf => FdinfoTable {
                process: pid,
                thread: Some(tid),
            },
            Self::Process(process) => FdinfoTable {
                process,
                thread: None,
            },
            Self::Thread { process, thread } => FdinfoTable {
                process: process.unwrap_or(pid),
                thread: Some(thread),
            },
        }
    }
}

fn parse_fdinfo_owner(path: &str) -> Option<FdinfoOwner> {
    let relative = path.strip_prefix("/proc/")?;
    match relative.split('/').collect::<Vec<_>>().as_slice() {
        ["self", "fdinfo", _] => Some(FdinfoOwner::SelfProcess),
        ["thread-self", "fdinfo", _] => Some(FdinfoOwner::ThreadSelf),
        [process, "fdinfo", _] if is_numeric_id(process) => {
            Some(FdinfoOwner::Process(process.parse().ok()?))
        }
        [process, "task", thread, "fdinfo", _]
            if is_proc_process_name(process) && is_numeric_id(thread) =>
        {
            let process = match *process {
                "self" => None,
                number => Some(number.parse().ok()?),
            };
            Some(FdinfoOwner::Thread {
                process,
                thread: thread.parse().ok()?,
            })
        }
        _ => None,
    }
}

fn parse_fdinfo_target(path: &str) -> Option<i32> {
    let relative = path.strip_prefix("/proc/")?;
    let components = relative.split('/').collect::<Vec<_>>();
    let fd = match components.as_slice() {
        [task, "fdinfo", fd] if is_proc_task_name(task) => *fd,
        [process, "task", thread, "fdinfo", fd]
            if is_proc_process_name(process) && is_numeric_id(thread) =>
        {
            *fd
        }
        _ => return None,
    };
    fd.parse().ok()
}

const VIRTUAL_CPU_FREQUENCY_KHZ: u64 = 1_000_000;

/// The attribute a path names in a cpufreq policy directory, by either of
/// Linux's spellings: `cpu/cpuN/cpufreq/<attribute>` or
/// `cpu/cpufreq/policyN/<attribute>`.
fn cpufreq_policy_attribute(path: &Path) -> Option<&str> {
    let relative = path.strip_prefix("/sys/devices/system/cpu").ok()?;
    let components = relative
        .iter()
        .map(|component| component.to_str())
        .collect::<Option<Vec<_>>>()?;
    let numbered = |name: &str, prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
    };
    match components.as_slice() {
        [cpu, "cpufreq", attribute] if numbered(cpu, "cpu") => Some(*attribute),
        ["cpufreq", policy, attribute] if numbered(policy, "policy") => Some(*attribute),
        _ => None,
    }
}

fn is_cpufreq_policy_value_path(path: &Path) -> bool {
    let Some(attribute) = cpufreq_policy_attribute(path) else {
        return false;
    };
    matches!(
        attribute,
        "scaling_cur_freq"
            | "cpuinfo_cur_freq"
            | "cpuinfo_avg_freq"
            | "cpuinfo_min_freq"
            | "cpuinfo_max_freq"
            | "scaling_min_freq"
            | "scaling_max_freq"
    )
}

fn is_proc_task_name(name: &str) -> bool {
    matches!(name, "self" | "thread-self") || is_numeric_id(name)
}

fn is_proc_process_name(name: &str) -> bool {
    name == "self" || is_numeric_id(name)
}

fn is_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_block_stat_path(path: &str) -> bool {
    path.strip_prefix("/sys/block/")
        .and_then(|path| path.strip_suffix("/stat"))
        .is_some_and(|device| !device.is_empty() && !device.contains('/'))
}

/// The topology attributes Linux prints as CPU lists and as masks.
const CPU_TOPOLOGY_ATTRIBUTES: [&str; 6] = [
    "thread_siblings",
    "core_cpus",
    "core_siblings",
    "cluster_cpus",
    "die_cpus",
    "package_cpus",
];

/// What a CPU-list or CPU-mask file in `/sys` names, on the machine
/// `--virtual-cpus` describes: single-core sockets on one node. In run
/// mode the node directory itself is absent, as on a kernel built
/// without NUMA (https://github.com/rrnewton/hermit/issues/5269), so the
/// node entries below classify only what record mode — which leaves
/// sysfs lookups alone by design — can still open. Each is a set of CPU
/// numbers, except the node lists', which number nodes and print the
/// same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum CpuFileSet {
    /// Every CPU: `cpu/{online,possible,present,enabled}` and `node0`'s
    /// CPUs.
    Every,
    /// Node 0, the only node, as the node lists ([`NODE_LISTS`]) name it: the
    /// set `{0}` of node numbers.
    Node0,
    /// CPU `n` alone: every topology list of `cpuN` (its socket has one core
    /// of one thread) and the CPUs sharing each of its caches (its socket's
    /// own).
    Cpu(u32),
}

impl CpuFileSet {
    /// The set a CPU-list file at `path` names.
    fn of_list(path: &str) -> Option<Self> {
        match path {
            "/sys/devices/system/cpu/online"
            | "/sys/devices/system/cpu/possible"
            | "/sys/devices/system/cpu/present"
            | "/sys/devices/system/cpu/enabled"
            | "/sys/devices/system/node/node0/cpulist" => Some(Self::Every),
            _ if path
                .strip_prefix("/sys/devices/system/node/")
                .is_some_and(|list| NODE_LISTS.contains(&list)) =>
            {
                Some(Self::Node0)
            }
            _ => {
                let (cpu, attribute) = cpu_file(path)?;
                let named = cpu_cache_attribute(attribute) == Some("shared_cpu_list")
                    || attribute
                        .strip_prefix("topology/")
                        .and_then(|attribute| attribute.strip_suffix("_list"))
                        .is_some_and(|attribute| CPU_TOPOLOGY_ATTRIBUTES.contains(&attribute));
                named.then_some(Self::Cpu(cpu))
            }
        }
    }

    /// The set a CPU-mask file at `path` names: the mask forms of
    /// [`Self::of_list`]'s files.
    fn of_mask(path: &str) -> Option<Self> {
        if path == "/sys/devices/system/node/node0/cpumap" {
            return Some(Self::Every);
        }
        let (cpu, attribute) = cpu_file(path)?;
        let named = cpu_cache_attribute(attribute) == Some("shared_cpu_map")
            || attribute
                .strip_prefix("topology/")
                .is_some_and(|attribute| CPU_TOPOLOGY_ATTRIBUTES.contains(&attribute));
        named.then_some(Self::Cpu(cpu))
    }

    /// The CPUs named, of a machine with `cpus` CPUs.
    pub(crate) fn cpus(self, cpus: u32) -> CpuSet {
        match self {
            Self::Every => CpuSet::first(cpus),
            Self::Node0 => CpuSet::only(0),
            Self::Cpu(cpu) => CpuSet::only(cpu),
        }
    }

    /// The CPU whose directory holds the file, for a CPU's own file.
    fn cpu(self) -> Option<u32> {
        match self {
            Self::Cpu(cpu) => Some(cpu),
            Self::Every | Self::Node0 => None,
        }
    }
}

/// The CPU and the path below its directory of a file in
/// `/sys/devices/system/cpu/cpuN/`: `(N, "topology/core_id")`.
fn cpu_file(path: &str) -> Option<(u32, &str)> {
    let (cpu, attribute) = path
        .strip_prefix("/sys/devices/system/cpu/cpu")?
        .split_once('/')?;
    if cpu.is_empty() || !cpu.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((cpu.parse().ok()?, attribute))
}

/// The attribute of a CPU's cache file, `cache/index<M>/<attribute>`.
fn cpu_cache_attribute(within_cpu: &str) -> Option<&str> {
    let (index, attribute) = within_cpu.strip_prefix("cache/index")?.split_once('/')?;
    (!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())).then_some(attribute)
}

/// The node lists in `/sys/devices/system/node` that name nodes: those that
/// are online, possible, or have CPUs or memory. Hermit's single virtual node
/// is node 0, which has both.
const NODE_LISTS: &[&str] = &[
    "online",
    "possible",
    "has_cpu",
    "has_memory",
    "has_normal_memory",
];

/// CPU and node files whose contents Hermit fixes for the virtual CPUs on
/// its single node, whatever the host reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum CpuConstantFile {
    /// `cpu/kernel_max`, the highest CPU number the kernel supports
    /// (`NR_CPUS - 1`): 127, the size of the 128-bit mask Detcore's
    /// `sched_getaffinity` answers with ([`VIRTUAL_CPUSET_BYTES`]), so a
    /// guest that sizes its CPU set from `kernel_max + 1`, as the kernel
    /// documents, passes a buffer that call accepts. An SMP kernel reports at
    /// least 1 here whatever CPUs are present; only a uniprocessor kernel
    /// reports 0, and it has no `cpu/smt`.
    KernelMax,
    /// `cpu/smt/active`: no SMT sibling is online.
    SmtActive,
    /// `cpu/smt/control`: `notsupported`, as for a CPU without SMT.
    SmtControl,
    /// `cpuN`'s package and cluster IDs: N, the socket it alone occupies,
    /// as `/proc/cpuinfo`'s `physical id` numbers it. The cluster ID is
    /// Hermit's choice, not Linux's output: x86 prints 65535 for a CPU whose
    /// CPUID names no L2 sharing (`l2c_id` left `BAD_APICID`), where Hermit
    /// keeps the 0 it always gave cpu0 and numbers each socket's cluster as
    /// the socket, whose caches are its own.
    PackageId(u32),
    /// `cpuN`'s core and die IDs: 0, its socket's only core and die, as
    /// `/proc/cpuinfo`'s `core id` numbers it.
    CoreId(u32),
    /// `node/has_generic_initiator`: empty, as on a machine without generic
    /// initiators.
    GenericInitiators,
    /// `node0/distance`: one distance per node, so only node 0's to itself,
    /// which Linux reports as 10.
    Node0Distance,
    /// cpufreq's `boost`, the global switch and each policy's: 0, off. The
    /// virtual CPU cannot boost: its CPUID shows neither Intel's turbo
    /// (`ida`) nor AMD's core performance boost (`cpb`), and its cpufreq
    /// policy reports one frequency, [`VIRTUAL_CPU_FREQUENCY_KHZ`], as its
    /// minimum, maximum and current. Linux shows no `boost` for such a CPU;
    /// like the other cpufreq files, it is kept where the host has it.
    CpufreqBoost,
}

impl CpuConstantFile {
    fn from_path(path: &str) -> Option<Self> {
        Some(match path {
            "/sys/devices/system/cpu/kernel_max" => Self::KernelMax,
            "/sys/devices/system/cpu/smt/active" => Self::SmtActive,
            "/sys/devices/system/cpu/smt/control" => Self::SmtControl,
            "/sys/devices/system/node/has_generic_initiator" => Self::GenericInitiators,
            "/sys/devices/system/node/node0/distance" => Self::Node0Distance,
            "/sys/devices/system/cpu/cpufreq/boost" => Self::CpufreqBoost,
            _ if cpufreq_policy_attribute(Path::new(path)) == Some("boost") => Self::CpufreqBoost,
            _ => {
                let (cpu, attribute) = cpu_file(path)?;
                match attribute.strip_prefix("topology/")? {
                    "cluster_id" | "physical_package_id" => Self::PackageId(cpu),
                    "core_id" | "die_id" => Self::CoreId(cpu),
                    _ => return None,
                }
            }
        })
    }

    /// The CPU whose directory holds the file, for a CPU's own file.
    fn cpu(self) -> Option<u32> {
        match self {
            Self::PackageId(cpu) | Self::CoreId(cpu) => Some(cpu),
            _ => None,
        }
    }

    fn contents(self) -> Vec<u8> {
        match self {
            Self::KernelMax => format!("{}\n", VIRTUAL_CPUSET_BYTES * 8 - 1).into_bytes(),
            Self::PackageId(cpu) => format!("{cpu}\n").into_bytes(),
            Self::SmtActive | Self::CoreId(_) | Self::CpufreqBoost => b"0\n".to_vec(),
            Self::SmtControl => b"notsupported\n".to_vec(),
            Self::GenericInitiators => b"\n".to_vec(),
            Self::Node0Distance => b"10\n".to_vec(),
        }
    }
}

/// Whether `directory` is one CPU's own sysfs directory, by any of its
/// spellings: the device directory, its bus alias, or through the processor
/// driver's link to it. Only a direct `cpu<N>` child of those parents names
/// one; a directory below a CPU (its `topology`, say) or the `cpufreq`
/// directory does not.
fn cpu_backlink_directory(directory: &Path) -> bool {
    let Some(directory) = directory.to_str() else {
        return false;
    };
    [
        "/sys/devices/system/cpu/cpu",
        "/sys/bus/cpu/devices/cpu",
        "/sys/bus/cpu/drivers/processor/cpu",
    ]
    .into_iter()
    .any(|prefix| {
        directory
            .strip_prefix(prefix)
            .is_some_and(|cpu| !cpu.is_empty() && cpu.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

/// The CPUs the machine Detcore presents has in sysfs: how many, and whether
/// each has a `cache` directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SysfsCpus {
    /// How many CPUs (`Config::virtual_cpu_count`): `cpuN` for each N below.
    pub(crate) count: u32,
    /// Whether each CPU has its `cache` directory. On a GenuineIntel CPU
    /// Linux builds that directory from CPUID leaf 4 alone
    /// (`populate_cache_leaves`), and a CPU whose leaf 4 lists no cache has
    /// none: `init_cache_level` is -ENOENT for zero leaves
    /// (arch/x86/kernel/cpu/cacheinfo.c in v7.3). False where Detcore
    /// answers the guest's CPUID instruction from a virtual table, which
    /// lists none (`Detcore::sysfs_cpus`).
    pub(crate) caches: bool,
}

#[cfg(test)]
impl SysfsCpus {
    /// `count` CPUs, each with the host's `cache` directory.
    pub(crate) fn with_caches(count: u32) -> Self {
        Self {
            count,
            caches: true,
        }
    }
}

/// Whether `name`, an entry of the directory at the canonical path
/// `directory`, is absent from the machine Detcore presents: a CPU or
/// cpufreq policy numbered `cpus.count` or more, which a machine with that
/// many CPUs does not have; a CPU's `cache` directory where its CPUID lists
/// no cache ([`SysfsCpus::caches`],
/// https://github.com/facebookexperimental/hermit/issues/438); and every
/// NUMA node name, because that machine is a kernel built without NUMA
/// (https://github.com/rrnewton/hermit/issues/5269).
/// Without `drivers/base/node.o` Linux registers no node subsystem, so the
/// `node` directory itself is missing from `/sys/devices/system` and from
/// `/sys/bus` — not an empty directory — and neither a memory block nor a
/// CPU holds a link to a node; nor are there memory tiers or memory
/// policies to list. glibc's `get_nprocs_conf`
/// (`sysconf(_SC_NPROCESSORS_CONF)`,
/// `nproc --all`) counts the `cpuN` entries of `/sys/devices/system/cpu`,
/// and libnuma counts them and probes `/sys/devices/system/node`, which a
/// kernel without NUMA does not have.
pub(crate) fn is_absent_cpu_entry(directory: &Path, name: &[u8], cpus: SysfsCpus) -> bool {
    match (directory.to_str(), name) {
        // The node directory itself, in each of its two parents.
        (Some("/sys/devices/system" | "/sys/bus"), b"node") => return true,
        // The directories of the rest of NUMA's code, which such a kernel
        // does not build either (mm/Makefile:86 and 99 at v7.1): memory
        // tiering's bus and its devices' root (mm/memory-tiers.c:50 and 910)
        // and its tunables (991), and the memory policies' tunables
        // (mm/mempolicy.c:3931).
        (Some("/sys/bus" | "/sys/devices/virtual"), b"memory_tiering")
        | (Some("/sys/kernel/mm"), b"numa" | b"mempolicy") => return true,
        _ => {}
    }
    // The backlink each CPU directory holds to its node is absent for every
    // node number, on a present CPU just as on an absent one: without the
    // node subsystem no CPU is registered on a node (`register_cpu`'s
    // `register_cpu_under_node` is a `CONFIG_NUMA` stub returning 0).
    if cpu_backlink_directory(directory) {
        // The CPU's `cache` directory, which Linux builds from CPUID leaf 4.
        if name == b"cache" {
            return !cpus.caches;
        }
        return name
            .strip_prefix(b"node")
            .is_some_and(|node| !node.is_empty() && node.iter().all(u8::is_ascii_digit));
    }
    let (prefix, present): (&[u8], u32) = match directory.to_str() {
        Some(
            "/sys/devices/system/cpu"
            | "/sys/bus/cpu/devices"
            // The processor driver's link to each CPU it binds. (A node's
            // links to its CPUs went with the node directory.)
            | "/sys/bus/cpu/drivers/processor",
        ) => (b"cpu", cpus.count),
        // Inside the node directories themselves, should a listing of one
        // ever be filtered: no node is present.
        Some("/sys/devices/system/node" | "/sys/bus/node/devices") => (b"node", 0),
        Some("/sys/devices/system/cpu/cpufreq") => (b"policy", cpus.count),
        // A memory block's link to the node it belongs to: none, without NUMA.
        Some(directory)
            if directory
                .strip_prefix("/sys/devices/system/memory/memory")
                .is_some_and(|block| {
                    !block.is_empty() && block.bytes().all(|byte| byte.is_ascii_digit())
                }) =>
        {
            (b"node", 0)
        }
        _ => return false,
    };
    name.strip_prefix(prefix)
        .filter(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit))
        .is_some_and(|number| {
            // A number too large for a u64 is past every CPU too.
            std::str::from_utf8(number)
                .ok()
                .and_then(|number| number.parse::<u64>().ok())
                .is_none_or(|number| number >= u64::from(present))
        })
}

/// The prefix of the absolute `path` that ends at the first component
/// [`is_absent_cpu_entry`] leaves out of its directory, walking `path`'s
/// normal components from the left: `/sys/devices/system/node` for
/// `/sys/devices/system/node/node0/cpulist`. `None` where no component is
/// absent, for a relative path, and at a `..` (the kernel's to resolve,
/// through any link before it). A lookup of the prefix, or of a name below
/// it, finds nothing, as on the machine with `cpus` and no NUMA that the
/// listings, `online` and `sched_getaffinity` describe.
pub(crate) fn absent_cpu_entry_prefix(path: &Path, cpus: SysfsCpus) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    let mut prefix = PathBuf::from("/");
    for component in components {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => return None,
        };
        if is_absent_cpu_entry(&prefix, name.as_encoded_bytes(), cpus) {
            prefix.push(name);
            return Some(prefix);
        }
        prefix.push(name);
    }
    None
}

/// What one of a device's NUMA attributes is on the kernel built without NUMA
/// that Detcore presents (https://github.com/rrnewton/hermit/issues/5269).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeviceNodeAttribute {
    /// The kernel registers no such attribute: a lookup finds nothing, and a
    /// listing leaves it out.
    Absent,
    /// The kernel registers it, with these contents rather than the host's.
    Reads(DeviceNodeFile),
}

/// A device's NUMA attribute that a kernel without NUMA registers, with
/// contents of its own rather than the host's ([`device_node_attribute`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum DeviceNodeFile {
    /// A node number that is the same for every such device: -1
    /// (`NUMA_NO_NODE`) or node 0.
    Node(i32),
    /// An NVMe namespace path's `numa_nodes`: the nodes whose I/O takes this
    /// path, printed as a node list (drivers/nvme/host/multipath.c:1084-1109
    /// at v7.1), or nothing at all where the subsystem's I/O policy is not
    /// `numa`. With one node, `for_each_node` visits node 0 alone
    /// (include/linux/nodemask.h:476), so the list is `0` or empty: `0` here
    /// where the host's list has node 0.
    PathNodes,
}

impl DeviceNodeFile {
    /// What the attribute reads, from `kernel`, the host's bytes, which are
    /// kept as they are where they do not have the attribute's format.
    fn contents(self, kernel: &[u8]) -> Vec<u8> {
        let Some(line) = kernel
            .strip_suffix(b"\n")
            .and_then(|line| std::str::from_utf8(line).ok())
        else {
            return kernel.to_vec();
        };
        match self {
            Self::Node(node) if line.parse::<i32>().is_ok() => format!("{node}\n").into_bytes(),
            Self::PathNodes
                if line
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b',' || byte == b'-') =>
            {
                // The list is sorted, so node 0 is in it where its first
                // range starts at 0.
                let first = line.split([',', '-']).next().unwrap_or_default();
                if first == "0" {
                    b"0\n".to_vec()
                } else {
                    b"\n".to_vec()
                }
            }
            Self::Node(_) | Self::PathNodes => kernel.to_vec(),
        }
    }
}

/// How the subsystem a device's `subsystem` link names, as its last two
/// components (`bus` or `class`, then the name), decides the device's NUMA
/// attribute `name` on a kernel built without NUMA (Linux 7.1). `None` for
/// every other attribute or subsystem: those are the kernel's.
fn subsystem_node_rule(kind: &str, subsystem: &str, name: &[u8]) -> Option<SubsystemNodeRule> {
    use DeviceNodeAttribute::Absent;
    use DeviceNodeAttribute::Reads;
    use DeviceNodeFile::Node;
    use DeviceNodeFile::PathNodes;
    use SubsystemNodeRule::ByDaxProvider;
    use SubsystemNodeRule::Is;
    Some(match (kind, subsystem, name) {
        // - PCI defines and registers `numa_node` only under `CONFIG_NUMA`
        //   (drivers/pci/pci-sysfs.c:361-398 and 633-635);
        // - platform hides it for a device on `NUMA_NO_NODE`
        //   (drivers/base/platform.c:1331-1340), which without NUMA
        //   `dev_to_node` is for every device (include/linux/device.h:899-907);
        // - CXL (a memory device's), DAX and NVDIMM hide it under
        //   `!CONFIG_NUMA` (drivers/cxl/core/memdev.c:488,
        //   drivers/dax/bus.c:1384-1385, drivers/nvdimm/bus.c:709), NVDIMM its
        //   `target_node` with it (704-717);
        // - VMBus registers it only under `CONFIG_NUMA`
        //   (drivers/hv/vmbus_drv.c:587-589).
        ("bus", "cxl" | "dax" | "pci" | "platform" | "vmbus", b"numa_node")
        | ("bus", "nd", b"numa_node" | b"target_node") => Is(Absent),
        // An NVMe controller prints its `numa_node`
        // (drivers/nvme/host/sysfs.c:386 and 756), which every transport sets
        // by `dev_to_node` (pci.c:2379, fc.c:3518, and rdma.c:791 through
        // `ibdev_to_node`) or leaves `NUMA_NO_NODE` (core.c:5137); and an
        // Intel DSA or IAA device prints `dev_to_node` of its PCI device
        // (drivers/dma/idxd/sysfs.c:1450-1457 and 1803). Without NUMA that
        // is -1 for every device.
        ("class", "nvme", b"numa_node") | ("bus", "dsa", b"numa_node") => Is(Reads(Node(-1))),
        // A SmartPQI controller's SCSI devices print the controller's node
        // (drivers/scsi/smartpqi/smartpqi_init.c:7520-7529 and 7590), which
        // for a device on `NUMA_NO_NODE` is `cpu_to_node(0)` (9316-9332):
        // without NUMA 0 (include/asm-generic/topology.h:30-36, which x86's
        // arch/x86/include/asm/topology.h:83-103 uses).
        ("bus", "scsi", b"numa_node") => Is(Reads(Node(0))),
        ("bus", "dax", b"target_node") => ByDaxProvider,
        ("class", "block", b"numa_nodes") => Is(Reads(PathNodes)),
        _ => return None,
    })
}

/// A rule of [`subsystem_node_rule`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SubsystemNodeRule {
    Is(DeviceNodeAttribute),
    /// A DAX device's `target_node`, which its region's provider decides
    /// ([`dax_target_node`]).
    ByDaxProvider,
}

/// The last two components of the `subsystem` link of the device whose sysfs
/// directory the tool reaches at `directory` (`bus` and `pci` for
/// `../../../bus/pci`), whichever spelling reached the directory: the device
/// path, its bus alias (`/sys/bus/pci/devices/<address>`), a class device's
/// `device` link, or a driver's link to a device it binds.
fn device_subsystem(directory: &Path) -> Option<(String, String)> {
    let subsystem = std::fs::read_link(directory.join("subsystem")).ok()?;
    let mut components = subsystem.components().rev();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), Some(Component::Normal(kind))) => {
            Some((kind.to_str()?.to_owned(), name.to_str()?.to_owned()))
        }
        _ => None,
    }
}

/// A DAX device's `target_node` on a kernel built without NUMA: its region's
/// node, which the bus shows only where it is not negative
/// (drivers/dax/bus.c:1284-1298 and 1382-1383 at v7.1). The device's parent
/// is its region's provider's device, which sets that node:
/// - a CXL DAX region (bus `cxl`), by `phys_to_target_node`
///   (drivers/dax/cxl.c:12-21);
/// - a soft-reserved memory range's platform device, likewise
///   (drivers/dax/hmem/device.c:88, drivers/dax/hmem/hmem.c:30-31);
/// - an NVDIMM namespace's DAX device (bus `nd`), by its region's
///   (drivers/dax/pmem.c:54-56), which ACPI's NFIT sets by `pxm_to_node` or
///   `phys_to_target_node` (drivers/acpi/nfit/core.c:2632-2648), e820 and
///   virtio-pmem by `phys_to_target_node` (drivers/nvdimm/e820.c:23-28,
///   drivers/nvdimm/virtio_pmem.c:105), and a device tree's region by
///   `dev_to_node` (drivers/nvdimm/of_pmem.c:63-64).
///
/// Without NUMA `phys_to_target_node` and `pxm_to_node` are 0
/// (include/linux/numa.h:57-64, include/acpi/acpi_numa.h:33-36) and
/// `dev_to_node` is -1, so the attribute reads 0, except for a device tree's
/// region, whose DAX device has none. `None` for a provider of another kind.
fn dax_target_node(directory: &Path) -> Option<DeviceNodeAttribute> {
    let provider = directory.join("..");
    match device_subsystem(&provider)? {
        (kind, name) if kind == "bus" && (name == "cxl" || name == "platform") => {}
        (kind, name) if kind == "bus" && name == "nd" => {
            // The NVDIMM namespace's DAX device is its region's child, the
            // region the NVDIMM bus's, and the bus its provider's device's.
            let driver = std::fs::read_link(provider.join("../../../driver")).ok();
            if driver.is_some_and(|driver| driver.file_name().is_some_and(|name| name == "of_pmem"))
            {
                return Some(DeviceNodeAttribute::Absent);
            }
        }
        _ => return None,
    }
    Some(DeviceNodeAttribute::Reads(DeviceNodeFile::Node(0)))
}

/// What `name`, in the directory the tool reaches at `directory`, is on the
/// kernel without NUMA Detcore presents, where it is a device's NUMA
/// attribute that such a kernel leaves out or renders differently: by the
/// device's subsystem ([`subsystem_node_rule`]). `None` elsewhere, where the
/// kernel's file stands. The caller checks that `directory` is on sysfs, so
/// that a guest's own file of that name, in a directory with a `subsystem`
/// link of its own, stays.
pub(crate) fn device_node_attribute(directory: &Path, name: &[u8]) -> Option<DeviceNodeAttribute> {
    if !matches!(name, b"numa_node" | b"target_node" | b"numa_nodes") {
        return None;
    }
    let (kind, subsystem) = device_subsystem(directory)?;
    match subsystem_node_rule(&kind, &subsystem, name)? {
        SubsystemNodeRule::Is(attribute) => Some(attribute),
        SubsystemNodeRule::ByDaxProvider => dax_target_node(directory),
    }
}

/// Whether `name`, in the directory the tool reaches at `directory`, is a
/// device's NUMA attribute that the kernel without NUMA Detcore presents does
/// not register ([`device_node_attribute`]).
pub(crate) fn is_absent_device_attribute(directory: &Path, name: &[u8]) -> bool {
    device_node_attribute(directory, name) == Some(DeviceNodeAttribute::Absent)
}

/// The prefix of the absolute `path` that ends at the first component naming
/// a device attribute [`is_absent_device_attribute`] leaves out, in the
/// tool's view: `/sys/bus/pci/devices/0000:00:00.0/numa_node` for itself, or
/// with a name below it. Unlike [`absent_cpu_entry_prefix`], the walk goes on
/// through a `..`: the tool's lookup of the directory resolves it as the
/// guest's does. `None` for a relative path, and where no component is
/// absent.
pub(crate) fn absent_device_attribute_prefix(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    let mut prefix = PathBuf::from("/");
    for component in components {
        if component == Component::CurDir {
            continue;
        }
        let absent = matches!(component, Component::Normal(name)
            if is_absent_device_attribute(&prefix, name.as_encoded_bytes()));
        prefix.push(component);
        if absent {
            return Some(prefix);
        }
    }
    None
}

fn is_numa_node_file(path: &str, filename: &str) -> bool {
    path.strip_prefix("/sys/devices/system/node/node")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(node, leaf)| {
            !node.is_empty() && node.bytes().all(|byte| byte.is_ascii_digit()) && leaf == filename
        })
}

fn is_hwmon_input_file(path: &str) -> bool {
    path.strip_prefix("/sys/class/hwmon/hwmon")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(instance, attribute)| {
            !instance.is_empty()
                && instance.bytes().all(|byte| byte.is_ascii_digit())
                && !attribute.contains('/')
                && attribute.ends_with("_input")
        })
}

/// Sanitizer refusals this process has recorded, by format. The
/// grammar-backed sanitizers fail closed: kernel bytes they cannot
/// parse are never republished to the guest. Each refusal is
/// counted here, named at the read path, and surfaced by format in
/// the run summary (`procfs_sanitize_refusals`), which is the
/// counter's production reader. A refusal stops the run by name in
/// strict mode (or fails every read of the file with `EIO` under
/// `--allow-unsupported-syscalls`): the file was already opened
/// through the kernel, and the alternatives are republishing host
/// bytes or fabricating a partial file.
static SANITIZE_REFUSALS: [std::sync::atomic::AtomicU64; 9] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Status labels dropped by name (the file still served), counted
/// apart from whole-file refusals above.
static SANITIZE_STATUS_UNKNOWN_DROPPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Labels dropped from sanitized status files in this Detcore
/// process (see the run summary's `procfs_status_unknown_dropped`).
pub(crate) fn sanitize_status_unknown_dropped() -> u64 {
    SANITIZE_STATUS_UNKNOWN_DROPPED.load(std::sync::atomic::Ordering::Relaxed)
}

fn record_status_unknown_dropped(count: usize) {
    SANITIZE_STATUS_UNKNOWN_DROPPED.fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
}

/// The formats [`sanitize_refusal_counts`] reports, in counter order.
const SANITIZE_FORMATS: [&str; 9] = [
    "stat", "status", "statm", "io", "sched", "fdinfo", "netlink", "unix", "inet",
];

fn sanitize_refusal_index(format: &str) -> usize {
    match format {
        "stat" => 0,
        "status" => 1,
        "statm" => 2,
        "io" => 3,
        "sched" => 4,
        "fdinfo" => 5,
        "netlink" => 6,
        "unix" => 7,
        "inet" => 8,
        _ => {
            debug_assert!(false, "unknown sanitize format {format}");
            0
        }
    }
}

/// Nonzero per-format refusal counts for this Detcore process, for
/// the run summary. (One Hermit run is one Detcore process in the
/// ptrace backend; the per-refusal `warn` lines remain the record
/// where a backend splits the tool across processes.)
pub(crate) fn sanitize_refusal_counts() -> BTreeMap<String, u64> {
    SANITIZE_FORMATS
        .iter()
        .enumerate()
        .filter_map(|(i, format)| {
            let count = SANITIZE_REFUSALS[i].load(std::sync::atomic::Ordering::Relaxed);
            (count > 0).then(|| (format.to_string(), count))
        })
        .collect()
}

fn record_sanitize_refusal(format: &str) {
    SANITIZE_REFUSALS[sanitize_refusal_index(format)]
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Count one refusal and build its named reason. The checked
/// sanitizers return this as their error; the snapshot read path
/// turns it into the named policy refusal (or an `EIO` under
/// `--allow-unsupported-syscalls`), so the guest never sees an
/// empty file for it. The `Vec<u8>` wrappers below keep the
/// historical empty-file shape for unit-level callers and tests.
fn counted_refusal_reason(format: &str, reason: impl std::fmt::Display) -> String {
    record_sanitize_refusal(format);
    format!("procfs sanitize refused {format}: {reason}")
}

/// Take a checked sanitizer's bytes, or record its refusal on the
/// file being initialized and yield no bytes: the caller holds no
/// snapshot while refused, and every read path refuses by name
/// before taking bytes.
fn checked_or_refusal(result: Result<Vec<u8>, String>, refusal: &mut Option<String>) -> Vec<u8> {
    match result {
        Ok(bytes) => bytes,
        Err(reason) => {
            *refusal = Some(reason);
            Vec::new()
        }
    }
}

#[cfg(test)]
fn sanitize_refusal_count() -> u64 {
    SANITIZE_REFUSALS
        .iter()
        .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        .sum()
}

/// Zero one volatile `stat` field by its 1-based field number. The
/// inventory is `do_task_stat`'s (`fs/proc/array.c`); the volatile
/// set is Detcore's determinism policy (the same table the
/// reverie-procfs consumer keeps).
fn zero_stat_field(stat: &mut Stat, field: usize) {
    match field {
        10 => stat.minflt = 0,
        11 => stat.cminflt = 0,
        12 => stat.majflt = 0,
        13 => stat.cmajflt = 0,
        14 => stat.utime = 0,
        15 => stat.stime = 0,
        16 => stat.cutime = 0,
        17 => stat.cstime = 0,
        21 => stat.itrealvalue = 0,
        22 => stat.starttime = 0,
        23 => stat.vsize = 0,
        24 => stat.rss = 0,
        26 => stat.startcode = 0,
        27 => stat.endcode = 0,
        28 => stat.startstack = 0,
        29 => stat.kstkesp = 0,
        30 => stat.kstkeip = 0,
        31 => stat.signal = 0,
        32 => stat.blocked = 0,
        33 => stat.sigignore = 0,
        34 => stat.sigcatch = 0,
        35 => stat.wchan = 0,
        36 => stat.nswap = 0,
        37 => stat.cnswap = 0,
        39 => stat.processor = 0,
        42 => stat.delayacct_blkio_ticks = 0,
        43 => stat.guest_time = 0,
        44 => stat.cguest_time = 0,
        45 => stat.start_data = 0,
        46 => stat.end_data = 0,
        47 => stat.start_brk = 0,
        48 => stat.arg_start = 0,
        49 => stat.arg_end = 0,
        50 => stat.env_start = 0,
        51 => stat.env_end = 0,
        _ => debug_assert!(false, "field {field} is not a volatile stat field"),
    }
}

// TODO-HUMAN-REVIEW(PR-723): Review /proc stat identity field normalization.
// TODO-HUMAN-REVIEW(PR-843): Review process memory and runtime normalization.
#[cfg(test)]
fn sanitize_stat(contents: &[u8], virtual_identity: Option<(i32, i32)>) -> Vec<u8> {
    match sanitize_stat_checked(contents, virtual_identity, 0) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

/// The kernel's `stat` line with Detcore's identity and determinism policy:
/// every volatile field zeroed, then the start time (field 22) set to
/// `start_ticks`, the task's start Detcore records in clock ticks since the
/// virtual boot, the value its own rendering shows
/// (`task_stat::TaskStat::start_ticks`), never the host's.
fn sanitize_stat_checked(
    contents: &[u8],
    virtual_identity: Option<(i32, i32)>,
    start_ticks: u64,
) -> Result<Vec<u8>, String> {
    const VOLATILE_FIELDS: &[usize] = &[
        10, 11, 12, 13, 14, 15, 16, 17, 21, 22, 23, 24, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36,
        37, 39, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
    ];

    // Grammar-backed parse; refused (counted, logged, empty) on any
    // input the grammar cannot account for. The text surgery this
    // replaces returned the host bytes verbatim for exactly the
    // inputs that needed sanitizing (non-UTF-8 comm above all).
    let mut stat = match parse_stat(contents) {
        Ok(stat) => stat,
        Err(error) => return Err(counted_refusal_reason("stat", error)),
    };
    if let Some((virtual_pid, virtual_ppid)) = virtual_identity {
        stat.pid = virtual_pid;
        stat.ppid = virtual_ppid;
        stat.pgrp = 0;
        stat.session = 0;
    } else {
        stat.state = b'S';
    }
    for field in VOLATILE_FIELDS {
        zero_stat_field(&mut stat, *field);
    }
    stat.starttime = start_ticks;
    Ok(render_stat_snapshot(&stat))
}

/// The `status` lines whose values are process or thread numbers that
/// [`renumber_status`] renumbers.
const STATUS_NUMBER_LABELS: &[&str] = &["Tgid", "Pid", "PPid", "NStgid", "NSpid"];

/// The guest's number for the kernel number `id`, where it is a
/// positive number: from `numbers`, or 0 where it has none. Anything
/// else (`-1`, `0`) is kept.
fn renumbered_id(id: i32, numbers: &BTreeMap<i32, i32>) -> i32 {
    if id > 0 {
        numbers.get(&id).copied().unwrap_or(0)
    } else {
        id
    }
}

/// A process's sanitized `stat` with its pid, parent, process group,
/// session and terminal group renumbered from the kernel's numbers
/// to the guest's.
#[cfg(test)]
fn renumber_stat(contents: &[u8], numbers: &BTreeMap<i32, i32>) -> Vec<u8> {
    match renumber_stat_checked(contents, numbers) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn renumber_stat_checked(contents: &[u8], numbers: &BTreeMap<i32, i32>) -> Result<Vec<u8>, String> {
    // Empty is the upstream sanitize step's already-counted refusal.
    if contents.is_empty() {
        return Ok(Vec::new());
    }
    let mut stat = match parse_stat(contents) {
        Ok(stat) => stat,
        Err(error) => return Err(counted_refusal_reason("stat", error)),
    };
    stat.pid = renumbered_id(stat.pid, numbers);
    stat.ppid = renumbered_id(stat.ppid, numbers);
    stat.pgrp = renumbered_id(stat.pgrp, numbers);
    stat.session = renumbered_id(stat.session, numbers);
    stat.tpgid = renumbered_id(stat.tpgid, numbers);
    Ok(render_stat_snapshot(&stat))
}

/// A process's sanitized `status` with the numbers in its
/// [`STATUS_NUMBER_LABELS`] lines renumbered from the kernel's to the
/// guest's.
#[cfg(test)]
fn renumber_status(contents: &[u8], numbers: &BTreeMap<i32, i32>) -> Vec<u8> {
    match renumber_status_checked(contents, numbers) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn renumber_status_checked(
    contents: &[u8],
    numbers: &BTreeMap<i32, i32>,
) -> Result<Vec<u8>, String> {
    // Empty is the upstream sanitize step's already-counted refusal.
    if contents.is_empty() {
        return Ok(Vec::new());
    }
    let mut status = match parse_status_preserving_unknown(contents) {
        Ok(status) => status,
        Err(error) => return Err(counted_refusal_reason("status", error)),
    };
    // Never renumber a field we cannot type into the guest's file.
    // Count and name whatever this site actually drops: after the
    // sanitize step there is normally nothing left to drop, so each
    // unknown label is counted exactly once, by whichever site
    // drops it first.
    let dropped_unknown = status.drop_unknown();
    if !dropped_unknown.is_empty() {
        record_status_unknown_dropped(dropped_unknown.len());
        let labels: Vec<String> = dropped_unknown
            .iter()
            .map(|label| String::from_utf8_lossy(label).into_owned())
            .collect();
        tracing::warn!(
            "renumber dropped unknown status labels by name: {}",
            labels.join(", ")
        );
    }
    for line in &mut status.lines {
        let StatusLine::Known { label, value } = line else {
            continue;
        };
        if !STATUS_NUMBER_LABELS.contains(&label.name()) {
            continue;
        }
        match value {
            StatusValue::Decimal(value) => {
                if let Ok(id) = i32::try_from(*value) {
                    *value = i64::from(renumbered_id(id, numbers));
                }
            }
            StatusValue::PidList(ids) => {
                for id in ids {
                    *id = renumbered_id(*id, numbers);
                }
            }
            _ => {}
        }
    }
    Ok(render_status_snapshot(&status))
}

#[cfg(test)]
fn sanitize_statm(contents: &[u8]) -> Vec<u8> {
    match sanitize_statm_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn sanitize_statm_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    if let Err(error) = parse_statm(contents) {
        return Err(counted_refusal_reason("statm", error));
    }
    Ok(render_statm(&Statm {
        size: 0,
        resident: 0,
        shared: 0,
        text: 0,
        lib: 0,
        data: 0,
        dirty: 0,
    }))
}

/// A process's `uid_map` or `gid_map`, with the host's id dropped from the
/// container's own map. Linux prints one line per extent, `"%10u %10u
/// %10u\n"`: the extent's first id inside the namespace, its first id
/// outside, and its length (`uid_m_show` and `gid_m_show`,
/// kernel/user_namespace.c in v7.3).
///
/// The kernel prints a map's outside ids for the credentials that OPENED
/// the file, whoever reads it: in the opener's user namespace, or in its
/// parent's where the opener lives in the map's own namespace. That is
/// `uid_m_show`'s `lower_ns = seq_user_ns(seq)`, the file's `f_cred`
/// (kernel/user_namespace.c and include/linux/seq_file.h), and
/// `proc_id_map_open` fixes the namespace whose map the file shows at the
/// open (fs/proc/base.c).
///
/// Hermit's container namespace maps its root alone, to the id of whoever
/// ran Hermit (reverie's `Container::map_root`). So a file opened there read
/// `0 <that id> 1`: different bytes for each user and host
/// (<https://github.com/facebookexperimental/hermit/issues/439>). Where the
/// file is the container namespace's own map, opened from inside that
/// namespace ([`IdMapView::ContainerOwn`], decided at the open:
/// [`ProcfsFile::bind_id_map_view`]), and the map is that one extent with a
/// nonzero outside id, it reads `0 0 1`, a map that sends the namespace's
/// root to its parent's root. It stays a namespace that maps one id, as the
/// kernel's own permission checks treat the guest, never the initial
/// namespace's whole range.
///
/// Every other map is the kernel's, and none names a host id: a map of a
/// namespace a guest made below the container's, whose outside ids are the
/// guest's own choice (a map `0 1000 1` two levels down stays `0 1000 1`),
/// and the container's map opened from such a namespace, which prints that
/// namespace's id.
fn sanitize_id_map(contents: &[u8], view: IdMapView) -> Vec<u8> {
    const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
    let maps_root_to_another_id = || -> Option<bool> {
        let line = std::str::from_utf8(contents).ok()?.strip_suffix('\n')?;
        if line.contains('\n') {
            return Some(false);
        }
        let fields = line
            .split_whitespace()
            .map(|field| field.parse::<u32>().ok())
            .collect::<Option<Vec<_>>>()?;
        Some(matches!(fields.as_slice(), [0, outside, 1] if *outside != 0))
    };
    if view == IdMapView::ContainerOwn && maps_root_to_another_id() == Some(true) {
        ROOT_TO_ROOT.to_vec()
    } else {
        contents.to_vec()
    }
}

/// The named refusal of an operation on a process's `uid_map` or `gid_map`
/// whose iterator the processes a fork made would share, where Detcore runs
/// in each guest process, when a read or a seek left the iterator at a
/// position other than 0 while the map had no extents, and `when`, from the
/// first extent, once the map was written: the iterator's record index no
/// longer follows from its position, and the record sequence Detcore shares
/// between the processes has no place for it
/// ([`seq_file::SeqCursor::shared_form`]).
pub(crate) fn id_map_unshared_refusal(when: &str) -> String {
    format!(
        "a process's uid_map or gid_map whose seq_file iterator a read or a seek left at a \
         position other than 0 while the map had no extents, where {when} from the first \
         extent once the map was written: the processes a fork made share that iterator, \
         where Detcore runs in each guest process, and Detcore's shared record sequence has \
         no place for its record index, which no longer follows from its position"
    )
}

/// [`sanitize_status_held`] with no held masks, as every status was rendered
/// before A5 step 3c.1e A.
#[cfg(test)]
fn sanitize_status(
    contents: &[u8],
    virtual_identity: Option<(i32, i32, i32)>,
    published_sigblk: Option<u64>,
    hides_ignored: bool,
) -> Vec<u8> {
    sanitize_status_held(
        contents,
        virtual_identity,
        published_sigblk,
        hides_ignored,
        (0, 0),
        None,
    )
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#553)
// TODO-HUMAN-REVIEW(PR-723): Review /proc status identity field normalization.
/// `cpus_allowed` is the described thread's affinity under `--virtual-cpus`
/// and the machine's CPU count, the `nr_cpu_ids` bits Linux prints
/// `Cpus_allowed` with (`task_cpus_allowed`, fs/proc/array.c); `None` reports
/// Hermit's historical single CPU in a 128-bit mask.
#[cfg(test)]
fn sanitize_status_held(
    contents: &[u8],
    virtual_identity: Option<(i32, i32, i32)>,
    published_sigblk: Option<u64>,
    hides_ignored: bool,
    held_ignored: (u64, u64),
    cpus_allowed: Option<(CpuSet, u32)>,
) -> Vec<u8> {
    match sanitize_status_held_checked(
        contents,
        virtual_identity,
        published_sigblk,
        hides_ignored,
        held_ignored,
        cpus_allowed,
    ) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn sanitize_status_held_checked(
    contents: &[u8],
    virtual_identity: Option<(i32, i32, i32)>,
    published_sigblk: Option<u64>,
    hides_ignored: bool,
    held_ignored: (u64, u64),
    cpus_allowed: Option<(CpuSet, u32)>,
) -> Result<Vec<u8>, String> {
    // Grammar-backed parse; the rewrite policy below is unchanged.
    // What changes is the failure mode: input the grammar cannot
    // parse at all is refused counted, logged, and empty, where the
    // line surgery republished such lines verbatim. A label merely
    // missing from the grammar's inventory (a newer kernel field)
    // is dropped by name below, counted and logged: the known lines
    // still serve sanitized instead of the guest losing the file.
    let mut status = match parse_status_preserving_unknown(contents) {
        Ok(status) => status,
        Err(error) => return Err(counted_refusal_reason("status", error)),
    };
    let dropped_unknown = status.drop_unknown();
    if !dropped_unknown.is_empty() {
        record_status_unknown_dropped(dropped_unknown.len());
        let labels: Vec<String> = dropped_unknown
            .iter()
            .map(|label| String::from_utf8_lossy(label).into_owned())
            .collect();
        tracing::warn!(
            "procfs sanitize status dropped unknown label(s) {}; serving known lines",
            labels.join(", ")
        );
    }

    // Under the in-guest delivery gate (A5 step 3c.1d, design D37): the
    // ignored signals the guest's mask lets in, which Linux discarded when
    // they were sent, are left out of both pending fields. The actions and
    // the mask are the snapshot's own lines, all read under one lock of the
    // thread's signal state (fs/proc/array.c:264-300 at v6.12). A status
    // missing one of them is left as it is.
    let hidden = if hides_ignored {
        match (
            status.hex_mask(StatusLabel::SigIgn),
            status.hex_mask(StatusLabel::SigCgt),
            status.hex_mask(StatusLabel::SigBlk),
        ) {
            (Some(ignored), Some(caught), Some(blocked)) => {
                Some((ignored, caught, published_sigblk.unwrap_or(blocked)))
            }
            _ => None,
        }
    } else {
        None
    };
    if let Some((ignored, caught, mask)) = hidden {
        // A5 step 3c.1e A: each queue keeps its own held instances
        // (D37's held masks), never the other queue's.
        for (label, held) in [
            (StatusLabel::SigPnd, held_ignored.0),
            (StatusLabel::ShdPnd, held_ignored.1),
        ] {
            if let Some(pending) = status.hex_mask(label) {
                let shown = pending
                    & !crate::ignored_signals::hidden_from_status(
                        pending,
                        ignored,
                        caught,
                        mask | held,
                    );
                status.set_hex_mask(label, shown);
            }
        }
    }

    status.set(
        StatusLabel::State,
        StatusValue::State(b'S', b"sleeping".to_vec()),
    );
    if let Some((virtual_tgid, virtual_pid, virtual_ppid)) = virtual_identity {
        status.set_decimal(StatusLabel::Tgid, i64::from(virtual_tgid));
        status.set(
            StatusLabel::NStgid,
            StatusValue::PidList(vec![virtual_tgid]),
        );
        status.set_decimal(StatusLabel::Pid, i64::from(virtual_pid));
        status.set(StatusLabel::NSpid, StatusValue::PidList(vec![virtual_pid]));
        status.set_decimal(StatusLabel::PPid, i64::from(virtual_ppid));
    }
    // No guest task has a tracer the guest could know of: Detcore
    // refuses `ptrace` to every guest
    // (`is_privileged_observation_refused_syscall`), and the backend's
    // own tracer (under ptrace, Hermit's container init, pid 1 in the
    // guest's pid namespace) is not the guest's debugger. Linux shows 0
    // for a task with no tracer (`task_state`, fs/proc/array.c,
    // lines 156, 163-165 and 188 at v6.16), which is what the program
    // reads natively. Showing the tracer sent programs that look for a
    // debugger down their debugger path: a death test's assertion then
    // raised SIGTRAP to break into it instead of aborting.
    status.set_decimal(StatusLabel::TracerPid, 0);
    status.set(StatusLabel::NSpgid, StatusValue::PidList(vec![0]));
    status.set(StatusLabel::NSsid, StatusValue::PidList(vec![0]));
    status.set(StatusLabel::SigQ, StatusValue::SigQ(0, 0));
    if let Some(mask) = published_sigblk {
        // The guest's own mask while Detcore holds the thread under a
        // private one; the kernel's value is Detcore's.
        status.set_hex_mask(StatusLabel::SigBlk, mask);
    }
    let (allowed_bitmap, allowed_list) = match cpus_allowed {
        Some((cpus, bits)) => {
            match (
                parse_bitmap_token(cpus.mask(bits).as_bytes()),
                parse_range_list_token(cpus.list().as_bytes()),
            ) {
                (Ok(bitmap), Ok(ranges)) => (bitmap, ranges),
                _ => {
                    return Err(counted_refusal_reason(
                        "status",
                        "CpuSet rendering did not parse as a kernel bitmap/list",
                    ));
                }
            }
        }
        // Hermit's historical single CPU in a 128-bit mask.
        None => (
            Bitmap::new(8, vec![0, 0, 0, 1]).expect("historical 128-bit mask fits its width"),
            vec![(0, 0)],
        ),
    };
    status.set(
        StatusLabel::CpusAllowed,
        StatusValue::Bitmap(allowed_bitmap),
    );
    status.set(
        StatusLabel::CpusAllowedList,
        StatusValue::RangeList(allowed_list),
    );
    // The nodes the task may allocate from: node 0 alone, the one node a
    // kernel built without NUMA has. Its `MAX_NUMNODES` is 1, without
    // `CONFIG_NODES_SHIFT` (include/linux/nodemask_types.h:7-13 and
    // arch/x86/Kconfig:1555-1561 at v7.1), the width
    // `cpuset_task_status_allowed` prints the mask with
    // (kernel/cgroup/cpuset.c:4385-4391, include/linux/nodemask.h:104-109),
    // so the mask is the one hexadecimal digit `1` (`bitmap_string`,
    // lib/vsprintf.c:1232-1273) and the list `0`.
    status.set(
        StatusLabel::MemsAllowed,
        StatusValue::Bitmap(Bitmap::new(1, vec![1]).expect("node-0 mask fits its width")),
    );
    status.set(
        StatusLabel::MemsAllowedList,
        StatusValue::RangeList(vec![(0, 0)]),
    );
    status.set(StatusLabel::VoluntaryCtxtSwitches, StatusValue::Counter(0));
    status.set(
        StatusLabel::NonvoluntaryCtxtSwitches,
        StatusValue::Counter(0),
    );
    for label in [
        StatusLabel::VmPeak,
        StatusLabel::VmSize,
        StatusLabel::VmLck,
        StatusLabel::VmPin,
        StatusLabel::VmHWM,
        StatusLabel::VmRSS,
        StatusLabel::RssAnon,
        StatusLabel::RssFile,
        StatusLabel::RssShmem,
        StatusLabel::VmData,
        StatusLabel::VmStk,
        StatusLabel::VmExe,
        StatusLabel::VmLib,
        StatusLabel::VmPTE,
        StatusLabel::VmSwap,
        StatusLabel::HugetlbPages,
    ] {
        status.set(label, StatusValue::Kb(0));
    }
    Ok(render_status_snapshot(&status))
}

/// Reports `/proc/cpuinfo` for the virtual CPUs, `cpus` of them, the ones
/// `sched_getaffinity` returns, where CPUID is the host's. The kernel prints
/// one block per online CPU, separated by blank lines; the first block is
/// kept, once per virtual CPU, so the processor count no longer follows the
/// host's. Each block's topology fields describe CPU N of a machine of
/// single-core sockets: a one-core, one-thread package numbered N, whose
/// APIC ID is N; its frequency is the virtual 1 GHz.
fn sanitize_cpuinfo(contents: &[u8], cpus: u32) -> Vec<u8> {
    let mut first_block = Vec::with_capacity(contents.len());
    let mut seen_processor = false;
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"processor") {
            if seen_processor {
                // The second CPU's block: the blank line that ended the first
                // one has already been copied, as the kernel's file ends.
                break;
            }
            seen_processor = true;
        }
        first_block.extend_from_slice(line);
    }
    (0..cpus)
        .flat_map(|cpu| cpuinfo_block_for(&first_block, cpu))
        .collect()
}

/// `block`, one CPU's block of `/proc/cpuinfo`, with the fields that differ
/// from CPU to CPU of a machine of single-core sockets set for CPU `cpu`, and
/// its frequency set to the virtual 1 GHz.
fn cpuinfo_block_for(block: &[u8], cpu: u32) -> Vec<u8> {
    let replacement = |key: &[u8]| -> Option<String> {
        Some(match key {
            b"processor" => format!("processor\t: {cpu}"),
            b"cpu MHz" => "cpu MHz\t\t: 1000.000".to_owned(),
            b"physical id" => format!("physical id\t: {cpu}"),
            b"siblings" => "siblings\t: 1".to_owned(),
            b"core id" => "core id\t\t: 0".to_owned(),
            b"cpu cores" => "cpu cores\t: 1".to_owned(),
            b"apicid" => format!("apicid\t\t: {cpu}"),
            b"initial apicid" => format!("initial apicid\t: {cpu}"),
            _ => return None,
        })
    };
    let mut normalized = Vec::with_capacity(block.len());
    for line in block.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = line.last() == Some(&b'\n');
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let key = body
            .split(|byte| *byte == b':')
            .next()
            .unwrap_or_default()
            .trim_ascii_end();
        match replacement(key) {
            Some(replaced) => normalized.extend_from_slice(replaced.as_bytes()),
            None => normalized.extend_from_slice(body),
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

/// Reports a kernel CPU mask (comma-separated groups of hex digits, as in
/// `cpu0/topology/thread_siblings` or `node0/cpumap`) as naming `named`, of a
/// machine with `cpus` CPUs, which the kernel prints with `nr_cpu_ids`
/// (`cpus`) bits: `1` for CPU 0 of one CPU. Anything that is not a
/// newline-terminated hex mask is returned unchanged.
fn sanitize_cpu_mask(contents: &[u8], named: CpuSet, cpus: u32) -> Vec<u8> {
    let Some(mask) = contents.strip_suffix(b"\n") else {
        return contents.to_vec();
    };
    if mask.is_empty()
        || !mask
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || *byte == b',')
    {
        return contents.to_vec();
    }
    format!("{}\n", named.mask(cpus)).into_bytes()
}

/// Reports a kernel CPU list (`/sys/devices/system/cpu/online` and its
/// `possible` and `present` siblings, a CPU's topology lists) as naming
/// `named`. glibc's `get_nprocs`, and so `sysconf(_SC_NPROCESSORS_ONLN)`,
/// `getconf` and Python's `os.cpu_count`, read `online`; reported raw, they
/// count the host's CPUs while `sched_getaffinity` reports the virtual ones.
/// Anything that is not a cpulist of digits, commas and ranges is returned
/// unchanged.
fn sanitize_cpu_list(contents: &[u8], named: CpuSet) -> Vec<u8> {
    let Some(list) = contents.strip_suffix(b"\n") else {
        return contents.to_vec();
    };
    if list.is_empty()
        || !list
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b',' || *byte == b'-')
    {
        return contents.to_vec();
    }
    format!("{}\n", named.list()).into_bytes()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-861): Review deterministic kernel I/O accounting values.
fn sanitize_diskstats(contents: &[u8]) -> Vec<u8> {
    sanitize_numeric_lines(contents, 3)
}

fn sanitize_block_stat(contents: &[u8]) -> Vec<u8> {
    sanitize_numeric_lines(contents, 0)
}

fn sanitize_numeric_lines(contents: &[u8], stable_fields: usize) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = line.last() == Some(&b'\n');
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let fields = body
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>();
        let counters = fields.get(stable_fields..).unwrap_or_default();
        if !counters.is_empty()
            && counters
                .iter()
                .all(|field| field.iter().all(u8::is_ascii_digit))
        {
            for (index, field) in fields.iter().take(stable_fields).enumerate() {
                if index > 0 {
                    normalized.push(b' ');
                }
                normalized.extend_from_slice(field);
            }
            for (index, _) in counters.iter().enumerate() {
                if !normalized.is_empty() && normalized.last() != Some(&b'\n') {
                    normalized.push(b' ');
                }
                let value = match index {
                    0 | 4 => 1,
                    2 | 6 => 8,
                    _ => 0,
                };
                normalized.extend_from_slice(value.to_string().as_bytes());
            }
        } else {
            normalized.extend_from_slice(body);
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-865): Review synthetic NUMA and hwmon accounting values.
fn sanitize_node_numastat(contents: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = line.last() == Some(&b'\n');
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let fields = body
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>();
        if fields.len() == 2 && fields[1].iter().all(u8::is_ascii_digit) {
            normalized.extend_from_slice(fields[0]);
            normalized.extend_from_slice(b" 0");
        } else {
            normalized.extend_from_slice(body);
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

#[cfg(test)]
fn sanitize_process_io(contents: &[u8]) -> Vec<u8> {
    match sanitize_process_io_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn sanitize_process_io_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    // Every counter becomes zero. Refused (counted, logged, empty)
    // on unparseable input; previously unknown lines passed through
    // verbatim, so a new kernel counter would have leaked host I/O
    // accounting.
    if let Err(error) = parse_process_io(contents) {
        return Err(counted_refusal_reason("io", error));
    }
    Ok(render_process_io(&ProcessIo {
        rchar: 0,
        wchar: 0,
        syscr: 0,
        syscw: 0,
        read_bytes: 0,
        write_bytes: 0,
        cancelled_write_bytes: 0,
    }))
}

fn sanitize_node_meminfo(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let mut normalized = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let Some((label, value)) = body.split_once(':') else {
            normalized.push_str(body);
            if has_newline {
                normalized.push('\n');
            }
            continue;
        };
        let field = label.split_whitespace().last().unwrap_or_default();
        let mut value_fields = value.split_whitespace();
        let numeric = value_fields.next();
        let unit = value_fields.next();
        if numeric.is_some_and(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            && value_fields.next().is_none()
        {
            // Keep the node online and internally consistent while hiding live usage.
            let synthetic = match field {
                "MemTotal" | "MemFree" => 1_048_576,
                _ => 0,
            };
            normalized.push_str(label);
            normalized.push_str(": ");
            normalized.push_str(&synthetic.to_string());
            if let Some(unit) = unit {
                normalized.push(' ');
                normalized.push_str(unit);
            }
        } else {
            normalized.push_str(body);
        }
        if has_newline {
            normalized.push('\n');
        }
    }
    normalized.into_bytes()
}

fn sanitize_numeric_scalar(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    if text.trim().parse::<i64>().is_err() {
        return contents.to_vec();
    }
    if text.ends_with('\n') {
        b"0\n".to_vec()
    } else {
        b"0".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-764)
// TODO-HUMAN-REVIEW(PR-932): Review average-frequency snapshot normalization.
/// Expose one coherent virtual cpufreq policy across current, average, and
/// min/max attributes.
fn sanitize_scaling_cur_freq(contents: &[u8]) -> Vec<u8> {
    let Ok(value) = std::str::from_utf8(contents) else {
        return Vec::new();
    };
    if value.trim().parse::<u64>().is_err() {
        return Vec::new();
    }
    format!("{VIRTUAL_CPU_FREQUENCY_KHZ}\n").into_bytes()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-969): Review Btrfs bytes_reserved normalization.
fn sanitize_btrfs_bytes_reserved(contents: &[u8]) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let value = contents.strip_suffix(b"\n").unwrap_or(contents);
    let valid_value = std::str::from_utf8(value)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .is_some();
    if !valid_value {
        return contents.to_vec();
    }

    if has_newline {
        b"0\n".to_vec()
    } else {
        b"0".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-971): Review Btrfs bytes_pinned normalization.
fn sanitize_btrfs_bytes_pinned(contents: &[u8]) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let value = contents.strip_suffix(b"\n").unwrap_or(contents);
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return contents.to_vec();
    }

    if has_newline {
        b"0\n".to_vec()
    } else {
        b"0".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-935): Review cpuidle counter normalization.
fn sanitize_cpuidle_counter(contents: &[u8]) -> Vec<u8> {
    if contents.is_empty() {
        Vec::new()
    } else {
        b"0\n".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-941): Review transparent-hugepage counter normalization.
fn sanitize_thp_counter(contents: &[u8]) -> Vec<u8> {
    if contents.is_empty() {
        Vec::new()
    } else {
        b"0\n".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-950): Review ACPI CPPC feedback counter values.
fn sanitize_cppc_feedback(contents: &[u8]) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let body = contents.strip_suffix(b"\n").unwrap_or(contents);
    let Ok(text) = std::str::from_utf8(body) else {
        return contents.to_vec();
    };
    let mut fields = text.split_whitespace();
    let (Some(reference), Some(delivered), None) = (fields.next(), fields.next(), fields.next())
    else {
        return contents.to_vec();
    };
    let valid_reference = reference
        .strip_prefix("ref:")
        .is_some_and(|value| value.parse::<u64>().is_ok());
    let valid_delivered = delivered
        .strip_prefix("del:")
        .is_some_and(|value| value.parse::<u64>().is_ok());
    if !valid_reference || !valid_delivered {
        return contents.to_vec();
    }

    let mut normalized = b"ref:0 del:0".to_vec();
    if has_newline {
        normalized.push(b'\n');
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-963): Review virtual RTC attribute values.
fn sanitize_sysfs_rtc_attribute(
    contents: &[u8],
    kind: ProcfsKind,
    virtual_realtime_seconds: i64,
) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let value = contents.strip_suffix(b"\n").unwrap_or(contents);
    let valid = match kind {
        ProcfsKind::SysfsRtcDate => matches_digit_separated(value, 10, &[(4, b'-'), (7, b'-')]),
        ProcfsKind::SysfsRtcTime => matches_digit_separated(value, 8, &[(2, b':'), (5, b':')]),
        ProcfsKind::SysfsRtcEpoch => !value.is_empty() && value.iter().all(u8::is_ascii_digit),
        _ => return contents.to_vec(),
    };
    if !valid {
        return contents.to_vec();
    }
    let Some(now) = DateTime::<Utc>::from_timestamp(virtual_realtime_seconds, 0) else {
        return contents.to_vec();
    };
    let fixed = match kind {
        ProcfsKind::SysfsRtcDate => now.format("%Y-%m-%d").to_string(),
        ProcfsKind::SysfsRtcTime => now.format("%H:%M:%S").to_string(),
        ProcfsKind::SysfsRtcEpoch => virtual_realtime_seconds.to_string(),
        _ => unreachable!("validated sysfs RTC kind changed"),
    };

    let mut normalized = fixed.into_bytes();
    if has_newline {
        normalized.push(b'\n');
    }
    normalized
}

fn matches_digit_separated(value: &[u8], expected_len: usize, separators: &[(usize, u8)]) -> bool {
    value.len() == expected_len
        && value.iter().enumerate().all(|(index, byte)| {
            separators
                .iter()
                .find_map(|(position, separator)| (*position == index).then_some(*separator))
                .map_or_else(|| byte.is_ascii_digit(), |separator| *byte == separator)
        })
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-957): Review Btrfs bytes_may_use normalization.
fn sanitize_btrfs_bytes_may_use(contents: &[u8]) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let value = contents.strip_suffix(b"\n").unwrap_or(contents);
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return contents.to_vec();
    }

    if has_newline {
        b"0\n".to_vec()
    } else {
        b"0".to_vec()
    }
}

/// `/proc/uptime` in the layout of Linux's `uptime_proc_show`
/// (fs/proc/uptime.c): the virtual uptime of the snapshot's read, its whole
/// seconds and two digits of truncated centiseconds
/// ([`VirtualUptime::proc_uptime_field`](crate::syscalls::sysinfo::VirtualUptime::proc_uptime_field)),
/// and an idle time of `0.00`. Linux's idle time sums every CPU's idle
/// clock; Detcore models no idle time (`/proc/stat`'s idle columns are 0
/// too), so it is not a projection of the virtual clock and stays 0.
fn sanitize_uptime(
    contents: &[u8],
    virtual_uptime: crate::syscalls::sysinfo::VirtualUptime,
) -> Vec<u8> {
    if contents.is_empty() {
        Vec::new()
    } else {
        format!("{} 0.00\n", virtual_uptime.proc_uptime_field()).into_bytes()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-843): Review deterministic procfs system accounting.
/// `/proc/stat` for a snapshot the kernel's file was captured for (under
/// record and replay, or after a `chroot`): the same bytes Detcore renders
/// for its own open ([`render_system_stat`]), so that the file has one layout
/// whichever opened it. Nothing of the capture is kept but whether it was
/// empty: the host's lines, such as its `intr` line with a field per host
/// interrupt number, would show the host.
fn sanitize_system_stat(
    contents: &[u8],
    virtual_uptime_seconds: u64,
    virtual_boot_time_seconds: i64,
    cpus: u32,
) -> Vec<u8> {
    if contents.is_empty() {
        Vec::new()
    } else {
        render_system_stat(virtual_uptime_seconds, virtual_boot_time_seconds, cpus)
    }
}

/// The kernel-shaped bytes a rendered `/proc/stat` snapshot starts from:
/// [`render_system_stat`] at uptime 0 and boot time 0 on one CPU.
const SYSTEM_STAT_TEMPLATE: &[u8] = b"cpu  0 0 0 0 0 0 0 0 0 0\n\
cpu0 0 0 0 0 0 0 0 0 0 0\n\
intr 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
ctxt 0\n\
btime 0\n\
processes 0\n\
procs_running 0\n\
procs_blocked 0\n\
softirq 0 0 0 0 0 0 0 0 0 0 0\n";

/// `/proc/stat` in the layout of Linux's `show_stat` (`fs/proc/stat.c`), for
/// a machine of `cpus` CPUs whose uptime is `virtual_uptime_seconds` and whose
/// boot instant is `virtual_boot_time_seconds`:
///
/// - the aggregate line, spelled `cpu` and two spaces as Linux spells it, and
///   a `cpuN` line per CPU, each with Linux's ten columns in USER_HZ (100)
///   ticks. Every CPU spent the whole uptime in the first column (user),
///   none of it idle, as `/proc/uptime`'s idle time of 0 says; the aggregate
///   is their sum.
/// - `intr`, the total and one count per interrupt number, for the
///   [`fixed::NR_IRQS`] numbers every x86 kernel has (`/proc/interrupts`
///   lists lines below it); `ctxt`; `btime`, the boot instant, which is fixed
///   for the run; `processes`, `procs_running` and `procs_blocked`; and
///   `softirq`, the total and one count per softirq ([`fixed::SOFTIRQS`],
///   Linux's `NR_SOFTIRQS`). Every count is 0, as `/proc/interrupts` and
///   `/proc/softirqs` show.
///
/// Nothing here comes from the host, so every backend renders the same bytes.
fn render_system_stat(
    virtual_uptime_seconds: u64,
    virtual_boot_time_seconds: i64,
    cpus: u32,
) -> Vec<u8> {
    // USER_HZ.
    let per_cpu = virtual_uptime_seconds.saturating_mul(100);
    let total = per_cpu.saturating_mul(u64::from(cpus));
    let idle_columns = " 0".repeat(9);
    let mut out = format!("cpu  {total}{idle_columns}\n");
    for cpu in 0..cpus {
        out += &format!("cpu{cpu} {per_cpu}{idle_columns}\n");
    }
    out += &format!("intr 0{}\n", " 0".repeat(fixed::NR_IRQS));
    out += &format!(
        "ctxt 0\nbtime {virtual_boot_time_seconds}\nprocesses 0\nprocs_running 0\nprocs_blocked 0\n"
    );
    out += &format!("softirq 0{}\n", " 0".repeat(fixed::SOFTIRQS.len()));
    out.into_bytes()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-927): Review the /proc/sys/kernel/pty/nr policy.
fn sanitize_pty_nr(contents: &[u8], virtual_count: usize) -> Vec<u8> {
    let Ok(value) = std::str::from_utf8(contents) else {
        return Vec::new();
    };
    if value.trim().parse::<u64>().is_err() {
        return Vec::new();
    }
    format!("{virtual_count}\n").into_bytes()
}

fn is_node_vmstat_path(path: &str) -> bool {
    let relative = path
        .strip_prefix("/sys/devices/system/node/")
        .unwrap_or(path);
    let Some(node) = relative.strip_suffix("/vmstat") else {
        return false;
    };
    let Some(index) = node.strip_prefix("node") else {
        return false;
    };
    !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-939): Review the zeroed node VM accounting policy.
fn sanitize_node_vmstat(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let mut fields = body.split_whitespace();
        let (Some(name), Some(value), None) = (fields.next(), fields.next(), fields.next()) else {
            return contents.to_vec();
        };
        if value.parse::<u64>().is_err() {
            return contents.to_vec();
        }

        normalized.extend_from_slice(name.as_bytes());
        normalized.extend_from_slice(b" 0");
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-958): Review the synthetic /sys/kernel/uevent_seqnum value.
fn sanitize_uevent_seqnum(contents: &[u8]) -> Vec<u8> {
    let Some(value) = contents.strip_suffix(b"\n") else {
        return contents.to_vec();
    };
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        contents.to_vec()
    } else {
        b"0\n".to_vec()
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-866): Review the /proc/net/sockstat field policy.
fn sanitize_sockstat(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let mut fields = body
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();

        match fields.first().map(String::as_str) {
            Some("TCP:") => {
                let inuse = sockstat_field(&fields, "inuse").unwrap_or_else(|| "0".to_owned());
                replace_sockstat_field(&mut fields, "orphan", "0");
                replace_sockstat_field(&mut fields, "alloc", &inuse);
                replace_sockstat_field(&mut fields, "mem", "0");
            }
            Some("UDP:") => replace_sockstat_field(&mut fields, "mem", "0"),
            _ => {}
        }

        normalized.extend_from_slice(fields.join(" ").as_bytes());
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

/// The header every `/proc/net/unix` table is served under: the v7.1.3
/// kernel's (`unix_seq_show`, net/unix/af_unix.c), whose header 7.4-rc3 keeps.
const UNIX_SOCKETS_HEADER: &str = "Num       RefCount Protocol Flags    Type St Inode Path";

#[cfg(test)]
fn sanitize_unix_sockets(contents: &[u8]) -> Vec<u8> {
    match sanitize_unix_sockets_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-967): Review Unix socket identity normalization.
/// Zero the host identities in `/proc/net/unix`, or refuse the table by name.
///
/// Every row is accepted exactly as `unix_seq_show` prints it, in either
/// kernel layout, or the whole table is refused (counted, named, no bytes
/// served): host bytes of an unknown shape never reach the guest.
///
/// - `Num` is the socket's address printed `%pK:` (v7.1.3: 16 lower-hex
///   digits), or the constant 0 printed `%08u:` (7.4-rc3: exactly `00000000:`).
///   Either way it is served as 16 zero digits, so the guest's table is the
///   same on both kernels.
/// - `RefCount`, `Protocol` and `Flags` are `%08X`, `Type` is `%04X` and `St`
///   is `%02X`: upper-case hex, served as printed.
/// - `Inode` is `%5llu`, a host-global counter, served as 0.
/// - A bound socket's path follows `Inode` after exactly one space and is
///   every byte after it, raw (every byte but NUL is printed as it is),
///   served as printed. It is never empty (an abstract name prints at least
///   `@`), so an empty path, like any other separator, is refused. A newline
///   in a path
///   splits its row: the rest is refused unless it is itself a valid row,
///   which no reader of the kernel's format can tell apart from one, and
///   whose identities are then zeroed like any row's.
///
/// The header is accepted by its words and served as [`UNIX_SOCKETS_HEADER`];
/// rows are single-spaced and sorted.
fn sanitize_unix_sockets_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    const HEADER: [&str; 8] = [
        "Num", "RefCount", "Protocol", "Flags", "Type", "St", "Inode", "Path",
    ];
    /// `Num` as 7.4-rc3 prints it: the constant 0, `%08u:`.
    const V7_4_RC3_NUM: &str = "00000000:";
    const ZERO_NUM: &str = "0000000000000000:";
    /// The upper-case hex fields after `Num`: index, name and width.
    const HEX_FIELDS: [(usize, &str, usize); 5] = [
        (1, "RefCount", 8),
        (2, "Protocol", 8),
        (3, "Flags", 8),
        (4, "Type", 4),
        (5, "St", 2),
    ];
    let refuse = |reason: String| counted_refusal_reason("unix", reason);

    let Some(body) = contents.strip_suffix(b"\n") else {
        return Err(refuse("no trailing newline".to_owned()));
    };
    let mut lines = body.split(|byte| *byte == b'\n');
    // `split` yields at least one item, so a header line is always present.
    let header = lines.next().unwrap_or_default();
    if !std::str::from_utf8(header).is_ok_and(|header| header.split_whitespace().eq(HEADER)) {
        return Err(refuse("header".to_owned()));
    }

    let mut rows = Vec::new();
    for (index, line) in lines.enumerate() {
        let number = index + 2;
        let Some((mut fields, rest)) = unix_socket_fields(line) else {
            return Err(refuse(format!("line {number}: seven text fields")));
        };
        let num_known = fields[0] == V7_4_RC3_NUM
            || fields[0]
                .strip_suffix(':')
                .is_some_and(|num| is_fixed_lower_hex(num, 16));
        if !num_known {
            return Err(refuse(format!("line {number}: Num")));
        }
        for (field, name, width) in HEX_FIELDS {
            if !is_fixed_upper_hex(fields[field], width) {
                return Err(refuse(format!("line {number}: {name}")));
            }
        }
        if !is_decimal(fields[6]) {
            return Err(refuse(format!("line {number}: Inode")));
        }
        // An unbound socket's row ends at `Inode`; a bound socket's path
        // follows it after exactly one space (`seq_putc(seq, ' ')`) and is
        // never empty (an abstract name prints at least `@`).
        let path = match rest {
            [] => None,
            [b' '] => return Err(refuse(format!("line {number}: empty path"))),
            [b' ', path @ ..] => Some(path),
            _ => return Err(refuse(format!("line {number}: path separator"))),
        };

        fields[0] = ZERO_NUM;
        fields[6] = "0";
        let mut row = fields.join(" ").into_bytes();
        if let Some(path) = path {
            row.push(b' ');
            row.extend_from_slice(path);
        }
        rows.push(row);
    }
    rows.sort_unstable();

    let mut normalized = Vec::with_capacity(contents.len());
    normalized.extend_from_slice(UNIX_SOCKETS_HEADER.as_bytes());
    normalized.push(b'\n');
    for row in rows {
        normalized.extend_from_slice(&row);
        normalized.push(b'\n');
    }
    Ok(normalized)
}

/// The seven fixed fields of a `/proc/net/unix` row, which must be text, and
/// the rest of the row after them, untrimmed: empty for an unbound socket,
/// else the separator and the path, raw bytes.
fn unix_socket_fields(line: &[u8]) -> Option<(Vec<&str>, &[u8])> {
    const FIELD_COUNT: usize = 7;

    let mut fields = Vec::with_capacity(FIELD_COUNT);
    let mut remainder = line;
    while fields.len() < FIELD_COUNT {
        remainder = trim_ascii_whitespace_start(remainder);
        if remainder.is_empty() {
            return None;
        }
        let end = remainder
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(remainder.len());
        fields.push(std::str::from_utf8(&remainder[..end]).ok()?);
        remainder = &remainder[end..];
    }

    Some((fields, remainder))
}

fn trim_ascii_whitespace_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn is_fixed_lower_hex(field: &str, width: usize) -> bool {
    field.len() == width
        && field
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `%X` digits: exactly `width` of `0-9` and `A-F`.
fn is_fixed_upper_hex(field: &str, width: usize) -> bool {
    field.len() == width
        && field
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte))
}

fn is_decimal(field: &str) -> bool {
    !field.is_empty()
        && field.bytes().all(|byte| byte.is_ascii_digit())
        && field.parse::<u64>().is_ok()
}

/// The header every `/proc/net/netlink` table is served under: the v7.1.3
/// kernel's (`netlink_native_seq_show`, net/netlink/af_netlink.c). 7.4-rc3
/// prints a narrower `sk` column, which no longer carries an address.
const NETLINK_SOCKETS_HEADER: &str =
    "sk               Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode";

#[cfg(test)]
fn sanitize_netlink_sockets(contents: &[u8]) -> Vec<u8> {
    match sanitize_netlink_sockets_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-961): Review proc netlink identity normalization.
/// Zero the host identities in `/proc/net/netlink`, or refuse the table by
/// name.
///
/// Every row is accepted exactly as `netlink_native_seq_show` prints it, in
/// either kernel layout, or the whole table is refused (counted, named, no
/// bytes served): host bytes of an unknown shape never reach the guest.
///
/// - `sk` is the socket's address printed `%pK` (v7.1.3: 16 lower-hex
///   digits), or the literal `0` (7.4-rc3). Either way it is served as 16 zero
///   digits, so the guest's table is the same on both kernels.
/// - `Groups` is `%08x`: exactly 8 lower-hex digits.
/// - `Eth`, `Pid`, `Rmem`, `Wmem`, `Dump`, `Locks` and `Drops` are decimal.
/// - `Inode` is `%-8llu`, a host-global counter, served as 0.
///
/// The header is accepted by its words and served as
/// [`NETLINK_SOCKETS_HEADER`]; rows are single-spaced and sorted on their
/// numbers.
fn sanitize_netlink_sockets_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    const HEADER: [&str; 10] = [
        "sk", "Eth", "Pid", "Groups", "Rmem", "Wmem", "Dump", "Locks", "Drops", "Inode",
    ];
    /// `sk` as 7.4-rc3 prints it: the literal `0`.
    const V7_4_RC3_SK: &str = "0";
    const ZERO_POINTER: &str = "0000000000000000";
    let refuse = |reason: String| counted_refusal_reason("netlink", reason);

    let Ok(text) = std::str::from_utf8(contents) else {
        return Err(refuse("not UTF-8".to_owned()));
    };
    let Some(body) = text.strip_suffix('\n') else {
        return Err(refuse("no trailing newline".to_owned()));
    };
    let mut lines = body.split('\n');
    // `split` yields at least one item, so a header line is always present.
    let header = lines.next().unwrap_or_default();
    if !header.split_whitespace().eq(HEADER) {
        return Err(refuse("header".to_owned()));
    }

    let mut rows = Vec::new();
    for (index, line) in lines.enumerate() {
        let number = index + 2;
        let mut fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() != HEADER.len() {
            return Err(refuse(format!(
                "line {number}: {} fields, not {}",
                fields.len(),
                HEADER.len()
            )));
        }
        if !(is_lower_hex(fields[0], 16) || fields[0] == V7_4_RC3_SK) {
            return Err(refuse(format!("line {number}: sk")));
        }
        let groups = match parse_lower_hex(fields[3]) {
            Some(groups) if is_lower_hex(fields[3], 8) => groups,
            _ => return Err(refuse(format!("line {number}: Groups"))),
        };
        let decimal = |field: usize| {
            parse_decimal(fields[field])
                .ok_or_else(|| refuse(format!("line {number}: {}", HEADER[field])))
        };
        // The sort key: every field but the two identities, as numbers.
        let key = [
            decimal(1)?,
            decimal(2)?,
            groups,
            decimal(4)?,
            decimal(5)?,
            decimal(6)?,
            decimal(7)?,
            decimal(8)?,
        ];
        decimal(9)?;

        fields[0] = ZERO_POINTER;
        fields[9] = "0";
        rows.push((key, fields.join(" ")));
    }
    rows.sort_unstable();

    let mut normalized = String::with_capacity(text.len());
    normalized.push_str(NETLINK_SOCKETS_HEADER);
    normalized.push('\n');
    for (_, row) in rows {
        normalized.push_str(&row);
        normalized.push('\n');
    }
    Ok(normalized.into_bytes())
}

#[cfg(test)]
fn sanitize_inet_sockets(contents: &[u8]) -> Vec<u8> {
    match sanitize_inet_sockets_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

/// Zero the host-assigned identities in `/proc/net/tcp{,6}` and
/// `/proc/net/udp{,6}`.
///
/// Two columns carry host state and both differ on every run. Measured under
/// `hermit run --strict`, two runs of a guest binding two listeners:
///
/// ```text
/// run 1  ... 0 3066787052 1 0000000042a27170 100 ...
/// run 2  ... 0 3071433840 1 000000005b1c887b 100 ...
/// ```
///
/// `inode` is a host-global counter and `pointer` is the kernel socket address.
/// This mirrors `sanitize_netlink_sockets`, which zeroes the same two kinds of
/// field, and it is the text half of the `AF_INET`/`AF_INET6` work in
/// `crate::sock_diag`. Both views zero the socket inode; this text view also
/// zeroes the kernel pointer; the binary view leaves `AF_INET` and `AF_INET6`
/// cookies untouched; and they differ in failure policy: this text view refuses
/// an unknown shape, while the binary view (fail-open) passes it through.
///
/// Zero is in range for `inode` rather than a substitute chosen here. The
/// kernel emits it itself for sockets with no owning file -- on the host that
/// developed this, `/proc/net/tcp` carried 176 rows of which 12 had inode 0,
/// all in state 06 (`TCP_TIME_WAIT`).
///
/// Row ORDER also varies and is canonicalized here, which zeroing alone does
/// not fix. Measured after the two columns above were already zeroed, six runs
/// of the same guest binding ports 8000 and 8001: port 8000 appeared in row 0
/// on four runs and in row 1 on the other two. The kernel walks a hash table,
/// so the order depends on host-side bucket state. Rows are therefore sorted on
/// their content with `sl` excluded, and `sl` is then renumbered to match --
/// sorting without renumbering would leave a positional index contradicting its
/// own position.
///
/// Every row is accepted exactly as the kernel prints it for its table's
/// class (v7.1.3 or v7.4-rc3), or the whole table is refused: counted, named,
/// no byte served.
fn sanitize_inet_sockets_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    let refuse = |reason: String| counted_refusal_reason("inet", reason);

    let Ok(text) = std::str::from_utf8(contents) else {
        return Err(refuse("not UTF-8".to_owned()));
    };
    let Some(body) = text.strip_suffix('\n') else {
        return Err(refuse("no trailing newline".to_owned()));
    };
    let mut lines = body.split('\n');
    // `split` yields at least one item, so a header line is always present.
    let header = lines.next().unwrap_or_default();
    let Some(class) = InetClass::of_header(header) else {
        return Err(refuse("header".to_owned()));
    };

    let mut rows = Vec::new();
    for (index, line) in lines.enumerate() {
        let number = index + 2;
        // The kernel separates and pads these columns with spaces only, so any
        // other byte stays inside a field and fails that field's rule.
        let mut fields = line
            .split(' ')
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>();
        if let Err(name) = check_inet_row(class, &fields) {
            return Err(refuse(format!("line {number}: {name}")));
        }
        fields[INET_INODE_FIELD] = "0";
        fields[INET_POINTER_FIELD] = "0000000000000000";
        // Sort on everything but the index, then reassign the index, so the
        // ordering key cannot be perturbed by the very column it decides.
        rows.push(fields[1..].join(" "));
    }
    rows.sort_unstable();

    let mut normalized = String::with_capacity(text.len());
    normalized.push_str(header);
    normalized.push('\n');
    for (index, row) in rows.iter().enumerate() {
        normalized.push_str(&format!("{index}: {row}\n"));
    }
    Ok(normalized.into_bytes())
}

/// The field `/proc/net/{tcp,udp}{,6}` print the socket inode in.
const INET_INODE_FIELD: usize = 9;
/// The field they print the socket pointer in: `%pK` (16 lower-hex digits)
/// in v7.1.3, the literal `0` in v7.4-rc3.
const INET_POINTER_FIELD: usize = 11;

/// `/proc/net/tcp`'s header text (`tcp4_seq_show`), which `seq_pad` pads with
/// spaces to `TMPSZ - 1` = 149 bytes.
const INET_TCP4_HEADER_TEXT: &str = concat!(
    "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  ",
    "timeout inode",
);
const INET_TCP4_HEADER_WIDTH: usize = 149;
/// `/proc/net/udp`'s header text (`udp4_seq_show`), padded to 127 bytes.
const INET_UDP4_HEADER_TEXT: &str = concat!(
    "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  ",
    "timeout inode ref pointer drops",
);
const INET_UDP4_HEADER_WIDTH: usize = 127;
/// `/proc/net/tcp6`'s header (`tcp6_seq_show`), unpadded.
const INET_TCP6_HEADER: &str = concat!(
    "  sl  local_address                         remote_address                        ",
    "st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
);
/// `/proc/net/udp6`'s header (`IPV6_SEQ_DGRAM_HEADER`), unpadded.
const INET_UDP6_HEADER: &str = concat!(
    "  sl  local_address                         remote_address                        ",
    "st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops",
);
const _: () = assert!(INET_TCP4_HEADER_TEXT.len() == 96);
const _: () = assert!(INET_UDP4_HEADER_TEXT.len() == 115);
const _: () = assert!(INET_TCP6_HEADER.len() == 144);
const _: () = assert!(INET_UDP6_HEADER.len() == 162);

/// The TCP states a full row may carry: `TCP_ESTABLISHED` (1) to `TCP_CLOSING`
/// (11) in `include/net/tcp_states.h`. A request socket prints as `03` in a
/// 12-field row, and `TCP_BOUND_INACTIVE` is never listed.
const INET_TCP_FULL_STATES: [&str; 11] = [
    "01", "02", "03", "04", "05", "06", "07", "08", "09", "0A", "0B",
];

/// A `/proc/net` socket table's class, which its header alone decides.
#[derive(Clone, Copy)]
enum InetClass {
    Tcp4,
    Tcp6,
    Udp4,
    Udp6,
}

impl InetClass {
    /// The class whose header `header` is, byte for byte, padding included.
    fn of_header(header: &str) -> Option<Self> {
        let padded = |text: &str, width: usize| {
            header.len() == width
                && header.starts_with(text)
                && header[text.len()..].bytes().all(|byte| byte == b' ')
        };
        if padded(INET_TCP4_HEADER_TEXT, INET_TCP4_HEADER_WIDTH) {
            Some(Self::Tcp4)
        } else if header == INET_TCP6_HEADER {
            Some(Self::Tcp6)
        } else if padded(INET_UDP4_HEADER_TEXT, INET_UDP4_HEADER_WIDTH) {
            Some(Self::Udp4)
        } else if header == INET_UDP6_HEADER {
            Some(Self::Udp6)
        } else {
            None
        }
    }

    fn is_tcp(self) -> bool {
        matches!(self, Self::Tcp4 | Self::Tcp6)
    }

    /// The hex digits of an address: `%08X` for IPv4, four of them for IPv6.
    fn address_digits(self) -> usize {
        match self {
            Self::Tcp4 | Self::Udp4 => 8,
            Self::Tcp6 | Self::Udp6 => 32,
        }
    }
}

/// Check one row's fields against its class, in the kernel's format strings'
/// terms, and name the first field that is not as the kernel prints it.
fn check_inet_row(class: InetClass, fields: &[&str]) -> Result<(), &'static str> {
    let count_fits = if class.is_tcp() {
        fields.len() == 12 || fields.len() == 17
    } else {
        fields.len() == 13
    };
    inet_field(count_fits, "field count")?;
    let digits = class.address_digits();
    inet_field(is_inet_sl(fields[0]), "sl")?;
    inet_field(is_inet_address(fields[1], digits), "local_address")?;
    inet_field(is_inet_address(fields[2], digits), "rem_address")?;
    inet_field(is_inet_upper_hex(fields[3], 2), "st")?;
    if !class.is_tcp() {
        return check_inet_udp_row(fields);
    }
    if fields.len() == 17 {
        inet_field(INET_TCP_FULL_STATES.contains(&fields[3]), "state")?;
        return check_inet_full_row(fields);
    }
    match fields[3] {
        "03" => check_inet_request_row(fields),
        "05" | "06" => check_inet_timewait_row(fields),
        _ => Err("state"),
    }
}

/// `Ok` if `ok`, else the field `name` as the refusal's reason.
fn inet_field(ok: bool, name: &'static str) -> Result<(), &'static str> {
    if ok { Ok(()) } else { Err(name) }
}

/// A full row (`get_tcp4_sock`, `get_tcp6_sock`): 17 fields.
fn check_inet_full_row(fields: &[&str]) -> Result<(), &'static str> {
    inet_field(is_inet_queues(fields[4]), "tx_queue")?;
    inet_field(is_inet_timer(fields[5]), "tr")?;
    inet_field(is_inet_upper_hex(fields[6], 8), "retrnsmt")?;
    inet_field(is_inet_decimal(fields[7]), "uid")?;
    inet_field(is_inet_signed(fields[8]), "timeout")?;
    inet_field(is_inet_decimal(fields[9]), "inode")?;
    inet_field(is_inet_signed(fields[10]), "ref")?;
    inet_field(is_inet_pointer(fields[11]), "pointer")?;
    inet_field(is_inet_decimal(fields[12]), "rto")?;
    inet_field(is_inet_decimal(fields[13]), "ato")?;
    inet_field(is_inet_decimal(fields[14]), "quick")?;
    inet_field(is_inet_decimal(fields[15]), "cwnd")?;
    inet_field(is_inet_signed(fields[16]), "ssthresh")
}

/// A timewait row (`get_timewait4_sock`, `get_timewait6_sock`): 12 fields, with
/// the timer flag 3 and constant zeros where the kernel prints them.
fn check_inet_timewait_row(fields: &[&str]) -> Result<(), &'static str> {
    inet_field(fields[4] == "00000000:00000000", "tx_queue")?;
    inet_field(
        fields[5]
            .strip_prefix("03:")
            .is_some_and(is_inet_timer_tail),
        "tr",
    )?;
    inet_field(fields[6] == "00000000", "retrnsmt")?;
    inet_field(fields[7] == "0", "uid")?;
    inet_field(fields[8] == "0", "timeout")?;
    inet_field(fields[9] == "0", "inode")?;
    inet_field(is_inet_signed(fields[10]), "ref")?;
    inet_field(is_inet_pointer(fields[11]), "pointer")
}

/// A request row (`get_openreq4`, `get_openreq6`): 12 fields, with the timer
/// flag 1 and constant zeros where the kernel prints them.
fn check_inet_request_row(fields: &[&str]) -> Result<(), &'static str> {
    inet_field(fields[4] == "00000000:00000000", "tx_queue")?;
    inet_field(
        fields[5]
            .strip_prefix("01:")
            .is_some_and(is_inet_timer_tail),
        "tr",
    )?;
    inet_field(is_inet_upper_hex(fields[6], 8), "retrnsmt")?;
    inet_field(is_inet_decimal(fields[7]), "uid")?;
    inet_field(fields[8] == "0", "timeout")?;
    inet_field(fields[9] == "0", "inode")?;
    inet_field(fields[10] == "0", "ref")?;
    inet_field(is_inet_pointer(fields[11]), "pointer")
}

/// A UDP row (`udp4_format_sock`, `__ip6_dgram_sock_seq_show`): 13 fields.
fn check_inet_udp_row(fields: &[&str]) -> Result<(), &'static str> {
    inet_field(is_inet_queues(fields[4]), "tx_queue")?;
    inet_field(fields[5] == "00:00000000", "tr")?;
    inet_field(fields[6] == "00000000", "retrnsmt")?;
    inet_field(is_inet_decimal(fields[7]), "uid")?;
    inet_field(fields[8] == "0", "timeout")?;
    inet_field(is_inet_decimal(fields[9]), "inode")?;
    inet_field(is_inet_signed(fields[10]), "ref")?;
    inet_field(is_inet_pointer(fields[11]), "pointer")?;
    inet_field(is_inet_decimal(fields[12]), "drops")
}

/// Exactly `width` uppercase hex digits: `%0NX` where the type bounds the width.
fn is_inet_upper_hex(field: &str, width: usize) -> bool {
    field.len() == width
        && field
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte))
}

/// `0`, or a digit 1-9 and more digits: `%u`, `%lu` and `%llu` never pad with
/// zeros.
fn is_inet_decimal(field: &str) -> bool {
    field == "0"
        || (field.starts_with(|c: char| ('1'..='9').contains(&c))
            && field.bytes().all(|byte| byte.is_ascii_digit()))
}

/// A decimal, or `-` and a digit 1-9 and more digits: `%d`.
fn is_inet_signed(field: &str) -> bool {
    is_inet_decimal(field)
        || field
            .strip_prefix('-')
            .is_some_and(|digits| digits != "0" && is_inet_decimal(digits))
}

/// `sl`: `%4d:` or `%5d:`, space-padded, never zero-padded.
fn is_inet_sl(field: &str) -> bool {
    field.strip_suffix(':').is_some_and(is_inet_decimal)
}

/// An address and port: `%08X:%04X`, or `%08X%08X%08X%08X:%04X` for IPv6.
fn is_inet_address(field: &str, digits: usize) -> bool {
    field
        .split_once(':')
        .is_some_and(|(host, port)| is_inet_upper_hex(host, digits) && is_inet_upper_hex(port, 4))
}

/// `tx_queue:rx_queue`: `%08X:%08X`.
fn is_inet_queues(field: &str) -> bool {
    field
        .split_once(':')
        .is_some_and(|(tx, rx)| is_inet_upper_hex(tx, 8) && is_inet_upper_hex(rx, 8))
}

/// `tr:tm->when`: `%02X:%08lX`.
fn is_inet_timer(field: &str) -> bool {
    field
        .split_once(':')
        .is_some_and(|(active, tail)| is_inet_upper_hex(active, 2) && is_inet_timer_tail(tail))
}

/// `%08lX` of a long: 8 digits, or 9 to 16 with no leading zero.
fn is_inet_timer_tail(tail: &str) -> bool {
    is_inet_upper_hex(tail, 8)
        || ((9..=16).contains(&tail.len())
            && !tail.starts_with('0')
            && is_inet_upper_hex(tail, tail.len()))
}

/// The socket pointer: `%pK` as 16 lower-hex digits (v7.1.3), or the literal
/// `0` (v7.4-rc3). A 32-bit kernel's 8 digits and `(____ptrval____)` are refused.
fn is_inet_pointer(field: &str) -> bool {
    is_lower_hex(field, 16) || field == "0"
}

fn is_lower_hex(field: &str, width: usize) -> bool {
    field.len() == width
        && field
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_lower_hex(field: &str) -> Option<u64> {
    u64::from_str_radix(field, 16).ok()
}

fn parse_decimal(field: &str) -> Option<u64> {
    if field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    field.parse().ok()
}

fn is_irq_per_cpu_count_path(path: &Path) -> bool {
    if path.file_name().and_then(|leaf| leaf.to_str()) != Some("per_cpu_count") {
        return false;
    }
    let Some(irq_directory) = path.parent() else {
        return false;
    };
    let Some(irq) = irq_directory.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    !irq.is_empty()
        && irq.bytes().all(|byte| byte.is_ascii_digit())
        && irq_directory.parent() == Some(Path::new("/sys/kernel/irq"))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-960): Review the /sys/kernel/irq/<IRQ>/per_cpu_count field policy.
fn sanitize_irq_per_cpu_count(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let has_newline = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.contains('\n') {
        return contents.to_vec();
    }

    let fields = body.split(',').collect::<Vec<_>>();
    if fields.is_empty()
        || fields
            .iter()
            .any(|field| field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return contents.to_vec();
    }

    let mut normalized = vec!["0"; fields.len()].join(",").into_bytes();
    if has_newline {
        normalized.push(b'\n');
    }
    normalized
}

fn is_block_inflight_path(path: &Path) -> bool {
    path.file_name().and_then(|leaf| leaf.to_str()) == Some("inflight")
        && path.parent().and_then(Path::parent) == Some(Path::new("/sys/block"))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-956): Review the /sys/block/<device>/inflight field policy.
fn sanitize_block_inflight(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let has_newline = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.contains('\n') {
        return contents.to_vec();
    }

    let mut fields = body.split_whitespace();
    let valid = matches!(
        (fields.next(), fields.next(), fields.next()),
        (Some(reads), Some(writes), None)
            if reads.parse::<u64>().is_ok() && writes.parse::<u64>().is_ok()
    );
    if !valid {
        return contents.to_vec();
    }

    if has_newline {
        b"0 0\n".to_vec()
    } else {
        b"0 0".to_vec()
    }
}

fn sockstat_field(fields: &[String], name: &str) -> Option<String> {
    let index = fields.iter().position(|field| field == name)?;
    fields.get(index + 1).cloned()
}

fn replace_sockstat_field(fields: &mut [String], name: &str, value: &str) {
    let Some(index) = fields.iter().position(|field| field == name) else {
        return;
    };
    let Some(field_value) = fields.get_mut(index + 1) else {
        return;
    };
    *field_value = value.to_owned();
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-928): Review the /proc/self/sched field policy.
#[cfg(test)]
fn sanitize_self_sched(contents: &[u8]) -> Vec<u8> {
    match sanitize_self_sched_checked(contents) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

fn sanitize_self_sched_checked(contents: &[u8]) -> Result<Vec<u8>, String> {
    const FLOAT_FIELDS: &[&[u8]] = &[b"se.exec_start", b"se.vruntime", b"se.sum_exec_runtime"];
    const INTEGER_FIELDS: &[&[u8]] = &[
        b"se.nr_migrations",
        b"nr_switches",
        b"nr_voluntary_switches",
        b"nr_involuntary_switches",
        b"se.avg.load_sum",
        b"se.avg.runnable_sum",
        b"se.avg.util_sum",
        b"se.avg.load_avg",
        b"se.avg.runnable_avg",
        b"se.avg.util_avg",
        b"se.avg.last_update_time",
        b"se.avg.util_est",
        b"clock-delta",
    ];
    const STABLE_INTEGER_FIELDS: &[&[u8]] = &[
        b"se.load.weight",
        b"policy",
        b"prio",
        b"se.slice",
        b"ext.enabled",
        b"uclamp.min",
        b"uclamp.max",
        b"effective uclamp.min",
        b"effective uclamp.max",
    ];
    const UCLAMP_FIELDS: &[(&[u8], i128)] = &[
        (b"uclamp.min", 0),
        (b"uclamp.max", 1024),
        (b"effective uclamp.min", 0),
        (b"effective uclamp.max", 1024),
    ];
    // NUMA balancing's lines, with its `current_node=` line and a
    // `numa_faults` line per node, which a kernel built without NUMA does
    // not print (`sched_show_numa`, kernel/sched/debug.c:1250-1262 at v7.1,
    // under `CONFIG_NUMA_BALANCING`, which depends on `CONFIG_NUMA`): each is
    // checked as the others are and left out, as is how many nodes the host
    // has.
    const NUMA_BALANCING_FIELDS: &[&[u8]] = &[
        b"mm->numa_scan_seq",
        b"numa_pages_migrated",
        b"numa_preferred_nid",
        b"total_numa_faults",
    ];

    // Grammar-backed parse (comm as bytes, fixed-point values
    // typed); the policy below — what is zeroed, kept, dropped, or
    // refused — is unchanged from the text-surgery version it
    // replaces. Refusals are counted and logged empty files.
    let mut sched = match parse_sched(contents) {
        Ok(sched) => sched,
        Err(error) => return Err(counted_refusal_reason("sched", error)),
    };
    sched.pid = 0;
    sched.threads = 1;
    let mut core_fields_seen = [false; 3];
    let mut kept = Vec::with_capacity(sched.entries.len());
    enum Action {
        Keep,
        Drop,
        Set(SchedValue),
        Refuse,
    }
    for mut entry in std::mem::take(&mut sched.entries) {
        let action = match &entry {
            SchedEntry::Separator(_) => Action::Keep,
            SchedEntry::CurrentNode { .. } | SchedEntry::NumaFaults { .. } => Action::Drop,
            SchedEntry::Field { label, value, .. } => {
                if NUMA_BALANCING_FIELDS.contains(&label.as_slice()) {
                    match value {
                        SchedValue::Int(_) => Action::Drop,
                        _ => Action::Refuse,
                    }
                } else if let Some(index) = FLOAT_FIELDS
                    .iter()
                    .position(|field| *field == label.as_slice())
                {
                    match value {
                        SchedValue::Fixed6(v) | SchedValue::Int(v) if *v >= 0 => {
                            core_fields_seen[index] = true;
                            Action::Set(SchedValue::Fixed6(0))
                        }
                        _ => Action::Refuse,
                    }
                } else if let Some((_, replacement)) = UCLAMP_FIELDS
                    .iter()
                    .find(|(field, _)| *field == label.as_slice())
                {
                    match value {
                        SchedValue::Int(v) if *v >= 0 => Action::Set(SchedValue::Int(*replacement)),
                        _ => Action::Refuse,
                    }
                } else if INTEGER_FIELDS.contains(&label.as_slice()) {
                    match value {
                        SchedValue::Int(v) if *v >= 0 => Action::Set(SchedValue::Int(0)),
                        _ => Action::Refuse,
                    }
                } else if STABLE_INTEGER_FIELDS.contains(&label.as_slice()) {
                    match value {
                        SchedValue::Int(_) => Action::Keep,
                        _ => Action::Refuse,
                    }
                } else {
                    // New kernels may append observational counters;
                    // numeric telemetry is zeroed, anything else (a
                    // negative unknown field) still fails closed. The
                    // schedstats nanosecond fields print as fixed-point
                    // milliseconds and land in the Fixed6 arm.
                    match value {
                        SchedValue::Int(v) if *v >= 0 => Action::Set(SchedValue::Int(0)),
                        SchedValue::Fixed6(v) if *v >= 0 => Action::Set(SchedValue::Fixed6(0)),
                        _ => Action::Refuse,
                    }
                }
            }
            _ => Action::Refuse,
        };
        match action {
            Action::Keep => kept.push(entry),
            Action::Drop => {}
            Action::Set(new_value) => {
                // Canonical column width for the new value, never the
                // width the host value occupied.
                entry.set_value(new_value);
                kept.push(entry);
            }
            Action::Refuse => {
                return Err(counted_refusal_reason(
                    "sched",
                    "scheduler accounting line refused by policy",
                ));
            }
        }
    }
    if !core_fields_seen.iter().all(|seen| *seen) {
        return Err(counted_refusal_reason(
            "sched",
            "missing core scheduler fields",
        ));
    }
    sched.entries = kept;
    Ok(render_sched(&sched))
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-931): Review the /proc/self/fdinfo field policy.
#[cfg(test)]
fn sanitize_fdinfo(contents: &[u8], identity: Option<(u64, i32, u64, u64)>) -> Vec<u8> {
    match sanitize_fdinfo_checked(contents, identity, None) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!("{reason}");
            Vec::new()
        }
    }
}

/// `lock_lines`: the caller's account of the kernel's `lock:` lines, given
/// only for a fdinfo of one of the reader's own descriptors.
fn sanitize_fdinfo_checked(
    contents: &[u8],
    identity: Option<(u64, i32, u64, u64)>,
    lock_lines: Option<&FdinfoLockLines>,
) -> Result<Vec<u8>, String> {
    let Some((virtual_inode, logical_flags, virtual_open_file, virtual_mount_id)) = identity else {
        // No virtual identity to substitute: a named, counted refusal like
        // every other unserved shape, never an empty file, before the bytes
        // are parsed, as before the lock ledger.
        return Err(counted_refusal_reason(
            "fdinfo",
            "no fd identity for the fdinfo snapshot",
        ));
    };
    // Grammar-backed parse; identity substitution below is the same
    // policy the line surgery applied. Kinds this policy does not
    // serve (epoll, inotify, fuse) and unparseable input are refused by
    // name and counted; lock lines are served only as the caller
    // accounted for them (`serve_lock_lines`).
    let mut fdinfo = match parse_fdinfo(contents) {
        Ok(fdinfo) => fdinfo,
        Err(error) => return Err(counted_refusal_reason("fdinfo", error)),
    };
    // An account's refusal stands with no lock line too: the guest's own
    // lease, gone from the fdinfo (`locks::LockLedger::fdinfo_owners`).
    if !fdinfo.locks.is_empty() || lock_lines.is_some_and(|lines| lines.owners.is_err()) {
        serve_lock_lines(contents, &mut fdinfo, virtual_inode, lock_lines)?;
    }
    fdinfo.mnt_id = virtual_mount_id;
    fdinfo.ino = virtual_inode;
    fdinfo.flags = logical_flags as u32;
    match &mut fdinfo.kind {
        FdinfoKind::Plain
        | FdinfoKind::Signalfd { .. }
        | FdinfoKind::Timerfd(_)
        | FdinfoKind::UnixSocket { .. } => {}
        FdinfoKind::Eventfd { id, .. } => {
            *id = virtual_open_file;
        }
        FdinfoKind::Pidfd { pid, nspid } => {
            *pid = 1;
            *nspid = vec![1];
        }
        _ => return Err(counted_refusal_reason("fdinfo", "fd kind is not served")),
    }
    Ok(render_fdinfo(&fdinfo))
}

/// The refusal of a fdinfo's `lock:` lines no account of the caller's
/// covers ([`serve_lock_lines`]), or that have no identity to be served with
/// (`sanitize_fdinfo_checked`).
const UNSERVED_LOCK_LINES: &str = "lock lines are not served";

/// Replace the host values of `fdinfo`'s `lock:` lines, parsed from the
/// kernel's `contents`, with what the caller's account says the guest sees
/// ([`FdinfoLockLines`]): each line's owner, the file's device, and
/// `virtual_inode`, the fdinfo's own. Refused by name, and counted: no
/// account, the account's own refusal, an account of other lines than these,
/// and a line on another file than the descriptor's, which Linux never lists
/// there (`__show_fd_locks` lists only locks taken through this description).
fn serve_lock_lines(
    contents: &[u8],
    fdinfo: &mut Fdinfo,
    virtual_inode: u64,
    lock_lines: Option<&FdinfoLockLines>,
) -> Result<(), String> {
    let Some(lines) = lock_lines else {
        return Err(counted_refusal_reason("fdinfo", UNSERVED_LOCK_LINES));
    };
    let owners = lines
        .owners
        .as_ref()
        .map_err(|reason| counted_refusal_reason("fdinfo", format!("lock lines: {reason}")))?;
    if locks::fdinfo_lock_rows(contents).as_ref() != Some(&lines.rows)
        || owners.len() != fdinfo.locks.len()
    {
        return Err(counted_refusal_reason(
            "fdinfo",
            "lock lines other than those Detcore accounted for",
        ));
    }
    let file = (
        fdinfo.ino,
        fdinfo.locks[0].dev_major,
        fdinfo.locks[0].dev_minor,
    );
    if fdinfo
        .locks
        .iter()
        .any(|lock| (lock.inode, lock.dev_major, lock.dev_minor) != file)
    {
        return Err(counted_refusal_reason(
            "fdinfo",
            "a lock line names another file than the descriptor's",
        ));
    }
    let (dev_major, dev_minor) = lines.device;
    for (lock, owner) in fdinfo.locks.iter_mut().zip(owners) {
        lock.owner = *owner;
        lock.dev_major = dev_major;
        lock.dev_minor = dev_minor;
        lock.inode = virtual_inode;
    }
    Ok(())
}

fn numa_page_accounting_value(field: &str) -> Option<&str> {
    let (name, value) = field.split_once('=')?;
    let fixed_counter = matches!(
        name,
        "active" | "anon" | "dirty" | "mapped" | "mapmax" | "swapcache" | "writeback"
    );
    let node_counter = name
        .strip_prefix('N')
        .is_some_and(|node| !node.is_empty() && node.bytes().all(|byte| byte.is_ascii_digit()));
    (fixed_counter || node_counter).then_some(value)
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-934): Review the /proc/self/numa_maps field policy.
fn sanitize_numa_maps(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let mut normalized = Vec::with_capacity(contents.len());
    let mut row_count = 0;

    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let fields = body.split_whitespace().collect::<Vec<_>>();
        if fields.len() < 2 || u64::from_str_radix(fields[0], 16).is_err() {
            return contents.to_vec();
        }

        let mut kept = Vec::with_capacity(fields.len());
        for field in fields {
            if let Some(value) = numa_page_accounting_value(field) {
                if value.parse::<u64>().is_err() {
                    return contents.to_vec();
                }
            } else {
                kept.push(field);
            }
        }
        normalized.extend_from_slice(kept.join(" ").as_bytes());
        if has_newline {
            normalized.push(b'\n');
        }
        row_count += 1;
    }

    if row_count == 0 {
        contents.to_vec()
    } else {
        normalized
    }
}

/// Every `smaps`/`smaps_rollup` field that counts pages the host currently
/// holds for the mapping: resident, dirty, swapped, huge-page backed, reclaim
/// pending, or locked. Reclaim, writeback, khugepaged and swap change these
/// without any guest action, so both sanitizers report each one as `0 kB`.
/// The zero `Rss` bounds every field except `Swap` and `SwapPss`, which count
/// swapped-out pages, and `Shared_Hugetlb` and `Private_Hugetlb`, which count
/// hugetlb pages that the kernel keeps out of `Rss`. All zero is still a
/// state Linux reports, for example for an untouched mapping.
const SMAPS_ACCOUNTING_FIELDS: &[&str] = &[
    "Rss",
    "Pss",
    "Pss_Dirty",
    "Pss_Anon",
    "Pss_File",
    "Pss_Shmem",
    "Shared_Clean",
    "Shared_Dirty",
    "Private_Clean",
    // Counts a page as dirty when its page-cache copy is dirty, not only
    // when the guest wrote it, so a freshly written executable reports
    // 4 kB per text mapping until host writeback runs.
    "Private_Dirty",
    "Referenced",
    "Anonymous",
    "KSM",
    "LazyFree",
    "AnonHugePages",
    "ShmemPmdMapped",
    "FilePmdMapped",
    "Shared_Hugetlb",
    "Private_Hugetlb",
    "Swap",
    "SwapPss",
    "Locked",
];

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-937): Review the /proc/self/smaps_rollup field policy.
fn sanitize_smaps_rollup(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let accounting_label = body.split_once(':').and_then(|(label, value)| {
            let mut fields = value.split_whitespace();
            let amount = fields.next()?;
            (amount.parse::<u64>().is_ok()
                && fields.next() == Some("kB")
                && fields.next().is_none())
            .then_some(label)
        });
        if let Some(label) =
            accounting_label.filter(|label| SMAPS_ACCOUNTING_FIELDS.contains(label))
        {
            normalized.extend_from_slice(label.as_bytes());
            normalized.extend_from_slice(b":\t0 kB");
        } else {
            normalized.extend_from_slice(body.as_bytes());
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

/// A process's cgroup, as for a process in the root cgroup: every
/// `hierarchy-ID:controllers:path` line keeps its ID and controllers and gets
/// the path `/`. That agrees with the guest's other views, which are the
/// initial cgroup namespace's (`/proc/self/ns/cgroup`) and the host's
/// `/sys/fs/cgroup`. The host's path names whatever launched Hermit, such as a
/// systemd unit named after its start time, so two separately launched runs
/// read different bytes, and Go, which reads this file at every process start
/// to size GOMAXPROCS from its cgroup's `cpu.max`, then took different
/// branches, ran for different virtual times and wrote different timestamps
/// into its build cache (https://github.com/rrnewton/hermit/issues/4378).
/// With the path `/`, Go reads `/sys/fs/cgroup/cpu.max` instead: absent on a
/// host's real root cgroup, but the launcher's quota at the root of a private
/// cgroup namespace (a container), so launchers with different quotas can
/// still differ (https://github.com/rrnewton/hermit/issues/4388).
///
/// Split on bytes: a cgroup directory name may hold any byte but `/` and NUL,
/// and a name that is not UTF-8 must not pass through.
fn sanitize_process_cgroup(contents: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|&byte| byte == b'\n') {
        let has_newline = line.ends_with(b"\n");
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let mut fields = body.splitn(3, |&byte| byte == b':');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(hierarchy), Some(controllers), Some(_path)) => {
                normalized.extend_from_slice(hierarchy);
                normalized.push(b':');
                normalized.extend_from_slice(controllers);
                normalized.extend_from_slice(b":/");
            }
            _ => normalized.extend_from_slice(body),
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-944): Review the /proc/self/arch_status field policy.
fn sanitize_arch_status(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        // The kernel prints -1 for a task that has never used AVX-512
        // (arch/x86/kernel/fpu/xstate.c, avx512_status), so whether a guest
        // sees -1 or a time depends on whether the host's libraries chose
        // AVX-512 code. Both become 0, the same on every host.
        let elapsed = body
            .strip_prefix("AVX512_elapsed_ms:")
            .map(str::trim)
            .filter(|value| *value == "-1" || value.parse::<u64>().is_ok());
        if elapsed.is_some() {
            normalized.extend_from_slice(b"AVX512_elapsed_ms:\t0");
        } else {
            normalized.extend_from_slice(body.as_bytes());
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-949): Review the /proc/self/smaps accounting field policy.
fn sanitize_smaps(contents: &[u8], table: &BTreeMap<(u64, u64), (u64, u64)>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let mut normalized = Vec::with_capacity(contents.len());
    let mut mapping_count = 0;
    let mut accounting_count = 0;

    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);

        if is_smaps_mapping_header(body) {
            mapping_count += 1;
            // Was passed through verbatim, which left smaps carrying the same
            // raw device and inode as maps while appearing sanitized.
            normalized.extend_from_slice(rewrite_mapping_header(body, table).as_bytes());
        } else {
            if mapping_count == 0 {
                return contents.to_vec();
            }
            let Some((label, value)) = body.split_once(':') else {
                return contents.to_vec();
            };

            if SMAPS_ACCOUNTING_FIELDS.contains(&label) {
                if !is_smaps_kilobyte_value(value) {
                    return contents.to_vec();
                }
                normalized.extend_from_slice(label.as_bytes());
                normalized.extend_from_slice(b":\t0 kB");
                accounting_count += 1;
            } else {
                let valid_static_field = match label {
                    "Size" | "KernelPageSize" | "MMUPageSize" => is_smaps_kilobyte_value(value),
                    "THPeligible" | "ProtectionKey" => is_smaps_integer_value(value),
                    "VmFlags" => value
                        .split_whitespace()
                        .all(|flag| flag.bytes().all(|byte| byte.is_ascii_alphanumeric())),
                    _ => false,
                };
                if !valid_static_field {
                    return contents.to_vec();
                }
                normalized.extend_from_slice(body.as_bytes());
            }
        }

        if has_newline {
            normalized.push(b'\n');
        }
    }

    if mapping_count == 0 || accounting_count == 0 {
        contents.to_vec()
    } else {
        normalized
    }
}

/// Parse the DEVICE and INODE from a `maps`/`smaps` mapping header line.
///
/// Layout: `addr-addr perms offset MAJ:MIN INODE [pathname]`, with the device
/// in hex `major:minor` and the inode in decimal. Returns `None` for anything
/// that is not a backed mapping -- anonymous mappings carry `00:00 0`, and
/// there is nothing to determinize about a file that does not exist.
pub(crate) fn mapping_header_identity(line: &str) -> Option<(u64, u64)> {
    let mut fields = line.split_whitespace();
    let _range = fields.next()?;
    let _perms = fields.next()?;
    let _offset = fields.next()?;
    let (major, minor) = fields.next()?.split_once(':')?;
    let major = u32::from_str_radix(major, 16).ok()?;
    let minor = u32::from_str_radix(minor, 16).ok()?;
    let inode: u64 = fields.next()?.parse().ok()?;
    if inode == 0 {
        return None;
    }
    Some((libc::makedev(major, minor), inode))
}

/// Rewrite the device and inode of one mapping header from the caller-supplied
/// table, preserving every other byte of the line and the COLUMN its pathname
/// starts in.
///
/// A raw pair absent from the table is left ALONE rather than guessed at: the
/// table is built from this same snapshot, so a miss means the pair was not
/// determinizable (an anonymous mapping), and inventing a value here is the
/// precise failure this design exists to avoid.
///
/// ⚠️ PRESERVE THE COLUMN, NOT THE PADDING BYTES. This used to copy the raw
/// whitespace run after the inode verbatim, which silently republished the
/// HOST inode's digit count as line length. The kernel pads the pathname to a
/// fixed column (`seq_setwidth(m, 25 + sizeof(void *) * 6)`, measured at column
/// 73 on x86_64), so that run is `73 - len(host_inode_digits)` characters long.
/// Substituting a short determinized inode into it therefore left a line whose
/// every VISIBLE field was deterministic and whose LENGTH was not.
///
/// Measured 2026-08-26 at hermit `d741307158`: for a LiteInst guest, whose
/// `/memfd:liteinst2-trampoline` mappings take inodes from a host-global
/// counter, `cat /proc/self/maps` under `--backend liteinst --strict` produced
/// TWO distinct outputs in 20 runs (14x one, 6x the other) differing in nothing
/// but one space on each memfd line -- the runs where the host counter had
/// crossed a power of ten. With `--detlog-io-buffers` hashing `read()` payloads
/// that is a hard `--verify` divergence, and `/usr/bin/tail -n 2 <fixture>`
/// under LiteInst failed 10 of 20 verified runs on it.
///
/// Padding to the column the RAW line used keeps this in step with the kernel
/// rather than hard-coding 73, and that column does not depend on the inode.
fn rewrite_mapping_header(line: &str, table: &BTreeMap<(u64, u64), (u64, u64)>) -> String {
    let Some(raw) = mapping_header_identity(line) else {
        return line.to_string();
    };
    let Some((det_dev, det_inode)) = table.get(&raw).copied() else {
        return line.to_string();
    };
    let mut out = String::with_capacity(line.len());
    let mut remaining = line;
    // Copy the first three fields (range, perms, offset) verbatim, whitespace
    // included, then substitute the fourth and fifth.
    for _ in 0..3 {
        let field_end = match remaining.find(char::is_whitespace) {
            Some(index) => index,
            None => return line.to_string(),
        };
        let gap_end = remaining[field_end..]
            .find(|c: char| !c.is_whitespace())
            .map_or(remaining.len(), |offset| field_end + offset);
        out.push_str(&remaining[..gap_end]);
        remaining = &remaining[gap_end..];
    }
    let dev_end = match remaining.find(char::is_whitespace) {
        Some(index) => index,
        None => return line.to_string(),
    };
    let dev_gap = remaining[dev_end..]
        .find(|c: char| !c.is_whitespace())
        .map_or(remaining.len(), |offset| dev_end + offset);
    out.push_str(&format!(
        "{:02x}:{:02x}",
        libc::major(det_dev),
        libc::minor(det_dev)
    ));
    out.push_str(&remaining[dev_end..dev_gap]);
    remaining = &remaining[dev_gap..];
    let inode_end = remaining
        .find(char::is_whitespace)
        .unwrap_or(remaining.len());
    let tail = &remaining[inode_end..];
    let pad_len = tail
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(tail.len());
    // Column the pathname starts in on the raw line. `line.len() - remaining.len()`
    // is how much of the line has already been consumed by the first four fields.
    let name_column = (line.len() - remaining.len()) + inode_end + pad_len;
    out.push_str(&det_inode.to_string());
    let name = &tail[pad_len..];
    if name.is_empty() {
        // No pathname, so there is no column to preserve and nothing to pad to.
        // Trailing whitespace here would be pure host-inode-width leakage.
        return out;
    }
    // A determinized inode can in principle be WIDER than the raw one, which
    // leaves no room to pad. One space is what the kernel's `seq_pad` emits in
    // that same situation.
    if out.len() < name_column {
        out.extend(std::iter::repeat_n(' ', name_column - out.len()));
    } else {
        out.push(' ');
    }
    out.push_str(name);
    out
}

/// `/proc/*/maps`: rewrite only the device and inode columns.
fn sanitize_maps(contents: &[u8], table: &BTreeMap<(u64, u64), (u64, u64)>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        out.push_str(&rewrite_mapping_header(body, table));
        if has_newline {
            out.push('\n');
        }
    }
    out.into_bytes()
}

fn is_smaps_mapping_header(line: &str) -> bool {
    let mut fields = line.split_whitespace();
    let Some((start, end)) = fields.next().and_then(|range| range.split_once('-')) else {
        return false;
    };
    let (Ok(start), Ok(end)) = (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
    else {
        return false;
    };
    let Some(permissions) = fields.next() else {
        return false;
    };
    let permissions = permissions.as_bytes();
    let valid_permissions = permissions.len() == 4
        && matches!(permissions[0], b'r' | b'-')
        && matches!(permissions[1], b'w' | b'-')
        && matches!(permissions[2], b'x' | b'-')
        && matches!(permissions[3], b'p' | b's');
    let valid_offset = fields
        .next()
        .is_some_and(|offset| u64::from_str_radix(offset, 16).is_ok());
    let valid_device = fields.next().is_some_and(|device| {
        device.split_once(':').is_some_and(|(major, minor)| {
            u64::from_str_radix(major, 16).is_ok() && u64::from_str_radix(minor, 16).is_ok()
        })
    });
    let valid_inode = fields
        .next()
        .is_some_and(|inode| inode.parse::<u64>().is_ok());

    start < end && valid_permissions && valid_offset && valid_device && valid_inode
}

fn is_smaps_kilobyte_value(value: &str) -> bool {
    let mut fields = value.split_whitespace();
    matches!(
        (fields.next(), fields.next(), fields.next()),
        (Some(number), Some("kB"), None) if number.parse::<u64>().is_ok()
    )
}

fn is_smaps_integer_value(value: &str) -> bool {
    let mut fields = value.split_whitespace();
    matches!(
        (fields.next(), fields.next()),
        (Some(number), None) if number.parse::<u64>().is_ok()
    )
}

fn sanitize_pressure(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let fields = body
            .split_whitespace()
            .map(|field| {
                let Some((name, _)) = field.split_once('=') else {
                    return field.to_owned();
                };
                match name {
                    "avg10" | "avg60" | "avg300" => format!("{name}=0.00"),
                    "total" => "total=0".to_owned(),
                    _ => field.to_owned(),
                }
            })
            .collect::<Vec<_>>();

        normalized.extend_from_slice(fields.join(" ").as_bytes());
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

/// `/sys/module/<name>/refcnt` agrees with the published `/proc/modules`: that
/// table lists no module, so nothing holds `module` and its count is 0.
/// Deriving the count from the host holder list would leak the same host
/// state `sanitize_modules` hides (a module loaded between runs changes the
/// holders of the modules it depends on).
fn sanitize_module_refcnt(contents: &[u8], _module: &str) -> Vec<u8> {
    let has_newline = contents.ends_with(b"\n");
    let value = contents.strip_suffix(b"\n").unwrap_or(contents);
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return contents.to_vec();
    }

    let mut normalized = b"0".to_vec();
    if has_newline {
        normalized.push(b'\n');
    }
    normalized
}

fn decimal_bytes(field: &[u8]) -> Option<u64> {
    parse_decimal(std::str::from_utf8(field).ok()?)
}

fn mount_peer_group(field: &[u8]) -> Result<Option<(&'static [u8], u64)>, ()> {
    for prefix in MOUNT_PEER_PREFIXES {
        if let Some(raw) = field.strip_prefix(prefix) {
            return decimal_bytes(raw).map(|id| Some((prefix, id))).ok_or(());
        }
    }
    Ok(None)
}

fn sanitize_mountinfo(contents: &[u8], snapshot: &MountInfoSnapshot) -> Vec<u8> {
    fn rewrite_root_prefix(field: &[u8], rewrites: &[(Vec<u8>, Vec<u8>)]) -> Option<Vec<u8>> {
        for (raw, deterministic) in rewrites {
            let Some(suffix) = field.strip_prefix(raw.as_slice()) else {
                continue;
            };
            if suffix.is_empty() || suffix.first() == Some(&b'/') {
                let mut rewritten = deterministic.clone();
                rewritten.extend_from_slice(suffix);
                return Some(rewritten);
            }
        }
        None
    }

    let mut normalized = Vec::with_capacity(contents.len());
    let mut rows = snapshot.rows.iter();
    let mut rewritten_roots = 0;
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = line.last() == Some(&b'\n');
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let row = rows.next().expect("validated mountinfo row disappeared");
        let fields = body.split(|byte| *byte == b' ').collect::<Vec<_>>();
        let separator = fields
            .iter()
            .position(|field| *field == b"-")
            .expect("validated mountinfo separator disappeared");
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                normalized.push(b' ');
            }
            match index {
                0 | 1 => {
                    let raw = if index == 0 {
                        row.raw_mount_id
                    } else {
                        row.raw_parent_id
                    };
                    normalized.extend_from_slice(snapshot.mount_ids[&raw].to_string().as_bytes());
                }
                2 => {
                    let device = snapshot.devices[&row.raw_device];
                    normalized.extend_from_slice(
                        format!("{}:{}", libc::major(device), libc::minor(device)).as_bytes(),
                    );
                }
                3 if snapshot.root_rewrites.contains_key(&row.raw_mount_id) => {
                    normalized.extend_from_slice(&snapshot.root_rewrites[&row.raw_mount_id]);
                    rewritten_roots += 1;
                }
                3 => match rewrite_root_prefix(field, &snapshot.root_prefix_rewrites) {
                    Some(rewritten) => normalized.extend_from_slice(&rewritten),
                    None => normalized.extend_from_slice(field),
                },
                4 => match rewrite_root_prefix(field, &snapshot.mountpoint_prefix_rewrites) {
                    Some(rewritten) => normalized.extend_from_slice(&rewritten),
                    None => normalized.extend_from_slice(field),
                },
                6.. if index < separator => match mount_peer_group(field)
                    .expect("validated mountinfo peer group became malformed")
                {
                    Some((prefix, raw)) => {
                        normalized.extend_from_slice(prefix);
                        normalized
                            .extend_from_slice(snapshot.peer_groups[&raw].to_string().as_bytes());
                    }
                    None => normalized.extend_from_slice(field),
                },
                _ => normalized.extend_from_slice(field),
            }
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    assert!(
        rows.next().is_none(),
        "validated mountinfo row count changed"
    );
    assert_eq!(
        rewritten_roots,
        snapshot.root_rewrites.len(),
        "a proven mountinfo root rewrite did not identify exactly one row"
    );
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-955): Review deterministic kernel UUID generation.
fn sanitize_random_uuid(contents: &[u8], mut random: [u8; 16]) -> Vec<u8> {
    const HYPHENS: &[usize] = &[8, 13, 18, 23];

    if contents.len() != 37 || contents[36] != b'\n' {
        return contents.to_vec();
    }
    for (index, byte) in contents[..36].iter().copied().enumerate() {
        if HYPHENS.contains(&index) {
            if byte != b'-' {
                return contents.to_vec();
            }
        } else if !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte) {
            return contents.to_vec();
        }
    }
    if contents[14] != b'4' || !matches!(contents[19], b'8' | b'9' | b'a' | b'b') {
        return contents.to_vec();
    }

    random[6] = (random[6] & 0x0f) | 0x40;
    random[8] = (random[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\n",
        random[0],
        random[1],
        random[2],
        random[3],
        random[4],
        random[5],
        random[6],
        random[7],
        random[8],
        random[9],
        random[10],
        random[11],
        random[12],
        random[13],
        random[14],
        random[15]
    )
    .into_bytes()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-922): Review the /proc/self/schedstat field policy.
/// A task's `schedstat` (`proc_pid_schedstat`, fs/proc/base.c:511-523 at
/// v6.16): its runtime, `runtime` (`se.sum_exec_runtime`, in nanoseconds),
/// where Detcore knows it, else 0; and 0 for the time it waited on a run
/// queue and the times it ran (`sched_info.run_delay`, `pcount`), which
/// Detcore does not model, as `getrusage`'s context-switch counts stay 0.
fn sanitize_task_schedstat(contents: &[u8], runtime: Option<LogicalTime>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let fields = text.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 3 || fields.iter().any(|field| field.parse::<u64>().is_err()) {
        return contents.to_vec();
    }
    let runtime = runtime.map_or(0, |runtime| runtime.as_nanos());
    let newline = if text.ends_with('\n') { "\n" } else { "" };
    format!("{runtime} 0 0{newline}").into_bytes()
}

// TODO-HUMAN-REVIEW(PR-909): Review the single-CPU softnet policy.
/// Exposes the virtual CPUs, `cpus` of them, and hides host CPU count,
/// hotplug state, CPU identifiers, and live network backlog counters: one
/// idle row per CPU, whose thirteenth column is the CPU's number, as
/// `softnet_seq_show` prints it.
fn sanitize_softnet_stat(cpus: u32) -> Vec<u8> {
    (0..cpus)
        .map(|cpu| format!("{}{cpu:08x} 00000000 00000000\n", "00000000 ".repeat(12)))
        .collect::<String>()
        .into_bytes()
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-916): Review the /proc/net/protocols field policy.
fn sanitize_protocols(contents: &[u8]) -> Vec<u8> {
    const HEADER: &[&str] = &[
        "protocol", "size", "sockets", "memory", "press", "maxhdr", "slab", "module",
    ];

    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return contents.to_vec();
    };
    let header_fields = header.split_whitespace().collect::<Vec<_>>();
    if !header_fields.starts_with(HEADER) {
        return contents.to_vec();
    }

    let mut normalized = Vec::new();
    normalized.push(header.to_owned());
    for line in lines {
        let mut fields = line
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if fields.len() != header_fields.len()
            || fields[1].parse::<u64>().is_err()
            || fields[2].parse::<u64>().is_err()
            || (fields[3] != "-1" && fields[3].parse::<u64>().is_err())
        {
            return contents.to_vec();
        }

        fields[2] = "0".to_owned();
        if fields[3] != "-1" {
            fields[3] = "0".to_owned();
        }
        normalized.push(fields.join(" "));
    }
    if normalized.len() == 1 {
        return contents.to_vec();
    }

    let mut output = normalized.join("\n").into_bytes();
    if text.ends_with('\n') {
        output.push(b'\n');
    }
    output
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-917): Review virtual RTC clock and alarm policy.
fn sanitize_rtc(contents: &[u8], virtual_realtime_seconds: i64) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let Some(now) = DateTime::<Utc>::from_timestamp(virtual_realtime_seconds, 0) else {
        return contents.to_vec();
    };
    let rtc_time = now.format("%H:%M:%S").to_string();
    let rtc_date = now.format("%Y-%m-%d").to_string();

    let mut normalized = Vec::with_capacity(contents.len());
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        let replacement = body.split_once(':').and_then(|(key, _)| {
            let value = match key.trim() {
                "rtc_time" => rtc_time.as_str(),
                "rtc_date" => rtc_date.as_str(),
                "alrm_time" => "00:00:00",
                "alrm_date" => rtc_date.as_str(),
                "alarm_IRQ"
                | "alrm_pending"
                | "update IRQ enabled"
                | "periodic IRQ enabled"
                | "periodic_IRQ"
                | "update_IRQ" => "no",
                "periodic IRQ frequency" | "max user IRQ frequency" | "periodic_freq" => "0",
                _ => return None,
            };
            Some(format!("{key}: {value}"))
        });
        if let Some(replacement) = replacement {
            normalized.extend_from_slice(replacement.as_bytes());
        } else {
            normalized.extend_from_slice(body.as_bytes());
        }
        if has_newline {
            normalized.push(b'\n');
        }
    }
    normalized
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-926): Review the /proc/locks identity-virtualization policy.
//
// `/proc/locks` rows have the shape
//     `SEQ: [->] CLASS MODE RW PID MAJOR:MINOR:INODE START END`
// where the leading `SEQ:` is a kernel-global lock counter, `PID` is the owner
// task, and `MAJOR:MINOR:INODE` identifies the backing object. All three are
// host-specific and vary run-to-run, and the kernel emits rows in an internal
// order. A granted lock and the blocked waiters queued behind it share one
// `SEQ`, and a waiter row is marked with `->`.
//
// Rather than collapse every identity to a single constant, derive dense IDs
// from stable lock semantics. Equal raw values remain equal, distinct objects
// stay distinct, holder/waiter groups stay adjacent, and raw ID renumbering or
// row reordering does not change the resulting snapshot. An unknown format
// fails the complete snapshot closed instead of leaking any raw identities.
//
// The rows reaching this function are the guest's own: the caller has already
// dropped every other process's rows (`locks::keep_lock_rows`), so a lock
// outside the container neither adds a row nor shifts the numbering of the
// guest's rows.
fn sanitize_locks(contents: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return Vec::new();
    };
    if text.is_empty() {
        return Vec::new();
    }

    use locks::LockLine as LockRow;

    let mut rows: Vec<LockRow> = Vec::new();
    for line in text.lines() {
        let Some(row) = locks::parse_line(line) else {
            return Vec::new();
        };
        rows.push(row);
    }

    let mut object_signatures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in &rows {
        let mut signature = row.fields.clone();
        signature[0] = if row.waiter { "waiter" } else { "holder" }.to_owned();
        signature[row.owner_index] = "owner".to_owned();
        signature[row.object_index] = "object".to_owned();
        object_signatures
            .entry(row.fields[row.object_index].clone())
            .or_default()
            .push(signature.join(" "));
    }
    let mut objects = object_signatures.into_iter().collect::<Vec<_>>();
    for (_, signatures) in &mut objects {
        signatures.sort_unstable();
    }
    objects.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    let object_ids = objects
        .into_iter()
        .enumerate()
        .map(|(index, (object, _))| (object, index + 1))
        .collect::<BTreeMap<_, _>>();
    for row in &mut rows {
        let object_id = object_ids[&row.fields[row.object_index]];
        row.fields[row.object_index] = format!("00:00:{object_id}");
    }

    let mut owner_signatures: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for row in &rows {
        let owner = row.fields[row.owner_index]
            .parse::<i64>()
            .expect("owner was validated above");
        if owner == -1 {
            continue;
        }
        let mut signature = row.fields.clone();
        signature[0] = if row.waiter { "waiter" } else { "holder" }.to_owned();
        signature[row.owner_index] = "owner".to_owned();
        owner_signatures
            .entry(owner)
            .or_default()
            .push(signature.join(" "));
    }
    let mut owners = owner_signatures.into_iter().collect::<Vec<_>>();
    for (_, signatures) in &mut owners {
        signatures.sort_unstable();
    }
    owners.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    let owner_ids = owners
        .into_iter()
        .enumerate()
        .map(|(index, (owner, _))| (owner, index + 1))
        .collect::<BTreeMap<_, _>>();
    for row in &mut rows {
        let owner = row.fields[row.owner_index]
            .parse::<i64>()
            .expect("owner was validated above");
        if owner != -1 {
            row.fields[row.owner_index] = owner_ids[&owner].to_string();
        }
    }

    let mut groups: BTreeMap<String, Vec<LockRow>> = BTreeMap::new();
    for row in rows {
        groups.entry(row.sequence.clone()).or_default().push(row);
    }
    let mut groups = groups.into_values().collect::<Vec<_>>();
    for rows in &mut groups {
        rows.sort_by(|left, right| {
            left.waiter
                .cmp(&right.waiter)
                .then_with(|| left.fields.cmp(&right.fields))
        });
    }
    groups.sort_by_key(|rows| {
        rows.iter()
            .map(|row| {
                let mut fields = row.fields.clone();
                fields[0] = "sequence:".to_owned();
                fields.join(" ")
            })
            .collect::<Vec<_>>()
    });

    let normalized_rows = groups
        .into_iter()
        .enumerate()
        .flat_map(|(sequence, rows)| {
            rows.into_iter().map(move |mut row| {
                row.fields[0] = format!("{}:", sequence + 1);
                row.fields.join(" ")
            })
        })
        .collect::<Vec<_>>();
    let mut normalized = normalized_rows.join("\n").into_bytes();
    if text.ends_with('\n') {
        normalized.push(b'\n');
    }
    normalized
}

fn is_btrfs_commit_stats_path(path: &Path) -> bool {
    if path.file_name().and_then(|leaf| leaf.to_str()) != Some("commit_stats") {
        return false;
    }
    let Some(filesystem_directory) = path.parent() else {
        return false;
    };
    let Some(uuid) = filesystem_directory
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    is_lowercase_uuid(uuid) && filesystem_directory.parent() == Some(Path::new("/sys/fs/btrfs"))
}

fn is_lowercase_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
            }
        })
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-966): Review the Btrfs commit_stats field policy.
fn sanitize_btrfs_commit_stats(contents: &[u8]) -> Vec<u8> {
    const LABELS: &[&str] = &[
        "commits",
        "cur_commit_ms",
        "last_commit_ms",
        "max_commit_ms",
        "total_commit_ms",
    ];

    let Ok(text) = std::str::from_utf8(contents) else {
        return contents.to_vec();
    };
    let has_newline = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines = body.split('\n').collect::<Vec<_>>();
    if lines.len() != LABELS.len() {
        return contents.to_vec();
    }

    for (line, expected_label) in lines.iter().zip(LABELS) {
        let mut fields = line.split_whitespace();
        let (Some(label), Some(value), None) = (fields.next(), fields.next(), fields.next()) else {
            return contents.to_vec();
        };
        if label != *expected_label || value.parse::<u64>().is_err() {
            return contents.to_vec();
        }
    }

    let mut normalized = LABELS
        .iter()
        .map(|label| format!("{label} 0"))
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    if has_newline {
        normalized.push(b'\n');
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The opener's own `mem` file by every spelling Detcore serves, with the
    /// opener at pid 3 and tid 5; another task's, or a spelling of something
    /// else, is not.
    #[test]
    fn own_process_mem_spellings() {
        let own = Some((3, 5));
        for path in [
            "/proc/self/mem",
            "/proc/thread-self/mem",
            "/proc/3/mem",
            "/proc/5/mem",
            "/proc/self/task/5/mem",
            "/proc/3/task/7/mem",
            "/proc/self/../self/mem",
        ] {
            assert!(is_own_process_mem_path(Path::new(path), own), "{path}");
            assert!(is_process_mem_path(Path::new(path)), "{path}");
        }
        for path in ["/proc/4/mem", "/proc/4/task/4/mem", "/proc/1/mem"] {
            assert!(!is_own_process_mem_path(Path::new(path), own), "{path}");
            assert!(is_process_mem_path(Path::new(path)), "{path}");
        }
        // In a nested PID namespace only `self` and `thread-self` count.
        assert!(is_own_process_mem_path(Path::new("/proc/self/mem"), None));
        assert!(!is_own_process_mem_path(Path::new("/proc/3/mem"), None));
        for path in [
            "/proc/self/maps",
            "/proc/self/task/5/maps",
            "/proc/mem",
            "/proc/sys/mem",
            "/tmp/proc/self/mem",
            "/proc/self/fd/3",
        ] {
            assert!(!is_own_process_mem_path(Path::new(path), own), "{path}");
            assert!(!is_process_mem_path(Path::new(path)), "{path}");
        }
    }

    /// A bound link name leaves a `ProcfsFile`'s positional bincode encoding,
    /// which global RPC messages carry, exactly as it was without one, and a
    /// decoded file holds none.
    #[test]
    fn a_link_name_is_not_on_the_wire() {
        let plain = ProcfsFile::from_path(Path::new("/proc/self/status")).unwrap();
        let mut named = plain.clone();
        named.bind_link_name(PathBuf::from("/proc/3/status"));
        let encode = |file: &ProcfsFile| {
            bincode::serde::encode_to_vec(file, bincode::config::legacy()).unwrap()
        };
        assert_eq!(encode(&named), encode(&plain));
        let (decoded, _): (ProcfsFile, usize) =
            bincode::serde::decode_from_slice(&encode(&named), bincode::config::legacy()).unwrap();
        assert_eq!(decoded.link_name(), None);
        assert_eq!(decoded, plain);
    }

    /// A `/proc/self/stat` file, as an exec's handoff carries it
    /// (`ExecProcfsRecord` in `PrepareExec`, when the descriptor survives
    /// `exec`), encodes byte for byte as it did before Detcore served id maps.
    /// An id map's view is the `ProcfsKind::IdMap` variant's own payload,
    /// never a field every procfs file carries, and an id map's iterator and
    /// refusal (`ProcfsFile::id_map_cursor`, `ProcfsFile::sequence_refusal`)
    /// are never serialized: the revision they took, because the digest reads
    /// `ProcfsFile` as text, names the same bytes as the one before it.
    #[test]
    fn a_procfs_file_encodes_as_before_id_maps() {
        // The 35 bytes this file encoded to at 7f56ce80533c (D133763919),
        // the revision before Detcore served id maps, printed there by a
        // scratch test with this test's own encode call.
        const STAT_BEFORE_ID_MAPS: &[u8] = &[
            0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0,
        ];
        let file = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
        let mut expected = STAT_BEFORE_ID_MAPS.to_vec();
        expected.push(0);
        assert_eq!(
            bincode::serde::encode_to_vec(&file, bincode::config::legacy()).unwrap(),
            expected
        );
    }

    /// An id map's view is the `ProcfsKind::IdMap` variant's own payload, so
    /// a bincode round trip of the file keeps it. This checks the encoding
    /// alone: no exec handoff carries an id map's description, as an exec
    /// carries only mapping files and files that follow a record sequence
    /// (`DetFd`'s exec eligibility).
    #[test]
    fn an_id_maps_view_is_part_of_its_encoding() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/uid_map")).unwrap();
        file.bind_id_map_view(IdMapView::ContainerOwn);
        let wire = bincode::serde::encode_to_vec(&file, bincode::config::legacy()).unwrap();
        let (decoded, _): (ProcfsFile, usize) =
            bincode::serde::decode_from_slice(&wire, bincode::config::legacy()).unwrap();
        assert_eq!(decoded.id_map_view(), Some(IdMapView::ContainerOwn));
        assert_eq!(decoded, file);
    }

    #[test]
    fn recognizes_only_normalized_procfs_paths() {
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/stat"))
                .unwrap()
                .kind,
            ProcfsKind::Stat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/status"))
                .unwrap()
                .kind,
            ProcfsKind::Status
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/thread-self/stat"))
                .unwrap()
                .kind,
            ProcfsKind::ThreadStat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/thread-self/status"))
                .unwrap()
                .kind,
            ProcfsKind::ThreadStatus
        );
        for (path, kind) in [
            ("/proc/123/stat", ProcfsKind::ProcessStat),
            ("/proc/self/statm", ProcfsKind::Statm),
            ("/proc/123/statm", ProcfsKind::Statm),
            ("/proc/123/status", ProcfsKind::ProcessStatus),
            ("/proc/stat", ProcfsKind::SystemStat),
        ] {
            assert_eq!(ProcfsFile::from_path(Path::new(path)).unwrap().kind, kind);
        }
        assert!(ProcfsFile::from_path(Path::new("/proc/not-a-pid/stat")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/cpuinfo"))
                .unwrap()
                .kind,
            ProcfsKind::Cpuinfo
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/diskstats"))
                .unwrap()
                .kind,
            ProcfsKind::Diskstats
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/loadavg"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Loadavg)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/uptime"))
                .unwrap()
                .kind,
            ProcfsKind::Uptime
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/meminfo"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Meminfo)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/net/sockstat"))
                .unwrap()
                .kind,
            ProcfsKind::Sockstat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/vmstat"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Vmstat)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/block/md0/inflight"))
                .unwrap()
                .kind,
            ProcfsKind::BlockInflight
        );
        assert!(ProcfsFile::from_path(Path::new("/sys/block/md0/size")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/class/block/md0/inflight")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/kernel/uevent_seqnum"))
                .unwrap()
                .kind,
            ProcfsKind::UeventSeqnum
        );
        assert!(ProcfsFile::from_path(Path::new("/sys/kernel/uevent_helper")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/kernel/irq/254/per_cpu_count"))
                .unwrap()
                .kind,
            ProcfsKind::IrqPerCpuCount
        );
        assert!(ProcfsFile::from_path(Path::new("/sys/kernel/irq/irq254/per_cpu_count")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/kernel/irq/254/actions")).is_none());
        assert!(
            ProcfsFile::from_path(Path::new("/sys/kernel/irq/254/device/per_cpu_count")).is_none()
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/kernel/pty/nr"))
                .unwrap()
                .kind,
            ProcfsKind::PtyNr
        );
        for path in [
            "/proc/self/sched",
            "/proc/thread-self/sched",
            "/proc/123/sched",
            "/proc/self/task/456/sched",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::SelfSched
            );
        }
        for path in [
            "/proc/self/fdinfo/17",
            "/proc/thread-self/fdinfo/17",
            "/proc/123/fdinfo/17",
            "/proc/self/task/456/fdinfo/17",
        ] {
            let procfs = ProcfsFile::from_path(Path::new(path)).unwrap();
            assert_eq!(procfs.kind, ProcfsKind::Fdinfo);
            assert_eq!(procfs.target_fd(), Some(17));
        }
        assert!(ProcfsFile::from_path(Path::new("/proc/self/fdinfo/")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/proc/self/fdinfo/stdin")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/aio-nr"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::AioNr)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/aio-max-nr"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::AioMaxNr)
        );
        // No NUMA: the kernel Detcore presents registers no `numa_maps`.
        assert!(ProcfsFile::from_path(Path::new("/proc/self/numa_maps")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/smaps_rollup"))
                .unwrap()
                .kind,
            ProcfsKind::SmapsRollup
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/arch_status"))
                .unwrap()
                .kind,
            ProcfsKind::ArchStatus
        );
        for path in [
            "/proc/self/cgroup",
            "/proc/42/cgroup",
            "/proc/42/task/43/cgroup",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::ProcessCgroup,
                "{path}"
            );
        }
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/swaps"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Swaps)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/key-users"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::KeyUsers)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/123/io"))
                .unwrap()
                .kind,
            ProcfsKind::ProcessIo
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/block/nvme0n1/stat"))
                .unwrap()
                .kind,
            ProcfsKind::BlockStat
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/not-a-pid/io")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/block/nvme0n1/size")).is_none());
        for path in [
            "/proc/pressure/cpu",
            "/proc/pressure/io",
            "/proc/pressure/memory",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::Pressure
            );
        }
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/buddyinfo"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Buddyinfo)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/schedstat"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Schedstat)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/net/softnet_stat"))
                .unwrap()
                .kind,
            ProcfsKind::SoftnetStat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/file-nr"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::FileNr)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/file-max"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::FileMax)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/zoneinfo"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Zoneinfo)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/inode-nr"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::InodeNr)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/inode-state"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::InodeState)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/net/protocols"))
                .unwrap()
                .kind,
            ProcfsKind::Protocols
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/cgroups"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Cgroups)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/locks"))
                .unwrap()
                .kind,
            ProcfsKind::Locks
        );
        for alias in ["/proc/./locks", "/proc/self/../locks"] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(alias)).unwrap().kind,
                ProcfsKind::Locks
            );
        }
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/smaps"))
                .unwrap()
                .kind,
            ProcfsKind::Smaps
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/driver/rtc"))
                .unwrap()
                .kind,
            ProcfsKind::Rtc
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/sys/fs/dentry-state"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::DentryState)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/net/netlink"))
                .unwrap()
                .kind,
            ProcfsKind::NetlinkSockets
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/net/packet")).is_none());
        assert_eq!(
            ProcfsFile::from_path(Path::new(
                "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/commit_stats"
            ))
            .unwrap()
            .kind,
            ProcfsKind::BtrfsCommitStats
        );
        assert!(
            ProcfsFile::from_path(Path::new(
                "/sys/fs/btrfs/004B7924-9DF8-4EC2-AEA0-D9775554E1BA/commit_stats"
            ))
            .is_none()
        );
        assert!(
            ProcfsFile::from_path(Path::new(
                "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/generation"
            ))
            .is_none()
        );
        assert!(
            ProcfsFile::from_path(Path::new(
                "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/nested/commit_stats"
            ))
            .is_none()
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/net/unix"))
                .unwrap()
                .kind,
            ProcfsKind::UnixSockets
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/net/packet")).is_none());
        // Each spelling describes one task, the caller's process (by its
        // leader, 7) and thread (9) resolved as Linux resolves them.
        for (path, described) in [
            ("/proc/self/schedstat", 7),
            ("/proc/thread-self/schedstat", 9),
            ("/proc/123/schedstat", 123),
            ("/proc/self/task/456/schedstat", 456),
            ("/proc/123/task/456/schedstat", 456),
        ] {
            let file = ProcfsFile::from_path(Path::new(path)).unwrap();
            assert_eq!(file.kind, ProcfsKind::TaskSchedstat, "{path}");
            assert!(file.is_task_schedstat(), "{path}");
            assert_eq!(
                schedstat_task_at(Path::new(path), 7, 9),
                Some(described),
                "{path}"
            );
        }
        assert!(
            !ProcfsFile::from_path(Path::new("/proc/self/stat"))
                .unwrap()
                .is_task_schedstat()
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/self/task/nope/schedstat")).is_none());
        // `/proc/self/maps` USED TO BE ASSERTED UNRECOGNIZED HERE, which is how
        // the defect was codified: the file carries a device and an inode for
        // every backed mapping, the same two fields `determinize_stat`
        // sanitizes, so leaving it unrecognized let a guest read two different
        // identities for one file depending on the route it asked through.
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/maps"))
                .unwrap()
                .kind,
            ProcfsKind::Maps
        );
        // Sibling names must NOT collide with it: `smaps` is its own kind
        // and `is_process_file_path` compares the final component exactly,
        // which this pins; `numa_maps` names no file at all now.
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/smaps"))
                .unwrap()
                .kind,
            ProcfsKind::Smaps
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/self/numa_maps")).is_none());
        for path in [
            "/proc/self/maps",
            "/proc/123/maps",
            "/proc/123/task/456/maps",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::Maps
            );
        }
    }

    /// BOTH COLUMNS, not just the inode. `determinize_stat` sanitizes `st_dev`
    /// as well, so a fix that rewrote only the inode would remove the reported
    /// symptom and leave the device disagreeing -- the same defect, harder to
    /// see. This asserts the device is rewritten too.
    #[test]
    fn maps_rewrites_both_the_device_and_the_inode() {
        let raw =
            b"7f0000000000-7f0000001000 r-xp 00000000 08:02 1234567 /lib/libc.so.6\n" as &[u8];
        let table = BTreeMap::from([(
            (libc::makedev(0x08, 0x02), 1_234_567u64),
            (libc::makedev(0x00, 0x2a), 99u64),
        )]);
        let out = String::from_utf8(sanitize_maps(raw, &table)).unwrap();
        assert!(out.contains(" 00:2a 99 "), "both columns rewritten: {out}");
        assert!(!out.contains("08:02"), "raw device must not survive: {out}");
        assert!(
            !out.contains("1234567"),
            "raw inode must not survive: {out}"
        );
        assert!(
            out.ends_with("/lib/libc.so.6\n"),
            "pathname preserved: {out}"
        );
    }

    /// ⚠️ THE LINE'S LENGTH IS PART OF ITS CONTENT. The kernel pads the pathname
    /// to a fixed column, so the whitespace run after the inode is
    /// `73 - len(host_inode_digits)` characters long. Copying that run verbatim
    /// while substituting a short determinized inode produced a line whose every
    /// VISIBLE field was deterministic and whose LENGTH still counted the host's
    /// digits -- invisible to the eye, and a hard `--verify` divergence once
    /// `--detlog-io-buffers` began hashing `read()` payloads.
    ///
    /// The two inputs below are the SAME mapping observed either side of the
    /// host inode counter crossing a power of ten. They must determinize to the
    /// same bytes. Measured before the fix: LiteInst's `/memfd:` trampolines hit
    /// exactly this, and `cat /proc/self/maps` under `--backend liteinst
    /// --strict` gave two distinct outputs in 20 runs.
    #[test]
    fn maps_padding_does_not_republish_the_host_inode_width() {
        // Everything up to and including the space before the inode.
        const HEAD: &str = "70f80000-71000000 r-xs 00000000 00:06 ";
        const NAME: &str = "/memfd:liteinst2-trampoline (deleted)";
        // `seq_setwidth(m, 25 + sizeof(void *) * 6)` in the kernel's
        // `show_map_vma`; measured at 73 on x86_64.
        const PATHNAME_COLUMN: usize = 73;

        let kernel_line = |inode: u64| {
            let prefix = format!("{HEAD}{inode}");
            let pad = PATHNAME_COLUMN - prefix.len();
            format!("{prefix}{}{NAME}\n", " ".repeat(pad))
        };
        let table = |inode: u64| {
            BTreeMap::from([(
                (libc::makedev(0x00, 0x06), inode),
                (libc::makedev(0x00, 0x06), 8u64),
            )])
        };

        let four_digit = sanitize_maps(kernel_line(9_999).as_bytes(), &table(9_999));
        let five_digit = sanitize_maps(kernel_line(10_000).as_bytes(), &table(10_000));
        assert_eq!(
            String::from_utf8(four_digit.clone()).unwrap(),
            String::from_utf8(five_digit).unwrap(),
            "the host inode's digit count must not survive as line length",
        );

        // And the surviving line is still a well-formed maps line: same
        // pathname, at the column the kernel put it in.
        let out = String::from_utf8(four_digit).unwrap();
        let body = out.strip_suffix('\n').unwrap();
        assert_eq!(
            body.find('/'),
            Some(PATHNAME_COLUMN),
            "pathname column preserved: {out:?}",
        );
        assert!(body.ends_with(NAME), "pathname preserved: {out:?}");
        // Read the inode COLUMN rather than substring-searching the line: the
        // address range `70f80000-71000000` itself contains "10000", so a
        // `contains` check here passes for the wrong reason on one input and
        // fails for the wrong reason on the other.
        assert_eq!(
            body.split_whitespace().nth(4),
            Some("8"),
            "raw inode must not survive in the inode column: {out:?}",
        );
    }

    /// An anonymous mapping has `00:00 0` and no file to identify. It must pass
    /// through untouched rather than be assigned an invented identity.
    #[test]
    fn maps_leaves_anonymous_mappings_alone() {
        let raw = b"7ffd00000000-7ffd00021000 rw-p 00000000 00:00 0 [stack]\n" as &[u8];
        assert_eq!(
            mapping_header_identity(std::str::from_utf8(raw).unwrap().trim_end()),
            None
        );
        assert_eq!(sanitize_maps(raw, &BTreeMap::new()), raw.to_vec());
    }

    /// A pair absent from the caller's table is left ALONE. The table is built
    /// from this same snapshot, so a miss means the pair was not determinizable
    /// -- inventing a value here is exactly the failure this design avoids.
    #[test]
    fn maps_never_invents_an_identity_for_an_untabled_mapping() {
        let raw =
            b"7f0000000000-7f0000001000 r-xp 00000000 08:02 1234567 /lib/libc.so.6\n" as &[u8];
        assert_eq!(sanitize_maps(raw, &BTreeMap::new()), raw.to_vec());
    }

    /// smaps repeats the maps header before each accounting block, and used to
    /// copy it through verbatim -- carrying the same raw identity while looking
    /// sanitized. It must go through the same rewriter.
    #[test]
    fn smaps_header_is_rewritten_like_maps() {
        let raw = b"7f0000000000-7f0000001000 r-xp 00000000 08:02 1234567 /lib/libc.so.6\n\
Size:                  4 kB\n\
Rss:                   4 kB\n" as &[u8];
        let table = BTreeMap::from([(
            (libc::makedev(0x08, 0x02), 1_234_567u64),
            (libc::makedev(0x00, 0x2a), 99u64),
        )]);
        let out = String::from_utf8(sanitize_smaps(raw, &table)).unwrap();
        assert!(out.contains(" 00:2a 99 "), "smaps header rewritten: {out}");
        assert!(
            !out.contains("1234567"),
            "raw inode must not survive smaps: {out}"
        );
    }

    #[test]
    fn timer_slack_recognizes_only_linux_top_level_spellings() {
        let mut self_file = ProcfsFile::from_path(Path::new("/proc/self/timerslack_ns")).unwrap();
        assert_eq!(self_file.kind, ProcfsKind::TimerSlack(None));
        assert!(self_file.needs_bound_thread_identity());
        self_file.bind_thread_identity(101, 202, 303, DetTid::from_raw(202));
        assert_eq!(self_file.timer_slack_target(), Some(101));

        let tid_file = ProcfsFile::from_path(Path::new("/proc/202/timerslack_ns")).unwrap();
        assert_eq!(tid_file.kind, ProcfsKind::TimerSlack(Some(202)));
        assert!(!tid_file.needs_bound_thread_identity());

        for path in [
            "/proc/thread-self/timerslack_ns",
            "/proc/self/task/202/timerslack_ns",
            "/proc/101/task/202/timerslack_ns",
            "/proc/0/timerslack_ns",
            "/proc/-1/timerslack_ns",
            "/proc/not-a-tid/timerslack_ns",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn timer_slack_snapshot_rewinds_and_positioned_reads_are_fresh() {
        let mut procfs = ProcfsFile::from_path(Path::new("/proc/202/timerslack_ns")).unwrap();
        let failed = procfs.preview_timer_slack(111, 2).unwrap();
        assert_eq!(failed.bytes, b"11");
        assert_eq!(procfs.position(), (0, None));

        let first = procfs.preview_timer_slack(222, 2).unwrap();
        assert_eq!(first.bytes, b"22");
        procfs.commit_timer_slack_read(&first, first.bytes.len());
        assert_eq!(
            procfs.preview_timer_slack(999, usize::MAX).unwrap().bytes,
            b"2\n",
            "a partial sequential read retains its original scalar"
        );

        procfs.set_offset(0);
        let rewound = procfs.preview_timer_slack(333, usize::MAX).unwrap();
        assert_eq!(rewound.bytes, b"333\n");
        procfs.commit_timer_slack_read(&rewound, rewound.bytes.len());
        assert_eq!(procfs.take_timer_slack_at(333, 1, 2).unwrap(), b"33");
        assert_eq!(
            procfs.preview_timer_slack(444, usize::MAX).unwrap().bytes,
            b"",
            "positioned reads do not change the shared cursor"
        );
    }

    #[test]
    fn recognizes_coherent_cpufreq_policy_paths() {
        for path in [
            "/sys/devices/system/cpu/cpu3/cpufreq/cpuinfo_cur_freq",
            "/sys/devices/system/cpu/cpu3/cpufreq/cpuinfo_avg_freq",
            "/sys/devices/system/cpu/cpu3/cpufreq/scaling_min_freq",
            "/sys/devices/system/cpu/cpufreq/policy3/cpuinfo_avg_freq",
            "/sys/devices/system/cpu/cpufreq/policy3/cpuinfo_max_freq",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::ScalingCurFreq
            );
        }
        assert!(
            ProcfsFile::from_path(Path::new("/tmp/cpufreq/policy3/cpuinfo_avg_freq")).is_none()
        );
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    #[test]
    fn recognizes_mount_and_random_uuid_paths() {
        for (path, kind) in [
            ("/proc/self/mountinfo", ProcfsKind::Mountinfo),
            ("/proc/thread-self/mountinfo", ProcfsKind::Mountinfo),
            ("/proc/37/mountinfo", ProcfsKind::Mountinfo),
            ("/proc/self/task/38/mountinfo", ProcfsKind::Mountinfo),
            ("/proc/37/task/38/mountinfo", ProcfsKind::Mountinfo),
            ("/proc/mounts", ProcfsKind::ProcessMounts),
            ("/proc/self/mounts", ProcfsKind::ProcessMounts),
            ("/proc/thread-self/mounts", ProcfsKind::ProcessMounts),
            ("/proc/37/task/38/mounts", ProcfsKind::ProcessMounts),
            ("/proc/sys/kernel/random/uuid", ProcfsKind::RandomUuid),
        ] {
            assert_eq!(ProcfsFile::from_path(Path::new(path)).unwrap().kind, kind);
        }
        for path in [
            "/proc/task/mountinfo",
            "/proc/37/task/self/mountinfo",
            "/proc/37/task/38/mountinfo/extra",
            "/proc/mounts/extra",
            "/proc/37/task/self/mounts",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none(), "{path}");
        }
    }

    /// A process's `mountinfo` and `mounts` are per-process files Detcore
    /// renders exactly in a session with a container mount table
    /// (https://github.com/rrnewton/hermit/issues/4213, K3a), at their task's
    /// path, with their snapshot taken at the first read and no task check
    /// at a read. `/proc/mounts` is the caller's `mounts`, through Linux's
    /// link.
    #[test]
    fn the_mount_table_files_are_rendered_per_process_where_the_session_has_a_table() {
        for (spelling, name, rendering) in [
            (
                "/proc/self/mountinfo",
                "mountinfo",
                MountTableRendering::Mountinfo,
            ),
            (
                "/proc/thread-self/mountinfo",
                "mountinfo",
                MountTableRendering::Mountinfo,
            ),
            ("/proc/mounts", "mounts", MountTableRendering::Mounts),
            ("/proc/self/mounts", "mounts", MountTableRendering::Mounts),
        ] {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some(name), "{spelling}");
            assert_eq!(file.mount_table_rendering(), Some(rendering), "{spelling}");
            assert!(file.snapshot_at_first_read(), "{spelling}");
            assert!(!file.shows_at_read(), "{spelling}");
            assert!(file.kernel_served(), "{spelling}");
            assert!(file.seeks_only_from_start_or_position(), "{spelling}");
            assert_eq!(file.rendered_path(RenderedFiles::ALL), None, "unbound");
            file.bind_task(37, 38);
            let without = RenderedFiles::of(true, true, false, false);
            assert_eq!(
                file.rendered_path(without),
                None,
                "{spelling} without a table"
            );
            let expected = if spelling.starts_with("/proc/thread-self") {
                format!("/proc/37/task/38/{name}")
            } else {
                format!("/proc/37/{name}")
            };
            let path = file.rendered_path(RenderedFiles::ALL).unwrap();
            assert_eq!(path, Path::new(&expected), "{spelling}");
            // Opened as rendered, it stays so whatever the session renders.
            let rendered = file.into_rendered();
            assert_eq!(rendered.rendered_path(without), Some(path));
            assert_eq!(rendered.rendering_template(), b"");
        }
        // A kernel-opened file's view is pinned at its open, and survives a
        // copy of the description.
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/mountinfo")).unwrap();
        assert_eq!(file.pinned_mount_view(), None);
        file.pin_mount_view(true);
        assert_eq!(file.clone().pinned_mount_view(), Some(true));
        let restored: ProcfsFile =
            serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(restored.pinned_mount_view(), Some(true));
        assert!(is_proc_mounts_link(Path::new("/proc/mounts")));
        assert!(is_proc_mounts_link(Path::new("/proc/./mounts")));
        assert!(!is_proc_mounts_link(Path::new("/proc/self/mounts")));
        // Without a table, a kernel-opened `mounts` reads the kernel's bytes.
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/mounts")).unwrap();
        let kernel = b"proc /proc proc rw 0 0\n".to_vec();
        file.initialize(kernel.clone(), ProcfsSnapshotContext::default());
        assert_eq!(file.contents.as_deref(), Some(kernel.as_slice()));
    }

    fn mountinfo_snapshot(contents: &[u8], devices: BTreeMap<u64, u64>) -> MountInfoSnapshot {
        mountinfo_snapshot_with_policy(contents, true, devices, BTreeMap::new())
    }

    fn mountinfo_snapshot_with_rewrites(
        contents: &[u8],
        devices: BTreeMap<u64, u64>,
        root_rewrites: BTreeMap<u64, Vec<u8>>,
    ) -> MountInfoSnapshot {
        let rewrites = root_rewrites
            .into_iter()
            .map(|(raw_mount_id, deterministic_root)| {
                (
                    raw_mount_id,
                    MountInfoRootRewrite {
                        raw_mount_id,
                        deterministic_root,
                        raw_root_prefix: None,
                        deterministic_root_prefix: None,
                        raw_mountpoint_prefix: None,
                        deterministic_mountpoint_prefix: None,
                    },
                )
            })
            .collect();
        mountinfo_snapshot_with_policy(contents, true, devices, rewrites)
    }

    fn mountinfo_snapshot_with_policy(
        contents: &[u8],
        virtualize_metadata: bool,
        devices: BTreeMap<u64, u64>,
        root_rewrites: BTreeMap<u64, MountInfoRootRewrite>,
    ) -> MountInfoSnapshot {
        let rows = parse_mountinfo(contents).unwrap();
        MountInfoSnapshot::new(rows, &[], virtualize_metadata, devices, root_rewrites).unwrap()
    }

    #[test]
    fn only_proven_private_mount_roots_are_guest_stable() {
        let input = b"37 29 0:31 /tmpvol/.tmpAb12Z9 /tmp rw - btrfs /dev/md0 rw\n38 29 0:31 /host/data /data ro - btrfs /dev/md0 ro\n39 29 0:31 /tmp/.tmp654321 /etc/group ro - btrfs /dev/md0 ro\n40 29 0:31 /arbitrary/host/tmpdir/.tmpxZruR5 /run/nscd ro - btrfs /dev/md0 rw\n41 29 0:31 /another/place/.tmp123abc /etc/group ro - btrfs /dev/md0 rw\n42 29 0:31 /stacked/.tmpABC123 /tmp rw - btrfs /dev/md0 rw\n";
        let device = libc::makedev(0, 31);
        let snapshot = mountinfo_snapshot_with_rewrites(
            input,
            BTreeMap::from([(device, device)]),
            BTreeMap::from([
                (37, b"/tmpvol/.hermit/tmp".to_vec()),
                (39, b"/tmpvol/.hermit/etc/group".to_vec()),
                (40, b"/tmpvol/.hermit/run/nscd".to_vec()),
            ]),
        );
        assert_eq!(
            sanitize_mountinfo(input, &snapshot),
            b"1 7 0:31 /tmpvol/.hermit/tmp /tmp rw - btrfs /dev/md0 rw\n2 7 0:31 /host/data /data ro - btrfs /dev/md0 ro\n3 7 0:31 /tmpvol/.hermit/etc/group /etc/group ro - btrfs /dev/md0 ro\n4 7 0:31 /tmpvol/.hermit/run/nscd /run/nscd ro - btrfs /dev/md0 rw\n5 7 0:31 /another/place/.tmp123abc /etc/group ro - btrfs /dev/md0 rw\n6 7 0:31 /stacked/.tmpABC123 /tmp rw - btrfs /dev/md0 rw\n"
        );
    }

    #[test]
    fn proven_private_tmp_canonicalizes_its_root_and_descendant_mountpoints_only() {
        let input = b"37 29 0:31 /host/.tmpABC123 /tmp rw - tmpfs tmpfs rw\n\
38 37 0:32 / /host/.tmpABC123/user-mount rw - tmpfs tmpfs rw\n\
39 29 0:33 / /host/.tmpABC123-lookalike rw - tmpfs tmpfs rw\n\
40 37 0:34 /host/.tmpABC123/child /data rw - tmpfs tmpfs rw\n";
        let devices = BTreeMap::from([
            (libc::makedev(0, 31), 1),
            (libc::makedev(0, 32), 2),
            (libc::makedev(0, 33), 3),
            (libc::makedev(0, 34), 4),
        ]);
        let rewrite = MountInfoRootRewrite {
            raw_mount_id: 37,
            deterministic_root: b"/tmpvol/.hermit/tmp".to_vec(),
            raw_root_prefix: Some(b"/host/.tmpABC123".to_vec()),
            deterministic_root_prefix: Some(b"/tmpvol/.hermit/tmp".to_vec()),
            raw_mountpoint_prefix: Some(b"/host/.tmpABC123".to_vec()),
            deterministic_mountpoint_prefix: Some(b"/tmp".to_vec()),
        };
        let snapshot =
            mountinfo_snapshot_with_policy(input, true, devices, BTreeMap::from([(37, rewrite)]));
        assert_eq!(
            sanitize_mountinfo(input, &snapshot),
            b"1 5 0:1 /tmpvol/.hermit/tmp /tmp rw - tmpfs tmpfs rw\n\
2 1 0:2 / /tmp/user-mount rw - tmpfs tmpfs rw\n\
3 5 0:3 / /host/.tmpABC123-lookalike rw - tmpfs tmpfs rw\n\
4 1 0:4 /tmpvol/.hermit/tmp/child /data rw - tmpfs tmpfs rw\n"
        );
    }

    #[test]
    fn unrelated_mount_roots_are_preserved() {
        let device = libc::makedev(0, 31);
        for (root, mountpoint) in [
            ("/tmpvol/build/not-a-tempfile", "/tmp"),
            ("/tmpvol/build/.tmpAb12Z!", "/tmp"),
            ("/tmpvol/build/.tmpAb12Z9/child", "/tmp"),
            ("/tmpvol/build/.tmpAb12Z9", "/data"),
        ] {
            let input = format!("37 29 0:31 {root} {mountpoint} rw - btrfs /dev/md0 rw\n");
            let snapshot = mountinfo_snapshot(input.as_bytes(), BTreeMap::from([(device, device)]));
            assert_eq!(
                sanitize_mountinfo(input.as_bytes(), &snapshot),
                format!("1 2 0:31 {root} {mountpoint} rw - btrfs /dev/md0 rw\n").as_bytes()
            );
        }
    }

    #[test]
    fn mountinfo_identities_are_stable_with_a_forward_parent_reference() {
        let first = b"20 10 259:5 / /child rw shared:1 - ext4 /dev/a rw\n10 1 8:1 / / rw - ext4 /dev/b rw\n";
        let second = b"90 80 0:44 / /child rw shared:99 - ext4 /dev/a rw\n80 7 0:33 / / rw - ext4 /dev/b rw\n";
        let first_snapshot = mountinfo_snapshot(
            first,
            BTreeMap::from([
                (libc::makedev(259, 5), libc::makedev(0, 1)),
                (libc::makedev(8, 1), libc::makedev(0, 2)),
            ]),
        );
        let second_snapshot = mountinfo_snapshot(
            second,
            BTreeMap::from([
                (libc::makedev(0, 44), libc::makedev(0, 1)),
                (libc::makedev(0, 33), libc::makedev(0, 2)),
            ]),
        );
        let expected =
            b"1 2 0:1 / /child rw shared:1 - ext4 /dev/a rw\n2 3 0:2 / / rw - ext4 /dev/b rw\n";

        assert_eq!(sanitize_mountinfo(first, &first_snapshot), expected);
        assert_eq!(sanitize_mountinfo(second, &second_snapshot), expected);
    }

    #[test]
    fn mountinfo_device_column_follows_the_metadata_virtualization_policy() {
        let input = b"20 10 259:5 / /child rw - ext4 /dev/a rw\n";
        let raw_device = libc::makedev(259, 5);
        let deterministic_device = libc::makedev(0, 7);

        let virtualized = mountinfo_snapshot_with_policy(
            input,
            true,
            BTreeMap::from([(raw_device, deterministic_device)]),
            BTreeMap::new(),
        );
        assert_eq!(
            sanitize_mountinfo(input, &virtualized),
            b"1 2 0:7 / /child rw - ext4 /dev/a rw\n"
        );

        let native = mountinfo_snapshot_with_policy(input, false, BTreeMap::new(), BTreeMap::new());
        assert_eq!(
            sanitize_mountinfo(input, &native),
            b"1 2 259:5 / /child rw - ext4 /dev/a rw\n"
        );
    }

    #[test]
    fn mountinfo_topology_preserves_self_and_unknown_parents() {
        let input = b"10 10 8:1 / / rw shared:44 master:55 propagate_from:66 unbindable - ext4 /dev/a rw\n20 999 8:2 / /child rw - ext4 /dev/b rw\n";
        let snapshot = mountinfo_snapshot(
            input,
            BTreeMap::from([
                (libc::makedev(8, 1), libc::makedev(0, 1)),
                (libc::makedev(8, 2), libc::makedev(0, 2)),
            ]),
        );
        assert_eq!(
            sanitize_mountinfo(input, &snapshot),
            b"1 1 0:1 / / rw shared:1 master:2 propagate_from:3 unbindable - ext4 /dev/a rw\n2 3 0:2 / /child rw - ext4 /dev/b rw\n"
        );
    }

    #[test]
    fn mountinfo_parser_accepts_non_utf8_and_literal_control_bytes() {
        let input = b"20 10 259:5 /\xff\x0broot /child rw shared:44 - ext4 /dev/\xfe rw\n";
        let snapshot = mountinfo_snapshot(
            input,
            BTreeMap::from([(libc::makedev(259, 5), libc::makedev(0, 1))]),
        );
        assert_eq!(
            sanitize_mountinfo(input, &snapshot),
            b"1 2 0:1 /\xff\x0broot /child rw shared:1 - ext4 /dev/\xfe rw\n"
        );
    }

    #[test]
    fn one_malformed_mountinfo_row_rejects_the_snapshot() {
        for input in [
            b"20 10 259:5 / /child rw - ext4 /dev/a rw\n37 29 0:31 / / rw\n".as_slice(),
            b"20 10 259:5 / /child rw - - ext4 /dev/a rw\n".as_slice(),
            b"mount 10 259:5 / /child rw - ext4 /dev/a rw\n".as_slice(),
            b"20 10 4294967296:5 / /child rw - ext4 /dev/a rw\n".as_slice(),
            b"20 10 259:5 / /child rw shared:not-a-number - ext4 /dev/a rw\n".as_slice(),
            b"20 10 259:5 / /child rw future_peer:77 - ext4 /dev/a rw\n".as_slice(),
        ] {
            assert!(
                parse_mountinfo(input).is_none(),
                "malformed mountinfo was accepted: {}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[test]
    fn empty_mountinfo_snapshot_renders_empty_for_process_and_task_aliases() {
        let rows = parse_mountinfo(b"").expect("empty mountinfo is a valid empty snapshot");
        let snapshot = MountInfoSnapshot::new(rows, &[], false, BTreeMap::new(), BTreeMap::new())
            .expect("empty mountinfo identity snapshot");
        for path in ["/proc/37/mountinfo", "/proc/37/task/38/mountinfo"] {
            let mut file = ProcfsFile::from_path(Path::new(path))
                .unwrap_or_else(|| panic!("{path} must classify as mountinfo"));
            file.initialize(
                Vec::new(),
                ProcfsSnapshotContext {
                    mountinfo: Some(snapshot.clone()),
                    ..ProcfsSnapshotContext::default()
                },
            );
            assert_eq!(file.take(usize::MAX), Some(Vec::new()), "{path}");
        }
    }

    const SEED_ROW: &[u8] = b"76 1 0:50 / /mnt/xarfuse/uid-1000/e62a203d-seed-nspid4026531836_cgpid16161-ns-4026531832 rw,nosuid,nodev,relatime master:48 - fuse.squashfuse_ll squashfuse_ll rw,user_id=1000,group_id=100,allow_other\n";
    const SEED_ROW_2: &[u8] = b"83 1 0:57 / /mnt/xarfuse/uid-0/695e3eea-seed-nspid4026531836_cgpid52904797-ns-4026531832 rw,nosuid,nodev,relatime master:55 - fuse.squashfuse_ll squashfuse_ll rw,user_id=0,group_id=0,allow_other\n";
    const LEGIT_ROWS: &[u8] = b"18 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime master:18 - proc proc rw\n100 1 0:70 / /test rw,relatime - tmpfs none rw,uid=1000,gid=100\n37 32 0:36 / /data/users/example/local/fbsource rw,nosuid,relatime master:34 - fuse edenfs: rw,user_id=1000,group_id=100\n";

    /// Discriminating regression for the host-membership leak: two host
    /// tables differing only in seed-row membership/order (host churn
    /// between two strict runs) must produce identical guest contents,
    /// while every legitimate row survives in order.
    #[test]
    fn seed_churn_does_not_change_guest_mountinfo_membership() {
        let mut churned_a = LEGIT_ROWS.to_vec();
        churned_a.extend_from_slice(SEED_ROW);
        let mut churned_b = Vec::new();
        churned_b.extend_from_slice(SEED_ROW_2);
        churned_b.extend_from_slice(LEGIT_ROWS);
        churned_b.extend_from_slice(SEED_ROW);
        assert_eq!(
            exclude_ephemeral_host_seed_mounts(&churned_a),
            LEGIT_ROWS.to_vec(),
            "seed rows must be excluded, legitimate rows kept in order"
        );
        assert_eq!(
            exclude_ephemeral_host_seed_mounts(&churned_a),
            exclude_ephemeral_host_seed_mounts(&churned_b),
            "host seed churn must not change guest-visible membership"
        );
        // And through the full sanitize path with identities assigned over
        // the filtered membership, both churn variants render identically.
        let render = |contents: &[u8]| {
            let filtered = exclude_ephemeral_host_seed_mounts(contents);
            let rows = parse_mountinfo(&filtered).unwrap();
            let snapshot =
                MountInfoSnapshot::new(rows, &[], false, BTreeMap::new(), BTreeMap::new()).unwrap();
            sanitize_mountinfo(&filtered, &snapshot)
        };
        assert_eq!(render(&churned_a), render(&churned_b));
        assert!(render(&churned_a).windows(5).any(|w| w == b"/test"));
    }

    /// Boundary behavior (not observed in real tables — seeds are leaves
    /// with parent 1): if a retained row's parent mount were itself an
    /// excluded seed, the snapshot constructor's parent pass still covers
    /// retained parents deterministically and the child row renders; the
    /// dangling raw parent ID never reaches guest output unrewritten.
    #[test]
    fn retained_row_with_seed_parent_still_snapshots() {
        let contents =
            b"99 1 0:1 / /mnt/xarfuse/uid-1/e62a203d-seed-nspid1_cgpid2-ns-3 rw - fuse.squashfuse_ll squashfuse_ll rw\n20 99 8:1 / /child rw - ext4 /dev/a rw\n";
        let filtered = exclude_ephemeral_host_seed_mounts(contents);
        let rows = parse_mountinfo(&filtered).unwrap();
        let snapshot = MountInfoSnapshot::new(rows, &[], false, BTreeMap::new(), BTreeMap::new())
            .expect("parent pass must cover the retained child");
        let rendered = sanitize_mountinfo(&filtered, &snapshot);
        assert!(rendered.windows(6).any(|w| w == b"/child"));
        assert!(!rendered.windows(7).any(|w| w == b"xarfuse"));
    }

    /// Mountinfo renders the run-global numbers, not the snapshot's
    /// positional ones, and a mismatched assignment leaves it unchanged.
    #[test]
    fn run_mount_ids_replace_positional_ids_only_when_they_cover_the_snapshot() {
        let contents =
            b"20 10 8:1 / /a rw - ext4 /dev/a rw\n30 20 8:2 / /a/b rw - ext4 /dev/b rw\n";
        let snapshot = || {
            let rows = parse_mountinfo(contents).unwrap();
            MountInfoSnapshot::new(rows, &[], false, BTreeMap::new(), BTreeMap::new()).unwrap()
        };
        let positional = snapshot();
        let raw_order = positional.raw_mount_id_order();
        assert_eq!(raw_order, [20, 30, 10]);

        for (raw, virtual_ids) in [
            (vec![20, 30], vec![5, 6]),
            (vec![20, 30, 10, 40], vec![5, 6, 7, 8]),
            (vec![20, 30, 99], vec![5, 6, 7]),
            (vec![20, 20, 10], vec![5, 6, 7]),
            (vec![20, 30, 10], vec![5, 5, 7]),
            (vec![20, 30, 10], vec![5, 6]),
        ] {
            let mut refused = snapshot();
            assert!(
                !refused.use_run_mount_ids(&raw, &virtual_ids),
                "{raw:?} -> {virtual_ids:?} must be refused"
            );
            assert_eq!(
                sanitize_mountinfo(contents, &refused),
                sanitize_mountinfo(contents, &positional)
            );
        }

        let mut run_global = snapshot();
        assert!(run_global.use_run_mount_ids(&raw_order, &[7, 3, 9]));
        assert_eq!(run_global.canonical_mount_id(20), Some(7));
        assert_eq!(run_global.canonical_mount_id(30), Some(3));
        assert_eq!(run_global.canonical_mount_id(10), Some(9));
        assert_eq!(
            sanitize_mountinfo(contents, &run_global),
            b"7 9 8:1 / /a rw - ext4 /dev/a rw\n3 7 8:2 / /a/b rw - ext4 /dev/b rw\n"
        );
    }

    /// The same chroot view (row 20 under parent 10, which is outside the
    /// view) can sit in a captured namespace that lists 10 before 20 or after
    /// it. The canonical order follows the capture and may differ; the
    /// observation order, which numbers the view, must not.
    #[test]
    fn observation_order_follows_the_view_not_the_captured_namespace() {
        let contents = b"20 10 8:1 / /proc rw - proc proc rw\n";
        let snapshot = |captured: &[u64]| {
            MountInfoSnapshot::new(
                parse_mountinfo(contents).unwrap(),
                captured,
                false,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .unwrap()
        };
        let parent_first = snapshot(&[10, 20, 9]);
        let parent_last = snapshot(&[20, 10]);
        let uncaptured = snapshot(&[]);
        assert_eq!(parent_first.raw_mount_id_order(), [10, 20]);
        assert_eq!(parent_last.raw_mount_id_order(), [20, 10]);
        for view in [&parent_first, &parent_last, &uncaptured] {
            assert_eq!(view.raw_mount_id_observation_order(), [20, 10]);
        }

        // Numbering in observation order renders identical text either way.
        let render = |mut view: MountInfoSnapshot| {
            let order = view.raw_mount_id_observation_order();
            assert!(view.use_run_mount_ids(&order, &[1, 2]));
            sanitize_mountinfo(contents, &view)
        };
        let expected = b"1 2 8:1 / /proc rw - proc proc rw\n".to_vec();
        assert_eq!(render(parent_first), expected);
        assert_eq!(render(parent_last), expected);
        assert_eq!(render(uncaptured), expected);
    }

    #[test]
    fn duplicate_mount_id_or_unknown_proven_id_rejects_the_snapshot() {
        let duplicate = b"20 10 8:1 / /a rw - ext4 /dev/a rw\n20 10 8:1 / /b rw - ext4 /dev/a rw\n";
        assert!(parse_mountinfo(duplicate).is_none());

        let ordinary = b"20 10 8:1 / /a rw - ext4 /dev/a rw\n";
        let rows = parse_mountinfo(ordinary).unwrap();
        assert!(
            MountInfoSnapshot::new(
                rows,
                &[],
                false,
                BTreeMap::new(),
                BTreeMap::from([(
                    99,
                    MountInfoRootRewrite {
                        raw_mount_id: 99,
                        deterministic_root: b"/deterministic".to_vec(),
                        raw_root_prefix: None,
                        deterministic_root_prefix: None,
                        raw_mountpoint_prefix: None,
                        deterministic_mountpoint_prefix: None,
                    },
                )]),
            )
            .is_none()
        );

        let rows = parse_mountinfo(ordinary).unwrap();
        assert!(
            MountInfoSnapshot::new(
                rows,
                &[],
                false,
                BTreeMap::new(),
                BTreeMap::from([(
                    20,
                    MountInfoRootRewrite {
                        raw_mount_id: 20,
                        deterministic_root: b"/invalid root".to_vec(),
                        raw_root_prefix: None,
                        deterministic_root_prefix: None,
                        raw_mountpoint_prefix: None,
                        deterministic_mountpoint_prefix: None,
                    },
                )]),
            )
            .is_none()
        );
    }

    #[test]
    fn mountinfo_snapshot_accepts_only_known_ordered_subsets_and_matching_device_policy() {
        let input = b"20 10 8:1 / /a rw - ext4 /dev/a rw\n30 20 8:2 / /b rw - ext4 /dev/b rw\n";
        let rows = parse_mountinfo(input).unwrap();
        let first = libc::makedev(8, 1);
        assert!(
            MountInfoSnapshot::new(
                rows.clone(),
                &[],
                true,
                BTreeMap::from([(first, libc::makedev(0, 1))]),
                BTreeMap::new(),
            )
            .is_none()
        );
        assert!(
            MountInfoSnapshot::new(
                rows.clone(),
                &[],
                false,
                BTreeMap::from([(first, first)]),
                BTreeMap::new(),
            )
            .is_none()
        );
        assert!(
            MountInfoSnapshot::new(
                rows.clone(),
                &[20, 30],
                false,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .is_none(),
            "recorded mount identity order omitted parent 10"
        );
        assert!(
            MountInfoSnapshot::new(
                rows,
                &[20, 30, 10, 10],
                false,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .is_none(),
            "recorded mount identity order contained a duplicate"
        );

        let rows = parse_mountinfo(input).unwrap();
        assert!(
            MountInfoSnapshot::new(
                rows.clone(),
                &[30, 20, 10],
                false,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .is_none(),
            "visible mount rows must retain their producer-captured order"
        );

        let snapshot = MountInfoSnapshot::new(
            rows,
            &[5, 20, 25, 30, 10, 999],
            false,
            BTreeMap::new(),
            BTreeMap::from([(
                5,
                MountInfoRootRewrite {
                    raw_mount_id: 5,
                    deterministic_root: b"/invisible-but-captured".to_vec(),
                    raw_root_prefix: None,
                    deterministic_root_prefix: None,
                    raw_mountpoint_prefix: None,
                    deterministic_mountpoint_prefix: None,
                },
            )]),
        )
        .expect("a chroot-visible subset should retain captured canonical positions");
        assert_eq!(snapshot.canonical_mount_id(20), Some(2));
        assert_eq!(snapshot.canonical_mount_id(30), Some(4));
        assert_eq!(snapshot.canonical_mount_id(10), Some(5));
        assert_eq!(snapshot.raw_mount_id_order(), [20, 30, 10]);
        assert!(!snapshot.root_rewrites.contains_key(&5));
    }

    #[test]
    fn random_uuid_uses_deterministic_v4_bytes_or_fails_open() {
        let kernel_uuid = b"24e63f35-232a-43e2-8799-b151e9833f45\n";
        assert_eq!(
            sanitize_random_uuid(kernel_uuid, [0; 16]),
            b"00000000-0000-4000-8000-000000000000\n"
        );
        assert_eq!(
            sanitize_random_uuid(kernel_uuid, [0xff; 16]),
            b"ffffffff-ffff-4fff-bfff-ffffffffffff\n"
        );

        for malformed in [
            b"24e63f35-232a-1e32-8799-b151e9833f45\n".as_slice(),
            b"24e63f35-232a-4e32-c799-b151e9833f45\n",
            b"24E63F35-232A-4E32-8799-B151E9833F45\n",
            b"24e63f35-232a-4e32-8799-b151e9833f45",
            b"not-a-uuid\n",
        ] {
            assert_eq!(sanitize_random_uuid(malformed, [0; 16]), malformed);
        }
    }

    #[test]
    fn recognizes_only_btrfs_reserved_byte_gauges() {
        const UUID: &str = "004b7924-9df8-4ec2-aea0-d9775554e1ba";
        for class in ["data", "metadata", "system"] {
            let path = format!("/sys/fs/btrfs/{UUID}/allocation/{class}/bytes_reserved");
            assert_eq!(
                ProcfsFile::from_path(Path::new(&path)).unwrap().kind,
                ProcfsKind::BtrfsBytesReserved
            );
        }

        for path in [
            "/sys/fs/btrfs/004B7924-9df8-4ec2-aea0-d9775554e1ba/allocation/data/bytes_reserved",
            "/sys/fs/btrfs/not-a-uuid/allocation/data/bytes_reserved",
            "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/allocation/global/bytes_reserved",
            // bytes_may_use is now recognized as BtrfsBytesMayUse (PR-957).
            "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/allocation/data/bytes_used",
            "/sys/fs/btrfs/004b7924-9df8-4ec2-aea0-d9775554e1ba/allocation/data/nested/bytes_reserved",
            "/tmp/004b7924-9df8-4ec2-aea0-d9775554e1ba/allocation/data/bytes_reserved",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn recognizes_only_numa_node_vmstat_paths() {
        // Classified for record mode, which leaves sysfs lookups alone; in
        // run mode the absent-entry gate refuses every lookup below the
        // missing node directory before classification is consulted.
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/devices/system/node/node0/vmstat"))
                .unwrap()
                .kind,
            ProcfsKind::NodeVmstat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("node12/vmstat"))
                .unwrap()
                .kind,
            ProcfsKind::NodeVmstat
        );
        assert!(ProcfsFile::from_path(Path::new("node/vmstat")).is_none());
        assert!(ProcfsFile::from_path(Path::new("node0/meminfo")).is_none());
        // /proc/vmstat is now recognized as ProcfsKind::Fixed(FixedProcfsFile::Vmstat) (PR-938).
    }

    #[test]
    fn node_vmstat_preserves_fields_and_zeros_accounting() {
        let contents = b"nr_free_pages 3859604\nnuma_hit 197122344154\nnr_writeback 38\n";
        assert_eq!(
            sanitize_node_vmstat(contents),
            b"nr_free_pages 0\nnuma_hit 0\nnr_writeback 0\n"
        );
        assert!(sanitize_node_vmstat(b"").is_empty());
        assert_eq!(
            sanitize_node_vmstat(b"nr_free_pages unknown\n"),
            b"nr_free_pages unknown\n"
        );
        assert_eq!(
            sanitize_node_vmstat(b"nr_free_pages 1 extra\n"),
            b"nr_free_pages 1 extra\n"
        );
    }

    #[test]
    fn recognizes_numa_and_hwmon_accounting_paths() {
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/devices/system/node/node0/numastat"))
                .unwrap()
                .kind,
            ProcfsKind::NodeNumastat
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/devices/system/node/node12/meminfo"))
                .unwrap()
                .kind,
            ProcfsKind::NodeMeminfo
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/class/hwmon/hwmon4/power1_input"))
                .unwrap()
                .kind,
            ProcfsKind::HwmonInput
        );
        assert!(
            ProcfsFile::from_path(Path::new("/sys/devices/system/node/nodeX/numastat")).is_none()
        );
        assert!(ProcfsFile::from_path(Path::new("/sys/class/hwmon/hwmon4/power1_cap")).is_none());
    }

    #[test]
    fn scaling_cur_freq_is_fixed() {
        assert_eq!(sanitize_scaling_cur_freq(b"2483951\n"), b"1000000\n");
        assert!(sanitize_scaling_cur_freq(b"").is_empty());
    }

    #[test]
    fn softnet_stat_synthesizes_one_idle_row_per_virtual_cpu() {
        let row = |cpu: &str| {
            format!(
                "00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 \
                 00000000 00000000 00000000 00000000 {cpu} 00000000 00000000\n"
            )
        };
        assert_eq!(
            String::from_utf8(sanitize_softnet_stat(1)).unwrap(),
            row("00000000")
        );
        assert_eq!(
            String::from_utf8(sanitize_softnet_stat(3)).unwrap(),
            row("00000000") + &row("00000001") + &row("00000002")
        );
    }

    #[test]
    fn btrfs_reserved_bytes_are_fixed() {
        assert_eq!(sanitize_btrfs_bytes_reserved(b"164425728\n"), b"0\n");
        assert_eq!(sanitize_btrfs_bytes_reserved(b"164425728"), b"0");
        assert_eq!(
            sanitize_btrfs_bytes_reserved(b"18446744073709551615\n"),
            b"0\n"
        );
        for malformed in [
            b"".as_slice(),
            b"18446744073709551616\n",
            b"-1\n",
            b"123 456\n",
            b"unknown\n",
        ] {
            assert_eq!(sanitize_btrfs_bytes_reserved(malformed), malformed);
        }
    }

    #[test]
    fn recognizes_only_btrfs_pinned_space_gauges() {
        const UUID: &str = "63152d54-3f28-408a-80a2-46e53b5c0bda";
        for class in ["data", "metadata", "system"] {
            let path = format!("/sys/fs/btrfs/{UUID}/allocation/{class}/bytes_pinned");
            assert_eq!(
                ProcfsFile::from_path(Path::new(&path)).unwrap().kind,
                ProcfsKind::BtrfsBytesPinned
            );
        }

        let reserved_path = format!("/sys/fs/btrfs/{UUID}/allocation/data/bytes_reserved");
        assert_eq!(
            ProcfsFile::from_path(Path::new(&reserved_path))
                .unwrap()
                .kind,
            ProcfsKind::BtrfsBytesReserved
        );

        for path in [
            "/sys/fs/btrfs/63152D54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_pinned",
            "/sys/fs/btrfs/not-a-uuid/allocation/data/bytes_pinned",
            "/sys/fs/btrfs/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/global/bytes_pinned",
            "/sys/fs/btrfs/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_pinned/extra",
            "/tmp/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_pinned",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn btrfs_pinned_space_gauge_is_fixed() {
        assert_eq!(sanitize_btrfs_bytes_pinned(b"66535424\n"), b"0\n");
        assert_eq!(sanitize_btrfs_bytes_pinned(b"66535424"), b"0");
        for malformed in [
            b"".as_slice(),
            b"-1\n",
            b"123 456\n",
            b"123\n\n",
            b"unknown\n",
        ] {
            assert_eq!(sanitize_btrfs_bytes_pinned(malformed), malformed);
        }
    }

    #[test]
    fn recognizes_only_dynamic_cpuidle_counters() {
        for path in [
            "cpu0/cpuidle/state0/time",
            "/sys/devices/system/cpu/cpu3/cpuidle/state12/usage",
            "cpu0/cpuidle/state0/above",
            "cpu0/cpuidle/state0/below",
            "cpu0/cpuidle/state0/rejected",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::CpuidleCounter
            );
        }

        for path in [
            "cpu0/cpuidle/state0/name",
            "cpu0/cpuidle/state0/latency",
            "cpu0/cpuidle/state0/residency",
            "cpu0/cpuidle/state/usage",
            "cpu0/cpuidle/statex/time",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn cpuidle_counter_is_fixed() {
        assert_eq!(sanitize_cpuidle_counter(b"42496983978\n"), b"0\n");
        assert!(sanitize_cpuidle_counter(b"").is_empty());
    }

    #[test]
    fn recognizes_only_per_size_thp_counters() {
        for counter in THP_COUNTERS {
            let path = format!("hugepages-2048kB/stats/{counter}");
            assert_eq!(
                ProcfsFile::from_path(Path::new(&path)).unwrap().kind,
                ProcfsKind::ThpCounter
            );
        }

        for path in [
            "hugepages-2048kB/enabled",
            "hugepages-2048kB/shmem_enabled",
            "hugepages-2048kB/stats/unknown",
            "hugepages-kB/stats/nr_anon",
            "hugepages-2MB/stats/nr_anon",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn thp_counter_is_fixed() {
        assert_eq!(sanitize_thp_counter(b"37515411\n"), b"0\n");
        assert!(sanitize_thp_counter(b"").is_empty());
    }

    #[test]
    fn recognizes_only_numbered_cpu_cppc_feedback() {
        for path in [
            "cpu0/acpi_cppc/feedback_ctrs",
            "/sys/devices/system/cpu/cpu315/acpi_cppc/feedback_ctrs",
        ] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(path)).unwrap().kind,
                ProcfsKind::CppcFeedback
            );
        }

        for path in [
            "cpu/acpi_cppc/feedback_ctrs",
            "gpu0/acpi_cppc/feedback_ctrs",
            "cpu0/acpi_cppc/highest_perf",
            "cpu0/feedback_ctrs",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn cppc_feedback_counters_are_fixed() {
        assert_eq!(
            sanitize_cppc_feedback(b"ref:222494767542210 del:411574706774324\n"),
            b"ref:0 del:0\n"
        );
        assert_eq!(sanitize_cppc_feedback(b"ref:123 del:456"), b"ref:0 del:0");
        for malformed in [
            b"ref:abc del:456\n".as_slice(),
            b"ref:123 delivered:456\n",
            b"ref:123\n",
            b"ref:123 del:456 extra\n",
        ] {
            assert_eq!(sanitize_cppc_feedback(malformed), malformed);
        }
    }

    #[test]
    fn recognizes_only_numbered_sysfs_rtc_clock_attributes() {
        for (path, kind) in [
            ("/sys/class/rtc/rtc0/date", ProcfsKind::SysfsRtcDate),
            ("/sys/class/rtc/rtc12/time", ProcfsKind::SysfsRtcTime),
            (
                "/sys/class/rtc/rtc315/since_epoch",
                ProcfsKind::SysfsRtcEpoch,
            ),
        ] {
            assert_eq!(ProcfsFile::from_path(Path::new(path)).unwrap().kind, kind);
        }

        for path in [
            "/sys/class/rtc/rtc/date",
            "/sys/class/rtc/rtcX/time",
            "/sys/class/rtc/rtc0/hctosys",
            "/sys/class/rtc/rtc0/device/time",
            "/tmp/rtc0/since_epoch",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn sysfs_rtc_uses_the_virtual_realtime() {
        assert_eq!(
            sanitize_sysfs_rtc_attribute(b"2026-07-27\n", ProcfsKind::SysfsRtcDate, 1_767_225_600,),
            b"2026-01-01\n"
        );
        assert_eq!(
            sanitize_sysfs_rtc_attribute(b"12:24:03\n", ProcfsKind::SysfsRtcTime, 1_767_229_261,),
            b"01:01:01\n"
        );
        assert_eq!(
            sanitize_sysfs_rtc_attribute(b"1785155071", ProcfsKind::SysfsRtcEpoch, 1_735_689_600,),
            b"1735689600"
        );
        for (malformed, kind) in [
            (b"2026/07/27\n".as_slice(), ProcfsKind::SysfsRtcDate),
            (b"12:24\n".as_slice(), ProcfsKind::SysfsRtcTime),
            (b"-1\n".as_slice(), ProcfsKind::SysfsRtcEpoch),
            (b"\n".as_slice(), ProcfsKind::SysfsRtcEpoch),
        ] {
            assert_eq!(
                sanitize_sysfs_rtc_attribute(malformed, kind, 1_767_225_600),
                malformed
            );
        }
    }

    #[test]
    fn uevent_seqnum_is_fixed_after_strict_validation() {
        assert_eq!(sanitize_uevent_seqnum(b"1282733\n"), b"0\n");
        assert_eq!(sanitize_uevent_seqnum(b"1282733"), b"1282733");
        assert_eq!(sanitize_uevent_seqnum(b"unknown\n"), b"unknown\n");
        assert_eq!(sanitize_uevent_seqnum(b"\n"), b"\n");
    }

    #[test]
    fn recognizes_only_btrfs_reservation_gauges() {
        const UUID: &str = "63152d54-3f28-408a-80a2-46e53b5c0bda";
        for class in ["data", "metadata", "system"] {
            let path = format!("/sys/fs/btrfs/{UUID}/allocation/{class}/bytes_may_use");
            assert_eq!(
                ProcfsFile::from_path(Path::new(&path)).unwrap().kind,
                ProcfsKind::BtrfsBytesMayUse
            );
        }

        for path in [
            "/sys/fs/btrfs/63152D54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_may_use",
            "/sys/fs/btrfs/not-a-uuid/allocation/data/bytes_may_use",
            "/sys/fs/btrfs/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/global/bytes_may_use",
            "/sys/fs/btrfs/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_used",
            "/tmp/63152d54-3f28-408a-80a2-46e53b5c0bda/allocation/data/bytes_may_use",
        ] {
            assert!(ProcfsFile::from_path(Path::new(path)).is_none());
        }
    }

    #[test]
    fn btrfs_reservation_gauge_is_fixed() {
        assert_eq!(sanitize_btrfs_bytes_may_use(b"58974208\n"), b"0\n");
        assert_eq!(sanitize_btrfs_bytes_may_use(b"58974208"), b"0");
        for malformed in [b"".as_slice(), b"-1\n", b"123 456\n", b"unknown\n"] {
            assert_eq!(sanitize_btrfs_bytes_may_use(malformed), malformed);
        }
    }

    #[test]
    fn numa_and_hwmon_values_are_synthetic() {
        assert_eq!(
            sanitize_node_numastat(b"numa_hit 123\nnuma_miss 7\n"),
            b"numa_hit 0\nnuma_miss 0\n"
        );
        assert_eq!(
            sanitize_node_meminfo(
                b"Node 0 MemTotal: 791462432 kB\nNode 0 MemFree: 24654068 kB\nNode 0 Active: 100 kB\nNode 0 HugePages_Total: 2\n"
            ),
            b"Node 0 MemTotal: 1048576 kB\nNode 0 MemFree: 1048576 kB\nNode 0 Active: 0 kB\nNode 0 HugePages_Total: 0\n"
        );
        assert_eq!(sanitize_numeric_scalar(b"193723000\n"), b"0\n");
        assert_eq!(sanitize_numeric_scalar(b"-12000"), b"0");
        assert_eq!(
            sanitize_numeric_scalar(b"not-a-number\n"),
            b"not-a-number\n"
        );
    }

    /// Another process's `stat` and `status`, where the kernel numbers
    /// processes otherwise than Detcore (DBT), show the guest's numbers for
    /// the process, its parent, group and session, and 0 for one outside the
    /// guest's numbering, as Linux shows a number from outside the reader's
    /// PID namespace (slice B3a-4 of
    /// https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn process_files_are_renumbered_to_the_guests_numbers() {
        let file = ProcfsFile::from_path(Path::new("/proc/3/stat")).unwrap();
        let stat = format!("4 (bash) S 1 4 4 0 -1 {}\n", vec!["0"; 44].join(" "));
        assert_eq!(file.kernel_numbers_held(stat.as_bytes()), [4, 1, 4, 4]);
        let numbers = BTreeMap::from([(4, 3), (1, 1)]);
        let renumbered = String::from_utf8(renumber_stat(stat.as_bytes(), &numbers)).unwrap();
        assert!(
            renumbered.starts_with("3 (bash) S 1 3 3 0 -1 "),
            "{renumbered}"
        );
        let outside = BTreeMap::from([(4, 3)]);
        let renumbered = String::from_utf8(renumber_stat(stat.as_bytes(), &outside)).unwrap();
        assert!(
            renumbered.starts_with("3 (bash) S 0 3 3 0 -1 "),
            "{renumbered}"
        );

        let file = ProcfsFile::from_path(Path::new("/proc/3/status")).unwrap();
        let status = "Name:\tbash\nTgid:\t4\nPid:\t4\nPPid:\t1\nUid:\t0\t0\t0\t0\nNSpid:\t4\n";
        assert_eq!(file.kernel_numbers_held(status.as_bytes()), [4, 4, 1, 4]);
        assert_eq!(
            String::from_utf8(renumber_status(status.as_bytes(), &numbers)).unwrap(),
            "Name:\tbash\nTgid:\t3\nPid:\t3\nPPid:\t1\nUid:\t0\t0\t0\t0\nNSpid:\t3\n"
        );
        // Not a process's file: nothing held.
        let file = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
        assert!(file.kernel_numbers_held(stat.as_bytes()).is_empty());
    }

    #[test]
    fn stat_normalizes_runtime_counters() {
        let input = b"3 (name with spaces) R 1 0 0 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        let output = String::from_utf8(sanitize_stat(input, Some((3, 1)))).unwrap();
        let comm_end = output.rfind(") ").unwrap();
        let fields = output[comm_end + 2..]
            .split_whitespace()
            .collect::<Vec<_>>();
        for field in [
            10, 11, 12, 13, 14, 15, 16, 17, 21, 22, 23, 24, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35,
            36, 37, 39, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
        ] {
            assert_eq!(fields[field - 3], "0", "field {field} was not normalized");
        }
        assert!(output.starts_with("3 (name with spaces) R 1 0 0 "));
    }

    /// A `stat` the kernel opened (after `chroot`, under record and replay,
    /// through `..` or a symbolic link) shows in field 22 the start Detcore
    /// records for the task its field 1 shows, as Detcore's own rendering
    /// does, never the host's; every other volatile field stays zeroed.
    #[test]
    fn a_kernel_opened_stat_shows_the_recorded_start() {
        let input = b"3 (name with spaces) R 1 0 0 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        let output =
            String::from_utf8(sanitize_stat_checked(input, Some((3, 1)), 12_345).unwrap()).unwrap();
        let fields = output[output.rfind(") ").unwrap() + 2..]
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(fields[22 - 3], "12345", "{output}");
        for field in [
            10, 11, 12, 13, 14, 15, 16, 17, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36,
            37, 39, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
        ] {
            assert_eq!(fields[field - 3], "0", "field {field} was not normalized");
        }
        // The task is the one the open bound, by Detcore's identity of it:
        // the opener's process for `/proc/self/stat` (field 1 3, its pid in
        // its own namespace; Detcore's 9), whoever reads first, the opener's
        // thread for a thread's own file (its namespace's tid 2, Detcore's
        // 17), and for another process's the kernel's number, the container
        // procfs's, where that is Detcore's numbering or renumbered where
        // the kernel numbers processes otherwise. Where Detcore cannot name
        // the task, `Err` says why, whatever the kernel numbering.
        let mut own = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
        assert!(own.needs_bound_opener_process());
        for numbering in [true, false] {
            assert!(
                matches!(own.kernel_stat_task(input, numbering), Some(Err(_))),
                "never bound"
            );
        }
        own.bind_opener_process(OpenerTask {
            process: DetTid::from_raw(9),
            thread: DetTid::from_raw(9),
            pid: 3,
            tid: 3,
            ppid: 1,
        });
        assert_eq!(own.kernel_stat_task(input, true), Some(Ok(9)));
        assert_eq!(own.kernel_stat_task(input, false), Some(Ok(9)));
        let mut thread = ProcfsFile::from_path(Path::new("/proc/thread-self/stat")).unwrap();
        assert!(!thread.needs_bound_opener_process());
        assert!(
            matches!(thread.kernel_stat_task(input, true), Some(Err(_))),
            "never bound"
        );
        thread.bind_thread_identity(1, 2, 0, DetTid::from_raw(17));
        assert_eq!(thread.kernel_stat_task(input, true), Some(Ok(17)));
        assert_eq!(thread.kernel_stat_task(input, false), Some(Ok(17)));
        let mut other = ProcfsFile::from_path(Path::new("/proc/3/stat")).unwrap();
        assert!(!other.needs_bound_opener_process());
        assert_eq!(other.kernel_stat_task(input, true), Some(Ok(3)));
        assert!(
            matches!(other.kernel_stat_task(input, false), Some(Err(_))),
            "a kernel number that is not Detcore's, untranslated, names no task"
        );
        other.set_guest_numbers(BTreeMap::from([(3, 5)]));
        assert_eq!(other.kernel_stat_task(input, false), Some(Ok(5)));
        other.set_guest_numbers(BTreeMap::new());
        assert_eq!(other.kernel_stat_task(input, false), Some(Ok(0)));
        assert_eq!(other.kernel_stat_task(b"3 (x) S 1\n", true), None);
        // Detcore's own rendering carries its task's facts; no other file
        // has a start.
        let rendered = bound_rendered_stat("/proc/self/stat");
        assert_eq!(rendered.kernel_stat_task(input, true), None);
        let uptime = ProcfsFile::from_path(Path::new("/proc/uptime")).unwrap();
        assert_eq!(uptime.kernel_stat_task(input, true), None);
    }

    /// A kernel-opened `stat` whose task Detcore cannot name is the
    /// sanitizer's named, counted refusal, by each spelling, never a start
    /// time made up for it: the snapshot holds no bytes and the read path
    /// refuses by the reason.
    #[test]
    fn a_kernel_opened_stat_whose_task_detcore_cannot_name_is_refused() {
        let input = b"3 (x) R 1 0 0 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        // A thread's own file shows the identity its open bound.
        let open = |path: &str| {
            let mut file = ProcfsFile::from_path(Path::new(path)).unwrap();
            if file.needs_bound_thread_identity() {
                file.bind_thread_identity(3, 3, 1, DetTid::from_raw(3));
            }
            file
        };
        for path in ["/proc/self/stat", "/proc/thread-self/stat", "/proc/3/stat"] {
            let mut file = open(path);
            let before = sanitize_refusal_count();
            file.initialize(
                input.to_vec(),
                ProcfsSnapshotContext {
                    virtual_pid: 3,
                    virtual_ppid: 1,
                    kernel_stat_start_ticks: Some(Err("its open bound no opener".to_string())),
                    ..ProcfsSnapshotContext::default()
                },
            );
            assert!(
                sanitize_refusal_count() > before,
                "{path}: refusal must be counted"
            );
            let reason = file.sanitize_refusal().map(str::to_string);
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("procfs sanitize refused stat")
                        && reason.contains("start time (field 22)")
                        && reason.contains("its open bound no opener")),
                "{path}: {reason:?}"
            );
            assert!(file.needs_snapshot(), "{path}: no snapshot is held");
            // The same file with its start named shows it.
            let mut named = open(path);
            named.initialize(
                input.to_vec(),
                ProcfsSnapshotContext {
                    virtual_pid: 3,
                    virtual_ppid: 1,
                    kernel_stat_start_ticks: Some(Ok(12_345)),
                    ..ProcfsSnapshotContext::default()
                },
            );
            assert_eq!(named.sanitize_refusal(), None, "{path}");
            let output = String::from_utf8(named.take(usize::MAX).unwrap()).unwrap();
            let fields = output[output.rfind(") ").unwrap() + 2..]
                .split_whitespace()
                .collect::<Vec<_>>();
            assert_eq!(fields[22 - 3], "12345", "{path}: {output}");
        }
        // A thread's own `stat` whose open bound no thread identity is the
        // same counted, named refusal, not a panic, even with its start named.
        let mut unbound = ProcfsFile::from_path(Path::new("/proc/thread-self/stat")).unwrap();
        let before = sanitize_refusal_count();
        unbound.initialize(
            input.to_vec(),
            ProcfsSnapshotContext {
                virtual_pid: 3,
                virtual_ppid: 1,
                kernel_stat_start_ticks: Some(Ok(12_345)),
                ..ProcfsSnapshotContext::default()
            },
        );
        assert!(sanitize_refusal_count() > before, "refusal must be counted");
        let reason = unbound.sanitize_refusal().map(str::to_string);
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason.contains("procfs sanitize refused stat")
                    && reason.contains("its open bound no thread identity")),
            "{reason:?}"
        );
        assert!(unbound.needs_snapshot(), "no snapshot is held");
    }

    /// A `/proc/self` or `/proc/thread-self` spelling is governed by its last
    /// selector the rest does not climb out of, at a depth below that task's
    /// directory; a lookup relative to such a directory is its opener's task
    /// while it stays within the directory, and is resolved again by whoever
    /// looks it up once its `..` climbs out.
    #[test]
    fn a_selector_directory_names_its_openers_task_below_it() {
        let at = |path: &str| SelectorTask::governing(Path::new(path));
        assert_eq!(at("/proc/self"), Some((false, 0)));
        assert_eq!(at("/proc/self/"), Some((false, 0)));
        assert_eq!(at("/proc/self/task"), Some((false, 1)));
        assert_eq!(at("/proc/self/task/.."), Some((false, 0)));
        assert_eq!(at("/proc/thread-self"), Some((true, 0)));
        assert_eq!(at("/proc/self/../thread-self"), Some((true, 0)));
        for none in [
            "/proc/self/..",
            "/proc",
            "/proc/9",
            "/proc/9/task/17",
            "/proc/9/self",
            "/sys/self",
            "proc/self",
        ] {
            assert_eq!(at(none), None, "{none}");
        }
        let opener = OpenerTask {
            process: DetTid::from_raw(9),
            thread: DetTid::from_raw(17),
            pid: 1,
            tid: 2,
            ppid: 0,
        };
        let task = |thread_self, depth| SelectorTask {
            opener,
            thread_self,
            depth,
        };
        let own = task(false, 0);
        assert_eq!(own.below(Path::new("stat")), Some(task(false, 1)));
        assert_eq!(own.below(Path::new("./stat")), Some(task(false, 1)));
        assert_eq!(own.below(Path::new("task/../stat")), Some(task(false, 1)));
        assert_eq!(own.below(Path::new("../self/stat")), None);
        assert_eq!(own.below(Path::new("/proc/self/stat")), None);
        let tasks = task(false, 1);
        assert_eq!(tasks.below(Path::new("../stat")), Some(task(false, 1)));
        assert_eq!(tasks.below(Path::new("../../self/stat")), None);
        let thread_self = task(true, 0);
        assert_eq!(thread_self.below(Path::new("stat")), Some(task(true, 1)));
    }

    /// A task's own file opened by `/proc/self` or `/proc/thread-self` binds
    /// the task the selector named only if the descriptor the kernel returned
    /// names that file of that task by its link, which the kernel numbers by
    /// Detcore's numbering (`Detcore::handle_openat`, the check before the
    /// bindings). A spelling read before another thread moved the lookup's
    /// directory descriptor can name a file the kernel never opened: an
    /// ordinary file called `stat`, or another task's `stat`, has another
    /// link, and is then classified by that link alone. The task is
    /// compared by Detcore's identity (9, thread 17), never by the injected
    /// numbers the record holds for rendering (1 and 2 here, as in a nested
    /// PID namespace), which can name another task of the container: a link
    /// naming `/proc/1/stat`, the container's init, confirms nothing.
    #[test]
    fn a_selector_bound_file_needs_its_descriptors_link_to_name_the_selectors_task() {
        let opener = OpenerTask {
            process: DetTid::from_raw(9),
            thread: DetTid::from_raw(17),
            pid: 1,
            tid: 2,
            ppid: 0,
        };
        let file = |spelling: &str| ProcfsFile::from_path(Path::new(spelling)).unwrap();
        let confirms = |file: &ProcfsFile, link: &str| {
            file.selector_link_confirms(Some(Path::new(link)), opener)
        };
        for spelling in [
            "/proc/self/stat",
            "/proc/thread-self/stat",
            "/proc/thread-self/status",
            "/proc/self/timerslack_ns",
        ] {
            assert!(file(spelling).binds_selector_task(), "{spelling}");
            assert!(
                !file(spelling).selector_link_confirms(None, opener),
                "no link confirms {spelling}"
            );
        }
        let stat = file("/proc/self/stat");
        assert!(confirms(&stat, "/proc/9/stat"));
        for other in [
            // Another task's `stat`, and the container's init by the
            // opener's injected pid.
            "/proc/10/stat",
            "/proc/1/stat",
            // An ordinary file called `stat`, below a directory moved over
            // the descriptor.
            "/tmp/ordinary/stat",
            // The task's thread's file, another file, and a selector, which
            // no kernel link spells.
            "/proc/9/task/9/stat",
            "/proc/9/status",
            "/proc/self/stat",
        ] {
            assert!(!confirms(&stat, other), "/proc/self/stat by {other}");
        }
        let thread_stat = file("/proc/thread-self/stat");
        assert!(confirms(&thread_stat, "/proc/9/task/17/stat"));
        for other in [
            "/proc/9/stat",
            "/proc/9/task/18/stat",
            "/proc/10/task/17/stat",
            "/proc/1/task/2/stat",
            "/proc/9/task/17/status",
            "/proc/thread-self/stat",
        ] {
            assert!(
                !confirms(&thread_stat, other),
                "/proc/thread-self/stat by {other}"
            );
        }
        let thread_status = file("/proc/thread-self/status");
        assert!(confirms(&thread_status, "/proc/9/task/17/status"));
        assert!(!confirms(&thread_status, "/proc/9/task/17/stat"));
        assert!(!confirms(&thread_status, "/proc/9/status"));
        let timer_slack = file("/proc/self/timerslack_ns");
        assert!(confirms(&timer_slack, "/proc/9/timerslack_ns"));
        assert!(!confirms(&timer_slack, "/proc/10/timerslack_ns"));
        assert!(!confirms(&timer_slack, "/proc/1/timerslack_ns"));
        // A file that binds no selector's task is never checked, and
        // confirms nothing.
        let numbered = file("/proc/9/stat");
        assert!(!numbered.binds_selector_task());
        assert!(!confirms(&numbered, "/proc/9/stat"));
    }

    /// A process's own `stat` the kernel opened shows, in field 1, the pid
    /// of the process its open bound, as numbered at that open, and in field
    /// 4 that process's parent as it is at this read, not the parent at the
    /// open (its parent may have exited and left it to another): read by the
    /// bound process itself, its own parent at the snapshot; read by another
    /// process, the parent the caller found for the bound process. Never the
    /// reader's own identity, which only a file bound to nothing shows. A
    /// thread's own `stat` shows its tid as bound and its process's parent
    /// now, alike.
    #[test]
    fn a_kernel_opened_self_stat_shows_its_openers_pid_and_current_parent() {
        let input = b"3 (x) R 1 0 0 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        // The snapshot's own identity: pid 3 whose parent, now, is 7.
        let reader = ProcfsSnapshotContext {
            virtual_pid: 3,
            virtual_ppid: 7,
            kernel_stat_start_ticks: Some(Ok(12_025)),
            ..ProcfsSnapshotContext::default()
        };
        let fields = |file: &mut ProcfsFile| {
            let line = String::from_utf8(file.take(usize::MAX).unwrap()).unwrap();
            let pid = line.split_whitespace().next().unwrap().to_owned();
            let rest = line[line.rfind(") ").unwrap() + 2..]
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (pid, rest[4 - 3].clone(), rest[22 - 3].clone())
        };
        let triple = |pid: &str, ppid: &str| (pid.to_owned(), ppid.to_owned(), "12025".to_owned());
        // Opened as pid 1 whose parent, then, was 0.
        let bound = || {
            let mut file = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
            file.bind_opener_process(OpenerTask {
                process: DetTid::from_raw(5),
                thread: DetTid::from_raw(5),
                pid: 1,
                tid: 1,
                ppid: 0,
            });
            file
        };
        // Read by the bound process itself: its parent now, never the one
        // at the open.
        let mut by_itself = bound();
        by_itself.initialize(input.to_vec(), reader.clone());
        assert_eq!(by_itself.sanitize_refusal(), None);
        assert_eq!(fields(&mut by_itself), triple("1", "7"));
        // Read by another process: the bound process's parent now, as the
        // caller found it, never the reader's.
        let mut by_another = bound();
        by_another.initialize(
            input.to_vec(),
            ProcfsSnapshotContext {
                kernel_stat_parent: Some(Ok(6)),
                ..reader.clone()
            },
        );
        assert_eq!(by_another.sanitize_refusal(), None);
        assert_eq!(fields(&mut by_another), triple("1", "6"));
        // A parent the caller cannot number is the named refusal.
        let before = sanitize_refusal_count();
        let mut unnamed = bound();
        unnamed.initialize(
            input.to_vec(),
            ProcfsSnapshotContext {
                kernel_stat_parent: Some(Err("its pids were not recorded".to_string())),
                ..reader.clone()
            },
        );
        assert!(sanitize_refusal_count() > before, "refusal must be counted");
        let reason = unnamed.sanitize_refusal().map(str::to_string);
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason.contains("parent (field 4)")
                    && reason.contains("its pids were not recorded")),
            "{reason:?}"
        );
        assert!(unnamed.needs_snapshot(), "no snapshot is held");
        let mut unbound = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
        unbound.initialize(input.to_vec(), reader.clone());
        assert_eq!(fields(&mut unbound), triple("3", "7"));
        // A thread's own `stat` likewise: its tid as bound at the open (2),
        // and its process's parent now, never the parent its open bound (0).
        let thread = || {
            let mut file = ProcfsFile::from_path(Path::new("/proc/thread-self/stat")).unwrap();
            file.bind_thread_identity(1, 2, 0, DetTid::from_raw(17));
            file
        };
        let mut by_its_process = thread();
        by_its_process.initialize(input.to_vec(), reader.clone());
        assert_eq!(fields(&mut by_its_process), triple("2", "7"));
        let mut thread_by_another = thread();
        thread_by_another.initialize(
            input.to_vec(),
            ProcfsSnapshotContext {
                kernel_stat_parent: Some(Ok(6)),
                ..reader.clone()
            },
        );
        assert_eq!(fields(&mut thread_by_another), triple("2", "6"));
        let mut thread_unnamed = thread();
        thread_unnamed.initialize(
            input.to_vec(),
            ProcfsSnapshotContext {
                kernel_stat_parent: Some(Err("its pids were not recorded".to_string())),
                ..reader
            },
        );
        assert!(
            thread_unnamed
                .sanitize_refusal()
                .is_some_and(|reason| reason.contains("parent (field 4)")),
            "{:?}",
            thread_unnamed.sanitize_refusal()
        );
    }

    /// Which task's current parent a kernel-opened `/proc/self/stat` or
    /// `/proc/thread-self/stat` shows (the process, or the thread, its open
    /// bound), and the kernel's number for it in the line (field 4), only
    /// where the kernel's numbers are Detcore's; nothing for an unbound or
    /// rendered file, another kind, or a line the grammar cannot parse.
    #[test]
    fn a_kernel_opened_own_stat_names_its_tasks_parent() {
        let input = b"3 (x) R 6 0 0 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        let opener = OpenerTask {
            process: DetTid::from_raw(5),
            thread: DetTid::from_raw(5),
            pid: 1,
            tid: 1,
            ppid: 0,
        };
        let process = DetTid::from_raw(5);
        let mut own = ProcfsFile::from_path(Path::new("/proc/self/stat")).unwrap();
        assert_eq!(own.kernel_stat_parent(input, true), None, "unbound");
        own.bind_opener_process(opener);
        assert_eq!(own.kernel_stat_parent(input, true), Some((process, Ok(6))));
        assert!(matches!(
            own.kernel_stat_parent(input, false),
            Some((task, Err(_))) if task == process
        ));
        assert_eq!(own.kernel_stat_parent(b"3 (x) S\n", true), None);
        let rendered = bound_rendered_stat("/proc/self/stat");
        assert_eq!(rendered.kernel_stat_parent(input, true), None);
        let mut thread = ProcfsFile::from_path(Path::new("/proc/thread-self/stat")).unwrap();
        assert_eq!(thread.kernel_stat_parent(input, true), None, "unbound");
        thread.bind_thread_identity(1, 2, 0, DetTid::from_raw(17));
        assert_eq!(
            thread.kernel_stat_parent(input, true),
            Some((DetTid::from_raw(17), Ok(6)))
        );
        let other = ProcfsFile::from_path(Path::new("/proc/3/stat")).unwrap();
        assert_eq!(other.kernel_stat_parent(input, true), None);
        let status = ProcfsFile::from_path(Path::new("/proc/self/status")).unwrap();
        assert_eq!(status.kernel_stat_parent(input, true), None);
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#553)
    #[test]
    fn status_normalizes_affinity_and_context_switches() {
        let input = b"Name:\tcat\nTgid:\t1234\nPid:\t1234\nPPid:\t1200\nTracerPid:\t0\nNStgid:\t1234\nNSpid:\t1234\nNSpgid:\t1200\nNSsid:\t1190\nVmHWM:\t    1572 kB\nVmRSS:\t    1568 kB\nRssFile:\t    1452 kB\nSigQ:\t426/2042342\nCpus_allowed:\tffffffff,ffffffff\nCpus_allowed_list:\t0-63\nMems_allowed:\t00000000,00000003\nMems_allowed_list:\t0-1\nvoluntary_ctxt_switches:\t120\nnonvoluntary_ctxt_switches:\t3\n";
        assert_eq!(
            sanitize_status(input, Some((3, 3, 1)), None, false),
            b"Name:\tcat\nTgid:\t3\nPid:\t3\nPPid:\t1\nTracerPid:\t0\nNStgid:\t3\nNSpid:\t3\nNSpgid:\t0\nNSsid:\t0\nVmHWM:\t       0 kB\nVmRSS:\t       0 kB\nRssFile:\t       0 kB\nSigQ:\t0/0\nCpus_allowed:\t00000000,00000000,00000000,00000001\nCpus_allowed_list:\t0\nMems_allowed:\t1\nMems_allowed_list:\t0\nvoluntary_ctxt_switches:\t0\nnonvoluntary_ctxt_switches:\t0\n"
        );
    }

    /// A status shows no tracer, as Linux does for a task nobody traces,
    /// whatever the kernel reports for the backend's own tracer and whether
    /// the status is the reader's own (a virtual identity) or another task's.
    #[test]
    fn status_shows_no_tracer() {
        for kernel_tracer in ["0", "1", "4242"] {
            let input = format!("Name:\tcat\nPid:\t1234\nTracerPid:\t{kernel_tracer}\n");
            for identity in [Some((3, 3, 1)), None] {
                let output =
                    String::from_utf8(sanitize_status(input.as_bytes(), identity, None, false))
                        .unwrap();
                assert!(
                    output.contains("\nTracerPid:\t0\n"),
                    "kernel TracerPid {kernel_tracer}, identity {identity:?}: {output:?}"
                );
            }
        }
    }

    #[test]
    fn thread_status_uses_the_identity_bound_when_opened() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/thread-self/status")).unwrap();
        assert!(file.needs_bound_thread_identity());
        file.bind_thread_identity(3, 4, 1, DetTid::from_raw(4));
        file.initialize(
            b"Tgid:\t1234\nPid:\t1235\nPPid:\t1200\nNStgid:\t1234\nNSpid:\t1235\n".to_vec(),
            ProcfsSnapshotContext {
                virtual_pid: 99,
                virtual_ppid: 98,
                ..ProcfsSnapshotContext::default()
            },
        );
        assert_eq!(
            file.take(usize::MAX).unwrap(),
            b"Tgid:\t3\nPid:\t4\nPPid:\t1\nNStgid:\t3\nNSpid:\t4\n"
        );
    }

    #[test]
    fn process_accounting_preserves_identity_and_hides_live_state() {
        let stat = b"42 (worker) R 1 7 8 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        let output = String::from_utf8(sanitize_stat(stat, None)).unwrap();
        assert!(output.starts_with("42 (worker) S 1 7 8 "));
        let comm_end = output.rfind(") ").unwrap();
        let fields = output[comm_end + 2..]
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(fields[23 - 3], "0");
        assert_eq!(fields[24 - 3], "0");

        assert_eq!(
            sanitize_statm(b"62203 7952 5707 4033 0 3255 0\n"),
            b"0 0 0 0 0 0 0\n"
        );
        let status = b"Name:\thermit\nState:\tR (running)\nPid:\t1\nPPid:\t0\nVmSize:\t  249000 kB\nVmRSS:\t   30000 kB\n";
        assert_eq!(
            sanitize_status(status, None, None, false),
            b"Name:\thermit\nState:\tS (sleeping)\nPid:\t1\nPPid:\t0\nVmSize:\t       0 kB\nVmRSS:\t       0 kB\n"
        );
    }

    /// A5 step 3c.1d, design D37's visibility rule: under the in-guest
    /// delivery gate a status leaves out of `SigPnd` and `ShdPnd` the pending
    /// ignored signals the thread's published guest mask lets in (Linux
    /// discarded them at send), and keeps a blocked one, a caught one and
    /// every one that is not ignored; with nothing published the snapshot's
    /// own `SigBlk` is the mask. With the gate off both fields are the
    /// kernel's, byte for byte. Mutations: "the subtraction ignores the
    /// mask" (the blocked SIGURG row loses it), "the subtraction keyed on
    /// the gate being off" (the gate-off row changes).
    #[test]
    fn under_the_gate_a_status_hides_ignored_signals_the_guest_mask_lets_in() {
        let urg = 1_u64 << (libc::SIGURG - 1);
        let term = 1_u64 << (libc::SIGTERM - 1);
        let winch = 1_u64 << (libc::SIGWINCH - 1);
        let status = |pending: u64, shared: u64, blocked: u64, caught: u64| {
            format!(
                "Name:\tworker\nSigQ:\t0/0\nSigPnd:\t{pending:016x}\nShdPnd:\t{shared:016x}\n\
                 SigBlk:\t{blocked:016x}\nSigIgn:\t0000000000000000\nSigCgt:\t{caught:016x}\n"
            )
            .into_bytes()
        };
        let pending_fields = |output: &[u8]| {
            let text = String::from_utf8(output.to_vec()).unwrap();
            let field = |label: &str| {
                let line = text.lines().find(|line| line.starts_with(label)).unwrap();
                u64::from_str_radix(line[label.len()..].trim(), 16).unwrap()
            };
            (field("SigPnd:"), field("ShdPnd:"))
        };
        let input = status(urg | term, winch, !0, 0);
        assert_eq!(
            pending_fields(&sanitize_status(&input, None, Some(0), true)),
            (term, 0),
            "the guest mask blocks nothing: both ignored signals are hidden"
        );
        assert_eq!(
            pending_fields(&sanitize_status(&input, None, Some(urg), true)),
            (urg | term, 0),
            "a blocked ignored signal stays"
        );
        assert_eq!(
            pending_fields(&sanitize_status(
                &status(urg, winch, urg, 0),
                None,
                None,
                true
            )),
            (urg, 0),
            "with nothing published, the snapshot's SigBlk is the mask"
        );
        assert_eq!(
            pending_fields(&sanitize_status(
                &status(urg, 0, 0, urg),
                None,
                Some(0),
                true
            )),
            (urg, 0),
            "a caught SIGURG is not ignored"
        );
        assert_eq!(
            sanitize_status(&input, None, None, false),
            input,
            "with the gate off both fields are the kernel's"
        );
        assert_eq!(
            pending_fields(&sanitize_status(&input, None, Some(0), false)),
            (urg | term, winch),
            "with the gate off nothing is hidden, whatever the published mask"
        );
    }

    /// Under `--virtual-cpus` a status reports the affinity of the thread it
    /// describes, with `nr_cpu_ids` bits as `task_cpus_allowed` prints it;
    /// without it, Hermit's historical single CPU in 128 bits.
    #[test]
    fn a_status_reports_the_described_threads_affinity() {
        let status = b"Pid:\t5\nCpus_allowed:\tffffffff,ffffffff\nCpus_allowed_list:\t0-63\n";
        assert_eq!(
            String::from_utf8(sanitize_status(status, None, None, false)).unwrap(),
            "Pid:\t5\nCpus_allowed:\t00000000,00000000,00000000,00000001\nCpus_allowed_list:\t0\n"
        );
        assert_eq!(
            String::from_utf8(sanitize_status_held(
                status,
                None,
                None,
                false,
                (0, 0),
                Some((CpuSet::first(4), 4))
            ))
            .unwrap(),
            "Pid:\t5\nCpus_allowed:\tf\nCpus_allowed_list:\t0-3\n"
        );
        let pinned = CpuSet::from_mask_bytes(&[0b1010_0000]);
        assert_eq!(
            String::from_utf8(sanitize_status_held(
                status,
                None,
                None,
                false,
                (0, 0),
                Some((pinned, 8))
            ))
            .unwrap(),
            "Pid:\t5\nCpus_allowed:\ta0\nCpus_allowed_list:\t5,7\n"
        );
    }

    /// A status reports the guest's own mask, which the thread published
    /// while Detcore holds it under a private blocking mask, in place of the
    /// kernel's `SigBlk`, and leaves every other line as before; with nothing
    /// published the kernel's value stands (Codex review of R2b-2 stage 2,
    /// P2; https://github.com/rrnewton/hermit/issues/4273).
    #[test]
    fn a_status_reports_the_published_guest_mask_as_sigblk() {
        let status = b"Name:\tworker\nPid:\t5\nSigPnd:\t0000000000000000\nSigBlk:\tfffffffe7ffb7eef\nSigIgn:\t0000000000000000\n";
        assert_eq!(
            sanitize_status(status, None, Some(0x800), false),
            b"Name:\tworker\nPid:\t5\nSigPnd:\t0000000000000000\nSigBlk:\t0000000000000800\nSigIgn:\t0000000000000000\n"
        );
        assert_eq!(
            sanitize_status(status, None, None, false),
            status.to_vec(),
            "with nothing published, the kernel's mask stands"
        );

        // Which thread's published mask a status reports: the one its own
        // `Pid:` line names, whoever reads it.
        let process = ProcfsFile::from_path(Path::new("/proc/3/task/5/status")).unwrap();
        assert_eq!(process.status_mask_thread(status), Some(5));
        let own = ProcfsFile::from_path(Path::new("/proc/self/status")).unwrap();
        assert_eq!(own.status_mask_thread(status), Some(5));
        let mut thread_self = ProcfsFile::from_path(Path::new("/proc/thread-self/status")).unwrap();
        thread_self.bind_thread_identity(3, 7, 1, DetTid::from_raw(7));
        assert_eq!(thread_self.status_mask_thread(status), Some(5));
        let stat = ProcfsFile::from_path(Path::new("/proc/3/task/5/stat")).unwrap();
        assert_eq!(stat.status_mask_thread(status), None);
    }

    #[test]
    fn system_stat_uses_virtual_uptime_and_boot_time() {
        // Linux's layout (`show_stat`): `cpu` and two spaces, ten columns, a
        // count per interrupt number below NR_IRQS, and the ten softirqs.
        let expected: &[u8] = b"cpu  12000 0 0 0 0 0 0 0 0 0\n\
cpu0 12000 0 0 0 0 0 0 0 0 0\n\
intr 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
ctxt 0\n\
btime 1767225480\n\
processes 0\n\
procs_running 0\n\
procs_blocked 0\n\
softirq 0 0 0 0 0 0 0 0 0 0 0\n";
        assert_eq!(render_system_stat(120, 1_767_225_480, 1), expected);
        // A captured kernel file gives the same bytes, whatever the host's
        // lines were: none of them is kept.
        for host in [
            &b"cpu  1 2 3 4 5 6 7 8 9 10\ncpu0 1 2 3 4 5 6 7 8 9 10\nintr 9 8 7\nbtime 1234\nprocesses 55\n"[..],
            b"cpu  1 2 3\ncpu0 1 2 3\ncpu1 4 5 6\nintr 400 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20\nctxt 99\nbtime 7\nsoftirq 5 1 1 1 1 1\n",
            b"x",
        ] {
            assert_eq!(
                sanitize_system_stat(host, 120, 1_767_225_480, 1),
                expected,
                "{}",
                String::from_utf8_lossy(host)
            );
        }
        assert_eq!(sanitize_system_stat(b"", 120, 1_767_225_480, 1), b"");
        // Every column is a count of USER_HZ ticks; the aggregate is the sum
        // of the CPUs', and saturates.
        let two = String::from_utf8(render_system_stat(120, -5, 2)).unwrap();
        assert!(
            two.starts_with(
                "cpu  24000 0 0 0 0 0 0 0 0 0\ncpu0 12000 0 0 0 0 0 0 0 0 0\n\
                 cpu1 12000 0 0 0 0 0 0 0 0 0\nintr 0"
            ),
            "{two}"
        );
        assert!(two.contains("\nbtime -5\n"), "{two}");
        let huge = String::from_utf8(render_system_stat(u64::MAX / 10, 0, 1)).unwrap();
        assert!(huge.starts_with(&format!("cpu  {} 0", u64::MAX)), "{huge}");
    }

    #[test]
    fn only_system_stat_needs_the_boot_time() {
        // A boot instant before i64::MIN seconds refuses `/proc/stat` alone,
        // so every other snapshot is built without asking for it.
        for (path, needs) in [
            ("/proc/stat", true),
            ("/proc/uptime", false),
            ("/proc/meminfo", false),
            ("/proc/self/stat", false),
            ("/proc/loadavg", false),
        ] {
            let file = ProcfsFile::from_path(Path::new(path)).unwrap();
            assert_eq!(file.needs_boot_time(), needs, "{path}");
        }

        let mut uptime = ProcfsFile::from_path(Path::new("/proc/uptime")).unwrap();
        uptime.initialize(
            b"1.00 2.00\n".to_vec(),
            ProcfsSnapshotContext {
                virtual_uptime: crate::syscalls::sysinfo::VirtualUptime {
                    offset_seconds: 1 << 63,
                    elapsed_ticks: 0,
                },
                virtual_boot_time_seconds: None,
                ..ProcfsSnapshotContext::default()
            },
        );
        assert_eq!(
            uptime.take(usize::MAX).unwrap(),
            b"9223372036854775808.00 0.00\n"
        );
    }

    #[test]
    fn cpuinfo_normalizes_frequency() {
        let input = b"processor\t: 0\ncpu MHz\t\t: 2994.183\ncache size\t: 1024 KB\n";
        assert_eq!(
            sanitize_cpuinfo(input, 1),
            b"processor\t: 0\ncpu MHz\t\t: 1000.000\ncache size\t: 1024 KB\n"
        );
    }

    #[test]
    fn cpuinfo_describes_the_virtual_cpu_when_cpuid_is_virtualized() {
        let host = b"processor\t: 0\nmodel name\t: Example CPU\nflags\t\t: fpu avx512f\n\n";
        let read = |virtual_cpuinfo: Option<Vec<u8>>| {
            let mut file = ProcfsFile::from_path(Path::new("/proc/cpuinfo")).unwrap();
            file.initialize(
                host.to_vec(),
                ProcfsSnapshotContext {
                    virtual_cpuinfo,
                    ..ProcfsSnapshotContext::default()
                },
            );
            file.take(usize::MAX).unwrap()
        };
        let virtual_cpuinfo = crate::cpuid::InterceptedCpuid::new().cpuinfo(1);
        // The host's file does not show through, whatever it says.
        assert_eq!(read(Some(virtual_cpuinfo.clone())), virtual_cpuinfo);
        // When the guest's CPUID is the host's, so is the file, normalized.
        assert_eq!(read(None), sanitize_cpuinfo(host, 1));
    }

    /// Detcore renders `/proc/cpuinfo` only where it answers the guest's CPUID
    /// instruction from its own table; rendered, every byte is that table's,
    /// from no kernel file, and its placeholder carries none of it across
    /// `exec`, where the new image renders the same bytes again
    /// (<https://github.com/rrnewton/hermit/issues/4213>).
    #[test]
    fn rendered_cpuinfo_is_the_virtual_cpu_table_alone() {
        let file = ProcfsFile::from_path(Path::new("/proc/cpuinfo")).unwrap();
        // Where the guest sees the host's CPU, the kernel opens the file
        // (https://github.com/rrnewton/hermit/issues/4161).
        assert_eq!(file.rendered_path(RenderedFiles::WITHOUT_CPUINFO), None);
        assert_eq!(
            file.rendered_path(RenderedFiles::ALL),
            Some(Path::new("/proc/cpuinfo"))
        );
        assert_eq!(
            RenderedFiles::of(true, true, true, true),
            RenderedFiles::ALL
        );
        for (virtualize, intercepted) in [(true, false), (false, true), (false, false)] {
            assert_eq!(
                RenderedFiles::of(virtualize, intercepted, false, false),
                RenderedFiles::WITHOUT_CPUINFO
            );
        }
        assert_eq!(file.opened_path(), None);
        // Not a fixed file, which a kernel-opened alias would read as one.
        assert!(!file.snapshot_is_fixed());
        assert!(file.snapshot_is_rerendered());

        let mut file = file.into_rendered();
        // Opened so, it stays rendered whatever the session renders.
        assert_eq!(
            file.rendered_path(RenderedFiles::WITHOUT_CPUINFO),
            Some(Path::new("/proc/cpuinfo"))
        );
        assert_eq!(file.opened_path(), Some(Path::new("/proc/cpuinfo")));
        assert!(rendered_path_is_seq_file(file.opened_path().unwrap()));
        assert!(file.has_read_iter());
        assert!(!file.faults_on_a_short_copy());
        let template = file.rendering_template().to_vec();
        assert!(template.is_empty());
        let virtual_cpuinfo = crate::cpuid::InterceptedCpuid::new().cpuinfo(1);
        file.initialize(
            template,
            ProcfsSnapshotContext {
                virtual_cpuinfo: Some(virtual_cpuinfo.clone()),
                ..ProcfsSnapshotContext::default()
            },
        );
        assert_eq!(file.rendered_snapshot(), Some(virtual_cpuinfo.as_slice()));
        assert_eq!(file.take(usize::MAX), Some(virtual_cpuinfo));
    }

    /// A memfd named as a /proc/cpuinfo placeholder is one only in a session
    /// that renders the file: elsewhere Detcore made none, so a guest's memfd
    /// of that name (https://github.com/rrnewton/hermit/issues/4213, Codex
    /// review) stays the ordinary memfd it is. The other rendered files are
    /// placeholders in every session.
    #[test]
    fn a_cpuinfo_placeholder_name_counts_only_where_the_session_renders_it() {
        let cpuinfo = b"/memfd:hermit-procfs:/proc/cpuinfo@ (deleted)";
        assert_eq!(
            placeholder_link(cpuinfo, RenderedFiles::ALL),
            Some((Path::new("/proc/cpuinfo"), Vec::new()))
        );
        assert_eq!(
            placeholder_link(cpuinfo, RenderedFiles::WITHOUT_CPUINFO),
            None
        );
        let stat = b"/memfd:hermit-procfs:/proc/stat@ (deleted)";
        for files in [RenderedFiles::ALL, RenderedFiles::WITHOUT_CPUINFO] {
            assert_eq!(
                placeholder_link_path(stat, files),
                Some(Path::new("/proc/stat"))
            );
        }
    }

    /// A rendered `/proc/cpuinfo` has no kernel file to fall back to: a
    /// snapshot without the virtual CPU's table is a broken invariant, not
    /// the host's file normalized from an empty template.
    #[test]
    #[should_panic(expected = "only from the virtual CPUID table")]
    fn rendered_cpuinfo_refuses_a_snapshot_without_the_table() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/cpuinfo"))
            .unwrap()
            .into_rendered();
        let template = file.rendering_template().to_vec();
        file.initialize(template, ProcfsSnapshotContext::default());
    }

    #[test]
    fn cpuinfo_reports_one_virtual_cpu() {
        let block = |n: u32| {
            format!(
                "processor\t: {n}\nmodel name\t: Example CPU\ncpu MHz\t\t: 2994.183\n\
                 physical id\t: 1\nsiblings\t: 8\ncore id\t\t: {n}\ncpu cores\t: 4\n\
                 apicid\t\t: {n}\ninitial apicid\t: {n}\nflags\t\t: fpu sse2\n\n"
            )
        };
        let host = format!("{}{}{}", block(0), block(1), block(2));
        let virtual_block = |n: u32| {
            format!(
                "processor\t: {n}\nmodel name\t: Example CPU\ncpu MHz\t\t: 1000.000\n\
                 physical id\t: {n}\nsiblings\t: 1\ncore id\t\t: 0\ncpu cores\t: 1\n\
                 apicid\t\t: {n}\ninitial apicid\t: {n}\nflags\t\t: fpu sse2\n\n"
            )
        };
        assert_eq!(
            String::from_utf8(sanitize_cpuinfo(host.as_bytes(), 1)).unwrap(),
            virtual_block(0)
        );
        // A single-CPU host's file is already the virtual shape.
        assert_eq!(
            sanitize_cpuinfo(b"processor\t: 0\ncpu cores\t: 1\n\n", 1),
            b"processor\t: 0\ncpu cores\t: 1\n\n"
        );
        // Under --virtual-cpus, the first block once per virtual CPU, each a
        // single-core socket of its own: more CPUs than the host shows too.
        assert_eq!(
            String::from_utf8(sanitize_cpuinfo(host.as_bytes(), 4)).unwrap(),
            (0..4).map(virtual_block).collect::<String>()
        );
    }

    #[test]
    fn cpu_list_reports_the_virtual_cpus() {
        let one = CpuSet::first(1);
        assert_eq!(sanitize_cpu_list(b"0-315\n", one), b"0\n");
        assert_eq!(sanitize_cpu_list(b"0-3,8,10-11\n", one), b"0\n");
        assert_eq!(sanitize_cpu_list(b"0\n", one), b"0\n");
        assert_eq!(sanitize_cpu_list(b"0-1\n", CpuSet::first(8)), b"0-7\n");
        // Not the kernel's cpulist format: left alone.
        assert_eq!(sanitize_cpu_list(b"0-3", one), b"0-3");
        assert_eq!(sanitize_cpu_list(b"\n", one), b"\n");
        assert_eq!(sanitize_cpu_list(b"all\n", one), b"all\n");
        for path in ["online", "possible", "present", "enabled"] {
            assert_eq!(
                ProcfsFile::from_path(Path::new(&format!("/sys/devices/system/cpu/{path}")))
                    .unwrap()
                    .kind,
                ProcfsKind::CpuList(CpuFileSet::Every),
                "{path}"
            );
        }
        assert!(ProcfsFile::from_path(Path::new("/sys/devices/system/cpu/offline")).is_none());
    }

    #[test]
    fn cpu_topology_and_node0_report_single_core_sockets() {
        let kind = |path: &str| ProcfsFile::from_path(Path::new(path)).map(|file| file.kind);
        for (path, set) in [
            (
                "/sys/devices/system/cpu/cpu0/topology/thread_siblings_list",
                CpuFileSet::Cpu(0),
            ),
            (
                "/sys/devices/system/cpu/cpu0/topology/core_cpus_list",
                CpuFileSet::Cpu(0),
            ),
            (
                "/sys/devices/system/cpu/cpu3/topology/package_cpus_list",
                CpuFileSet::Cpu(3),
            ),
            (
                "/sys/devices/system/cpu/cpu5/cache/index3/shared_cpu_list",
                CpuFileSet::Cpu(5),
            ),
            ("/sys/devices/system/node/node0/cpulist", CpuFileSet::Every),
        ] {
            assert_eq!(kind(path), Some(ProcfsKind::CpuList(set)), "{path}");
        }
        for (path, set) in [
            (
                "/sys/devices/system/cpu/cpu0/topology/thread_siblings",
                CpuFileSet::Cpu(0),
            ),
            (
                "/sys/devices/system/cpu/cpu2/topology/package_cpus",
                CpuFileSet::Cpu(2),
            ),
            (
                "/sys/devices/system/cpu/cpu0/cache/index0/shared_cpu_map",
                CpuFileSet::Cpu(0),
            ),
            ("/sys/devices/system/node/node0/cpumap", CpuFileSet::Every),
        ] {
            assert_eq!(kind(path), Some(ProcfsKind::CpuMask(set)), "{path}");
        }
        // Other nodes, other topology attributes and other spellings are
        // untouched.
        for path in [
            "/sys/devices/system/node/node1/cpulist",
            "/sys/devices/system/cpu/cpu0/cache/index3/size",
            "/sys/devices/system/cpu/cpu0/topology/ppin",
            "/sys/devices/system/cpu/cpux/topology/core_cpus_list",
            "/sys/devices/system/cpu/cpu/topology/core_cpus_list",
            "/sys/devices/system/cpu/cpu1/cache/indexx/shared_cpu_list",
        ] {
            assert_eq!(kind(path), None, "{path}");
        }
        // A CPU's files exist only on a machine that has the CPU: the others
        // are the kernel's, as the listing leaves their directory out.
        let cpu3 = ProcfsFile::from_path(Path::new(
            "/sys/devices/system/cpu/cpu3/topology/thread_siblings_list",
        ))
        .unwrap();
        assert!(!cpu3.exists_on(1));
        assert!(!cpu3.exists_on(3));
        assert!(cpu3.exists_on(4));
        let online = ProcfsFile::from_path(Path::new("/sys/devices/system/cpu/online")).unwrap();
        assert!(online.exists_on(1));
        let one = CpuSet::first(1);
        assert_eq!(sanitize_cpu_list(b"0,158\n", one), b"0\n");
        assert_eq!(sanitize_cpu_list(b"0-15,158-173\n", one), b"0\n");
        assert_eq!(
            sanitize_cpu_list(b"0-15,158-173\n", CpuFileSet::Cpu(6).cpus(8)),
            b"6\n"
        );
        assert_eq!(
            sanitize_cpu_mask(
                b"00000000,00000000,00000000,00000001,00000000,00000001\n",
                one,
                1
            ),
            b"1\n"
        );
        assert_eq!(sanitize_cpu_mask(b"ffffffff,ffffffff\n", one, 1), b"1\n");
        // The kernel prints a mask with nr_cpu_ids bits, the virtual CPUs.
        assert_eq!(
            sanitize_cpu_mask(b"ffffffff,ffffffff\n", CpuFileSet::Every.cpus(4), 4),
            b"f\n"
        );
        assert_eq!(
            sanitize_cpu_mask(b"ffffffff,ffffffff\n", CpuFileSet::Cpu(2).cpus(4), 4),
            b"4\n"
        );
        assert_eq!(
            sanitize_cpu_mask(b"1\n", CpuFileSet::Cpu(33).cpus(40), 40),
            b"02,00000000\n"
        );
        // Not a mask: left alone.
        assert_eq!(sanitize_cpu_mask(b"ff", one, 1), b"ff");
        assert_eq!(sanitize_cpu_mask(b"0-3\n", one, 1), b"0-3\n");
        assert_eq!(sanitize_cpu_mask(b"\n", one, 1), b"\n");
    }

    #[test]
    fn kernel_max_smt_topology_ids_and_nodes_describe_one_cpu_and_node() {
        let kind = |path: &str| ProcfsFile::from_path(Path::new(path)).map(|file| file.kind);
        let constant = |path: &str| match kind(path) {
            Some(ProcfsKind::CpuConstant(file)) => file.contents(),
            other => panic!("{path} is {other:?}, not a constant"),
        };
        assert_eq!(constant("/sys/devices/system/cpu/kernel_max"), b"127\n");
        // The mask kernel_max sizes is one sched_getaffinity accepts.
        assert_eq!((127 + 1) / 8, VIRTUAL_CPUSET_BYTES);
        assert_eq!(constant("/sys/devices/system/cpu/smt/active"), b"0\n");
        assert_eq!(
            constant("/sys/devices/system/cpu/smt/control"),
            b"notsupported\n"
        );
        for attribute in ["cluster_id", "core_id", "die_id", "physical_package_id"] {
            assert_eq!(
                constant(&format!(
                    "/sys/devices/system/cpu/cpu0/topology/{attribute}"
                )),
                b"0\n",
                "{attribute}"
            );
        }
        // CPU 5 of a machine of single-core sockets is socket 5's only core.
        for (attribute, id) in [
            ("cluster_id", "5"),
            ("core_id", "0"),
            ("die_id", "0"),
            ("physical_package_id", "5"),
        ] {
            assert_eq!(
                String::from_utf8(constant(&format!(
                    "/sys/devices/system/cpu/cpu5/topology/{attribute}"
                )))
                .unwrap(),
                format!("{id}\n"),
                "{attribute}"
            );
        }
        assert_eq!(
            constant("/sys/devices/system/node/has_generic_initiator"),
            b"\n"
        );
        assert_eq!(constant("/sys/devices/system/node/node0/distance"), b"10\n");
        for path in [
            "/sys/devices/system/node/online",
            "/sys/devices/system/node/possible",
            "/sys/devices/system/node/has_cpu",
            "/sys/devices/system/node/has_memory",
            "/sys/devices/system/node/has_normal_memory",
        ] {
            assert_eq!(
                kind(path),
                Some(ProcfsKind::CpuList(CpuFileSet::Node0)),
                "{path}"
            );
        }
        // Another node's distances and cpu0's PPIN are left to the directory
        // listing or the host.
        for path in [
            "/sys/devices/system/node/node1/distance",
            "/sys/devices/system/cpu/cpu0/topology/ppin",
            "/sys/devices/system/node/has_cpu_extra",
        ] {
            assert_eq!(kind(path), None, "{path}");
        }
        assert_eq!(
            sanitize_cpu_list(b"0-1\n", CpuFileSet::Node0.cpus(4)),
            b"0\n"
        );
        assert_eq!(sanitize_cpu_list(b"\n", CpuSet::first(1)), b"\n");
    }

    /// Every spelling of cpufreq's boost switch reads 0 on every backend,
    /// whatever the host's value; other files of a policy keep their kinds.
    #[test]
    fn cpufreq_boost_is_off_on_every_policy() {
        let kind = |path: &str| ProcfsFile::from_path(Path::new(path)).map(|file| file.kind);
        for path in [
            "/sys/devices/system/cpu/cpufreq/boost",
            "/sys/devices/system/cpu/cpufreq/policy0/boost",
            "/sys/devices/system/cpu/cpufreq/policy17/boost",
            "/sys/devices/system/cpu/cpu0/cpufreq/boost",
            "/sys/devices/system/cpu/cpu5/cpufreq/boost",
        ] {
            let Some(ProcfsKind::CpuConstant(file)) = kind(path) else {
                panic!("{path} is {:?}, not a constant", kind(path));
            };
            assert_eq!(file.contents(), b"0\n", "{path}");
        }
        assert_eq!(
            kind("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq"),
            Some(ProcfsKind::ScalingCurFreq)
        );
        for path in [
            "/sys/devices/system/cpu/cpufreq/policyX/boost",
            "/sys/devices/system/cpu/cpufreq/policy0/boost/x",
            "/sys/devices/system/cpu/cpu0/boost",
            "/sys/devices/system/cpu/intel_pstate/no_turbo",
        ] {
            assert_eq!(kind(path), None, "{path}");
        }
    }

    #[test]
    fn directory_listings_drop_cpus_and_nodes_the_machine_lacks() {
        for (directory, absent, kept) in [
            (
                "/sys/devices/system/cpu",
                &["cpu1", "cpu10", "cpu315"][..],
                &[
                    "cpu0",
                    "cpufreq",
                    "cpuidle",
                    "online",
                    "kernel_max",
                    "cpu",
                    "cpux1",
                ][..],
            ),
            ("/sys/bus/cpu/devices", &["cpu7"], &["cpu0"]),
            // The node directory itself is absent from each parent, as on a
            // kernel without NUMA; its neighbours stay.
            (
                "/sys/devices/system",
                &["node"],
                &["cpu", "memory", "node0", "nodes"],
            ),
            (
                "/sys/bus",
                &["node", "memory_tiering"],
                &["cpu", "node0", "memory", "pci"],
            ),
            // So are memory tiering's directories and the NUMA and memory
            // policy tunables.
            (
                "/sys/devices/virtual",
                &["memory_tiering"],
                &["misc", "memory_tier"],
            ),
            (
                "/sys/kernel/mm",
                &["numa", "mempolicy"],
                &["transparent_hugepage", "hugepages", "ksm"],
            ),
            (
                "/sys/devices/system/node",
                &["node0", "node1", "node12"],
                &["online", "has_cpu", "node"],
            ),
            ("/sys/bus/node/devices", &["node0", "node1"], &["cpu0"]),
            (
                "/sys/bus/cpu/drivers/processor",
                &["cpu3"],
                &["cpu0", "bind"],
            ),
            (
                "/sys/devices/system/memory/memory12",
                &["node0", "node1"],
                &["online"],
            ),
            // A CPU's backlink to its node is absent for every node number,
            // on a present CPU just as on an absent one; only an actual
            // `node<N>` child is dropped, not the CPU's other entries.
            (
                "/sys/devices/system/cpu/cpu0",
                &["node0", "node2", "node999"],
                &["node", "nodex", "online", "topology", "cache"],
            ),
            (
                "/sys/bus/cpu/devices/cpu0",
                &["node0", "node999"],
                &["node", "driver", "subsystem", "topology"],
            ),
            (
                "/sys/bus/cpu/drivers/processor/cpu0",
                &["node0"],
                &["node", "topology"],
            ),
            (
                "/sys/devices/system/cpu/cpu0/topology",
                &[][..],
                &["node0", "core_id"],
            ),
            ("/sys/devices/system/cpu/cpufreq", &[][..], &["node0"]),
            (
                "/sys/devices/system/cpu/cpufreq",
                &["policy1", "policy315"],
                &["policy0", "boost"],
            ),
        ] {
            for name in absent {
                assert!(
                    is_absent_cpu_entry(
                        Path::new(directory),
                        name.as_bytes(),
                        SysfsCpus::with_caches(1)
                    ),
                    "{directory}/{name}"
                );
            }
            for name in kept {
                assert!(
                    !is_absent_cpu_entry(
                        Path::new(directory),
                        name.as_bytes(),
                        SysfsCpus::with_caches(1)
                    ),
                    "{directory}/{name}"
                );
            }
        }
        // A machine of 4 CPUs lists cpu0 to cpu3 and policy0 to policy3, and
        // still no node.
        for (directory, name, absent) in [
            ("/sys/devices/system/cpu", "cpu3", false),
            ("/sys/devices/system/cpu", "cpu4", true),
            ("/sys/devices/system/cpu", "cpu99999999999999999999", true),
            ("/sys/bus/cpu/devices", "cpu2", false),
            ("/sys/devices/system/cpu/cpufreq", "policy3", false),
            ("/sys/devices/system/cpu/cpufreq", "policy4", true),
            ("/sys/devices/system/node", "node1", true),
            ("/sys/devices/system/cpu/cpu3", "node0", true),
            ("/sys/devices/system/cpu/cpu3", "node99", true),
            ("/sys/devices/system/cpu/cpu3", "topology", false),
        ] {
            assert_eq!(
                is_absent_cpu_entry(
                    Path::new(directory),
                    name.as_bytes(),
                    SysfsCpus::with_caches(4)
                ),
                absent,
                "{directory}/{name}"
            );
        }
        // Other directories keep every entry.
        for (directory, name) in [
            ("/sys/devices/system/cpu/cpu0", "cpu1"),
            ("/sys/devices/system", "node1"),
            ("/tmp", "cpu1"),
        ] {
            assert!(
                !is_absent_cpu_entry(
                    Path::new(directory),
                    name.as_bytes(),
                    SysfsCpus::with_caches(1)
                ),
                "{directory}/{name}"
            );
        }
    }

    #[test]
    fn a_lookup_below_an_absent_cpu_or_node_finds_its_prefix() {
        for (path, prefix) in [
            (
                "/sys/devices/system/node/node1/cpulist",
                "/sys/devices/system/node",
            ),
            ("/sys/devices/system/node/node1", "/sys/devices/system/node"),
            ("/sys/devices/system/node", "/sys/devices/system/node"),
            ("/sys/bus/node", "/sys/bus/node"),
            ("/sys/bus/node/devices/node0/numastat", "/sys/bus/node"),
            (
                "/sys/devices/system/cpu/cpu1/topology/core_id",
                "/sys/devices/system/cpu/cpu1",
            ),
            (
                "/sys/devices/system/cpu/./cpu12/online",
                "/sys/devices/system/cpu/cpu12",
            ),
            ("/sys/bus/cpu/devices/cpu3", "/sys/bus/cpu/devices/cpu3"),
            ("/sys/bus/node/devices/node1/meminfo", "/sys/bus/node"),
            (
                "/sys/devices/system/cpu/cpufreq/policy2/scaling_cur_freq",
                "/sys/devices/system/cpu/cpufreq/policy2",
            ),
            (
                "/sys/devices/system/node/node0/cpu1/topology/core_id",
                "/sys/devices/system/node",
            ),
            (
                "/sys/bus/cpu/drivers/processor/cpu1/online",
                "/sys/bus/cpu/drivers/processor/cpu1",
            ),
            (
                "/sys/devices/system/memory/memory3/node1/cpulist",
                "/sys/devices/system/memory/memory3/node1",
            ),
            (
                "/sys/devices/system/cpu/cpu0/node0",
                "/sys/devices/system/cpu/cpu0/node0",
            ),
            (
                "/sys/devices/system/cpu/cpu0/node0/cpulist",
                "/sys/devices/system/cpu/cpu0/node0",
            ),
            (
                "/sys/bus/cpu/devices/cpu0/node2/meminfo",
                "/sys/bus/cpu/devices/cpu0/node2",
            ),
            (
                "/sys/bus/cpu/drivers/processor/cpu0/node0",
                "/sys/bus/cpu/drivers/processor/cpu0/node0",
            ),
            (
                "/sys/kernel/mm/numa/demotion_enabled",
                "/sys/kernel/mm/numa",
            ),
            (
                "/sys/kernel/mm/mempolicy/weighted_interleave/node0",
                "/sys/kernel/mm/mempolicy",
            ),
            (
                "/sys/bus/memory_tiering/devices/memory_tier4",
                "/sys/bus/memory_tiering",
            ),
            (
                "/sys/devices/virtual/memory_tiering/memory_tier4/nodelist",
                "/sys/devices/virtual/memory_tiering",
            ),
        ] {
            assert_eq!(
                absent_cpu_entry_prefix(Path::new(path), SysfsCpus::with_caches(1)).as_deref(),
                Some(Path::new(prefix)),
                "{path}"
            );
        }
        for path in [
            "/sys/devices/system/cpu/cpu0/topology/node0",
            "/sys/devices/system/cpu/cpufreq/node0",
            "/sys/devices/system/cpu/cpu0/topology/core_id",
            "/sys/devices/system/cpu/online",
            "/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq",
            // A `..` is the kernel's to resolve.
            "/sys/devices/system/cpu/../cpu/cpu1",
            // Relative spellings are judged once placed.
            "sys/devices/system/cpu/cpu1",
            "/tmp/cpu1/x",
        ] {
            assert_eq!(
                absent_cpu_entry_prefix(Path::new(path), SysfsCpus::with_caches(1)),
                None,
                "{path}"
            );
        }
    }

    /// On a machine whose CPUs' CPUID lists no leaf-4 cache, as every virtual
    /// table's does, each CPU's `cache` directory is absent, by every spelling
    /// of the CPU's directory, and so is everything below it: Linux builds
    /// that directory from leaf 4 alone (`init_cache_level` is -ENOENT for
    /// zero leaves, arch/x86/kernel/cpu/cacheinfo.c in v7.3;
    /// https://github.com/facebookexperimental/hermit/issues/438). A machine
    /// whose CPUs keep the host's caches keeps the directory.
    #[test]
    fn a_cpu_whose_cpuid_lists_no_cache_has_no_cache_directory() {
        let none = SysfsCpus {
            count: 2,
            caches: false,
        };
        let kept = SysfsCpus::with_caches(2);
        for directory in [
            "/sys/devices/system/cpu/cpu0",
            "/sys/devices/system/cpu/cpu1",
            "/sys/bus/cpu/devices/cpu1",
            "/sys/bus/cpu/drivers/processor/cpu0",
        ] {
            assert!(
                is_absent_cpu_entry(Path::new(directory), b"cache", none),
                "{directory}"
            );
            assert!(
                !is_absent_cpu_entry(Path::new(directory), b"cache", kept),
                "{directory}"
            );
            // The CPU's other entries stay.
            for name in ["topology", "online", "cpufreq", "caches"] {
                assert!(
                    !is_absent_cpu_entry(Path::new(directory), name.as_bytes(), none),
                    "{directory}/{name}"
                );
            }
        }
        // Only a CPU's own directory: no other `cache` entry is the CPU's.
        for directory in [
            "/sys/devices/system/cpu",
            "/sys/devices/system/cpu/cpu0/topology",
            "/sys/devices/system/cpu/cpu0/cache",
            "/sys/kernel/mm",
            "/tmp",
        ] {
            assert!(
                !is_absent_cpu_entry(Path::new(directory), b"cache", none),
                "{directory}"
            );
        }
        for (path, prefix) in [
            (
                "/sys/devices/system/cpu/cpu0/cache",
                "/sys/devices/system/cpu/cpu0/cache",
            ),
            (
                "/sys/devices/system/cpu/cpu1/cache/index0/size",
                "/sys/devices/system/cpu/cpu1/cache",
            ),
            (
                "/sys/bus/cpu/devices/cpu0/cache/index3/shared_cpu_list",
                "/sys/bus/cpu/devices/cpu0/cache",
            ),
            // A CPU the machine does not have is absent first.
            (
                "/sys/devices/system/cpu/cpu2/cache/index0/size",
                "/sys/devices/system/cpu/cpu2",
            ),
        ] {
            assert_eq!(
                absent_cpu_entry_prefix(Path::new(path), none).as_deref(),
                Some(Path::new(prefix)),
                "{path}"
            );
        }
        assert_eq!(
            absent_cpu_entry_prefix(
                Path::new("/sys/devices/system/cpu/cpu1/cache/index0/size"),
                kept
            ),
            None
        );
    }

    /// A device's NUMA attribute is absent where its subsystem's devices have
    /// none on a kernel without NUMA (an NVDIMM's `target_node` with its
    /// `numa_node`), reads that kernel's value where they keep it (-1 for an
    /// NVMe controller and a DSA device, 0 for a SmartPQI SCSI device), and
    /// is the kernel's for every other attribute and subsystem.
    #[test]
    fn device_numa_attributes_follow_a_kernel_without_numa() {
        use DeviceNodeAttribute::Absent;
        use DeviceNodeAttribute::Reads;
        use DeviceNodeFile::Node;
        use DeviceNodeFile::PathNodes;
        use SubsystemNodeRule::ByDaxProvider;
        use SubsystemNodeRule::Is;
        for (kind, subsystem, name, rule) in [
            ("bus", "pci", &b"numa_node"[..], Some(Is(Absent))),
            ("bus", "platform", b"numa_node", Some(Is(Absent))),
            ("bus", "cxl", b"numa_node", Some(Is(Absent))),
            ("bus", "dax", b"numa_node", Some(Is(Absent))),
            ("bus", "nd", b"numa_node", Some(Is(Absent))),
            ("bus", "nd", b"target_node", Some(Is(Absent))),
            ("bus", "vmbus", b"numa_node", Some(Is(Absent))),
            ("class", "nvme", b"numa_node", Some(Is(Reads(Node(-1))))),
            ("bus", "dsa", b"numa_node", Some(Is(Reads(Node(-1))))),
            ("bus", "scsi", b"numa_node", Some(Is(Reads(Node(0))))),
            ("bus", "dax", b"target_node", Some(ByDaxProvider)),
            ("class", "block", b"numa_nodes", Some(Is(Reads(PathNodes)))),
            // The neighbouring attributes, and the same names elsewhere.
            ("bus", "pci", b"vendor", None),
            ("bus", "pci", b"target_node", None),
            ("bus", "nd", b"devtype", None),
            ("bus", "dax", b"size", None),
            ("class", "nvme", b"cntlid", None),
            ("class", "nvme", b"target_node", None),
            ("class", "block", b"numa_node", None),
            ("bus", "usb", b"numa_node", None),
            ("class", "pci", b"numa_node", None),
            ("class", "net", b"numa_node", None),
            ("bus", "nvme", b"numa_node", None),
        ] {
            assert_eq!(
                subsystem_node_rule(kind, subsystem, name),
                rule,
                "{kind}/{subsystem} {:?}",
                String::from_utf8_lossy(name)
            );
        }

        // A device tree laid out as sysfs lays it out, in an ordinary
        // directory: these functions read links, and their callers check
        // that the directory is on sysfs.
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let link = |target: &str, link: PathBuf| std::os::unix::fs::symlink(target, link).unwrap();
        // A device at `path` below the root, on the bus or class `subsystem`
        // (`bus/pci`), linked to it as sysfs links it.
        let device = |path: &str, subsystem: &str| {
            let directory = root.join(path);
            std::fs::create_dir_all(&directory).unwrap();
            let up = "../".repeat(path.split('/').count());
            link(&format!("{up}{subsystem}"), directory.join("subsystem"));
            directory
        };
        let pci = device("devices/pci0000:00/0000:00:00.0", "bus/pci");
        let nvme = device("devices/pci0000:00/0000:00:00.0/nvme/nvme0", "class/nvme");
        let namespace = device(
            "devices/pci0000:00/0000:00:00.0/nvme/nvme0/nvme0n1",
            "class/block",
        );
        let dsa = device("devices/pci0000:00/0000:00:01.0/dsa0", "bus/dsa");
        let scsi = device(
            "devices/pci0000:00/0000:00:02.0/host0/target0:0:0/0:0:0:0",
            "bus/scsi",
        );
        // An NVDIMM region from ACPI's NFIT, its namespace's DAX device on
        // the nd bus and the DAX device on the dax bus below that; the same
        // from a device tree; a CXL region's DAX device; a soft-reserved
        // range's; and one below a provider of another kind.
        let nfit = "devices/LNXSYSTM:00/ACPI0012:00";
        device(nfit, "bus/acpi");
        link(
            "../../../bus/acpi/drivers/nfit",
            root.join(nfit).join("driver"),
        );
        let region = device(&format!("{nfit}/ndbus0/region0"), "bus/nd");
        let nd_dax = device(&format!("{nfit}/ndbus0/region0/dax0.1"), "bus/nd");
        let nfit_dax = device(&format!("{nfit}/ndbus0/region0/dax0.1/dax0.0"), "bus/dax");
        let tree = "devices/platform/pmem-region";
        device(tree, "bus/platform");
        link(
            "../../../bus/platform/drivers/of_pmem",
            root.join(tree).join("driver"),
        );
        device(&format!("{tree}/ndbus1/region1"), "bus/nd");
        device(&format!("{tree}/ndbus1/region1/dax1.1"), "bus/nd");
        let tree_dax = device(&format!("{tree}/ndbus1/region1/dax1.1/dax1.0"), "bus/dax");
        let cxl = "devices/platform/ACPI0017:00/root0/decoder0.0/region0/dax_region0";
        device(cxl, "bus/cxl");
        let cxl_dax = device(&format!("{cxl}/dax2.0"), "bus/dax");
        device("devices/platform/hmem.0", "bus/platform");
        let hmem_dax = device("devices/platform/hmem.0/dax3.0", "bus/dax");
        device("devices/virtual/other/provider", "class/other");
        let other_dax = device("devices/virtual/other/provider/dax4.0", "bus/dax");
        std::fs::create_dir_all(root.join("bus/pci/devices")).unwrap();
        link(
            "../../../devices/pci0000:00/0000:00:00.0",
            root.join("bus/pci/devices/0000:00:00.0"),
        );
        std::fs::create_dir_all(root.join("bus/dax/devices")).unwrap();
        link(
            "../../../devices/platform/ACPI0017:00/root0/decoder0.0/region0/dax_region0/dax2.0",
            root.join("bus/dax/devices/dax2.0"),
        );
        let alias = root.join("bus/pci/devices/0000:00:00.0");
        let dax_alias = root.join("bus/dax/devices/dax2.0");

        for (directory, name, expected) in [
            (&pci, &b"numa_node"[..], Some(Absent)),
            (&alias, b"numa_node", Some(Absent)),
            (&pci.join("nvme/.."), b"numa_node", Some(Absent)),
            (&nvme, b"numa_node", Some(Reads(Node(-1)))),
            (&dsa, b"numa_node", Some(Reads(Node(-1)))),
            (&scsi, b"numa_node", Some(Reads(Node(0)))),
            (&namespace, b"numa_nodes", Some(Reads(PathNodes))),
            (&region, b"numa_node", Some(Absent)),
            (&region, b"target_node", Some(Absent)),
            (&nd_dax, b"target_node", Some(Absent)),
            (&nfit_dax, b"target_node", Some(Reads(Node(0)))),
            (&nfit_dax, b"numa_node", Some(Absent)),
            (&tree_dax, b"target_node", Some(Absent)),
            (&cxl_dax, b"target_node", Some(Reads(Node(0)))),
            (&dax_alias, b"target_node", Some(Reads(Node(0)))),
            (&hmem_dax, b"target_node", Some(Reads(Node(0)))),
            (&other_dax, b"target_node", None),
            // The neighbouring attributes stay the kernel's.
            (&pci, b"vendor", None),
            (&pci, b"numa_node0", None),
            (&pci, b"subsystem", None),
            (&nvme, b"cntlid", None),
            (&region, b"devtype", None),
            (&cxl_dax, b"size", None),
            (&namespace, b"numa_node", None),
            // And a directory without a `subsystem` link has none.
            (&root.to_path_buf(), b"numa_node", None),
        ] {
            assert_eq!(
                device_node_attribute(directory, name),
                expected,
                "{directory:?} {:?}",
                String::from_utf8_lossy(name)
            );
            assert_eq!(
                is_absent_device_attribute(directory, name),
                expected == Some(Absent),
                "{directory:?}"
            );
        }

        for path in [
            alias.join("numa_node"),
            pci.join("numa_node"),
            pci.join("./numa_node"),
            pci.join("nvme/../numa_node"),
            alias.join("subsystem/devices/0000:00:00.0/numa_node"),
            region.join("target_node"),
            tree_dax.join("target_node"),
        ] {
            assert_eq!(
                absent_device_attribute_prefix(&path).as_deref(),
                Some(path.as_path()),
                "{path:?}"
            );
            // A name below it is not found either.
            assert_eq!(
                absent_device_attribute_prefix(&path.join("x")).as_deref(),
                Some(path.as_path()),
                "{path:?}"
            );
        }
        for path in [
            alias.join("vendor"),
            nvme.join("numa_node"),
            cxl_dax.join("target_node"),
            region.join("devtype"),
            root.join("numa_node"),
            PathBuf::from("devices/pci0000:00/0000:00:00.0/numa_node"),
        ] {
            assert_eq!(absent_device_attribute_prefix(&path), None, "{path:?}");
        }
    }

    /// A device's NUMA attribute that a kernel without NUMA registers reads
    /// that kernel's value in place of the host's, as a file Detcore
    /// classified when the kernel opened it, and keeps the host's bytes
    /// where they do not have the attribute's format.
    #[test]
    fn device_numa_attributes_read_a_kernel_without_numas_values() {
        for (file, kernel, expected) in [
            (DeviceNodeFile::Node(-1), &b"0\n"[..], &b"-1\n"[..]),
            (DeviceNodeFile::Node(-1), b"1\n", b"-1\n"),
            (DeviceNodeFile::Node(-1), b"-1\n", b"-1\n"),
            (DeviceNodeFile::Node(0), b"1\n", b"0\n"),
            (DeviceNodeFile::Node(0), b"-1\n", b"0\n"),
            (DeviceNodeFile::Node(-1), b"node\n", b"node\n"),
            (DeviceNodeFile::Node(-1), b"0", b"0"),
            (DeviceNodeFile::Node(-1), b"", b""),
            // An NVMe path's node list, of which only node 0 exists.
            (DeviceNodeFile::PathNodes, b"", b""),
            (DeviceNodeFile::PathNodes, b"\n", b"\n"),
            (DeviceNodeFile::PathNodes, b"0\n", b"0\n"),
            (DeviceNodeFile::PathNodes, b"0-1\n", b"0\n"),
            (DeviceNodeFile::PathNodes, b"0,3\n", b"0\n"),
            (DeviceNodeFile::PathNodes, b"1\n", b"\n"),
            (DeviceNodeFile::PathNodes, b"1-3\n", b"\n"),
            (DeviceNodeFile::PathNodes, b"2,5\n", b"\n"),
            (DeviceNodeFile::PathNodes, b"10\n", b"\n"),
            (DeviceNodeFile::PathNodes, b"x\n", b"x\n"),
        ] {
            assert_eq!(
                file.contents(kernel),
                expected,
                "{file:?} {:?}",
                String::from_utf8_lossy(kernel)
            );
            let mut opened = ProcfsFile::device_node(file);
            opened.initialize(kernel.to_vec(), ProcfsSnapshotContext::default());
            assert_eq!(opened.contents.as_deref(), Some(expected), "{file:?}");
        }
        // The classification survives the descriptor's serialization.
        let file = ProcfsFile::device_node(DeviceNodeFile::Node(-1));
        let restored: ProcfsFile =
            serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(restored, file);
    }

    #[test]
    fn system_stat_reports_one_virtual_cpu() {
        // The host's other CPUs are not shown: the machine has one, whose
        // line is the aggregate's. The whole file is the rendered layout.
        let stat = sanitize_system_stat(
            b"cpu  1 2 3\ncpu0 1 2 3\ncpu1 4 5 6\ncpu315 7 8 9\nintr 9 8 7\nbtime 1234\n",
            120,
            1_767_225_480,
            MachineDescription::default().cpus,
        );
        assert_eq!(
            String::from_utf8(stat).unwrap(),
            "cpu  12000 0 0 0 0 0 0 0 0 0\n\
             cpu0 12000 0 0 0 0 0 0 0 0 0\n\
             intr 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n\
             ctxt 0\n\
             btime 1767225480\n\
             processes 0\n\
             procs_running 0\n\
             procs_blocked 0\n\
             softirq 0 0 0 0 0 0 0 0 0 0 0\n"
        );
        // Detcore's own open renders the same file from its template, at the
        // uptime and boot instant of the first read.
        let mut rendered = ProcfsFile::from_path(Path::new("/proc/stat"))
            .unwrap()
            .into_rendered();
        assert!(rendered.snapshot_at_first_read());
        assert!(!rendered.snapshot_is_fixed());
        assert_eq!(rendered.rendering_template(), render_system_stat(0, 0, 1));
        let template = rendered.rendering_template().to_vec();
        rendered.initialize(
            template,
            ProcfsSnapshotContext {
                // 120.99 s: the CPU columns count the whole seconds.
                virtual_uptime: crate::syscalls::sysinfo::VirtualUptime {
                    offset_seconds: 120,
                    elapsed_ticks: 99,
                },
                virtual_boot_time_seconds: Some(1_767_225_480),
                ..ProcfsSnapshotContext::default()
            },
        );
        assert_eq!(
            rendered.rendered_snapshot().unwrap(),
            render_system_stat(120, 1_767_225_480, 1)
        );
    }

    #[test]
    fn io_accounting_counters_use_synthetic_values() {
        assert_eq!(
            sanitize_diskstats(b"259 0 nvme0n1 100 2 300 4 500 6 700 8 9 10 11\n"),
            b"259 0 nvme0n1 1 0 8 0 1 0 8 0 0 0 0\n"
        );
        assert_eq!(
            sanitize_block_stat(b"100 2 300 4 500 6 700 8 9 10 11\n"),
            b"1 0 8 0 1 0 8 0 0 0 0\n"
        );
        assert_eq!(
            sanitize_process_io(
                b"rchar: 100\nwchar: 200\nsyscr: 3\nsyscw: 4\nread_bytes: 5\nwrite_bytes: 6\ncancelled_write_bytes: 7\n"
            ),
            b"rchar: 0\nwchar: 0\nsyscr: 0\nsyscw: 0\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n"
        );
    }

    /// `/proc/uptime` is the virtual uptime, to the centisecond
    /// (`uptime_proc_show`'s two truncated digits), and an idle time of 0,
    /// whatever the host's file held.
    #[test]
    fn uptime_uses_the_virtual_value() {
        let uptime = |elapsed_ticks| crate::syscalls::sysinfo::VirtualUptime {
            offset_seconds: 120,
            elapsed_ticks,
        };
        assert_eq!(
            sanitize_uptime(b"156980.56 37990755.08\n", uptime(0)),
            b"120.00 0.00\n"
        );
        assert_eq!(
            sanitize_uptime(b"156980.56 37990755.08\n", uptime(53)),
            b"120.53 0.00\n"
        );
        assert_eq!(
            sanitize_uptime(b"156980.56 37990755.08\n", uptime(507)),
            b"125.07 0.00\n"
        );
        assert_eq!(sanitize_uptime(b"", uptime(53)), b"");
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-927): Review PTY count fixture coverage.
    #[test]
    fn pty_nr_hides_host_global_allocations() {
        assert_eq!(sanitize_pty_nr(b"107\n", 2), b"2\n");
        assert!(sanitize_pty_nr(b"", 2).is_empty());
    }

    #[test]
    fn sockstat_hides_host_global_allocation_and_memory_counters() {
        let contents = b"sockets: used 41\n\
TCP: inuse 3 orphan 2 tw 7 alloc 100 mem 200\n\
UDP: inuse 4 mem 99\n\
RAW: inuse 5\n";

        assert_eq!(
            sanitize_sockstat(contents),
            b"sockets: used 41\n\
TCP: inuse 3 orphan 0 tw 7 alloc 3 mem 0\n\
UDP: inuse 4 mem 0\n\
RAW: inuse 5\n"
        );
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    #[test]
    fn recognizes_interrupt_and_module_accounting_paths() {
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/interrupts"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Interrupts)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/softirqs"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Softirqs)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/modules"))
                .unwrap()
                .kind,
            ProcfsKind::Fixed(FixedProcfsFile::Modules)
        );
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/module/ipmi_si/refcnt"))
                .unwrap()
                .kind,
            ProcfsKind::ModuleRefcnt("ipmi_si".to_owned())
        );
        assert!(ProcfsFile::from_path(Path::new("/proc/devices")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/module/ipmi_si/coresize")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/module/refcnt")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/sys/module/ipmi_si/holders/refcnt")).is_none());
    }

    #[test]
    fn pressure_hides_host_stall_averages_and_totals() {
        let contents = b"some avg10=12.34 avg60=23.45 avg300=34.56 total=123456\n\
full avg10=1.23 avg60=2.34 avg300=3.45 total=654321\n";

        assert_eq!(
            sanitize_pressure(contents),
            b"some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
        );
    }

    #[test]
    fn rtc_uses_the_virtual_clock_and_hides_alarm_state() {
        let contents = b"rtc_time\t: 10:07:42\n\
rtc_date\t: 2026-07-27\n\
alrm_time\t: 00:50:12\n\
alrm_date\t: 2026-07-28\n\
alarm_IRQ\t: yes\n\
periodic IRQ enabled\t: yes\n\
periodic IRQ frequency\t: 1024\n\
24hr\t\t: yes\n";

        assert_eq!(
            sanitize_rtc(contents, 978_307_199),
            b"rtc_time\t: 23:59:59\n\
rtc_date\t: 2000-12-31\n\
alrm_time\t: 00:00:00\n\
alrm_date\t: 2000-12-31\n\
alarm_IRQ\t: no\n\
periodic IRQ enabled\t: no\n\
periodic IRQ frequency\t: 0\n\
24hr\t\t: yes\n"
        );
    }

    #[test]
    fn protocols_hides_live_socket_and_memory_counters() {
        let contents = b"protocol size sockets memory press maxhdr slab module cl co\n\
TCP 2304 17 12309 no 256 yes kernel y y\n\
RAW 1008 4 -1 NI 0 yes kernel y y\n";

        assert_eq!(
            sanitize_protocols(contents),
            b"protocol size sockets memory press maxhdr slab module cl co\n\
TCP 2304 0 0 no 256 yes kernel y y\n\
RAW 1008 0 -1 NI 0 yes kernel y y\n"
        );
    }

    #[test]
    fn task_schedstat_hides_host_scheduler_accounting() {
        assert_eq!(
            sanitize_task_schedstat(b"3029609 1559338 150\n", None),
            b"0 0 0\n"
        );
        assert_eq!(
            sanitize_task_schedstat(b"3029609 1559338 150", None),
            b"0 0 0"
        );
    }

    /// The runtime is the task's CPU time in nanoseconds, where Detcore
    /// knows it; the run-queue wait and the run count stay 0.
    #[test]
    fn task_schedstat_shows_the_tasks_runtime() {
        let runtime = Some(LogicalTime::from_nanos(41_250_370));
        assert_eq!(
            sanitize_task_schedstat(b"3029609 1559338 150\n", runtime),
            b"41250370 0 0\n"
        );
        assert_eq!(sanitize_task_schedstat(b"0 0 0", runtime), b"41250370 0 0");
    }

    #[test]
    fn task_schedstat_leaves_unknown_formats_untouched() {
        let runtime = Some(LogicalTime::from_nanos(7));
        let extra_field = b"3029609 1559338 150 4\n";
        assert_eq!(sanitize_task_schedstat(extra_field, runtime), extra_field);

        let invalid_counter = b"3029609 waiting 150\n";
        assert_eq!(
            sanitize_task_schedstat(invalid_counter, runtime),
            invalid_counter
        );
    }

    #[test]
    fn protocols_leaves_unknown_formats_untouched() {
        let missing_column = b"protocol size sockets press\nTCP 2304 17 no\n";
        assert_eq!(sanitize_protocols(missing_column), missing_column);

        let invalid_counter = b"protocol size sockets memory press maxhdr slab module\n\
TCP 2304 many 12309 no 256 yes kernel\n";
        assert_eq!(sanitize_protocols(invalid_counter), invalid_counter);
    }

    #[test]
    fn smaps_hides_host_memory_accounting_but_preserves_mapping_metadata() {
        let contents = b"71000000-71001000 r-xp 00000000 00:00 0\n\
Size:                  4 kB\n\
KernelPageSize:        4 kB\n\
MMUPageSize:           4 kB\n\
Rss:                   4 kB\n\
Pss:                   3 kB\n\
Shared_Clean:          4 kB\n\
Private_Dirty:         0 kB\n\
THPeligible:           0\n\
ProtectionKey:         0\n\
VmFlags: rd ex mr mw me ac\n";

        assert_eq!(
            sanitize_smaps(contents, &BTreeMap::new()),
            b"71000000-71001000 r-xp 00000000 00:00 0\n\
Size:                  4 kB\n\
KernelPageSize:        4 kB\n\
MMUPageSize:           4 kB\n\
Rss:\t0 kB\n\
Pss:\t0 kB\n\
Shared_Clean:\t0 kB\n\
Private_Dirty:\t0 kB\n\
THPeligible:           0\n\
ProtectionKey:         0\n\
VmFlags: rd ex mr mw me ac\n"
        );
    }

    /// Measured on a ptrace run of a just-compiled executable: its three
    /// read-only and text mappings reported `Private_Dirty: 4 kB` until host
    /// writeback cleaned the page cache, then `0 kB`, with no guest write in
    /// between. Two verify runs that straddled writeback diverged.
    #[test]
    fn smaps_hides_page_cache_dirty_state() {
        let dirty = b"00400000-00401000 r--p 00000000 00:2a 99 /guest\n\
Size:                  4 kB\n\
Rss:                   4 kB\n\
Private_Dirty:         4 kB\n\
VmFlags: rd mr mw me\n";
        let clean = b"00400000-00401000 r--p 00000000 00:2a 99 /guest\n\
Size:                  4 kB\n\
Rss:                   4 kB\n\
Private_Dirty:         0 kB\n\
VmFlags: rd mr mw me\n";

        let expected = b"00400000-00401000 r--p 00000000 00:2a 99 /guest\n\
Size:                  4 kB\n\
Rss:\t0 kB\n\
Private_Dirty:\t0 kB\n\
VmFlags: rd mr mw me\n";
        assert_eq!(sanitize_smaps(dirty, &BTreeMap::new()), expected);
        assert_eq!(sanitize_smaps(clean, &BTreeMap::new()), expected);
        assert_eq!(
            sanitize_smaps_rollup(b"Private_Dirty:        12 kB\n"),
            b"Private_Dirty:\t0 kB\n"
        );
    }

    /// Every host page-accounting field, in the order this kernel prints them.
    /// Deliberately a separate literal rather than `SMAPS_ACCOUNTING_FIELDS`, so
    /// dropping a field from the sanitizer's list fails here.
    const KERNEL_SMAPS_ACCOUNTING_LABELS: &[&str] = &[
        "Rss",
        "Pss",
        "Pss_Dirty",
        "Pss_Anon",
        "Pss_File",
        "Pss_Shmem",
        "Shared_Clean",
        "Shared_Dirty",
        "Private_Clean",
        "Private_Dirty",
        "Referenced",
        "Anonymous",
        "KSM",
        "LazyFree",
        "AnonHugePages",
        "ShmemPmdMapped",
        "FilePmdMapped",
        "Shared_Hugetlb",
        "Private_Hugetlb",
        "Swap",
        "SwapPss",
        "Locked",
    ];

    /// Reclaim, writeback, swap and khugepaged change every one of these
    /// between two runs of an unchanged guest. Two blocks that differ only in
    /// those values must sanitize to the same bytes, in both files.
    #[test]
    fn smaps_hides_every_host_page_accounting_field() {
        let block = |seed: u64| {
            let mut block = String::from(
                "00400000-00600000 rw-p 00000000 00:00 0\nSize:               2048 kB\n",
            );
            for (index, label) in KERNEL_SMAPS_ACCOUNTING_LABELS.iter().enumerate() {
                let value = seed * (index as u64 + 1);
                block.push_str(&format!("{:<16}{value:>8} kB\n", format!("{label}:")));
            }
            block.push_str("THPeligible:    1\nVmFlags: rd wr mr mw me ac\n");
            block
        };
        let idle = block(0);
        let busy = block(4);
        let mut expected =
            String::from("00400000-00600000 rw-p 00000000 00:00 0\nSize:               2048 kB\n");
        for label in KERNEL_SMAPS_ACCOUNTING_LABELS {
            expected.push_str(&format!("{label}:\t0 kB\n"));
        }
        expected.push_str("THPeligible:    1\nVmFlags: rd wr mr mw me ac\n");

        for input in [&idle, &busy] {
            let smaps = sanitize_smaps(input.as_bytes(), &BTreeMap::new());
            assert_eq!(String::from_utf8(smaps).unwrap(), expected);
        }

        let rollup = |block: &str| {
            let block = block.replace("00400000-00600000 rw-p", "00400000-7ffffffff000 ---p");
            let body: String = block
                .lines()
                .filter(|line| {
                    !line.starts_with("Size:")
                        && !line.starts_with("THPeligible:")
                        && !line.starts_with("VmFlags:")
                })
                .map(|line| format!("{line}\n"))
                .collect();
            String::from_utf8(sanitize_smaps_rollup(body.as_bytes())).unwrap()
        };
        let idle_rollup = rollup(&idle);
        assert_eq!(idle_rollup, rollup(&busy));
        for label in KERNEL_SMAPS_ACCOUNTING_LABELS {
            assert!(
                idle_rollup.contains(&format!("\n{label}:\t0 kB\n")),
                "rollup left {label} unsanitized: {idle_rollup}"
            );
        }
    }

    #[test]
    fn smaps_leaves_unknown_or_malformed_formats_untouched() {
        let invalid_counter = b"71000000-71001000 r-xp 00000000 00:00 0\nPss: many kB\n";
        assert_eq!(
            sanitize_smaps(invalid_counter, &BTreeMap::new()),
            invalid_counter
        );

        let unknown_field = b"71000000-71001000 r-xp 00000000 00:00 0\nMystery: 1 kB\n";
        assert_eq!(
            sanitize_smaps(unknown_field, &BTreeMap::new()),
            unknown_field
        );

        let invalid_header = b"not-a-range r-xp 00000000 00:00 0\nPss: 3 kB\n";
        assert_eq!(
            sanitize_smaps(invalid_header, &BTreeMap::new()),
            invalid_header
        );
    }

    #[test]
    fn arch_status_uses_logical_avx512_elapsed_time() {
        let contents = b"AVX512_elapsed_ms:\t48\n\
x86_Thread_features:\t\tshstk\n\
x86_Thread_features_locked:\t\n";

        assert_eq!(
            sanitize_arch_status(contents),
            b"AVX512_elapsed_ms:\t0\n\
x86_Thread_features:\t\tshstk\n\
x86_Thread_features_locked:\t\n"
        );
        assert_eq!(
            sanitize_arch_status(b"AVX512_elapsed_ms:\tunknown\n"),
            b"AVX512_elapsed_ms:\tunknown\n"
        );
        // A task that never used AVX-512 reads -1; it becomes 0 too.
        assert_eq!(
            sanitize_arch_status(b"AVX512_elapsed_ms:\t-1\n"),
            b"AVX512_elapsed_ms:\t0\n"
        );
        // Any other negative value is not the kernel's format: left alone.
        assert_eq!(
            sanitize_arch_status(b"AVX512_elapsed_ms:\t-2\n"),
            b"AVX512_elapsed_ms:\t-2\n"
        );
    }

    #[test]
    fn smaps_rollup_hides_physical_page_accounting() {
        let contents = b"71000000-7ffffffff000 ---p 00000000 00:00 0 [rollup]\n\
Rss:                2216 kB\n\
Pss:                 311 kB\n\
Pss_File:            131 kB\n\
Locked:                12 kB\n\
Swap:                   8 kB\n\
THPeligible:    0\n";

        assert_eq!(
            sanitize_smaps_rollup(contents),
            b"71000000-7ffffffff000 ---p 00000000 00:00 0 [rollup]\n\
Rss:\t0 kB\n\
Pss:\t0 kB\n\
Pss_File:\t0 kB\n\
Locked:\t0 kB\n\
Swap:\t0 kB\n\
THPeligible:    0\n"
        );
    }

    #[test]
    fn numa_maps_hides_host_page_accounting() {
        let contents = b"71000000 default heap anon=1 dirty=1 active=0 N12=1 kernelpagesize_kB=4\n\
7ffff7c00000 default file=/usr/lib64/libc.so.6 mapped=41 mapmax=443 N0=41 swapcache=2 writeback=3 kernelpagesize_kB=4\n";

        assert_eq!(
            sanitize_numa_maps(contents),
            b"71000000 default heap kernelpagesize_kB=4\n\
7ffff7c00000 default file=/usr/lib64/libc.so.6 kernelpagesize_kB=4\n"
        );
    }

    #[test]
    fn numa_maps_leaves_unknown_formats_untouched() {
        let invalid_address = b"address default anon=1\n";
        assert_eq!(sanitize_numa_maps(invalid_address), invalid_address);

        let invalid_counter = b"71000000 default active=recent N0=1\n";
        assert_eq!(sanitize_numa_maps(invalid_counter), invalid_counter);
    }

    #[test]
    fn fdinfo_hides_backing_identity_only() {
        // Kernel-real shapes: an eventfd's three lines (count is
        // space-padded hex, `%16llx`) and, separately, a unix
        // socket's scm_fds. (The previous fixture mixed both kinds in
        // one file with a zero-padded count, which no kernel prints.)
        let contents = format!(
            "pos:\t1\nflags:\t0100002\nmnt_id:\t16368\nino:\t47761541\n\
             eventfd-count: {:16x}\neventfd-id: 999\neventfd-semaphore: 0\n",
            7
        )
        .into_bytes();

        assert_eq!(
            sanitize_fdinfo(&contents, Some((9007, 0o100002, 42, 7))),
            format!(
                "pos:\t1\nflags:\t0100002\nmnt_id:\t7\nino:\t9007\n\
                 eventfd-count: {:16x}\neventfd-id: 42\neventfd-semaphore: 0\n",
                7
            )
            .into_bytes()
        );
        assert_eq!(
            sanitize_fdinfo(
                b"pos:\t0\nflags:\t02000002\nmnt_id:\t12\nino:\t99\nscm_fds: 2\n",
                Some((9007, 0o2000002, 42, 7))
            ),
            b"pos:\t0\nflags:\t02000002\nmnt_id:\t7\nino:\t9007\nscm_fds: 2\n".as_slice()
        );
        assert!(
            sanitize_fdinfo(
                b"pos:\t1\nflags:\t02\nmnt_id:\t7\nino:\t8\nunknown-field: 9\n",
                Some((9007, 2, 42, 7))
            )
            .is_empty(),
            "an unknown fdinfo field must continue to refuse normalization"
        );
    }

    #[test]
    fn fdinfo_rendered_directory_spelling_sanitizes() {
        // The contents `initialize_procfs_snapshot` fabricates for a
        // rendered directory target (a procfs directory opened as a
        // placeholder): flags must use the kernel's %#o minimum "00",
        // never a lone "0", or the strict fdinfo grammar refuses the
        // read one syscall later (bad number at the flags token).
        let fabricated = b"pos:\t3\nflags:\t00\nmnt_id:\t1\nino:\t0\n";
        assert_eq!(
            sanitize_fdinfo(fabricated, Some((9000, 0o200000, 42, 1))),
            b"pos:\t3\nflags:\t0200000\nmnt_id:\t1\nino:\t9000\n"
        );
    }

    #[test]
    fn fdinfo_placeholder_directory_spelling_sanitizes() {
        // The exact bytes `placeholder_fdinfo` fabricates for a described
        // directory, with the mount ID substituted: flags in the kernel's
        // %#o minimum "00" spelling, never a lone "0", which the strict
        // fdinfo grammar refuses at the flags token.
        let fabricated = b"pos:\t0\nflags:\t00\nmnt_id:\t1\nino:\t0\n";
        assert_eq!(
            sanitize_fdinfo(fabricated, Some((9000, 0o200000, 42, 1))),
            b"pos:\t0\nflags:\t0200000\nmnt_id:\t1\nino:\t9000\n"
        );
    }

    /// The kernel's header of the fdinfo the lock-line tests read: inode
    /// 1002 on mount 31, both host values.
    const LOCKED_FDINFO_HEADER: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t31\nino:\t1002\n";

    /// The descriptor's virtual identity: inode 9007, its flags, open file
    /// 42 and mount 7, as `Detcore` builds `fdinfo_identity`.
    const LOCKED_FDINFO_IDENTITY: Option<(u64, i32, u64, u64)> = Some((9007, 0o2100002, 42, 7));

    /// [`LOCKED_FDINFO_HEADER`] as the guest sees it.
    const SERVED_FDINFO_HEADER: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t7\nino:\t9007\n";

    /// The guest process a kernel owner number in the lock-line tests names:
    /// 3 is guest process 3 (the container's PID namespace numbers it as the
    /// guest does); any other number, such as host process 4242, names none.
    fn lock_test_guest_process(owner: i64) -> Option<crate::types::DetPid> {
        (owner == 3).then(|| crate::types::DetPid::from_raw(3))
    }

    /// What the snapshot's caller builds for a fdinfo the kernel printed of a
    /// descriptor of `open_file` (`Detcore::kernel_fdinfo_locks`): its lock
    /// lines, the owners `ledger` gives them (guest process 3 is listed), and
    /// 00:31 standing for the file's determinized device.
    fn kernel_fdinfo_lock_lines(
        ledger: &locks::LockLedger,
        open_file: crate::types::OpenFileId,
        contents: &[u8],
    ) -> FdinfoLockLines {
        let rows = locks::fdinfo_lock_rows(contents).expect("every lock line is a lock row");
        // The fdinfo's own `ino:` line, as the caller reads it.
        let file_inode = std::str::from_utf8(contents)
            .expect("fdinfo text")
            .lines()
            .find_map(|line| line.strip_prefix("ino:"))
            .map(str::trim);
        let owners = ledger.fdinfo_owners(
            open_file,
            &rows,
            &|process| process.as_raw() == 3,
            &lock_test_guest_process,
            file_inode,
        );
        FdinfoLockLines {
            rows,
            owners,
            device: (0, 0x31),
        }
    }

    /// The ledger's record that `open_file` holds the locks `lines` spell
    /// (each `lock:` line's text after its number), as a fdinfo read after
    /// a guest lock call through process 3's table records it.
    fn ledger_holding(
        ledger: &mut locks::LockLedger,
        open_file: crate::types::OpenFileId,
        lines: &[&str],
    ) {
        let text = lines
            .iter()
            .enumerate()
            .map(|(index, line)| format!("lock:\t{}: {line}\n", index + 1))
            .collect::<String>();
        let held = locks::held_locks_in_fdinfo(text.as_bytes());
        assert_eq!(
            held.len(),
            lines.len(),
            "every lock is an OFD lock or a flock"
        );
        ledger.note_locks(crate::types::DetPid::from_raw(3), open_file, held, 1);
    }

    /// (a) A fdinfo the kernel printed with lock lines is served, not
    /// refused: each line in the kernel's order (Linux's: a description's
    /// flock locks, then its record locks in list order, then its leases),
    /// spelled as Linux spells it, with the host's values replaced. Its
    /// object is the file's determinized device and the fdinfo's own virtual
    /// inode (every line names the description's file), and its owner is -1
    /// for an OFD lock, the guest process a kernel number names for a POSIX
    /// lock, a flock and an active lease, and 0 where the number names none,
    /// as Linux shows a taker its PID namespace cannot see.
    #[test]
    fn fdinfo_lock_lines_are_served_with_guest_owners_and_virtual_identity() {
        let process = crate::types::DetPid::from_raw(3);
        let [first, second, inherited, leased] =
            [0, 1, 2, 3].map(|sequence| crate::types::OpenFileId::new(process, sequence));
        let mut ledger = locks::LockLedger::default();
        let ofd = "OFDLCK ADVISORY  READ -1 00:2a:1002 100 EOF";
        ledger_holding(&mut ledger, first, &[ofd]);
        // This process's record lock on bytes 0 to 9 (namespace pid 3), then
        // its OFD lock from byte 100, as Linux lists both on the
        // description's fdinfo.
        let contents = format!(
            "{LOCKED_FDINFO_HEADER}lock:\t1: POSIX  ADVISORY  WRITE 3 00:2a:1002 0 9\n\
             lock:\t2: {ofd}\n"
        );
        let lines = kernel_fdinfo_lock_lines(&ledger, first, contents.as_bytes());
        assert_eq!(
            sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines),),
            Ok(format!(
                "{SERVED_FDINFO_HEADER}lock:\t1: POSIX  ADVISORY  WRITE 3 00:31:9007 0 9\n\
                 lock:\t2: OFDLCK ADVISORY  READ -1 00:31:9007 100 EOF\n"
            )
            .into_bytes())
        );

        // A shared flock through a second open, taken by guest process 3.
        let flock = "FLOCK  ADVISORY  READ 3 00:2a:1002 0 EOF";
        ledger_holding(&mut ledger, second, &[flock]);
        let contents = format!("{LOCKED_FDINFO_HEADER}lock:\t1: {flock}\n");
        let lines = kernel_fdinfo_lock_lines(&ledger, second, contents.as_bytes());
        assert_eq!(
            sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines),),
            Ok(format!(
                "{SERVED_FDINFO_HEADER}lock:\t1: FLOCK  ADVISORY  READ 3 00:31:9007 0 EOF\n"
            )
            .into_bytes())
        );

        // A flock a host process (4242) took on a description the guest
        // inherited, which the ledger read after the guest's own lock call
        // through it: owner 0, never the host's number.
        let host_flock = "FLOCK  ADVISORY  WRITE 4242 00:2a:1002 0 EOF";
        ledger_holding(&mut ledger, inherited, &[host_flock]);
        let contents = format!("{LOCKED_FDINFO_HEADER}lock:\t1: {host_flock}\n");
        let lines = kernel_fdinfo_lock_lines(&ledger, inherited, contents.as_bytes());
        assert_eq!(
            sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines),),
            Ok(format!(
                "{SERVED_FDINFO_HEADER}lock:\t1: FLOCK  ADVISORY  WRITE 0 00:31:9007 0 EOF\n"
            )
            .into_bytes())
        );

        // An active read lease guest process 3 set with its own F_SETLEASE,
        // which the ledger keeps: its taker is the kernel's number,
        // translated.
        ledger.note_lease(process, leased, Some("READ".to_owned()), 1);
        let contents =
            format!("{LOCKED_FDINFO_HEADER}lock:\t1: LEASE  ACTIVE    READ 3 00:2a:1002 0 EOF\n");
        let lines = kernel_fdinfo_lock_lines(&ledger, leased, contents.as_bytes());
        let served =
            sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines));
        assert_eq!(
            served,
            Ok(format!(
                "{SERVED_FDINFO_HEADER}lock:\t1: LEASE  ACTIVE    READ 3 00:31:9007 0 EOF\n"
            )
            .into_bytes())
        );
        // The host's raw device (00:2a) never reaches the guest.
        let served = String::from_utf8(served.unwrap()).unwrap();
        assert!(!served.contains("00:2a"), "{served}");
    }

    /// (d) A lock line naming another file than the descriptor's (here a
    /// POSIX lock on inode 1003 in the fdinfo of inode 1002), which Linux
    /// never lists there, is refused by name; and the guest's own lease gone
    /// from a fdinfo with no lock line at all (the kernel removed it after a
    /// break, on its own clock) is refused by name, not shown as no lease.
    #[test]
    fn fdinfo_lock_lines_on_another_file_or_a_vanished_lease_are_refused() {
        let process = crate::types::DetPid::from_raw(3);
        let description = crate::types::OpenFileId::new(process, 0);
        let ledger = locks::LockLedger::default();
        let contents = format!(
            "{LOCKED_FDINFO_HEADER}lock:\t1: POSIX  ADVISORY  WRITE 3 00:2a:1002 0 9\n\
             lock:\t2: POSIX  ADVISORY  WRITE 3 00:2a:1003 20 29\n"
        );
        let lines = kernel_fdinfo_lock_lines(&ledger, description, contents.as_bytes());
        let refusal =
            sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines))
                .expect_err("a line on another file is refused");
        assert!(
            refusal.contains("a lock line names another file than the descriptor's"),
            "{refusal}"
        );

        let mut leased = locks::LockLedger::default();
        leased.note_lease(process, description, Some("READ".to_owned()), 1);
        let no_lock_line = LOCKED_FDINFO_HEADER.to_owned();
        let lines = kernel_fdinfo_lock_lines(&leased, description, no_lock_line.as_bytes());
        let refusal = sanitize_fdinfo_checked(
            no_lock_line.as_bytes(),
            LOCKED_FDINFO_IDENTITY,
            Some(&lines),
        )
        .expect_err("the guest's vanished lease is refused");
        assert!(refusal.contains("is gone from its fdinfo"), "{refusal}");
        // With no account at all, the same fdinfo is shown: no lock line
        // needs one.
        assert!(
            sanitize_fdinfo_checked(no_lock_line.as_bytes(), LOCKED_FDINFO_IDENTITY, None,).is_ok()
        );
    }

    /// (b) Where the ledger cannot vouch for a description's OFD and flock
    /// locks, a fdinfo listing one is refused by name, never served: its
    /// locks are unknown (the ledger's own reason is named), or Detcore never
    /// read them.
    #[test]
    fn fdinfo_lock_lines_refuse_by_name_where_the_ledger_cannot_vouch() {
        let process = crate::types::DetPid::from_raw(3);
        let [unknown, unread] =
            [0, 1].map(|sequence| crate::types::OpenFileId::new(process, sequence));
        let mut ledger = locks::LockLedger::default();
        ledger.note_unknown(
            process,
            unknown,
            "after F_OFD_SETLK on fd 3, its fdinfo could not be read (EMFILE)".to_owned(),
            1,
        );
        let contents = format!(
            "{LOCKED_FDINFO_HEADER}lock:\t1: OFDLCK ADVISORY  READ -1 00:2a:1002 100 EOF\n"
        );
        for (open_file, reason) in [
            (unknown, "its fdinfo could not be read (EMFILE)"),
            (unread, "never read the locks of this open file description"),
        ] {
            let lines = kernel_fdinfo_lock_lines(&ledger, open_file, contents.as_bytes());
            let refusal =
                sanitize_fdinfo_checked(contents.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines))
                    .expect_err("a lock the ledger cannot vouch for is refused");
            assert!(
                refusal.contains("procfs sanitize refused fdinfo") && refusal.contains(reason),
                "{refusal}"
            );
        }
    }

    /// (c) A lock line the ledger does not hold never passes through: a lock
    /// the kernel lists through the description that the ledger did not read
    /// it holding (another holder of a description shared with the host), a
    /// lock the ledger holds that the kernel no longer lists, and lines other
    /// than those the caller accounted for are refused by name; and a lock
    /// with no caller's account at all is refused as before.
    #[test]
    fn fdinfo_lock_lines_the_ledger_does_not_hold_never_pass_through() {
        let process = crate::types::DetPid::from_raw(3);
        let description = crate::types::OpenFileId::new(process, 0);
        let guest_ofd = "OFDLCK ADVISORY  READ -1 00:2a:1002 100 EOF";
        let host_ofd = "OFDLCK ADVISORY  WRITE -1 00:2a:1002 0 0";
        let mut ledger = locks::LockLedger::default();
        ledger_holding(&mut ledger, description, &[guest_ofd]);

        let with_host =
            format!("{LOCKED_FDINFO_HEADER}lock:\t1: {host_ofd}\nlock:\t2: {guest_ofd}\n");
        let lines = kernel_fdinfo_lock_lines(&ledger, description, with_host.as_bytes());
        let refusal =
            sanitize_fdinfo_checked(with_host.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines))
                .expect_err("a lock the ledger does not hold is refused");
        assert!(
            refusal.contains("a change Detcore did not see"),
            "{refusal}"
        );

        let mut stale = locks::LockLedger::default();
        ledger_holding(&mut stale, description, &[host_ofd, guest_ofd]);
        let guest_only = format!("{LOCKED_FDINFO_HEADER}lock:\t1: {guest_ofd}\n");
        let lines = kernel_fdinfo_lock_lines(&stale, description, guest_only.as_bytes());
        let refusal =
            sanitize_fdinfo_checked(guest_only.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines))
                .expect_err("a lock the kernel no longer lists is refused");
        assert!(
            refusal.contains("a change Detcore did not see"),
            "{refusal}"
        );

        // The caller's account of other lines than the snapshot's.
        let lines = kernel_fdinfo_lock_lines(&ledger, description, guest_only.as_bytes());
        let refusal =
            sanitize_fdinfo_checked(with_host.as_bytes(), LOCKED_FDINFO_IDENTITY, Some(&lines))
                .expect_err("lines the caller did not account for are refused");
        assert!(
            refusal.contains("lock lines other than those Detcore accounted for"),
            "{refusal}"
        );

        let refusal = sanitize_fdinfo_checked(guest_only.as_bytes(), LOCKED_FDINFO_IDENTITY, None)
            .expect_err("lock lines with no account are refused");
        assert!(refusal.contains("lock lines are not served"), "{refusal}");

        // With no identity, a fdinfo is refused for its identity before its
        // bytes are read, lock lines or none, as before the lock ledger.
        for contents in [guest_only.as_str(), LOCKED_FDINFO_HEADER] {
            let refusal = sanitize_fdinfo_checked(contents.as_bytes(), None, None)
                .expect_err("a fdinfo with no identity is refused");
            assert!(
                refusal.contains("no fd identity for the fdinfo snapshot"),
                "{refusal}"
            );
        }
    }

    /// A fdinfo path names whose descriptor table: the opener's process
    /// (`self`) or thread (`thread-self`), once `..` is resolved, or a
    /// process's or a thread's by number; every other path names none. The
    /// open binds it to a task, resolving `self` and `thread-self` with the
    /// opener's numbers, and the binding stays with the file: a child that
    /// reads its parent's `self` fdinfo after a fork reads the parent's.
    #[test]
    fn fdinfo_paths_name_their_descriptor_table() {
        let owner = |path: &str| {
            ProcfsFile::from_path(Path::new(path)).and_then(|file| file.fdinfo_owner())
        };
        assert_eq!(owner("/proc/self/fdinfo/7"), Some(FdinfoOwner::SelfProcess));
        assert_eq!(
            owner("/proc/thread-self/fdinfo/7"),
            Some(FdinfoOwner::ThreadSelf)
        );
        assert_eq!(
            owner("/proc/self/../self/fdinfo/7"),
            Some(FdinfoOwner::SelfProcess)
        );
        let bound = |path: &str, opener: Option<(i32, i32)>| {
            let mut file = ProcfsFile::from_path(Path::new(path)).unwrap();
            file.bind_fdinfo_table(opener);
            file.fdinfo_table()
        };
        assert_eq!(
            bound("/proc/self/fdinfo/7", Some((3, 5))),
            Some(FdinfoTable {
                process: 3,
                thread: None
            })
        );
        assert_eq!(
            bound("/proc/thread-self/fdinfo/7", Some((3, 5))),
            Some(FdinfoTable {
                process: 3,
                thread: Some(5)
            })
        );
        assert_eq!(
            bound("/proc/self/task/6/fdinfo/7", Some((3, 5))),
            Some(FdinfoTable {
                process: 3,
                thread: Some(6)
            })
        );
        assert_eq!(bound("/proc/self/fdinfo/7", None), None);
        assert_eq!(owner("/proc/42/fdinfo/7"), Some(FdinfoOwner::Process(42)));
        assert_eq!(
            owner("/proc/42/fdinfo/../fdinfo/7"),
            Some(FdinfoOwner::Process(42))
        );
        assert_eq!(
            owner("/proc/self/task/43/fdinfo/7"),
            Some(FdinfoOwner::Thread {
                process: None,
                thread: 43
            })
        );
        assert_eq!(
            owner("/proc/42/task/43/fdinfo/7"),
            Some(FdinfoOwner::Thread {
                process: Some(42),
                thread: 43
            })
        );
        assert_eq!(owner("/proc/self/status"), None);
    }

    /// A binding taken from the spelling stands only where the link of the
    /// descriptor the kernel opened names the same task by number and the
    /// same descriptor (`ProcfsFile::confirm_fdinfo_table`). Another task's
    /// link, as after a `dup2` over the directory descriptor while the
    /// opener waited for its turn, a thread's table for a process's, another
    /// descriptor, a selector, an unrelated path or no link at all unbinds.
    #[test]
    fn a_fdinfo_binding_stands_only_where_the_opened_link_names_its_task() {
        let process = |process| FdinfoTable {
            process,
            thread: None,
        };
        let thread = FdinfoTable {
            process: 5,
            thread: Some(6),
        };
        for (spelling, link, kept) in [
            (
                "/proc/self/fdinfo/7",
                Some("/proc/5/fdinfo/7"),
                Some(process(5)),
            ),
            (
                "/proc/5/fdinfo/7",
                Some("/proc/5/fdinfo/7"),
                Some(process(5)),
            ),
            (
                "/proc/thread-self/fdinfo/7",
                Some("/proc/5/task/6/fdinfo/7"),
                Some(thread),
            ),
            (
                "/proc/self/task/6/fdinfo/7",
                Some("/proc/5/task/6/fdinfo/7"),
                Some(thread),
            ),
            ("/proc/5/fdinfo/7", Some("/proc/4/fdinfo/7"), None),
            ("/proc/5/fdinfo/7", Some("/proc/5/fdinfo/8"), None),
            ("/proc/self/fdinfo/7", Some("/proc/5/task/5/fdinfo/7"), None),
            ("/proc/thread-self/fdinfo/7", Some("/proc/5/fdinfo/7"), None),
            (
                "/proc/thread-self/fdinfo/7",
                Some("/proc/5/task/6/fdinfo/8"),
                None,
            ),
            ("/proc/5/fdinfo/7", Some("/proc/self/fdinfo/7"), None),
            ("/proc/5/fdinfo/7", Some("/proc/5/fdinfo"), None),
            ("/proc/5/fdinfo/7", Some("/tmp/fdinfo/7"), None),
            ("/proc/5/fdinfo/7", None, None),
        ] {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.bind_fdinfo_table(Some((5, 6)));
            assert!(file.fdinfo_table().is_some(), "{spelling} binds");
            file.confirm_fdinfo_table(link.map(Path::new));
            assert_eq!(file.fdinfo_table(), kept, "{spelling} opened as {link:?}");
        }
        // Nothing bound stays unbound.
        let mut file = ProcfsFile::from_path(Path::new("/proc/5/fdinfo/7")).unwrap();
        file.bind_fdinfo_table(None);
        file.confirm_fdinfo_table(Some(Path::new("/proc/5/fdinfo/7")));
        assert_eq!(file.fdinfo_table(), None);
    }

    /// A recorded link spells the recording's pid, so a replay that drew
    /// another pid confirms its own table only with the expectation put in
    /// the recording's numbers ([`RecordingCaller`]): the caller is pid 10
    /// here, thread 11, and was pid 7, thread 8, when the recording was
    /// made. Only that case moves. Another task's recorded link, as after a
    /// `dup2` over the directory descriptor, another descriptor, a
    /// selector, no link, and no expectation at all, as where the probe did
    /// not answer, still unbind, and a sibling thread's table gets no
    /// expectation, since no recording numbers here name the sibling.
    /// The selector check for `stat` and its kin takes the same
    /// translation and refuses the same shapes.
    #[test]
    fn a_recorded_link_confirms_in_the_recordings_numbers_and_refuses_the_rest() {
        assert_eq!(
            RecordingCaller::parse_thread_self(b"7/task/8"),
            Some((7, 8))
        );
        for other in [
            &b"7"[..],
            b"self/task/8",
            b"7/task/8/fd",
            b"0/task/8",
            b"/proc/7/task/8",
            b"7\xff/task/8",
            b"+7/task/8",
            b"007/task/8",
            b"7/task/08",
        ] {
            assert_eq!(RecordingCaller::parse_thread_self(other), None, "{other:?}");
        }
        let recording = RecordingCaller::new((10, 11), (7, 8)).unwrap();
        let process = FdinfoTable {
            process: 10,
            thread: None,
        };
        let thread = FdinfoTable {
            process: 10,
            thread: Some(11),
        };
        for (spelling, opener, link, kept) in [
            (
                "/proc/self/fdinfo/7",
                (10, 11),
                Some("/proc/7/fdinfo/7"),
                Some(process),
            ),
            (
                "/proc/thread-self/fdinfo/7",
                (10, 11),
                Some("/proc/7/task/8/fdinfo/7"),
                Some(thread),
            ),
            // The leader's table, opened by a thread of the process.
            (
                "/proc/self/task/10/fdinfo/7",
                (10, 11),
                Some("/proc/7/task/7/fdinfo/7"),
                Some(FdinfoTable {
                    process: 10,
                    thread: Some(10),
                }),
            ),
            // Another task of the recording, another descriptor, a
            // selector, and no link.
            (
                "/proc/self/fdinfo/7",
                (10, 11),
                Some("/proc/6/fdinfo/7"),
                None,
            ),
            (
                "/proc/self/fdinfo/7",
                (10, 11),
                Some("/proc/7/fdinfo/8"),
                None,
            ),
            (
                "/proc/self/fdinfo/7",
                (10, 11),
                Some("/proc/self/fdinfo/7"),
                None,
            ),
            ("/proc/self/fdinfo/7", (10, 11), None, None),
            // This run's own numbers name nobody of the recording here.
            (
                "/proc/self/fdinfo/7",
                (10, 11),
                Some("/proc/10/fdinfo/7"),
                None,
            ),
            // A sibling thread's table does not move.
            (
                "/proc/self/task/12/fdinfo/7",
                (10, 11),
                Some("/proc/7/task/9/fdinfo/7"),
                None,
            ),
        ] {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.bind_fdinfo_table(Some(opener));
            let expected = file
                .fdinfo_table()
                .and_then(|table| recording.fdinfo_table(table));
            file.confirm_fdinfo_table_against(link.map(Path::new), expected);
            assert_eq!(file.fdinfo_table(), kept, "{spelling} opened as {link:?}");
        }
        // No expectation, as where the probe did not answer, unbinds even
        // the recording's own link, in both runs alike.
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/fdinfo/7")).unwrap();
        file.bind_fdinfo_table(Some((10, 11)));
        file.confirm_fdinfo_table_against(Some(Path::new("/proc/7/fdinfo/7")), None);
        assert_eq!(file.fdinfo_table(), None);

        let opener = OpenerTask {
            process: DetTid::from_raw(10),
            thread: DetTid::from_raw(11),
            pid: 10,
            tid: 11,
            ppid: 1,
        };
        let confirms = |spelling: &str, link: Option<&str>| {
            ProcfsFile::from_path(Path::new(spelling))
                .unwrap()
                .selector_link_confirms_in_recording_numbers(
                    link.map(Path::new),
                    opener,
                    &recording,
                )
        };
        for (spelling, link) in [
            ("/proc/self/stat", "/proc/7/stat"),
            ("/proc/self/timerslack_ns", "/proc/7/timerslack_ns"),
            ("/proc/thread-self/stat", "/proc/7/task/8/stat"),
            ("/proc/thread-self/status", "/proc/7/task/8/status"),
        ] {
            assert!(confirms(spelling, Some(link)), "{spelling} by {link}");
            assert!(!confirms(spelling, None), "no link confirms {spelling}");
        }
        for (spelling, link) in [
            ("/proc/self/stat", "/proc/6/stat"),
            ("/proc/self/stat", "/proc/10/stat"),
            ("/proc/self/stat", "/proc/self/stat"),
            ("/proc/self/stat", "/proc/7/status"),
            ("/proc/self/stat", "/proc/7/task/7/stat"),
            ("/proc/thread-self/stat", "/proc/7/stat"),
            ("/proc/thread-self/stat", "/proc/6/task/8/stat"),
            ("/proc/thread-self/stat", "/proc/7/task/9/stat"),
            ("/proc/thread-self/stat", "/proc/thread-self/stat"),
        ] {
            assert!(!confirms(spelling, Some(link)), "{spelling} by {link}");
        }
    }

    /// The same check where the two runs' numbers cross, which is where a
    /// translation that moved only the process named a real task of the
    /// recording. The caller is pid 10, thread 11 here and was pid 12,
    /// thread 13 when the recording was made, so this run's sibling thread
    /// 12 carries the recording caller's pid and its thread 13 the recorded
    /// caller's tid. A sibling's table confirms against neither the
    /// recording's leader nor its caller, whatever a directory swap put in
    /// front of it, and the same holds in recording, where the caller and
    /// the recording agree and the sibling still isn't named. Another
    /// process that drew the recording caller's pid gets no expectation
    /// either, and neither does a selector directory a sibling opened.
    #[test]
    fn a_task_the_probe_does_not_name_confirms_nothing_where_the_numbers_cross() {
        // Neon's spellings too: a sibling at the recorded caller's tid or
        // pid, and another process at its pid.
        {
            let recording = RecordingCaller::new((10, 11), (7, 8)).unwrap();
            for table in [
                FdinfoTable {
                    process: 10,
                    thread: Some(8),
                },
                FdinfoTable {
                    process: 10,
                    thread: Some(7),
                },
                FdinfoTable {
                    process: 7,
                    thread: None,
                },
            ] {
                assert_eq!(recording.fdinfo_table(table), None, "{table:?}");
            }
        }
        // An inherited outer /proc: Detcore numbers the caller 7, the mount
        // spells 48123, and both a descriptor link and a selector link in
        // the mount's numbers confirm cleanly, while another outer task's
        // link doesn't. Topology that disagrees gets nothing, in either
        // direction.
        let outer = RecordingCaller::new((7, 7), (48123, 48123)).unwrap();
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/fdinfo/7")).unwrap();
        file.bind_fdinfo_table(Some((7, 7)));
        let expected = file
            .fdinfo_table()
            .and_then(|table| outer.fdinfo_table(table));
        file.confirm_fdinfo_table_against(Some(Path::new("/proc/48123/fdinfo/7")), expected);
        assert_eq!(
            file.fdinfo_table(),
            Some(FdinfoTable {
                process: 7,
                thread: None
            })
        );
        let outer_opener = OpenerTask {
            process: DetTid::from_raw(7),
            thread: DetTid::from_raw(7),
            pid: 7,
            tid: 7,
            ppid: 1,
        };
        assert!(
            ProcfsFile::from_path(Path::new("/proc/self/stat"))
                .unwrap()
                .selector_link_confirms_in_recording_numbers(
                    Some(Path::new("/proc/48123/stat")),
                    outer_opener,
                    &outer,
                )
        );
        assert!(
            !ProcfsFile::from_path(Path::new("/proc/self/stat"))
                .unwrap()
                .selector_link_confirms_in_recording_numbers(
                    Some(Path::new("/proc/48124/stat")),
                    outer_opener,
                    &outer,
                )
        );
        assert_eq!(RecordingCaller::new((10, 11), (7, 7)), None);
        assert_eq!(RecordingCaller::new((7, 7), (10, 11)), None);
        for (caller, recorded) in [((10, 11), (12, 13)), ((12, 13), (12, 13))] {
            let recording = RecordingCaller::new(caller, recorded).unwrap();
            let unbound = |spelling: &str, link: &str| {
                let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
                file.bind_fdinfo_table(Some(caller));
                let expected = file
                    .fdinfo_table()
                    .and_then(|table| recording.fdinfo_table(table));
                file.confirm_fdinfo_table_against(Some(Path::new(link)), expected);
                file.fdinfo_table()
            };
            // This run's sibling 12 and 13, against the recording's leader
            // and caller; another process at the recording caller's pid.
            if caller.0 == 12 {
                // In recording the sibling is 14, and it still isn't named.
                assert_eq!(
                    unbound("/proc/self/task/14/fdinfo/7", "/proc/12/task/14/fdinfo/7"),
                    None
                );
            } else {
                assert_eq!(
                    unbound("/proc/self/task/12/fdinfo/7", "/proc/12/task/12/fdinfo/7"),
                    None
                );
                assert_eq!(
                    unbound("/proc/self/task/13/fdinfo/7", "/proc/12/task/13/fdinfo/7"),
                    None
                );
            }
            if caller.0 != 12 {
                assert_eq!(unbound("/proc/12/fdinfo/7", "/proc/12/fdinfo/7"), None);
            }
            let sibling = OpenerTask {
                process: DetTid::from_raw(caller.0),
                thread: DetTid::from_raw(if caller.0 == 12 { 14 } else { 12 }),
                pid: caller.0,
                tid: if caller.0 == 12 { 14 } else { 12 },
                ppid: 1,
            };
            assert!(
                !ProcfsFile::from_path(Path::new("/proc/thread-self/stat"))
                    .unwrap()
                    .selector_link_confirms_in_recording_numbers(
                        Some(Path::new("/proc/12/task/12/stat")),
                        sibling,
                        &recording,
                    ),
                "a sibling's directory confirms nothing"
            );
        }
    }

    #[test]
    fn fdinfo_mount_ids_match_distinct_mountinfo_rows_and_repeat() {
        let mountinfo = b"37 29 8:1 / / rw - ext4 /dev/a rw\n\
48 37 0:22 / /proc rw - proc proc rw\n";
        let snapshot = mountinfo_snapshot(
            mountinfo,
            BTreeMap::from([(libc::makedev(8, 1), 1), (libc::makedev(0, 22), 2)]),
        );
        let root_mount = snapshot.canonical_mount_id(37).unwrap();
        let proc_mount = snapshot.canonical_mount_id(48).unwrap();
        assert_ne!(root_mount, proc_mount);

        let root_fdinfo = b"pos:\t0\nflags:\t0100000\nmnt_id:\t37\nino:\t10\n";
        let proc_fdinfo = b"pos:\t0\nflags:\t0100000\nmnt_id:\t48\nino:\t20\n";
        let root = sanitize_fdinfo(root_fdinfo, Some((100, 0o100000, 1, root_mount)));
        let proc = sanitize_fdinfo(proc_fdinfo, Some((200, 0o100000, 2, proc_mount)));
        assert!(
            root.windows(b"mnt_id:\t1".len())
                .any(|w| w == b"mnt_id:\t1")
        );
        assert!(
            proc.windows(b"mnt_id:\t2".len())
                .any(|w| w == b"mnt_id:\t2")
        );
        assert_eq!(
            root,
            sanitize_fdinfo(root_fdinfo, Some((100, 0o100000, 1, root_mount)))
        );
        assert_eq!(
            proc,
            sanitize_fdinfo(proc_fdinfo, Some((200, 0o100000, 2, proc_mount)))
        );
    }

    #[test]
    fn fdinfo_mount_id_parser_refuses_missing_duplicate_or_malformed_ids() {
        assert_eq!(
            detcore_model::procfs::parse_fdinfo_mount_id(b"mnt_id:\t37\n"),
            Some(37)
        );
        assert_eq!(
            detcore_model::procfs::parse_fdinfo_mount_id(b"mnt_id:\t0\n"),
            Some(0)
        );
        for contents in [
            b"pos:\t0\n".as_slice(),
            b"mnt_id:\t37\nmnt_id:\t38\n".as_slice(),
            b"mnt_id:\t-1\n".as_slice(),
            b"mnt_id:\t37 trailing\n".as_slice(),
            b"mnt_id:\t18446744073709551616\n".as_slice(),
        ] {
            assert_eq!(detcore_model::procfs::parse_fdinfo_mount_id(contents), None);
        }

        let snapshot = mountinfo_snapshot(
            b"37 29 8:1 / / rw - ext4 /dev/a rw\n",
            BTreeMap::from([(libc::makedev(8, 1), 1)]),
        );
        assert_eq!(snapshot.canonical_mount_id(38), None);
    }

    /// One canonical kernel sched integer line (`%-45s:%21Ld`).
    fn sched_int_line(label: &str, value: i64) -> String {
        format!("{label:<45}:{value:>21}\n")
    }

    /// One canonical kernel sched fixed-point line
    /// (`%-45s:%14Ld.%06ld`).
    fn sched_fixed_line(label: &str, whole: i64, frac: u32) -> String {
        format!("{label:<45}:{whole:>14}.{frac:06}\n")
    }

    #[test]
    fn self_sched_hides_host_scheduler_accounting() {
        let contents = format!(
            "cat (3, #threads: 7)\n{}{}{}{}{}{}{}{}{}{}{}{}current_node=7, numa_group_id=91\nnuma_faults node=7 task_private=8 task_shared=9 group_private=10 group_shared=11\n",
            sched_fixed_line("se.exec_start", 377_650_149, 445_644),
            sched_fixed_line("se.vruntime", 133_948_666, 432_951),
            sched_fixed_line("se.sum_exec_runtime", 3, 637_972),
            sched_int_line("nr_switches", 149),
            sched_int_line("se.avg.load_avg", 749),
            sched_int_line("uclamp.min", 128),
            sched_int_line("uclamp.max", 768),
            sched_int_line("effective uclamp.min", 256),
            sched_int_line("effective uclamp.max", 512),
            sched_int_line("policy", 0),
            sched_int_line("uclamp.max", 1024),
            sched_int_line("new.kernel.counter", 55),
        )
        .into_bytes();

        // Zeroed values render at the kernel's canonical column
        // width, not at the width the host value occupied.
        let expected = format!(
            "cat (0, #threads: 1)\n{}{}{}{}{}{}{}{}{}{}{}{}",
            sched_fixed_line("se.exec_start", 0, 0),
            sched_fixed_line("se.vruntime", 0, 0),
            sched_fixed_line("se.sum_exec_runtime", 0, 0),
            sched_int_line("nr_switches", 0),
            sched_int_line("se.avg.load_avg", 0),
            sched_int_line("uclamp.min", 0),
            sched_int_line("uclamp.max", 1024),
            sched_int_line("effective uclamp.min", 0),
            sched_int_line("effective uclamp.max", 1024),
            sched_int_line("policy", 0),
            sched_int_line("uclamp.max", 1024),
            sched_int_line("new.kernel.counter", 0),
        )
        .into_bytes();
        assert_eq!(sanitize_self_sched(&contents), expected);
    }

    /// A kernel built without NUMA prints none of NUMA balancing's lines
    /// (kernel/sched/debug.c:1239-1262 at v7.1), so they are left out, the
    /// one `numa_faults` line per host node with them; a malformed one still
    /// leaves the guest nothing, as any malformed line does.
    #[test]
    fn self_sched_leaves_out_numa_balancing() {
        let core = format!(
            "cat (3, #threads: 1)\n{}{}{}",
            sched_fixed_line("se.exec_start", 377_650_149, 445_644),
            sched_fixed_line("se.vruntime", 133_948_666, 432_951),
            sched_fixed_line("se.sum_exec_runtime", 3, 637_972),
        );
        let numa = "mm->numa_scan_seq                            :                    4\n\
numa_pages_migrated                          :                    5\n\
numa_preferred_nid                           :                   -1\n\
total_numa_faults                            :                    6\n\
current_node=1, numa_group_id=0\n\
numa_faults node=0 task_private=0 task_shared=0 group_private=0 group_shared=0\n\
numa_faults node=1 task_private=7 task_shared=0 group_private=0 group_shared=0\n";
        let expected = sanitize_self_sched(core.as_bytes());
        assert!(expected.starts_with(b"cat (0, #threads: 1)\n"));
        assert_eq!(
            sanitize_self_sched(format!("{core}{numa}").as_bytes()),
            expected
        );
        for malformed in [
            "numa_preferred_nid : none\n",
            "current_node=1\n",
            "numa_faults node=1 task_private=x task_shared=0 group_private=0 group_shared=0\n",
        ] {
            assert!(
                sanitize_self_sched(format!("{core}{malformed}").as_bytes()).is_empty(),
                "{malformed:?}"
            );
        }
    }

    // With kernel.sched_schedstats=1 the kernel adds these lines, printed with
    // "%-45s:%14Ld.%06ld" and "%-45s:%21Ld" (kernel/sched/debug.c,
    // proc_sched_show_task); avg_atom prints -1 as 0.000001. Each value
    // becomes zero, and the file still reaches the guest.
    #[test]
    fn self_sched_hides_schedstats_fields() {
        let core = format!(
            "cat (3, #threads: 1)\n{}{}{}",
            sched_fixed_line("se.exec_start", 377_650_149, 445_644),
            sched_fixed_line("se.vruntime", 133_948_666, 432_951),
            sched_fixed_line("se.sum_exec_runtime", 3, 637_972),
        );
        let decimal = |label: &str, value: &str| format!("{label:<45}:{value:>21}\n");
        let mut contents = core.clone();
        let mut expected = format!(
            "cat (0, #threads: 1)\n{}{}{}",
            sched_fixed_line("se.exec_start", 0, 0),
            sched_fixed_line("se.vruntime", 0, 0),
            sched_fixed_line("se.sum_exec_runtime", 0, 0),
        );
        for (label, value, zero) in [
            ("sum_sleep_runtime", "1234.567890", "0.000000"),
            ("wait_max", "2.500000", "0.000000"),
            ("wait_count", "7", "0"),
            ("avg_atom", "0.000001", "0.000000"),
        ] {
            contents.push_str(&decimal(label, value));
            // The zero keeps the kernel's right-aligned column.
            expected.push_str(&decimal(label, zero));
        }
        assert_eq!(
            String::from_utf8(sanitize_self_sched(contents.as_bytes())).unwrap(),
            expected
        );

        // A negative or non-finite unknown field still fails closed.
        for value in ["-1.500000", "inf"] {
            let refused = format!("{core}{}", decimal("wait_max", value));
            assert!(
                sanitize_self_sched(refused.as_bytes()).is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn self_sched_fails_closed_on_unknown_formats() {
        let missing_core_field = b"se.exec_start : 1.0\nse.vruntime : 2.0\n";
        assert!(sanitize_self_sched(missing_core_field).is_empty());

        let invalid_counter = b"se.exec_start : NaN\n\
se.vruntime : 2.0\n\
se.sum_exec_runtime : 3.0\n";
        assert!(sanitize_self_sched(invalid_counter).is_empty());

        let negative_counter = b"se.exec_start : 1.0\n\
se.vruntime : 2.0\n\
se.sum_exec_runtime : 3.0\n\
nr_switches : -1\n";
        assert!(sanitize_self_sched(negative_counter).is_empty());
    }

    /// Every grammar-backed sanitizer refuses unparseable or
    /// unserved input as a counted empty file, never the raw kernel
    /// bytes (D5). The counter is process-global and monotonic, so
    /// each path is checked by delta.
    #[test]
    fn sanitizers_fail_closed_and_count_refusals() {
        /// `body` must serve empty and move the refusal counter.
        fn assert_refused(body: impl FnOnce() -> Vec<u8>) {
            let before = sanitize_refusal_count();
            assert!(body().is_empty(), "refusal must serve an empty file");
            assert!(sanitize_refusal_count() > before, "refusal must be counted");
        }
        assert_refused(|| sanitize_stat(b"42 (x) S 1 2 3\n", None));
        assert_refused(|| sanitize_statm(b"1 2 3\n"));
        assert_refused(|| sanitize_process_io(b"rchar: x\n"));
        assert_refused(|| sanitize_status(b"Name:\tx\nSigBlk:\tZZZZ\n", None, None, false));
        // An unknown status label is dropped by name (counted apart
        // from whole-file refusals), not a whole-file refusal: known
        // lines still serve sanitized.
        let before = sanitize_status_unknown_dropped();
        assert_eq!(
            sanitize_status(
                b"Name:\tx\nPid:\t7\nNewKernelField:\t1\n",
                None,
                None,
                false
            ),
            b"Name:\tx\nPid:\t7\n"
        );
        assert!(
            sanitize_status_unknown_dropped() > before,
            "drop must be counted"
        );
        assert_refused(|| sanitize_self_sched(b"not a sched file\n"));
        assert_refused(|| {
            sanitize_fdinfo(
                b"pos:\t0\nflags:\t02\nmnt_id:\t1\nino:\t2\nSqMask:\t0xff\n",
                Some((1, 2, 3, 4)),
            )
        });
        // An epoll fdinfo parses but is not a served kind.
        assert_refused(|| {
            sanitize_fdinfo(
                b"pos:\t0\nflags:\t02000002\nmnt_id:\t18\nino:\t9225\n\
                  tfd:        4 events:       19 data:                4  \
                  pos:0 ino:2f sdev:f\n",
                Some((1, 2, 3, 4)),
            )
        });
        // A non-UTF-8 comm is not a refusal: it sanitizes.
        let stat = b"42 (\xff\xfe) R 1 7 8 0 -1 0 89 0 1 2 3 4 5 6 20 0 1 7 520343512 2879488 123 18446744073709551615 100 200 300 0 0 0 0 3145728 0 0 0 0 17 114 0 0 9 10 11 400 500 600 700 800 900 1000 0\n";
        assert!(!sanitize_stat(stat, None).is_empty());
        // Renumbering an already-refused empty snapshot is not a
        // second refusal (no double counting in the dispatch chain).
        assert!(renumber_stat(b"", &BTreeMap::new()).is_empty());
        assert!(renumber_status(b"", &BTreeMap::new()).is_empty());
    }

    #[test]
    fn kernel_numbers_held_reads_a_non_utf8_comm() {
        // The held-numbers read is grammar-based now: a non-UTF-8
        // comm yields the real kernel numbers, so the guest-number
        // map is populated and renumbering does not zero every pid
        // (the DBT failure this guards).
        let file = ProcfsFile::from_path(Path::new("/proc/4/stat")).unwrap();
        let mut stat = b"4 (".to_vec();
        stat.extend_from_slice(&[0xff, 0xfe]);
        stat.extend_from_slice(format!(") S 1 4 4 0 -1{}\n", " 0".repeat(44)).as_bytes());
        assert_eq!(file.kernel_numbers_held(&stat), [4, 1, 4, 4]);
    }

    #[test]
    fn locks_virtualize_identities_but_preserve_equivalences() {
        // A holder (seq 74) with a waiter blocked behind it on the same object,
        // a second lock by the same owner (PID 480) on a *different* object,
        // and a third lock by a different owner on the *first* object.
        let contents = b"74: POSIX  ADVISORY  WRITE 480 08:02:1111 0 EOF\n\
74: -> POSIX  ADVISORY  WRITE 481 08:02:1111 0 EOF\n\
9: OFDLCK ADVISORY  WRITE 480 08:02:2222 0 EOF\n\
21: FLOCK ADVISORY  WRITE 999 08:02:1111 0 EOF\n";

        let out = String::from_utf8(sanitize_locks(contents)).unwrap();
        let lines: Vec<&str> = out.lines().collect();

        // No host-specific sequence, PID, or device:inode magnitude survives.
        assert!(!out.contains("74"), "raw sequence leaked: {out}");
        assert!(!out.contains("480") && !out.contains("481") && !out.contains("999"));
        assert!(!out.contains("1111") && !out.contains("2222"));

        // The holder and its `->` waiter keep a shared virtual sequence and stay
        // adjacent (grouping preserved rather than scattered by a global sort).
        let holder = lines
            .iter()
            .position(|l| l.contains("POSIX") && !l.contains("->"));
        let waiter = lines.iter().position(|l| l.contains("->"));
        let (holder, waiter) = (holder.unwrap(), waiter.unwrap());
        assert_eq!(waiter, holder + 1, "waiter must immediately follow holder");
        let seq_of = |l: &str| l.split(':').next().unwrap().to_owned();
        assert_eq!(seq_of(lines[holder]), seq_of(lines[waiter]));

        // The two locks on object 08:02:1111 (holder + FLOCK) share one virtual
        // object id; the lock on 08:02:2222 keeps a *distinct* one.
        let obj_of = |l: &str| l.split_whitespace().nth_back(2).unwrap().to_owned();
        let flock = lines.iter().find(|l| l.contains("FLOCK")).unwrap();
        let ofd = lines.iter().find(|l| l.contains("OFDLCK")).unwrap();
        assert_eq!(
            obj_of(lines[holder]),
            obj_of(flock),
            "same object must match"
        );
        assert_ne!(
            obj_of(lines[holder]),
            obj_of(ofd),
            "distinct objects must differ"
        );

        // Same raw owner (PID 480) on two different objects keeps one virtual
        // owner; the other owners stay distinct.
        let pid_of = |l: &str| l.split_whitespace().nth_back(3).unwrap().to_owned();
        assert_eq!(pid_of(lines[holder]), pid_of(ofd), "same owner must match");
        assert_ne!(pid_of(lines[holder]), pid_of(lines[waiter]));
        assert_ne!(pid_of(lines[holder]), pid_of(flock));

        let renumbered_and_reordered = b"800: FLOCK ADVISORY WRITE 9000 00:fe:9001 0 EOF\n\
700: OFDLCK ADVISORY WRITE 8000 00:fe:9002 0 EOF\n\
900: -> POSIX ADVISORY WRITE 7000 00:fe:9001 0 EOF\n\
900: POSIX ADVISORY WRITE 8000 00:fe:9001 0 EOF\n";
        assert_eq!(
            sanitize_locks(contents),
            sanitize_locks(renumbered_and_reordered),
            "raw ID renumbering and row order changed the virtual graph"
        );

        // Fail closed, not open: one unclassifiable row suppresses the entire
        // snapshot instead of mixing a sentinel with partially trusted data.
        assert!(sanitize_locks(b"malformed row\n").is_empty());
        assert!(
            sanitize_locks(b"74: POSIX ADVISORY WRITE 480 08:02:1111 0 EOF\nmalformed\n")
                .is_empty()
        );
        assert!(sanitize_locks(&[0xff, 0xfe]).is_empty());
        assert!(sanitize_locks(b"").is_empty());
    }

    #[test]
    fn unix_sockets_hide_kernel_identities_and_sort_semantic_rows() {
        let contents = b"Num RefCount Protocol Flags Type St Inode Path\n\
00000000fedcba98: 00000003 00000000 00010000 0002 01 12346 /run/socket two\n\
000000001234abcd: 00000002 00000000 00000000 0001 03 12345\n";

        // The header served is the canonical one, whatever the input's
        // padding. Only the expected header changed, from the echoed input
        // header to that constant: the assertion stays byte-exact, and the
        // input and the expected rows are unchanged.
        assert_eq!(
            sanitize_unix_sockets(contents),
            b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00000000 0001 03 0\n\
0000000000000000: 00000003 00000000 00010000 0002 01 0 /run/socket two\n"
        );
    }

    /// The v7.1.3 row (`%pK:`, `unix_seq_show` in net/unix/af_unix.c) and the
    /// 7.4-rc3 row (the constant 0 printed `%08u:`) serve the same bytes, so
    /// the guest's table does not depend on the host kernel.
    #[test]
    fn unix_sockets_render_the_v7_1_3_and_v7_4_rc3_layouts_identically() {
        // Each row as `unix_seq_show` prints it: the identity, then
        // "%08X %08X %08X %04X %02X %5llu" and, for a bound socket, the path.
        let table = |identities: [String; 2]| {
            let rows = [
                (
                    3_u32,
                    0x10000_u32,
                    2_u32,
                    1_u32,
                    12346_u64,
                    " /run/socket two",
                ),
                (2, 0, 1, 3, 12345, ""),
            ];
            let mut table =
                String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
            for (identity, (refcount, flags, kind, state, inode, path)) in
                identities.iter().zip(rows)
            {
                table.push_str(&format!(
                    "{identity}: {refcount:08X} {:08X} {flags:08X} {kind:04X} {state:02X} {inode:>5}{path}\n",
                    0
                ));
            }
            table
        };
        let v7_1_3 = table([
            format!("{:016x}", 0xfedcba98_u64),
            format!("{:016x}", 0x1234abcd_u64),
        ]);
        let v7_4_rc3 = table([format!("{:08}", 0), format!("{:08}", 0)]);
        let canonical = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00000000 0001 03 0\n\
0000000000000000: 00000003 00000000 00010000 0002 01 0 /run/socket two\n";

        assert_eq!(sanitize_unix_sockets(v7_1_3.as_bytes()), canonical);
        assert_eq!(sanitize_unix_sockets(v7_4_rc3.as_bytes()), canonical);
    }

    /// Initialize the kernel-opened `path` with `contents`, and require a
    /// named refusal of `format`, counted under that format, with no
    /// servable byte. The counter is process-global and monotonic, so the
    /// count is checked by delta.
    fn assert_refused_without_bytes(path: &str, format: &str, contents: &[u8]) {
        // `sanitize_refusal_counts` omits a format with no refusal yet.
        let count = || sanitize_refusal_counts().get(format).copied().unwrap_or(0);
        let before = count();
        let mut file = ProcfsFile::from_path(Path::new(path)).unwrap();
        file.initialize(contents.to_vec(), ProcfsSnapshotContext::default());
        assert!(
            count() > before,
            "{path}: the refusal must be counted as {format}"
        );
        let prefix = format!("procfs sanitize refused {format}: ");
        assert!(
            file.sanitize_refusal()
                .is_some_and(|reason| reason.starts_with(&prefix)),
            "{path}: {:?}",
            file.sanitize_refusal()
        );
        assert_eq!(file.take(usize::MAX), None, "{path}: no byte is servable");
    }

    /// A table of unknown shape is refused by name and counted, and no byte
    /// of it is servable: the host's table never reaches the guest.
    #[test]
    fn unix_sockets_refuse_unknown_schemas_by_name() {
        for malformed in [
            b"".as_slice(),
            b"Num RefCount Protocol Flags Type St Inode Path",
            b"Num RefCount Protocol Flags Type St Inode Path Extra\n",
            b"Num RefCount Protocol Flags Type St Inode Path\n1234: 00000003 00000000 00000000 0001 03 12345\n",
            b"Num RefCount Protocol Flags Type St Inode Path\n000000001234abcd: 0000000G 00000000 00000000 0001 03 12345\n",
            b"Num RefCount Protocol Flags Type St Inode Path\n000000001234abcd: 00000003 00000000 00000000 0001 03 inode\n",
            b"Num RefCount Protocol Flags Type St Inode Path\n000000001234abcd: 00000003 00000000 00000000 0001 03 18446744073709551616\n",
            b"Num RefCount Protocol Flags Type St Inode Path\n000000001234abcd: 00000003 00000000 00000000 0001\n",
        ] {
            assert!(sanitize_unix_sockets(malformed).is_empty());
            assert_refused_without_bytes("/proc/net/unix", "unix", malformed);
        }
    }

    /// `unix_seq_show` prints RefCount, Protocol, Flags, Type and St with
    /// `%X`: upper-case hex is the kernel's own alphabet, served as printed.
    #[test]
    fn unix_sockets_accept_uppercase_hex_as_the_kernel_prints_it() {
        assert_eq!(
            sanitize_unix_sockets(
                b"Num       RefCount Protocol Flags    Type St Inode Path\n\
000000001234abcd: 0000000A 00000000 00000000 0001 03 12345\n"
            ),
            b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 0000000A 00000000 00000000 0001 03 0\n"
        );
    }

    /// A bound socket's path is raw bytes (`unix_seq_show` prints every byte
    /// but NUL as it is): a name that is not UTF-8 is served as printed.
    #[test]
    fn unix_sockets_keep_a_non_utf8_path_as_raw_bytes() {
        assert_eq!(
            sanitize_unix_sockets(
                b"Num       RefCount Protocol Flags    Type St Inode Path\n\
000000001234abcd: 00000002 00000000 00000000 0001 01 12345 /tmp/\xff\n"
            ),
            b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00000000 0001 01 0 /tmp/\xff\n"
        );
    }

    /// A newline in a path splits its row. When the rest is not a row, the
    /// table is refused by name, and no byte of it is servable.
    #[test]
    fn unix_sockets_refuse_a_path_split_by_a_newline() {
        let split = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
000000001234abcd: 00000002 00000000 00000000 0001 01 12345 /tmp/a\nb\n";

        assert!(sanitize_unix_sockets(split).is_empty());
        assert_refused_without_bytes("/proc/net/unix", "unix", split);
    }

    /// Rows one step from an accepted shape are refused by name, so no
    /// acceptance is wider than the kernel's format: a nonzero or short
    /// 7.4-rc3 `Num`, a `Num` without its colon, a lower-case `%X` field, a path
    /// separated from `Inode` by anything but one space, and an empty path
    /// after that space (a bound socket prints at least `@`).
    #[test]
    fn unix_sockets_refuse_near_miss_rows_by_name() {
        for row in [
            "00000001: 00000002 00000000 00000000 0001 01 12345",
            "0000000: 00000002 00000000 00000000 0001 01 12345",
            "00000000 00000002 00000000 00000000 0001 01 12345",
            "000000001234abcd: 0000000a 00000000 00000000 0001 01 12345",
            "000000001234abcd: 00000002 00000000 00000000 0001 01 12345\t/tmp/x",
            "000000001234abcd: 00000002 00000000 00000000 0001 01 12345 ",
        ] {
            let table = format!("Num       RefCount Protocol Flags    Type St Inode Path\n{row}\n");
            assert!(sanitize_unix_sockets(table.as_bytes()).is_empty(), "{row}");
            assert_refused_without_bytes("/proc/net/unix", "unix", table.as_bytes());
        }
    }

    /// `unix_seq_show` separates a bound path from `Inode` by one space, and
    /// the path is every byte after it: a name that begins with a space keeps
    /// that space.
    #[test]
    fn unix_sockets_keep_a_path_that_begins_with_a_space() {
        assert_eq!(
            sanitize_unix_sockets(
                b"Num       RefCount Protocol Flags    Type St Inode Path\n\
000000001234abcd: 00000002 00000000 00000000 0001 01 12345  lead\n"
            ),
            b"Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00000000 0001 01 0  lead\n"
        );
    }

    #[test]
    fn btrfs_commit_stats_hides_host_commit_telemetry() {
        let contents = b"commits 14545\n\
cur_commit_ms 3\n\
last_commit_ms 211\n\
max_commit_ms 1977796\n\
total_commit_ms 11281713\n";
        assert_eq!(
            sanitize_btrfs_commit_stats(contents),
            b"commits 0\n\
cur_commit_ms 0\n\
last_commit_ms 0\n\
max_commit_ms 0\n\
total_commit_ms 0\n"
        );
    }

    #[test]
    fn btrfs_commit_stats_leaves_unknown_formats_untouched() {
        let wrong_order = b"cur_commit_ms 3\ncommits 14545\n";
        assert_eq!(sanitize_btrfs_commit_stats(wrong_order), wrong_order);

        let invalid_value = b"commits many\ncur_commit_ms 3\nlast_commit_ms 211\nmax_commit_ms 7\ntotal_commit_ms 9\n";
        assert_eq!(sanitize_btrfs_commit_stats(invalid_value), invalid_value);

        let extra_field = b"commits 1 transactions\ncur_commit_ms 3\nlast_commit_ms 2\nmax_commit_ms 7\ntotal_commit_ms 9\n";
        assert_eq!(sanitize_btrfs_commit_stats(extra_field), extra_field);
    }

    #[test]
    fn netlink_sockets_hide_kernel_identities_and_sort_semantic_rows() {
        let contents = b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n\
00000000fedcba98 10 20 00000002 3 4 5 6 7 12346\n\
000000001234abcd 4 10 00000001 0 0 0 2 0 12345\n";

        // The header served is the canonical one, whatever the input's
        // padding. Only the expected header changed, from the echoed input
        // header to that constant: the assertion stays byte-exact, and the
        // input and the expected rows are unchanged.
        assert_eq!(
            sanitize_netlink_sockets(contents),
            b"sk               Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode\n\
0000000000000000 4 10 00000001 0 0 0 2 0 0\n\
0000000000000000 10 20 00000002 3 4 5 6 7 0\n"
        );
    }

    /// The v7.1.3 table (`%pK` under a header padded for it,
    /// `netlink_native_seq_show` in net/netlink/af_netlink.c) and the 7.4-rc3
    /// table (the literal `0` under a narrower header) serve the same bytes,
    /// so the guest's table does not depend on the host kernel.
    #[test]
    fn netlink_sockets_render_the_v7_1_3_and_v7_4_rc3_layouts_identically() {
        // Each row as `netlink_native_seq_show` prints it: the identity, then
        // "%-3d %-10u %08x %-8d %-8d %-5d %-8d %-8u %-8llu".
        let table = |header: &str, identities: [String; 2]| {
            let rows = [
                (
                    10_u32, 20_u32, 2_u32, 3_u32, 4_u32, 5_u32, 6_u32, 7_u32, 12346_u64,
                ),
                (4, 10, 1, 0, 0, 0, 2, 0, 12345),
            ];
            let mut table = format!("{header}\n");
            for (identity, (eth, pid, groups, rmem, wmem, dump, locks, drops, inode)) in
                identities.iter().zip(rows)
            {
                table.push_str(&format!(
                    "{identity} {eth:<3} {pid:<10} {groups:08x} {rmem:<8} {wmem:<8} {dump:<5} {locks:<8} {drops:<8} {inode:<8}\n"
                ));
            }
            table
        };
        let v7_1_3 = table(
            "sk               Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode",
            [
                format!("{:016x}", 0xfedcba98_u64),
                format!("{:016x}", 0x1234abcd_u64),
            ],
        );
        // 7.4-rc3 prints "0  %-3d ...": the literal 0, then two spaces.
        let v7_4_rc3 = table(
            "sk Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode",
            [String::from("0 "), String::from("0 ")],
        );
        let canonical = b"sk               Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode\n\
0000000000000000 4 10 00000001 0 0 0 2 0 0\n\
0000000000000000 10 20 00000002 3 4 5 6 7 0\n";

        assert_eq!(sanitize_netlink_sockets(v7_1_3.as_bytes()), canonical);
        assert_eq!(sanitize_netlink_sockets(v7_4_rc3.as_bytes()), canonical);
    }

    #[test]
    fn inet_sockets_zero_both_host_identities_and_canonicalize_row_order() {
        // Two rows deliberately given in the order the kernel happened to
        // produce on one run; a later run produced them the other way round.
        let contents = format!(
            "{}\n   0: 0100007F:8001 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 3066787053 1 00000000703938cf 100 0 0 10 0\n   1: 0100007F:8000 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 3066787052 1 0000000042a27170 100 0 0 10 0\n",
            fx_tcp4_header()
        );
        let contents = contents.as_bytes();
        // Same rows, opposite order, different host inodes and pointers: a
        // second run of the same guest. Both must normalize to one answer.
        let swapped = format!(
            "{}\n   0: 0100007F:8000 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 3071433840 1 000000005b1c887b 100 0 0 10 0\n   1: 0100007F:8001 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 3071433841 1 00000000ab7b588a 100 0 0 10 0\n",
            fx_tcp4_header()
        );
        let swapped = swapped.as_bytes();

        let first = sanitize_inet_sockets(contents);
        assert_eq!(
            first,
            sanitize_inet_sockets(swapped),
            "two runs differing only in host identity and row order must agree"
        );

        let text = String::from_utf8(first).unwrap();
        for row in text.lines().skip(1) {
            let fields = row.split_whitespace().collect::<Vec<_>>();
            assert_eq!(fields[9], "0", "inode must be zeroed: {row}");
            assert_eq!(
                fields[11], "0000000000000000",
                "pointer must be zeroed: {row}"
            );
        }
        // `sl` is renumbered to match the sorted order, not left contradicting it.
        let indices = text
            .lines()
            .skip(1)
            .map(|row| row.split_whitespace().next().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(indices, vec!["0:", "1:"]);
        // And sorted on content: port 8000 sorts before 8001.
        assert!(text.lines().nth(1).unwrap().contains(":8000"));
    }

    /// `/proc/net/tcp`'s header text as v7.1.3 and v7.4-rc3 print it
    /// (`tcp4_seq_show`), before `seq_pad` pads it with spaces to 149 bytes.
    const FX_TCP4_TEXT: &str = concat!(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  ",
        "timeout inode",
    );
    /// `/proc/net/udp`'s header text (`udp4_seq_show`, three leading spaces),
    /// before `seq_pad` pads it with spaces to 127 bytes.
    const FX_UDP4_TEXT: &str = concat!(
        "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  ",
        "timeout inode ref pointer drops",
    );

    fn fx_tcp4_header() -> String {
        format!("{FX_TCP4_TEXT:<149}")
    }

    fn fx_udp4_header() -> String {
        format!("{FX_UDP4_TEXT:<127}")
    }

    /// `/proc/net/tcp6`'s header (`tcp6_seq_show`): its two address columns
    /// are 38 wide, as the kernel's string spells them, and it is unpadded.
    fn fx_tcp6_header() -> String {
        format!(
            "  sl  {:<38}{:<38}st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
            "local_address", "remote_address"
        )
    }

    /// `/proc/net/udp6`'s header (`IPV6_SEQ_DGRAM_HEADER`), unpadded.
    fn fx_udp6_header() -> String {
        format!("{} ref pointer drops", fx_tcp6_header())
    }

    /// A table: `header`, then each row, every line ending in `\n`.
    fn fx_table(header: &str, rows: &[&str]) -> String {
        let mut table = format!("{header}\n");
        for row in rows {
            table.push_str(row);
            table.push('\n');
        }
        table
    }

    /// The served table: `header`, then each canonical row, numbered in order.
    fn fx_served(header: &str, rows: &[&str]) -> String {
        let mut served = format!("{header}\n");
        for (index, row) in rows.iter().enumerate() {
            served.push_str(&format!("{index}: {row}\n"));
        }
        served
    }

    /// `row`, single-spaced, with its field `index` replaced by `field`.
    fn fx_with(row: &str, index: usize, field: &str) -> String {
        let mut fields = row.split(' ').collect::<Vec<_>>();
        fields[index] = field;
        fields.join(" ")
    }

    /// `row` padded with spaces to `width`, as `seq_pad` pads tcp4 and udp4 rows.
    fn fx_pad(row: &str, width: usize) -> String {
        format!("{row:<width$}")
    }

    // Rows as v7.1.3 prints them, single-spaced (`FX_B*`), and as they are
    // served (`FX_C*`): `sl` dropped, inode 0 and the pointer 16 zeros.
    const FX_B4F: &str = "0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 4242 1 ffff8881234a5600 100 40 0 10 -1";
    const FX_C4F: &str = "0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 100 40 0 10 -1";
    const FX_C4F2: &str = "0100007F:1F91 00000000:0000 0A 00000000:00000000 01:100000000 00000000 1000 0 0 1 0000000000000000 100 40 0 10 -1";
    const FX_B4W: &str = "0: 0100007F:1F90 0100007F:A3B4 06 00000000:00000000 03:00001770 00000000 0 0 0 1 ffff8881234a5700";
    const FX_C4W: &str = "0100007F:1F90 0100007F:A3B4 06 00000000:00000000 03:00001770 00000000 0 0 0 1 0000000000000000";
    const FX_B4W2: &str = "1: 0100007F:1F90 0100007F:A3B6 05 00000000:00000000 03:00001770 00000000 0 0 0 1 ffff8881234a5e00";
    const FX_C4W2: &str = "0100007F:1F90 0100007F:A3B6 05 00000000:00000000 03:00001770 00000000 0 0 0 1 0000000000000000";
    const FX_B4R: &str = "0: 0100007F:1F90 0100007F:A3B5 03 00000000:00000000 01:00000064 00000000 1000 0 0 0 ffff8881234a5800";
    const FX_C4R: &str = "0100007F:1F90 0100007F:A3B5 03 00000000:00000000 01:00000064 00000000 1000 0 0 0 0000000000000000";
    const FX_B6F: &str = "0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 4343 1 ffff8881234a5900 100 40 0 10 -1";
    const FX_C6F: &str = "00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 100 40 0 10 -1";
    const FX_C6F2: &str = "00000000000000000000000001000000:1F91 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 100 40 0 10 -1";
    const FX_B6W: &str = "0: 00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B4 05 00000000:00000000 03:00001770 00000000 0 0 0 1 ffff8881234a5a00";
    const FX_C6W: &str = "00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B4 05 00000000:00000000 03:00001770 00000000 0 0 0 1 0000000000000000";
    const FX_B6W2: &str = "1: 00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B6 06 00000000:00000000 03:00001770 00000000 0 0 0 1 ffff8881234a5f00";
    const FX_C6W2: &str = "00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B6 06 00000000:00000000 03:00001770 00000000 0 0 0 1 0000000000000000";
    const FX_B6R: &str = "0: 00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B5 03 00000000:00000000 01:00000064 00000000 1000 0 0 0 ffff8881234a5b00";
    const FX_C6R: &str = "00000000000000000000000001000000:1F90 00000000000000000000000001000000:A3B5 03 00000000:00000000 01:00000064 00000000 1000 0 0 0 0000000000000000";
    const FX_BU4: &str = "0: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 4444 1 ffff8881234a5c00 0";
    const FX_CU4: &str = "00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 0";
    const FX_CU4B: &str = "00000000:0045 00000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 0";
    const FX_BU6: &str = "0: 00000000000000000000000000000000:0223 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 4545 1 ffff8881234a5d00 0";
    const FX_CU6: &str = "00000000000000000000000000000000:0223 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 0";
    const FX_CU6B: &str = "00000000000000000000000000000000:0224 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 0 1 0000000000000000 0";

    /// Read `contents` through the kernel-opened `path`, as a guest read does:
    /// the refusal reason, if the table is refused, and the servable bytes.
    fn inet_read(path: &str, contents: &[u8]) -> (Option<String>, Option<Vec<u8>>) {
        let mut file = ProcfsFile::from_path(Path::new(path)).unwrap();
        file.initialize(contents.to_vec(), ProcfsSnapshotContext::default());
        let refusal = file.sanitize_refusal().map(str::to_owned);
        (refusal, file.take(usize::MAX))
    }

    /// `contents`, read through `path`, is served as exactly `expected`.
    fn assert_inet_served(path: &str, contents: &str, expected: &str) {
        let (refusal, served) = inet_read(path, contents.as_bytes());
        assert_eq!(refusal, None, "{path}: must not be refused");
        assert_eq!(
            served.as_deref(),
            Some(expected.as_bytes()),
            "{path}: served bytes"
        );
    }

    /// Whether `contents`, read through `path`, is refused with exactly
    /// `reason`: counted under `inet`, named in full, no servable byte. The
    /// counter is process-global and shared with parallel tests, so only its
    /// rise is required; the full reason and `take` carry each case's proof.
    fn inet_refused_as(path: &str, contents: &str, reason: &str) -> bool {
        let count = || sanitize_refusal_counts().get("inet").copied().unwrap_or(0);
        let before = count();
        let (refusal, served) = inet_read(path, contents.as_bytes());
        let expected = format!("procfs sanitize refused inet: {reason}");
        count() > before && refusal.as_deref() == Some(expected.as_str()) && served.is_none()
    }

    /// Run every case, then fail once, listing each label not refused exactly
    /// as expected. Labels are constants; no table byte is printed.
    fn assert_inet_cases_refused(test: &str, cases: &[(&str, &str, String, &str)]) {
        let mut labels = cases.iter().map(|case| case.0).collect::<Vec<_>>();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(
            labels.len(),
            cases.len(),
            "{test}: case labels must be unique"
        );
        let outcomes = cases
            .iter()
            .map(|(label, path, table, reason)| (*label, inet_refused_as(path, table, reason)))
            .collect::<Vec<_>>();
        assert_eq!(outcomes.len(), cases.len(), "{test}: every case must run");
        let missed = outcomes
            .iter()
            .filter(|(_, refused)| !refused)
            .map(|(label, _)| *label)
            .collect::<Vec<_>>();
        assert!(
            missed.is_empty(),
            "{test} not refused as expected: {}",
            missed.join(" ")
        );
    }

    /// TIME_WAIT rows (12 fields, states 06 and 05) are served with their
    /// identities zeroed and sorted, not passed through as the host's bytes.
    #[test]
    fn inet_sockets_zero_identities_in_time_wait_rows() {
        assert_inet_served(
            "/proc/net/tcp",
            &fx_table(&fx_tcp4_header(), &[FX_B4W2, FX_B4W]),
            &fx_served(&fx_tcp4_header(), &[FX_C4W, FX_C4W2]),
        );
        assert_inet_served(
            "/proc/net/tcp6",
            &fx_table(&fx_tcp6_header(), &[FX_B6W2, FX_B6W]),
            &fx_served(&fx_tcp6_header(), &[FX_C6W, FX_C6W2]),
        );
    }

    /// SYN_RECV request rows (12 fields, state 03) are served with their
    /// identities zeroed, not passed through.
    #[test]
    fn inet_sockets_zero_identities_in_syn_recv_rows() {
        assert_inet_served(
            "/proc/net/tcp",
            &fx_table(&fx_tcp4_header(), &[FX_B4R]),
            &fx_served(&fx_tcp4_header(), &[FX_C4R]),
        );
        assert_inet_served(
            "/proc/net/tcp6",
            &fx_table(&fx_tcp6_header(), &[FX_B6R]),
            &fx_served(&fx_tcp6_header(), &[FX_C6R]),
        );
    }

    /// v7.4-rc3 prints the socket pointer as the literal `0`; a table in that
    /// layout is served exactly as its v7.1.3 twin is, in every class.
    #[test]
    fn inet_sockets_render_the_v7_1_3_and_v7_4_rc3_layouts_identically() {
        for (path, header, rows, served) in [
            (
                "/proc/net/tcp",
                fx_tcp4_header(),
                vec![FX_B4R, FX_B4W, FX_B4F],
                vec![FX_C4F, FX_C4W, FX_C4R],
            ),
            (
                "/proc/net/tcp6",
                fx_tcp6_header(),
                vec![FX_B6R, FX_B6W, FX_B6F],
                vec![FX_C6F, FX_C6W, FX_C6R],
            ),
            (
                "/proc/net/udp",
                fx_udp4_header(),
                vec![FX_BU4],
                vec![FX_CU4],
            ),
            (
                "/proc/net/udp6",
                fx_udp6_header(),
                vec![FX_BU6],
                vec![FX_CU6],
            ),
        ] {
            let expected = fx_served(&header, &served);
            let v7_4_rc3 = rows
                .iter()
                .map(|row| fx_with(row, 11, "0"))
                .collect::<Vec<_>>();
            let v7_4_rc3 = v7_4_rc3.iter().map(String::as_str).collect::<Vec<_>>();
            assert_inet_served(path, &fx_table(&header, &rows), &expected);
            assert_inet_served(path, &fx_table(&header, &v7_4_rc3), &expected);
        }
    }

    /// A table of unknown shape is refused by name, counted, and serves no
    /// byte. It replaces the fail-open test and keeps its five inputs.
    #[test]
    fn inet_sockets_refuse_unknown_schemas_by_name() {
        let tcp4_unpadded = format!("{FX_TCP4_TEXT}\n");
        let tcp4_short = format!("{FX_TCP4_TEXT:<148}\n");
        let udp4_two_spaces = format!("{:<127}\n", &FX_UDP4_TEXT[1..]);
        let cases: [(&[u8], &str); 9] = [
            (b"", "no trailing newline"),
            (b"  sl  local_address rem_address st inode", "no trailing newline"),
            (b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n", "header"),
            (b"  sl  local_address inode\n   0: 0100007F:8000 12345\n", "header"),
            (
                b"  sl  a b c d e f g h inode j pointer\n   0: 1 2 3 4 5 6 7 8 zero 1 0000000042a27170\n",
                "header",
            ),
            (b"\xff\n", "not UTF-8"),
            (tcp4_unpadded.as_bytes(), "header"),
            (tcp4_short.as_bytes(), "header"),
            (udp4_two_spaces.as_bytes(), "header"),
        ];
        for (contents, reason) in cases {
            assert_refused_without_bytes("/proc/net/tcp", "inet", contents);
            let (refusal, served) = inet_read("/proc/net/tcp", contents);
            let expected = format!("procfs sanitize refused inet: {reason}");
            assert_eq!(refusal.as_deref(), Some(expected.as_str()), "{reason}");
            assert_eq!(served, None, "{reason}");
            assert_eq!(
                sanitize_inet_sockets(contents),
                Vec::<u8>::new(),
                "{reason}"
            );
        }
    }

    /// Rows one rule away from a kernel row are refused by the rule's field:
    /// counts no class has, inode and pointer spellings, and one case per other
    /// field rule. Every case is otherwise valid for its own class.
    #[test]
    fn inet_sockets_refuse_near_miss_fields_by_name() {
        let tcp4 = |row: &str| fx_table(&fx_tcp4_header(), &[row]);
        let tcp6 = |row: &str| fx_table(&fx_tcp6_header(), &[row]);
        let udp4 = |row: &str| fx_table(&fx_udp4_header(), &[row]);
        let (t4, t6, u4) = ("/proc/net/tcp", "/proc/net/tcp6", "/proc/net/udp");
        let b4w_short = FX_B4W.rsplit_once(' ').unwrap().0;
        let b4f_line_3 = fx_with(
            &fx_with(&fx_with(FX_B4F, 0, "1:"), 1, "0100007F:1F91"),
            9,
            "4242a",
        );
        let cases = [
            ("[T5a-01]", t4, tcp4(b4w_short), "line 2: field count"),
            (
                "[T5a-02]",
                t4,
                tcp4(&format!("{FX_B4W} 0 0")),
                "line 2: field count",
            ),
            (
                "[T5a-03]",
                t4,
                tcp4(&format!("{FX_B4F} 0")),
                "line 2: field count",
            ),
            (
                "[T5a-04]",
                t4,
                tcp4(&fx_with(FX_B4F, 9, "4242a")),
                "line 2: inode",
            ),
            (
                "[T5a-05]",
                t4,
                tcp4(&fx_with(FX_B4F, 11, "fff8881234a5600")),
                "line 2: pointer",
            ),
            (
                "[T5a-06]",
                t4,
                tcp4(&fx_with(FX_B4F, 11, "FFFF8881234A5600")),
                "line 2: pointer",
            ),
            (
                "[T5a-07]",
                t4,
                tcp4(&fx_with(FX_B4F, 11, "00")),
                "line 2: pointer",
            ),
            ("[T5a-08]", t4, tcp4(&fx_with(FX_B4F, 0, "0")), "line 2: sl"),
            (
                "[T5a-09]",
                t4,
                tcp4(&fx_with(FX_B4F, 1, "0100007:1F90")),
                "line 2: local_address",
            ),
            (
                "[T5a-10]",
                t4,
                tcp4(&fx_with(FX_B4F, 2, "0000000G:0000")),
                "line 2: rem_address",
            ),
            (
                "[T5a-11]",
                t4,
                tcp4(&fx_with(FX_B4F, 7, "-1000")),
                "line 2: uid",
            ),
            (
                "[T5a-12]",
                t4,
                tcp4(&fx_with(FX_B4F, 16, "-")),
                "line 2: ssthresh",
            ),
            (
                "[T5a-13]",
                t4,
                tcp4(&fx_with(FX_B4W, 9, "7")),
                "line 2: inode",
            ),
            ("[T5a-14]", t4, tcp4(&fx_with(FX_B4F, 3, "A")), "line 2: st"),
            (
                "[T5a-15]",
                t4,
                tcp4(&fx_with(FX_B4F, 5, "00:00000000000000000")),
                "line 2: tr",
            ),
            (
                "[T5a-16]",
                t4,
                tcp4(&fx_with(FX_B4F, 4, "00000000:0000000a")),
                "line 2: tx_queue",
            ),
            (
                "[T5a-17]",
                u4,
                udp4(&fx_with(FX_BU4, 12, "-1")),
                "line 2: drops",
            ),
            (
                "[T5a-18]",
                t6,
                tcp6(&fx_with(FX_B6F, 1, "0000000000000000000000001000000:1F90")),
                "line 2: local_address",
            ),
            (
                "[T5a-19]",
                t4,
                tcp4(&fx_with(FX_B4F, 7, "01000")),
                "line 2: uid",
            ),
            (
                "[T5a-20]",
                t4,
                tcp4(&fx_with(FX_B4F, 16, "-0")),
                "line 2: ssthresh",
            ),
            (
                "[T5a-21]",
                t4,
                tcp4(&fx_with(FX_B4F, 5, "00:000000000")),
                "line 2: tr",
            ),
            (
                "[T5a-22]",
                t4,
                tcp4(&FX_B4F.replacen("1000 0", "1000\t0", 1)),
                "line 2: field count",
            ),
            (
                "[T5a-23]",
                t4,
                tcp4(&fx_with(FX_B4F, 0, "00:")),
                "line 2: sl",
            ),
            (
                "[T5a-24]",
                t4,
                fx_table(&fx_tcp4_header(), &[FX_B4F, b4f_line_3.as_str()]),
                "line 3: inode",
            ),
            (
                "[T5a-25]",
                t4,
                tcp4(&fx_with(FX_B4W, 5, "01:00001770")),
                "line 2: tr",
            ),
            (
                "[T5a-26]",
                t4,
                tcp4(&fx_with(FX_B4R, 5, "03:00000064")),
                "line 2: tr",
            ),
            (
                "[T5a-27]",
                t4,
                tcp4(&fx_with(FX_B4F, 5, "00:0000000")),
                "line 2: tr",
            ),
            (
                "[T5a-28]",
                t4,
                tcp4(&fx_with(FX_B4F, 6, "0000000")),
                "line 2: retrnsmt",
            ),
            (
                "[T5a-29]",
                u4,
                udp4(&fx_with(FX_BU4, 5, "00:00000001")),
                "line 2: tr",
            ),
            (
                "[T5a-30]",
                t4,
                tcp4(&fx_with(FX_B4W, 6, "00000001")),
                "line 2: retrnsmt",
            ),
            (
                "[T5a-31]",
                t4,
                tcp4(&fx_with(FX_B4W, 4, "00000000:00000001")),
                "line 2: tx_queue",
            ),
        ];
        assert_inet_cases_refused("T5a", &cases);
    }

    /// Rows valid in every field except their class or state are refused by
    /// that check alone: another class's field count, or a state outside the
    /// row's set. UDP state is unconstrained, so it gives no case here.
    #[test]
    fn inet_sockets_refuse_near_miss_classes_and_states_by_name() {
        let (t4, t6, u4) = ("/proc/net/tcp", "/proc/net/tcp6", "/proc/net/udp");
        let (b4f_00, b4f_0c) = (fx_with(FX_B4F, 3, "00"), fx_with(FX_B4F, 3, "0C"));
        let (b4w_01, b6w_04) = (fx_with(FX_B4W, 3, "01"), fx_with(FX_B6W, 3, "04"));
        let cases = [
            (
                "[T5b-01]",
                t4,
                fx_table(&fx_tcp4_header(), &[FX_BU4]),
                "line 2: field count",
            ),
            (
                "[T5b-02]",
                u4,
                fx_table(&fx_udp4_header(), &[FX_B4W]),
                "line 2: field count",
            ),
            (
                "[T5b-03]",
                u4,
                fx_table(&fx_udp4_header(), &[FX_B4F]),
                "line 2: field count",
            ),
            (
                "[T5b-04]",
                t4,
                fx_table(&fx_tcp4_header(), &[b4f_00.as_str()]),
                "line 2: state",
            ),
            (
                "[T5b-05]",
                t4,
                fx_table(&fx_tcp4_header(), &[b4f_0c.as_str()]),
                "line 2: state",
            ),
            (
                "[T5b-06]",
                t4,
                fx_table(&fx_tcp4_header(), &[b4w_01.as_str()]),
                "line 2: state",
            ),
            (
                "[T5b-07]",
                t6,
                fx_table(&fx_tcp6_header(), &[FX_BU6]),
                "line 2: field count",
            ),
            (
                "[T5b-08]",
                t6,
                fx_table(&fx_tcp6_header(), &[b6w_04.as_str()]),
                "line 2: state",
            ),
        ];
        assert_inet_cases_refused("T5b", &cases);
    }

    /// Each class's header alone is a valid table, served as exactly itself.
    #[test]
    fn inet_sockets_render_header_only_tables_exactly() {
        assert_eq!(FX_TCP4_TEXT.len(), 96);
        assert_eq!(fx_tcp4_header().len(), 149);
        assert_eq!(FX_UDP4_TEXT.len(), 115);
        assert_eq!(fx_udp4_header().len(), 127);
        assert_eq!(fx_tcp6_header().len(), 144);
        assert_eq!(fx_udp6_header().len(), 162);
        for (path, header) in [
            ("/proc/net/tcp", fx_tcp4_header()),
            ("/proc/net/tcp6", fx_tcp6_header()),
            ("/proc/net/udp", fx_udp4_header()),
            ("/proc/net/udp6", fx_udp6_header()),
        ] {
            let table = format!("{header}\n");
            assert_inet_served(path, &table, &table);
        }
    }

    /// Full rows of every class, in the kernel's widths and padding and out of
    /// order, are served zeroed, single-spaced and sorted. One timer tail has 9
    /// digits, as `%08lX` prints a value above 32 bits.
    #[test]
    fn inet_sockets_render_full_rows_canonically() {
        let tcp4 = [
            fx_pad(
                "   1: 0100007F:1F91 00000000:0000 0A 00000000:00000000 01:100000000 00000000  1000        0 4243 1 ffff8881234a6600 100 40 0 10 -1",
                149,
            ),
            fx_pad(
                "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 ffff8881234a5600 100 40 0 10 -1",
                149,
            ),
        ];
        let udp4 = [
            fx_pad(
                "   69: 00000000:0045 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4445 1 ffff8881234a6800 0",
                127,
            ),
            fx_pad(
                "   68: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4444 1 ffff8881234a5c00 0",
                127,
            ),
        ];
        let tcp6 = [
            "   1: 00000000000000000000000001000000:1F91 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4344 1 ffff8881234a6700 100 40 0 10 -1",
            "   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4343 1 ffff8881234a5900 100 40 0 10 -1",
        ];
        let udp6 = [
            "   36: 00000000000000000000000000000000:0224 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4546 1 ffff8881234a6900 0",
            "   35: 00000000000000000000000000000000:0223 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4545 1 ffff8881234a5d00 0",
        ];
        assert_inet_served(
            "/proc/net/tcp",
            &fx_table(&fx_tcp4_header(), &[tcp4[0].as_str(), tcp4[1].as_str()]),
            &fx_served(&fx_tcp4_header(), &[FX_C4F, FX_C4F2]),
        );
        assert_inet_served(
            "/proc/net/udp",
            &fx_table(&fx_udp4_header(), &[udp4[0].as_str(), udp4[1].as_str()]),
            &fx_served(&fx_udp4_header(), &[FX_CU4, FX_CU4B]),
        );
        assert_inet_served(
            "/proc/net/tcp6",
            &fx_table(&fx_tcp6_header(), &tcp6),
            &fx_served(&fx_tcp6_header(), &[FX_C6F, FX_C6F2]),
        );
        assert_inet_served(
            "/proc/net/udp6",
            &fx_table(&fx_udp6_header(), &udp6),
            &fx_served(&fx_udp6_header(), &[FX_CU6, FX_CU6B]),
        );
    }

    /// A table of unknown shape is refused by name and counted, and no byte
    /// of it is servable: the host's table never reaches the guest.
    #[test]
    fn netlink_sockets_refuse_unknown_schemas_by_name() {
        for malformed in [
            b"".as_slice(),
            b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode",
            b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode Extra\n",
            b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n1234 4 10 00000001 0 0 0 2 0 12345\n",
            b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n000000001234abcd 4 10 00000001 0 0 0 2 zero 12345\n",
            b"sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n000000001234abcd 4 10 00000001 0 0 0 2 0 12345 extra\n",
        ] {
            assert!(sanitize_netlink_sockets(malformed).is_empty());
            assert_refused_without_bytes("/proc/net/netlink", "netlink", malformed);
        }
    }

    /// Rows one step from an accepted `sk` are refused by name: the 7.4-rc3
    /// literal is exactly `0`, and the v7.1.3 address exactly 16 digits.
    #[test]
    fn netlink_sockets_refuse_near_miss_rows_by_name() {
        for row in [
            "1 4 10 00000001 0 0 0 2 0 12345",
            "00 4 10 00000001 0 0 0 2 0 12345",
        ] {
            let table = format!("sk Eth Pid Groups Rmem Wmem Dump Locks Drops Inode\n{row}\n");
            assert!(
                sanitize_netlink_sockets(table.as_bytes()).is_empty(),
                "{row}"
            );
            assert_refused_without_bytes("/proc/net/netlink", "netlink", table.as_bytes());
        }
    }

    #[test]
    fn irq_per_cpu_count_hides_host_interrupt_totals() {
        assert_eq!(
            sanitize_irq_per_cpu_count(b"0,17,0,983421,0\n"),
            b"0,0,0,0,0\n"
        );
        assert_eq!(sanitize_irq_per_cpu_count(b"42,0"), b"0,0");
    }

    #[test]
    fn irq_per_cpu_count_leaves_unknown_formats_untouched() {
        for contents in [
            b"".as_slice(),
            b"1,,2\n".as_slice(),
            b"1,2,three\n".as_slice(),
            b"1,2\n3,4\n".as_slice(),
        ] {
            assert_eq!(sanitize_irq_per_cpu_count(contents), contents);
        }
    }

    #[test]
    fn block_inflight_hides_host_queue_depths() {
        assert_eq!(sanitize_block_inflight(b"      24        3\n"), b"0 0\n");
        assert_eq!(sanitize_block_inflight(b"0 7"), b"0 0");
    }

    #[test]
    fn block_inflight_leaves_unknown_formats_untouched() {
        let malformed = b"reads writes\n";
        assert_eq!(sanitize_block_inflight(malformed), malformed);

        let extra_field = b"1 2 3\n";
        assert_eq!(sanitize_block_inflight(extra_field), extra_field);

        let extra_row = b"1 2\n3 4\n";
        assert_eq!(sanitize_block_inflight(extra_row), extra_row);
    }

    /// The sysctls Detcore renders fault on a short copy; its `seq_file`
    /// files and the files whose bytes come from the kernel do not.
    #[test]
    fn rendered_sysctls_fault_on_a_short_copy() {
        let faults = |path: &str| {
            ProcfsFile::from_path(Path::new(path))
                .unwrap()
                .faults_on_a_short_copy()
        };
        for path in [
            "/proc/sys/kernel/random/uuid",
            "/proc/sys/kernel/pty/nr",
            "/proc/sys/kernel/pid_max",
            "/proc/sys/kernel/random/boot_id",
            "/proc/sys/kernel/osrelease",
        ] {
            assert!(faults(path), "{path}");
        }
        for path in ["/proc/version", "/proc/cmdline", "/proc/self/status"] {
            assert!(!faults(path), "{path}");
        }
    }

    #[test]
    fn snapshot_supports_partial_reads() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/status")).unwrap();
        file.initialize(
            b"voluntary_ctxt_switches:\t12\n".to_vec(),
            ProcfsSnapshotContext {
                virtual_uptime: crate::syscalls::sysinfo::VirtualUptime {
                    offset_seconds: 120,
                    elapsed_ticks: 0,
                },
                virtual_pid: 3,
                virtual_ppid: 1,
                ..ProcfsSnapshotContext::default()
            },
        );
        assert_eq!(file.take(5).unwrap(), b"volun");
        assert_eq!(file.take(128).unwrap(), b"tary_ctxt_switches:\t0\n");
        assert!(file.take(1).unwrap().is_empty());
    }

    #[test]
    fn snapshot_supports_positional_reads_and_rewinds() {
        // A `seq_file` file, which serves reads at any position.
        let mut file = ProcfsFile::from_path(Path::new("/proc/version")).unwrap();
        file.initialize(
            Vec::new(),
            ProcfsSnapshotContext {
                virtual_pid: 1,
                ..ProcfsSnapshotContext::default()
            },
        );

        assert_eq!(file.take(2).unwrap(), b"Li");
        assert_eq!(file.take_at(4, 1).unwrap(), b"x");
        assert_eq!(file.position().0, 2, "pread must not move the cursor");
        file.set_offset(0);
        assert_eq!(
            file.take(128).unwrap(),
            FixedProcfsFile::Version.contents(&crate::machine::MachineDescription::default())
        );
    }

    /// Two-sided coverage for the #1558 fix-forward, counted on both sides.
    ///
    /// POSITIVE: every spelling that names the SAME kernel object classifies as
    /// ModuleRefcnt for the same module. NEGATIVE: shapes that are not that
    /// object are refused. The pathname the guest typed is a proxy; the opened
    /// object is the authority, so `handle_openat` resolves `/proc/<pid>/fd/<fd>`
    /// before calling `from_path` -- these cases pin the classifier that sits
    /// under that resolution.
    #[test]
    fn module_refcnt_classification_is_two_sided_over_path_shapes() {
        // POSITIVE: absolute, and the lexically-equivalent spellings a resolved
        // AT_FDCWD or dirfd open collapses to.
        let accepted = [
            "/sys/module/kvm/refcnt",
            "/sys/module/./kvm/refcnt",
            "/sys/module/kvm/../kvm/refcnt",
            "/sys/module/nvme/refcnt",
        ];
        let mut accepted_count = 0;
        for path in accepted {
            let kind = ProcfsFile::from_path(Path::new(path))
                .unwrap_or_else(|| panic!("{path} names a module refcnt object"))
                .kind;
            let expected = if path.contains("nvme") { "nvme" } else { "kvm" };
            assert_eq!(
                kind,
                ProcfsKind::ModuleRefcnt(expected.to_owned()),
                "{path} must classify as {expected}'s refcnt"
            );
            accepted_count += 1;
        }
        assert_eq!(
            accepted_count, 4,
            "all four accepted spellings were checked"
        );

        // NEGATIVE: not this object. An UNRESOLVED relative spelling is included
        // deliberately -- the classifier must NOT guess at it; correctness comes
        // from resolving before classification, not from pattern-matching a
        // relative path.
        let refused = [
            "refcnt",
            "kvm/refcnt",
            "sys/module/kvm/refcnt",
            "/sys/module/kvm/coresize",
            "/sys/module/refcnt",
            "/sys/module/kvm/holders/refcnt",
            "/sys/module//refcnt",
            "/sys/modulefoo/kvm/refcnt",
        ];
        let mut refused_count = 0;
        for path in refused {
            assert!(
                !matches!(
                    ProcfsFile::from_path(Path::new(path)).map(|file| file.kind),
                    Some(ProcfsKind::ModuleRefcnt(_))
                ),
                "{path} must not be classified as a module refcnt"
            );
            refused_count += 1;
        }
        assert_eq!(refused_count, 8, "all eight refused shapes were checked");
    }

    /// CROSS-SURFACE: the two module surfaces must agree. #1558 emitted a hard
    /// 0 in `/sys/module/<name>/refcnt` while `/proc/modules` published a
    /// nonzero use count. `/proc/modules` now publishes no module, so no module
    /// is held and every sysfs refcnt must be 0, never a host-derived count.
    #[test]
    fn sysfs_refcnt_agrees_with_proc_modules_use_count() {
        // `/proc/modules` lists no module, so nothing holds any module:
        // every refcnt is 0.
        assert!(
            FixedProcfsFile::Modules
                .contents(&crate::machine::MachineDescription::default())
                .is_empty()
        );
        for module in ["kvm_amd", "kvm", "llc"] {
            assert_eq!(sanitize_module_refcnt(b"999\n", module), b"0\n");
        }
        assert_eq!(sanitize_module_refcnt(b"7\n", "kvm_amd"), b"0\n");
        assert_eq!(sanitize_module_refcnt(b"12", "kvm_amd"), b"0");
        assert_eq!(sanitize_module_refcnt(b"9", "llc"), b"0");
        // Malformed contents still pass through untouched (fail open, unchanged).
        assert_eq!(
            sanitize_module_refcnt(b"not-a-count\n", "kvm"),
            b"not-a-count\n"
        );
        assert!(sanitize_module_refcnt(b"", "kvm").is_empty());
    }

    /// ROUND-2 REGRESSION GUARD for the scoped fd-resolution fallback.
    ///
    /// The first version of this fix resolved EVERY open through
    /// `/proc/<pid>/fd/<fd>`, which silently reclassified the spelling-defined
    /// kinds: `/proc/self/stat` resolves to `/proc/<pid>/stat`, a DIFFERENT
    /// kind with a different sanitizer, and the `thread-self` aliases resolve
    /// away entirely. The call site now classifies the spelling first and only
    /// consults the resolved path when the spelling yields nothing, so the
    /// fallback is MONOTONE.
    ///
    /// This test pins both halves of that property at the classifier level:
    /// the spelling-defined kinds keep their own classification (so resolution
    /// must never be consulted for them), and the AT_FDCWD/alias shapes have
    /// none (so resolution is the only thing that can classify them).
    #[test]
    fn spelling_defined_kinds_classify_without_resolution() {
        // REGRESSION GUARD: each of these classifies from the SPELLING. If any
        // stopped classifying, the call site would fall through to the resolved
        // numeric path and silently change the sanitizer applied.
        let spelling_defined = [
            ("/proc/self/stat", ProcfsKind::Stat),
            ("/proc/self/status", ProcfsKind::Status),
            ("/proc/thread-self/stat", ProcfsKind::ThreadStat),
            ("/proc/thread-self/status", ProcfsKind::ThreadStatus),
            ("/proc/self/statm", ProcfsKind::Statm),
            ("/proc/thread-self/statm", ProcfsKind::Statm),
            ("/proc/self/mountinfo", ProcfsKind::Mountinfo),
        ];
        let mut guarded = 0;
        for (path, expected) in spelling_defined {
            let kind = ProcfsFile::from_path(Path::new(path))
                .unwrap_or_else(|| panic!("{path} must classify from its spelling alone"))
                .kind;
            assert_eq!(kind, expected, "{path} must keep its spelling-defined kind");
            guarded += 1;
        }
        assert_eq!(guarded, 7, "all seven spelling-defined kinds were guarded");

        // And the numeric form these would resolve TO is a DIFFERENT answer --
        // which is exactly why unconditional resolution was a regression.
        let numeric = ProcfsFile::from_path(Path::new("/proc/1234/stat"))
            .expect("numeric process stat still classifies")
            .kind;
        assert_ne!(
            numeric,
            ProcfsKind::Stat,
            "/proc/<pid>/stat is a different kind from /proc/self/stat; \
             resolving the latter into the former is the regression this guards"
        );

        // POSITIVE (the gap the fallback exists to close): the AT_FDCWD/alias
        // spellings classify as NOTHING on their own, so the resolved path is
        // the only thing that can classify them -- and it does.
        let mut unresolved = 0;
        for path in ["refcnt", "kvm/refcnt", "sys/module/kvm/refcnt"] {
            assert!(
                ProcfsFile::from_path(Path::new(path)).is_none(),
                "{path} must not classify lexically; only resolution can"
            );
            unresolved += 1;
        }
        assert_eq!(unresolved, 3, "all three relative spellings were checked");
        assert_eq!(
            ProcfsFile::from_path(Path::new("/sys/module/kvm/refcnt"))
                .expect("the resolved form classifies")
                .kind,
            ProcfsKind::ModuleRefcnt("kvm".to_owned()),
            "resolution turns the unclassifiable spelling into the real kind"
        );
    }
    /// A process's cgroup reads as a cgroup namespace rooted at it shows it:
    /// the host's path, which names whatever launched Hermit, becomes `/` on
    /// every line, cgroup v1 or v2 (https://github.com/rrnewton/hermit/issues/4378).
    #[test]
    fn a_process_cgroup_reads_as_the_root_cgroup() {
        assert_eq!(
            sanitize_process_cgroup(
                b"0::/user.slice/user-1.slice/app.slice/safehermit-20261015T004318Z-183710.service\n"
            ),
            b"0::/\n"
        );
        assert_eq!(
            sanitize_process_cgroup(
                b"12:pids:/user.slice\n11:cpu,cpuacct:/user.slice/x\n0::/a/b\n"
            ),
            b"12:pids:/\n11:cpu,cpuacct:/\n0::/\n"
        );
        assert_eq!(
            sanitize_process_cgroup(b"not a cgroup line"),
            b"not a cgroup line"
        );
        // A directory name that is not UTF-8 is replaced too.
        assert_eq!(
            sanitize_process_cgroup(b"0::/user.slice/\xff\xfe.scope\n"),
            b"0::/\n"
        );
    }

    /// A process's cgroup file is named, for rendering, by the task its path
    /// names: `self` and `thread-self` bind to the caller's numbers at the
    /// lookup, a number names itself, and a number Linux's `name_to_int`
    /// refuses names no task. Every spelling of one task's file has one path,
    /// the one its descriptor link shows, and so one inode; a thread's
    /// `task/<tid>` file is another file.
    #[test]
    fn a_process_cgroup_is_rendered_for_the_task_its_path_names() {
        let bound = |spelling: &str| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some("cgroup"), "{spelling}");
            // `ONE("cgroup")`: `seq_read` without `read_iter`.
            assert!(!file.has_read_iter(), "{spelling}");
            file.bind_task(3, 5);
            file.rendered_path(RenderedFiles::WITHOUT_CPUINFO)
        };
        for (spelling, path) in [
            ("/proc/self/cgroup", Some("/proc/3/cgroup")),
            ("/proc/3/cgroup", Some("/proc/3/cgroup")),
            ("/proc/7/cgroup", Some("/proc/7/cgroup")),
            ("/proc/thread-self/cgroup", Some("/proc/3/task/5/cgroup")),
            ("/proc/self/task/5/cgroup", Some("/proc/3/task/5/cgroup")),
            ("/proc/3/task/5/cgroup", Some("/proc/3/task/5/cgroup")),
            ("/proc/7/task/9/cgroup", Some("/proc/7/task/9/cgroup")),
            ("/proc/self/./cgroup", Some("/proc/3/cgroup")),
            ("/proc/03/cgroup", None),
            ("/proc/3/task/05/cgroup", None),
            ("/proc/99999999999/cgroup", None),
        ] {
            assert_eq!(bound(spelling), path.map(Path::new), "{spelling}");
        }
        // Before the caller's spellings are bound there is no path.
        let unbound = ProcfsFile::from_path(Path::new("/proc/self/cgroup")).unwrap();
        assert_eq!(unbound.rendered_path(RenderedFiles::ALL), None);
        assert_eq!(unbound.bound_task(), None);
        // `thread-self` has no `task` below it, and other names are not the
        // file.
        assert!(ProcfsFile::from_path(Path::new("/proc/thread-self/task/5/cgroup")).is_none());
        assert!(ProcfsFile::from_path(Path::new("/proc/self/cgroups")).is_none());
        // The two tables of per-process files agree.
        assert_eq!(
            ProcfsFile::PER_PROCESS_KINDS.map(|(_, name)| name),
            ProcfsFile::PER_PROCESS_NAMES
        );
        // One interned path per task.
        let first = bound("/proc/self/cgroup").unwrap();
        let second = bound("/proc/3/cgroup").unwrap();
        assert!(std::ptr::eq(first, second));
        assert!(rendered_path_is_per_process(first));
        assert!(!rendered_path_is_per_process(Path::new("/proc/stat")));
        assert!(!rendered_path_is_per_process(Path::new(
            "/proc/sys/kernel/pty/nr"
        )));
    }

    /// The bytes are the root cgroup of the cgroup v2 hierarchy, rendered
    /// with no kernel object; a file the kernel opened (under record and
    /// replay, after `chroot`) keeps being served from the kernel's bytes,
    /// sanitized, even where its path names a task by number.
    #[test]
    fn a_rendered_process_cgroup_is_the_root_cgroup_and_only_once_opened_so() {
        let kernel_opened = ProcfsFile::from_path(Path::new("/proc/3/cgroup")).unwrap();
        assert_eq!(
            kernel_opened.rendered_path(RenderedFiles::ALL),
            Some(Path::new("/proc/3/cgroup"))
        );
        assert_eq!(kernel_opened.served_rendered_path(RenderedFiles::ALL), None);
        assert_eq!(kernel_opened.opened_path(), None);
        let mut rendered = kernel_opened.into_rendered();
        assert_eq!(
            rendered.served_rendered_path(RenderedFiles::WITHOUT_CPUINFO),
            Some(Path::new("/proc/3/cgroup"))
        );
        assert_eq!(rendered.opened_path(), Some(Path::new("/proc/3/cgroup")));
        let template = rendered.rendering_template().to_vec();
        rendered.initialize(template, ProcfsSnapshotContext::default());
        assert_eq!(rendered.rendered_snapshot(), Some(&b"0::/\n"[..]));
        assert!(rendered.seeks_only_from_start_or_position());
        // A system-wide file is served from its rendering whichever opened it.
        let stat = ProcfsFile::from_path(Path::new("/proc/stat")).unwrap();
        assert_eq!(
            stat.served_rendered_path(RenderedFiles::ALL),
            Some(Path::new("/proc/stat"))
        );
    }

    /// A placeholder's name carries a per-process file's task by number and
    /// identity, as Detcore names every one it makes, and is read back as the
    /// same file of the same task; a name with `self`, or without the task's
    /// identity, names no file Detcore made.
    #[test]
    fn a_process_cgroup_placeholder_names_its_task() {
        let file = |spelling: &str, incarnation| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.bind_task(3, 5);
            file.set_task_incarnation(incarnation);
            file.into_rendered().opened_path().unwrap()
        };
        let process = file(
            "/proc/self/cgroup",
            TaskIncarnation {
                process: 1,
                thread: None,
            },
        );
        let name = placeholder_name(process, b"");
        assert_eq!(name, "hermit-procfs:/proc/3/cgroup#1@");
        let link = format!("/memfd:{name} (deleted)");
        let (path, snapshot) =
            placeholder_link(link.as_bytes(), RenderedFiles::WITHOUT_CPUINFO).unwrap();
        assert!(
            std::ptr::eq(path, process),
            "the same file of the same task"
        );
        assert!(snapshot.is_empty());
        let thread = file(
            "/proc/thread-self/cgroup",
            TaskIncarnation {
                process: 1,
                thread: Some(2),
            },
        );
        let name = placeholder_name(thread, b"");
        assert_eq!(name, "hermit-procfs:/proc/3/task/5/cgroup#1.2@");
        let read = placeholder_link_path(
            format!("/memfd:{name} (deleted)").as_bytes(),
            RenderedFiles::ALL,
        )
        .unwrap();
        assert!(std::ptr::eq(read, thread));
        for forged in [
            "hermit-procfs:/proc/self/cgroup#1@",
            "hermit-procfs:/proc/3/cgroup@",
            "hermit-procfs:/proc/3/cgroup#1.2@",
            "hermit-procfs:/proc/3/task/5/cgroup#1@",
            "hermit-procfs:/proc/3/cgroup#x@",
            "hermit-procfs:/proc/stat#1@",
            "hermit-procfs:/proc/3/cgroup#256@",
            "hermit-procfs:/proc/3/task/5/cgroup#1.256@",
        ] {
            assert_eq!(
                placeholder_link_path(
                    format!("/memfd:{forged} (deleted)").as_bytes(),
                    RenderedFiles::ALL
                ),
                None,
                "{forged}"
            );
        }
    }

    /// A process's `auxv` is a per-process file Detcore renders from its own
    /// record, never from the kernel: a descriptor the kernel opened stays
    /// unclassified. Linux snapshots it at the open (`auxv_open` pins the
    /// memory map), so no read looks for the task again, and it is a plain
    /// file, not a `seq_file`, read through `read`, not `read_iter`. Its
    /// placeholder's name carries nothing: the snapshot stays with the open
    /// file description.
    #[test]
    fn a_process_auxv_is_pinned_at_its_open() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/auxv")).unwrap();
        assert_eq!(file.per_process_name(), Some("auxv"));
        assert!(file.is_process_auxv());
        assert!(!file.kernel_served());
        assert!(!file.shows_at_read());
        assert!(!file.snapshot_at_first_read());
        assert!(!file.has_read_iter());
        assert!(!file.seeks_only_from_start_or_position());
        file.bind_task(3, 5);
        file.set_task_incarnation(TaskIncarnation {
            process: 1,
            thread: None,
        });
        let rendered = file.into_rendered();
        assert!(!rendered.snapshot_is_rerendered());
        let path = rendered.opened_path().unwrap();
        assert_eq!(path, Path::new("/proc/3/auxv"));
        assert!(rendered_path_is_per_process(path));
        assert!(!rendered_path_is_seq_file(path));
        // A placeholder's name carries no `auxv` snapshot (it would not fit
        // a memfd name): the snapshot stays with the open file description.
        let name = placeholder_name(path, b"");
        assert_eq!(name, "hermit-procfs:/proc/3/auxv#1@");
        let (read, snapshot) = placeholder_link(
            format!("/memfd:{name} (deleted)").as_bytes(),
            RenderedFiles::WITHOUT_CPUINFO,
        )
        .unwrap();
        assert!(std::ptr::eq(read, path), "the same file of the same task");
        assert!(snapshot.is_empty());
        let rebuilt = ProcfsFile::from_rendered_path(read)
            .unwrap()
            .into_rendered();
        assert_eq!(rebuilt.rendered_snapshot(), None);
        assert!(rebuilt.rendering_template().is_empty());
        // A process's `cgroup` is shown at its reads.
        let cgroup = ProcfsFile::from_path(Path::new("/proc/self/cgroup")).unwrap();
        assert!(cgroup.kernel_served());
        assert!(cgroup.shows_at_read());
    }

    /// The auxiliary vector on a new image's initial stack: past `argc`, its
    /// arguments and their NULL, and the environment and its NULL, the pairs
    /// through `AT_NULL`, which the file includes. A stack whose words cannot
    /// be read, with an implausible `argc`, with no `AT_NULL` within Linux's
    /// `saved_auxv`, or whose vector has no `AT_PAGESZ` (a walk from a stack
    /// pointer that was not the image's first, as DBT's post-exec gave one),
    /// gives nothing.
    #[test]
    fn the_initial_stack_auxv_is_the_pairs_through_at_null() {
        let stack = 0x7ffe_0000_u64;
        let words = |values: &[u64]| {
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (stack + 8 * index as u64, *value))
                .collect::<std::collections::BTreeMap<u64, u64>>()
        };
        let read = |memory: &std::collections::BTreeMap<u64, u64>| {
            let memory = memory.clone();
            move |at: u64| memory.get(&at).copied()
        };
        // argc 2, two arguments, NULL, one environment entry, NULL, then
        // AT_PAGESZ 4096, AT_RANDOM, AT_NULL.
        let memory = words(&[
            2,
            0x1000,
            0x1008,
            0,
            0x1010,
            0,
            libc::AT_PAGESZ,
            4096,
            libc::AT_RANDOM,
            0x2000,
            libc::AT_NULL,
            0,
            0xdead,
        ]);
        let expected: Vec<u8> = [
            libc::AT_PAGESZ,
            4096,
            libc::AT_RANDOM,
            0x2000,
            libc::AT_NULL,
            0,
        ]
        .iter()
        .flat_map(|word| word.to_ne_bytes())
        .collect();
        assert_eq!(initial_stack_auxv(stack, read(&memory)), Some(expected));
        // No arguments and no environment: the vector follows two NULLs.
        let empty = words(&[0, 0, 0, libc::AT_PAGESZ, 4096, libc::AT_NULL, 0]);
        assert_eq!(
            initial_stack_auxv(stack, read(&empty)).map(|bytes| bytes.len()),
            Some(32),
            "AT_PAGESZ and AT_NULL"
        );
        // AT_NULL alone, as a walk from a stack pointer deep in the image's
        // stack found it under DBT (16 bytes where the vector had 368): no
        // AT_PAGESZ, so refused.
        let lone = words(&[0, 0, 0, libc::AT_NULL, 0]);
        assert_eq!(initial_stack_auxv(stack, read(&lone)), None);
        // An unreadable word.
        let short = words(&[0, 0, 0, libc::AT_PAGESZ, 4096]);
        assert_eq!(initial_stack_auxv(stack, read(&short)), None);
        // An implausible argc.
        let huge = words(&[1 << 21, 0, 0, libc::AT_PAGESZ, 4096, libc::AT_NULL, 0]);
        assert_eq!(initial_stack_auxv(stack, read(&huge)), None);
        // No AT_NULL within MAX_AUXV_BYTES.
        let mut endless = vec![0, 0, 0];
        endless.extend(std::iter::repeat_n([libc::AT_PAGESZ, 4096], 30).flatten());
        endless.extend([libc::AT_NULL, 0]);
        assert_eq!(initial_stack_auxv(stack, read(&words(&endless))), None);
        // Exactly MAX_AUXV_BYTES, the last pair AT_NULL.
        let mut full = vec![0, 0, 0];
        full.extend(std::iter::repeat_n([libc::AT_PAGESZ, 4096], 25).flatten());
        full.extend([libc::AT_NULL, 0]);
        assert_eq!(
            initial_stack_auxv(stack, read(&words(&full))).map(|bytes| bytes.len()),
            Some(MAX_AUXV_BYTES)
        );
    }

    /// A process's `cmdline` is a per-process file Detcore renders, by every
    /// spelling of a task's directory, and `/proc/cmdline` (the kernel's
    /// command line) is not one. Like `auxv` it is a plain file read through
    /// `read`, with no `show` method, and a descriptor the kernel opened stays
    /// unclassified; unlike `auxv`, a rendered one takes no snapshot: every
    /// read reads the process's memory, as `get_mm_cmdline` does.
    #[test]
    fn a_process_cmdline_is_rendered_at_every_read() {
        for spelling in [
            "/proc/self/cmdline",
            "/proc/thread-self/cmdline",
            "/proc/7/cmdline",
            "/proc/7/task/8/cmdline",
            "/proc/self/task/8/cmdline",
        ] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some("cmdline"), "{spelling}");
            assert!(file.is_process_cmdline(), "{spelling}");
            assert!(!file.kernel_served(), "{spelling}");
            assert!(!file.shows_at_read(), "{spelling}");
            assert!(!file.snapshot_at_first_read(), "{spelling}");
            assert!(!file.has_read_iter(), "{spelling}");
            assert!(!file.seeks_only_from_start_or_position(), "{spelling}");
            assert!(!file.faults_on_a_short_copy(), "{spelling}");
            // Not rendered: a kernel-opened descriptor reads the kernel.
            assert!(!file.reads_memory_at_every_read(), "{spelling}");
        }
        assert!(
            ProcfsFile::from_path(Path::new("/proc/cmdline"))
                .is_none_or(|file| file.per_process_name().is_none())
        );
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/cmdline")).unwrap();
        file.bind_task(3, 5);
        file.set_task_incarnation(TaskIncarnation {
            process: 1,
            thread: None,
        });
        let rendered = file.into_rendered();
        let path = rendered.opened_path().unwrap();
        assert_eq!(path, Path::new("/proc/3/cmdline"));
        assert!(!rendered_path_is_seq_file(path));
        assert!(rendered.rendering_template().is_empty());
        assert!(rendered.reads_memory_at_every_read());
        // No snapshot is ever taken: every read reads memory.
        assert_eq!(rendered.rendered_snapshot(), None);
        // The name came after the others, so they keep their inode numbers.
        assert_eq!(ProcfsFile::PER_PROCESS_NAMES[4], "cmdline");
    }

    /// A process's `stat` is a per-process file Detcore renders (package K
    /// slice D4c-1), by every spelling of a task's directory, appended after
    /// `cmdline` so the other files keep their inode numbers. It is a
    /// `single_open` seq file whose `show` runs at a read, like `cgroup`. A
    /// `stat` the kernel opened is classified and sanitized as before.
    /// `/proc/stat` is neither, and `/proc/self/statm` is a per-process file
    /// of its own (`comm`, named after `stat`, is the next test's).
    #[test]
    fn a_process_stat_is_a_rendered_per_process_seq_file() {
        assert_eq!(ProcfsFile::PER_PROCESS_NAMES[5], "stat");
        for spelling in [
            "/proc/self/stat",
            "/proc/thread-self/stat",
            "/proc/7/stat",
            "/proc/7/task/8/stat",
            "/proc/self/task/8/stat",
        ] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some("stat"), "{spelling}");
            assert!(file.is_task_stat(), "{spelling}");
            assert!(file.kernel_served(), "{spelling}");
            assert!(file.shows_at_read(), "{spelling}");
            assert!(file.snapshot_at_first_read(), "{spelling}");
            // `seq_read` without `read_iter` (`proc_single_file_operations`).
            assert!(!file.has_read_iter(), "{spelling}");
            // Not rendered: a kernel-opened descriptor keeps its sanitizer.
            assert!(!file.renders_task_record(), "{spelling}");
        }
        for other in ["/proc/stat", "/proc/self/stat/x"] {
            assert!(
                ProcfsFile::from_path(Path::new(other))
                    .is_none_or(|file| file.per_process_name().is_none()),
                "{other}"
            );
        }
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/statm"))
                .unwrap()
                .per_process_name(),
            Some("statm")
        );
        for (spelling, path) in [
            ("/proc/self/stat", "/proc/3/stat"),
            ("/proc/thread-self/stat", "/proc/3/task/5/stat"),
            ("/proc/3/task/5/stat", "/proc/3/task/5/stat"),
        ] {
            let rendered = bound_rendered_stat(spelling);
            assert_eq!(rendered.opened_path(), Some(Path::new(path)), "{spelling}");
            assert!(rendered_path_is_seq_file(Path::new(path)), "{spelling}");
            assert!(rendered.rendering_template().is_empty(), "{spelling}");
            assert!(rendered.renders_task_record(), "{spelling}");
        }
    }

    fn bound_rendered_stat(spelling: &str) -> ProcfsFile {
        let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
        file.bind_task(3, 5);
        file.set_task_incarnation(TaskIncarnation {
            process: 1,
            thread: file.bound_task().unwrap().thread.map(|_| 1),
        });
        file.into_rendered()
    }

    /// A task's `comm` is a per-process file Detcore renders (package K slice
    /// A+), by every spelling of a task's directory, named seventh, after
    /// every file that was there before it, so that each keeps its inode
    /// number. Linux opens it with `single_open`
    /// (`comm_open`) and serves it with `seq_read` and `seq_lseek`, so it is
    /// a seq file whose `show` runs at a read, rendered and positioned as a
    /// rendered `stat` is. A `comm` the kernel opened is never classified
    /// (not `kernel_served`): it keeps the kernel's bytes, as before.
    #[test]
    fn a_task_comm_is_a_rendered_per_process_seq_file_only_when_rendered() {
        assert_eq!(ProcfsFile::PER_PROCESS_NAMES[6], "comm");
        for spelling in [
            "/proc/self/comm",
            "/proc/thread-self/comm",
            "/proc/7/comm",
            "/proc/7/task/8/comm",
            "/proc/self/task/8/comm",
        ] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some("comm"), "{spelling}");
            assert!(file.is_task_comm(), "{spelling}");
            assert!(!file.is_task_stat(), "{spelling}");
            assert!(!file.kernel_served(), "{spelling}");
            assert!(file.shows_at_read(), "{spelling}");
            assert!(file.snapshot_at_first_read(), "{spelling}");
            // `seq_read` without `read_iter` (`proc_pid_set_comm_operations`).
            assert!(!file.has_read_iter(), "{spelling}");
            assert!(!file.renders_task_record(), "{spelling}");
        }
        for other in [
            "/proc/comm",
            "/proc/self/comm/x",
            "/proc/thread-self/task/8/comm",
            "/proc/7/task/self/comm",
            "/proc/7/task/8/comm/x",
        ] {
            assert!(
                ProcfsFile::from_path(Path::new(other))
                    .is_none_or(|file| file.per_process_name().is_none()),
                "{other}"
            );
        }
        for (spelling, path) in [
            ("/proc/self/comm", "/proc/3/comm"),
            ("/proc/thread-self/comm", "/proc/3/task/5/comm"),
            ("/proc/3/task/5/comm", "/proc/3/task/5/comm"),
        ] {
            let rendered = bound_rendered_stat(spelling);
            assert_eq!(rendered.opened_path(), Some(Path::new(path)), "{spelling}");
            assert!(rendered_path_is_seq_file(Path::new(path)), "{spelling}");
            assert!(rendered.rendering_template().is_empty(), "{spelling}");
            assert!(rendered.renders_task_record(), "{spelling}");
        }
    }

    /// A rendered `comm`'s snapshot is the task's name in the record the
    /// caller looked up, and a newline (`comm_show`); a rename the caller
    /// looks up for a later read at 0 renders again, while a sequential read
    /// keeps the buffered name, as `seq_read_iter` does.
    #[test]
    fn a_rendered_comm_snapshot_is_the_recorded_name_and_follows_seq_file() {
        let named = |name: &[u8]| task_stat::TaskStat {
            comm: task_stat::TaskComm::new(name),
            ..stat_record(1)
        };
        let render = |file: &mut ProcfsFile, position, name: &[u8]| {
            file.initialize(
                Vec::new(),
                ProcfsSnapshotContext {
                    task_stat: Some(named(name)),
                    ..ProcfsSnapshotContext::default()
                },
            );
            file.note_task_record_rendered(position, true);
        };
        let mut comm = bound_rendered_stat("/proc/self/comm");
        comm.drop_stale_task_snapshot(0);
        assert!(comm.needs_snapshot());
        render(&mut comm, 0, b"probe");
        assert_eq!(
            comm.rendered_snapshot(),
            Some(
                &b"probe
"[..]
            )
        );
        comm.commit_read(0, 2);
        // A sequential read continues the buffered name.
        comm.drop_stale_task_snapshot(2);
        assert!(!comm.needs_snapshot());
        // A pread at 0 after a rename renders the new name.
        comm.drop_stale_task_snapshot(0);
        assert!(comm.needs_snapshot());
        render(&mut comm, 0, b"0123456789abcdefghij");
        assert_eq!(comm.rendered_snapshot(), Some(&b"0123456789abcde\n"[..]));
        // A seek elsewhere renders at the seek; to 0, at the next read.
        assert!(comm.seek_task_record(3));
        assert!(comm.needs_snapshot());
        render(&mut comm, 3, b"a)b\n\\c");
        assert_eq!(comm.rendered_snapshot(), Some(&b"a)b\n\\c\n"[..]));
        assert!(!comm.seek_task_record(0));
        assert!(comm.needs_snapshot());
        // A rendered `stat` of the same task still renders its 52 fields.
        let mut stat = bound_rendered_stat("/proc/self/stat");
        stat.drop_stale_task_snapshot(0);
        render(&mut stat, 0, b"probe");
        assert_eq!(
            stat.rendered_snapshot(),
            Some(&task_stat::render_stat(&named(b"probe"))[..])
        );
    }

    fn stat_record(num_threads: i32) -> task_stat::TaskStat {
        task_stat::TaskStat {
            pid: 3,
            comm: task_stat::TaskComm::new(b"probe"),
            facts: task_stat::TaskStatFacts {
                comm: Some(task_stat::TaskComm::new(b"probe")),
                leads: true,
                process_exit_signal: libc::SIGCHLD,
                num_threads,
                process: Some(3),
                ..Default::default()
            },
            reader_is_task: true,
            ppid: 1,
            rsslim: task_stat::RLIM_INFINITY,
            processor: 0,
            cpu: task_stat::TaskCpuTimes::default(),
            permitted: true,
            start_ticks: 0,
        }
    }

    /// A rendered `stat` snapshot is rendered from the task's facts the
    /// caller looked up, whatever the template held; a `stat` the kernel
    /// opened is still the kernel's line, sanitized.
    #[test]
    fn a_rendered_stat_snapshot_is_the_tasks_record() {
        let record = stat_record(1);
        let context = || ProcfsSnapshotContext {
            task_stat: Some(record),
            ..ProcfsSnapshotContext::default()
        };
        let mut stat = bound_rendered_stat("/proc/self/stat");
        stat.initialize(Vec::new(), context());
        assert_eq!(
            stat.rendered_snapshot(),
            Some(&task_stat::render_stat(&record)[..])
        );
        // The kernel's own file of another process, sanitized as before.
        let mut kernel = ProcfsFile::from_path(Path::new("/proc/9/stat")).unwrap();
        let line = b"9 (other) R 1 9 9 34816 9 4194304 1 2 3 4 5 6 7 8 20 0 1 0 99 4096 7 \
            18446744073709551615 1 2 3 4 5 6 7 8 9 0 0 0 17 3 0 0 0 0 0 1 2 3 4 5 6 7 0\n";
        kernel.initialize(line.to_vec(), context());
        let sanitized = String::from_utf8(kernel.contents.clone().unwrap()).unwrap();
        assert!(
            sanitized.starts_with("9 (other) S 1 9 9 34816 9 4194304 0 "),
            "{sanitized}"
        );
    }

    /// A rendered `stat` follows Linux's seq_file positions: a read that
    /// continues the sequence keeps the buffered record; a read at 0, a read
    /// elsewhere (a `pread`, or a `read` after a `pread` moved the sequence)
    /// renders it anew (`seq_read_iter`); a seek elsewhere renders it at the
    /// seek, except to 0, where the next read renders (`seq_lseek`'s
    /// `traverse`). A kernel-opened file keeps its snapshot.
    #[test]
    fn a_rendered_stat_renders_again_where_linux_traverses() {
        let mut stat = bound_rendered_stat("/proc/self/stat");
        let render = |stat: &mut ProcfsFile, position, threads| {
            stat.initialize(
                Vec::new(),
                ProcfsSnapshotContext {
                    task_stat: Some(stat_record(threads)),
                    ..ProcfsSnapshotContext::default()
                },
            );
            stat.note_task_record_rendered(position, true);
        };
        // The first read at 0 renders; it copies 4 bytes.
        stat.drop_stale_task_snapshot(0);
        assert!(stat.needs_snapshot());
        render(&mut stat, 0, 1);
        stat.commit_read(0, 4);
        // A sequential read continues the buffered record.
        stat.drop_stale_task_snapshot(4);
        assert!(!stat.needs_snapshot());
        // A pread at 0 renders again, and leaves the sequence after its bytes.
        stat.drop_stale_task_snapshot(0);
        assert!(stat.needs_snapshot());
        render(&mut stat, 0, 2);
        stat.note_read_end(10);
        // A pread that continues it keeps the buffer.
        stat.drop_stale_task_snapshot(10);
        assert!(!stat.needs_snapshot());
        // A read at the file position (4), not where the pread left it,
        // renders again.
        stat.drop_stale_task_snapshot(4);
        assert!(stat.needs_snapshot());
        render(&mut stat, 4, 3);
        stat.commit_read(4, 2);
        // A seek to where the sequence is keeps it; a seek elsewhere renders
        // at the seek.
        assert!(!stat.seek_task_record(6));
        assert!(!stat.needs_snapshot());
        assert!(stat.seek_task_record(9));
        assert!(stat.needs_snapshot());
        render(&mut stat, 9, 4);
        // After that seek the sequence is at 9: a read there keeps it.
        stat.drop_stale_task_snapshot(9);
        assert!(!stat.needs_snapshot());
        // A seek to 0 renders nothing; the read at 0 does.
        assert!(!stat.seek_task_record(0));
        assert!(stat.needs_snapshot());
        // A kernel-opened stat runs its show again at a read elsewhere too:
        // its next read takes a new capture of the kernel's file.
        let mut kernel = ProcfsFile::from_path(Path::new("/proc/9/stat")).unwrap();
        kernel.initialize(b"9 (x) S 1\n".to_vec(), ProcfsSnapshotContext::default());
        // A malformed snapshot is a named sanitize refusal the read
        // path stops the run with, not an empty file to serve. No
        // snapshot is held while refused, so a later read re-enters
        // the refusal instead of serving placeholder bytes.
        assert!(
            kernel
                .sanitize_refusal()
                .is_some_and(|reason| reason.contains("stat")),
            "{:?}",
            kernel.sanitize_refusal()
        );
        assert!(kernel.needs_snapshot());
        assert!(kernel.drop_stale_task_snapshot(3));
        kernel.note_task_record_rendered(3, false);
        assert!(kernel.needs_snapshot());
    }

    /// Every rendered per-process file whose `show` Linux runs at a read, a
    /// `single_open` seq file of one record (a process's `stat`, `statm`,
    /// `io`, `arch_status` and `cgroup`, a task's `comm`), follows the
    /// record's sequence for positioned reads too: `show` runs at a read at
    /// 0 and at a read elsewhere than the sequence (a `pread` at 0 after a
    /// `pread` at 0, a `read` at the cursor after a `pread` moved the
    /// sequence), never for a read that continues it or one at its end
    /// (`seq_read_iter`, fs/seq_file.c:188-206 in 6.17), and at a seek
    /// elsewhere (`seq_lseek`). Before, `statm`, `io` and `arch_status`
    /// compared a `pread`'s position with the shared cursor, so a repeated
    /// `pread` at 0 reused the buffered record past a revoked `io` or a
    /// reaped task (Codex review of the kvm lane's slice N3, round 3b). A
    /// kernel-opened file, and a rendered `auxv` (whose snapshot Linux takes
    /// at the open), keep their snapshots.
    #[test]
    fn every_rendered_single_record_file_shows_where_linux_runs_show() {
        let record = b"0123456789\n".to_vec();
        for name in ["stat", "comm", "statm", "io", "arch_status", "cgroup"] {
            let fresh = bound_rendered_stat(&format!("/proc/7/{name}"));
            assert!(fresh.follows_record_sequence(), "{name}");
            let mut file = fresh;
            // The first read, at 0, shows.
            assert!(file.drop_stale_task_snapshot(0), "{name}");
            file = file.with_rendered_snapshot(record.clone());
            file.note_task_record_rendered(0, true);
            // A pread of 4 bytes at 0, then a pread at 0 again: it shows.
            file.note_read_end(4);
            assert!(file.drop_stale_task_snapshot(0), "{name}");
            assert!(file.needs_snapshot(), "{name}");
            file = file.with_rendered_snapshot(record.clone());
            file.note_task_record_rendered(0, true);
            file.note_read_end(4);
            // A pread continuing it at 4 does not; it reads to the end.
            assert!(!file.drop_stale_task_snapshot(4), "{name}");
            file.note_read_end(record.len());
            // A pread at the end reads nothing, with no show.
            assert!(!file.drop_stale_task_snapshot(record.len()), "{name}");
            assert!(!file.needs_snapshot(), "{name}");
            // A pread elsewhere shows (traverse).
            assert!(file.drop_stale_task_snapshot(5), "{name}");
            file = file.with_rendered_snapshot(record.clone());
            file.note_task_record_rendered(5, true);
            file.note_read_end(record.len());
            // A read at the shared cursor, still 0, shows.
            assert!(file.drop_stale_task_snapshot(0), "{name}");
            file = file.with_rendered_snapshot(record.clone());
            file.note_task_record_rendered(0, true);
            file.commit_read(0, 3);
            // A failed show resets the sequence: the cursor (3) is then
            // elsewhere, so the next read there shows again.
            assert!(file.drop_stale_task_snapshot(0), "{name}");
            file.note_task_record_rendered(0, false);
            assert!(file.drop_stale_task_snapshot(3), "{name}");
            // A seek elsewhere shows at the seek.
            file = file.with_rendered_snapshot(record.clone());
            file.note_task_record_rendered(3, true);
            assert!(file.seek_task_record(6), "{name}");
        }
        // A kernel-opened io follows it too: its show is a new capture of
        // the kernel's file. A rendered auxv, whose snapshot Linux takes at
        // the open, does not.
        let mut kernel = ProcfsFile::from_path(Path::new("/proc/7/io")).unwrap();
        assert!(kernel.follows_record_sequence());
        assert!(kernel.drop_stale_task_snapshot(0));
        kernel.initialize(
            b"rchar: 0\nwchar: 0\nsyscr: 0\nsyscw: 0\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n"
                .to_vec(),
            ProcfsSnapshotContext::default(),
        );
        kernel.note_task_record_rendered(0, true);
        kernel.commit_read(0, 9);
        assert!(!kernel.drop_stale_task_snapshot(9));
        assert!(!kernel.needs_snapshot());
        assert!(kernel.drop_stale_task_snapshot(0));
        assert!(kernel.needs_snapshot());
        let auxv = bound_rendered_stat("/proc/7/auxv");
        assert!(!auxv.follows_record_sequence());
    }

    /// A read that renders moves the sequence once the rendering succeeds,
    /// before its copy, as Linux sets `m->read_pos` when `traverse`
    /// succeeds: a copy that faults leaves the record buffered at that
    /// position, and a retry there reads it rather than a new rendering. A
    /// read at 0 always renders anew, as `seq_read_iter` resets the iterator
    /// there.
    #[test]
    fn a_rendered_stat_read_that_faults_keeps_its_traversal() {
        let mut stat = bound_rendered_stat("/proc/self/stat");
        let render = |stat: &mut ProcfsFile, position| {
            stat.initialize(
                Vec::new(),
                ProcfsSnapshotContext {
                    task_stat: Some(stat_record(1)),
                    ..ProcfsSnapshotContext::default()
                },
            );
            stat.note_task_record_rendered(position, true);
        };
        stat.drop_stale_task_snapshot(3);
        assert!(stat.needs_snapshot());
        render(&mut stat, 3);
        // The copy faulted: nothing committed. The retry keeps the record.
        stat.drop_stale_task_snapshot(3);
        assert!(!stat.needs_snapshot());
        // At 0, a faulted read's retry renders again, as on Linux.
        stat.drop_stale_task_snapshot(0);
        assert!(stat.needs_snapshot());
        render(&mut stat, 0);
        stat.drop_stale_task_snapshot(0);
        assert!(stat.needs_snapshot());
    }

    /// A rendering that fails (the task is gone) resets the sequence state,
    /// as `seq_read_iter` does after a failed `traverse`, and leaves the file
    /// cursor: a later seek into the record traverses again, where it fails
    /// as well, and a read at the cursor renders again.
    #[test]
    fn a_failed_rendering_resets_the_sequence_and_keeps_the_cursor() {
        let mut stat = bound_rendered_stat("/proc/self/stat");
        stat.drop_stale_task_snapshot(0);
        stat.initialize(
            Vec::new(),
            ProcfsSnapshotContext {
                task_stat: Some(stat_record(2)),
                ..ProcfsSnapshotContext::default()
            },
        );
        stat.note_task_record_rendered(0, true);
        stat.commit_read(0, 4);
        // A pread at 3 traverses, and its rendering fails.
        stat.drop_stale_task_snapshot(3);
        assert!(stat.needs_snapshot());
        stat.note_task_record_rendered(3, false);
        assert_eq!(stat.position(), (4, None), "the cursor stays at 4");
        // A seek to 3 traverses again (the sequence is at 0, not 3).
        assert!(stat.seek_task_record(3));
        // A read at the cursor renders again.
        stat.reset_task_record();
        stat.offset = 4;
        stat.drop_stale_task_snapshot(4);
        assert!(stat.needs_snapshot());
    }

    /// A fork that copies a per-process file's description where the tool
    /// runs in each guest process shares its record sequence through
    /// Detcore's global state from then on (`ProcfsFile::share_sequence`):
    /// only a file that follows a record's sequence is marked, the mark goes
    /// with the copy, and the sequence (the cursor, where the sequence is,
    /// the buffered record) moves whole, so the copy that takes it decides as
    /// the one that stored it would. Codex's case (narrow check of the kvm
    /// lane's slice N3, round 4): the parent reads 4 bytes of a task's `io`,
    /// a forked child 2 more, and the parent's next read, at the shared
    /// cursor 6, continues the buffered record with no `show`, where its own
    /// copy (the sequence still at 4) would have run one.
    #[test]
    fn a_shared_record_sequence_moves_between_copies_whole() {
        let record = b"rchar: 0\nwchar: 0\n".to_vec();
        let mut parent = bound_rendered_stat("/proc/7/io");
        assert!(!parent.sequence_is_shared());
        assert!(parent.drop_stale_task_snapshot(0));
        parent = parent.with_rendered_snapshot(record.clone());
        parent.note_task_record_rendered(0, true);
        parent.commit_read(0, 4);
        // The fork marks it, then copies it.
        assert!(parent.share_sequence());
        let mut child = parent.clone();
        assert!(child.sequence_is_shared());
        // The child continues the record for 2 bytes, then stores it.
        assert!(!child.drop_stale_task_snapshot(4));
        child.commit_read(4, 2);
        let stored = child.sequence();
        // The parent takes it: its read at the cursor 6 continues.
        let stale = parent.sequence();
        parent.adopt_sequence(stored.clone());
        assert_eq!(parent.position(), (6, Some(record.len())));
        assert!(!parent.drop_stale_task_snapshot(6));
        assert_eq!(parent.sequence(), stored);
        // The parent's own copy, the cursor moved by the child to 6 with its
        // sequence left at 4, would show again.
        let mut own = parent.clone();
        own.adopt_sequence(stale);
        own.offset = 6;
        assert!(own.drop_stale_task_snapshot(6));
        // A file that follows no record's sequence is not marked.
        let mut auxv = bound_rendered_stat("/proc/7/auxv");
        assert!(!auxv.share_sequence());
        assert!(!auxv.sequence_is_shared());
    }

    /// Guest memory for the `cmdline` rules: `bytes` at `base`, readable only
    /// there, as `access_remote_vm` reads it (the bytes from the address up
    /// to the first one that cannot be read).
    fn cmdline_memory(base: u64, bytes: &[u8]) -> impl FnMut(u64, &mut [u8]) -> usize + '_ {
        move |at, buffer| {
            let Some(offset) = at.checked_sub(base).map(|offset| offset as usize) else {
                return 0;
            };
            if offset >= bytes.len() {
                return 0;
            }
            let count = buffer.len().min(bytes.len() - offset);
            buffer[..count].copy_from_slice(&bytes[offset..offset + count]);
            count
        }
    }

    /// [`CmdlineMemory`] for the `cmdline` rules: the process's bytes as
    /// `read` reads them, and the caller's buffer as a vector that takes at
    /// most `writable` bytes (`copy_to_user` stops at the first byte it cannot
    /// write).
    struct TestCmdline<R> {
        read: R,
        out: Vec<u8>,
        writable: usize,
    }

    impl<R: FnMut(u64, &mut [u8]) -> usize> CmdlineMemory for TestCmdline<R> {
        fn read(&mut self, at: u64, buffer: &mut [u8]) -> usize {
            (self.read)(at, buffer)
        }

        fn copy_out(&mut self, offset: usize, bytes: &[u8]) -> usize {
            assert_eq!(offset, self.out.len(), "copied out in order");
            let room = self
                .writable
                .saturating_sub(self.out.len())
                .min(bytes.len());
            self.out.extend_from_slice(&bytes[..room]);
            room
        }
    }

    /// The bytes one read of `count` at `pos` copies out, the caller's buffer
    /// all writable.
    fn cmdline_bytes(
        area: &CmdlineArea,
        pos: u64,
        count: usize,
        read: impl FnMut(u64, &mut [u8]) -> usize,
    ) -> Vec<u8> {
        let mut memory = TestCmdline {
            read,
            out: Vec::new(),
            writable: usize::MAX,
        };
        let copied = read_cmdline(area, pos, count, &mut memory).unwrap();
        assert_eq!(copied, memory.out.len());
        memory.out
    }

    /// Linux's `get_mm_cmdline` (fs/proc/base.c, 6.17): the argument area
    /// exactly, at any position and count, while its last byte is NUL.
    #[test]
    fn a_cmdline_read_is_the_argument_area_at_its_position() {
        let base = 0x7fff_0000_u64;
        let memory = b"prog\0\0two words\0PATH=/bin\0HOME=/\0".to_vec();
        let area = CmdlineArea {
            arg_start: base,
            arg_end: base + 16,
            env_start: base + 16,
            env_end: base + memory.len() as u64,
        };
        let read = |pos, count| cmdline_bytes(&area, pos, count, cmdline_memory(base, &memory));
        assert_eq!(read(0, usize::MAX), b"prog\0\0two words\0");
        assert_eq!(read(0, 3), b"pro");
        assert_eq!(read(4, 3), b"\0\0t");
        assert_eq!(read(15, 8), b"\0");
        // At or past the argument area's end, nothing, though the file's
        // length (rule 2) counts the environment area.
        assert_eq!(read(16, 8), b"");
        assert_eq!(read(1 << 40, 8), b"");
        assert_eq!(read(0, 0), b"");
        // Inner bytes changed, the last still NUL: the area, as it now is.
        let mut renamed = memory.clone();
        renamed[4] = b'_';
        renamed[0] = b'P';
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &renamed)),
            b"Prog_\0two words\0"
        );
        // Bytes that cannot be read end the read (`access_remote_vm`).
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory[..7])),
            b"prog\0\0t"
        );
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base + 4, &memory[4..])),
            b""
        );
        // No environment area yet (`env_end` 0), or no argument area.
        let unborn = CmdlineArea { env_end: 0, ..area };
        assert_eq!(
            cmdline_bytes(&unborn, 0, 64, cmdline_memory(base, &memory)),
            b""
        );
        let empty = CmdlineArea {
            arg_end: base,
            ..area
        };
        assert_eq!(
            cmdline_bytes(&empty, 0, 64, cmdline_memory(base, &memory)),
            b""
        );
        assert_eq!(
            cmdline_bytes(&CmdlineArea::default(), 0, 64, cmdline_memory(0, b"")),
            b""
        );
    }

    /// Where the argument area's last byte is not NUL (`setproctitle`), the
    /// file is one string from `arg_start`, through its NUL, at most one page
    /// (`get_mm_proctitle`), and never past the environment area's end, or
    /// past the argument area's where the environment area does not follow
    /// it (rule 2).
    #[test]
    fn a_retitled_cmdline_is_one_string_into_the_environment_area() {
        let base = 0x7fff_0000_u64;
        let area = CmdlineArea {
            arg_start: base,
            arg_end: base + 16,
            env_start: base + 16,
            env_end: base + 40,
        };
        let titled = |title: &[u8]| {
            let mut memory = b"prog\0\0two words\0PATH=/bin\0HOME=/srv/xx\0/exe\0".to_vec();
            memory[..title.len()].copy_from_slice(title);
            memory
        };
        // A short title, the last argument byte overwritten: the title and its
        // NUL.
        let mut memory = titled(b"title\0");
        memory[15] = b'Z';
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory)),
            b"title\0"
        );
        assert_eq!(
            cmdline_bytes(&area, 2, 2, cmdline_memory(base, &memory)),
            b"tl"
        );
        assert_eq!(
            cmdline_bytes(&area, 6, 2, cmdline_memory(base, &memory)),
            b""
        );
        // A title running on into the environment area.
        let memory = titled(b"a title longer than the area\0");
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory)),
            b"a title longer than the area\0"
        );
        assert_eq!(
            cmdline_bytes(&area, 20, 4, cmdline_memory(base, &memory)),
            b"the "
        );
        // No NUL before the environment area's end: cut there, without one.
        let memory = titled(&[b'M'; 44]);
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory)),
            vec![b'M'; 40]
        );
        // No NUL in what can be read: all of it, within the file's length.
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory[..30])),
            vec![b'M'; 30]
        );
        // An environment area that does not start at `arg_end`, or is
        // reversed, does not count: the argument area bounds the title.
        let apart = CmdlineArea {
            env_start: base + 17,
            ..area
        };
        let reversed = CmdlineArea {
            env_start: base + 16,
            env_end: base + 15,
            ..area
        };
        for area in [apart, reversed] {
            assert_eq!(
                cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory)),
                vec![b'M'; 16],
                "{area:?}"
            );
        }
        // At most one page, and nothing at a position past it.
        let big = CmdlineArea {
            arg_start: base,
            arg_end: base + 16,
            env_start: base + 16,
            env_end: base + 10_000,
        };
        let long = vec![b'L'; 10_000];
        assert_eq!(
            cmdline_bytes(&big, 0, usize::MAX, cmdline_memory(base, &long)).len(),
            4096
        );
        assert_eq!(
            cmdline_bytes(&big, 4095, 8, cmdline_memory(base, &long)),
            b"L"
        );
        assert_eq!(
            cmdline_bytes(&big, 4096, 8, cmdline_memory(base, &long)),
            b""
        );
        // A last argument byte that cannot be read is not a title: the
        // argument area's readable bytes.
        assert_eq!(
            cmdline_bytes(&area, 0, usize::MAX, cmdline_memory(base, &memory[..15])),
            vec![b'M'; 15]
        );
    }

    /// A read starts at its position, so a page of the argument area that
    /// can be read is read even where an earlier one cannot (Linux reads
    /// from `arg_start + pos`, base.c:344-371); a page that cannot be read
    /// (PROT_NONE, or unmapped) ends the read there; and the setproctitle
    /// test reads exactly the one byte at `arg_end - 1`, so a following page
    /// that cannot be read does not hide it.
    #[test]
    fn a_cmdline_read_reads_from_its_position_page_by_page() {
        let base = 0x7fff_0000_u64;
        let mut bytes = vec![b'a'; 2 * 4096];
        bytes[2 * 4096 - 1] = 0;
        let area = CmdlineArea {
            arg_start: base,
            arg_end: base + 2 * 4096,
            env_start: base + 2 * 4096,
            env_end: base + 2 * 4096,
        };
        // The first page cannot be read; the second can.
        let second_page_only = |at: u64, buffer: &mut [u8]| {
            if at < base + 4096 {
                return 0;
            }
            cmdline_memory(base, &bytes)(at, buffer)
        };
        assert_eq!(cmdline_bytes(&area, 0, 64, second_page_only), b"");
        assert_eq!(
            cmdline_bytes(&area, 4096 + 10, 4, second_page_only),
            b"aaaa"
        );
        // The second page cannot be read: a read through it stops at its
        // start.
        assert_eq!(
            cmdline_bytes(&area, 4090, 64, cmdline_memory(base, &bytes[..4096])).len(),
            6
        );
        // The last argument byte is not NUL and the next page cannot be read:
        // a title, read as one string from arg_start (the sentinel is the one
        // byte at arg_end - 1, which a word-sized read would have missed).
        let mut titled = b"title\x00xyz".to_vec();
        let titled_area = CmdlineArea {
            arg_start: base,
            arg_end: base + titled.len() as u64,
            env_start: base + titled.len() as u64,
            env_end: base + titled.len() as u64,
        };
        assert_eq!(
            cmdline_bytes(&titled_area, 0, 64, cmdline_memory(base, &titled)),
            b"title\0"
        );
        // The last argument byte cannot be read (PROT_NONE): not a title, and
        // the read ends where the readable bytes do.
        titled.truncate(6);
        assert_eq!(
            cmdline_bytes(&titled_area, 0, 64, cmdline_memory(base, &titled)),
            b"title\0"
        );
    }

    /// Each page is read just before it is copied out, as Linux alternates
    /// `access_remote_vm` and `copy_to_user`; a copy out that copies nothing
    /// is EFAULT at the start and ends the read after it.
    #[test]
    fn a_cmdline_read_copies_out_in_linux_order() {
        let base = 0x7fff_0000_u64;
        let mut with_nul = vec![b'b'; 5000];
        with_nul[4999] = 0;
        let area = CmdlineArea {
            arg_start: base,
            arg_end: base + 5000,
            env_start: base + 5000,
            env_end: base + 5000,
        };
        let reads = std::cell::RefCell::new(Vec::new());
        let mut memory = TestCmdline {
            read: |at: u64, buffer: &mut [u8]| {
                reads.borrow_mut().push((at, buffer.len()));
                cmdline_memory(base, &with_nul)(at, buffer)
            },
            out: Vec::new(),
            writable: 4100,
        };
        assert_eq!(read_cmdline(&area, 0, 5000, &mut memory), Ok(4100));
        // The sentinel, the first page, the second page, whose copy out was
        // short (4 bytes), then, as Linux's loop goes on after a short copy
        // (base.c:355-374), the rest of that page, whose copy out copies
        // nothing and ends the read.
        assert_eq!(
            *reads.borrow(),
            vec![
                (base + 4999, 1),
                (base, 4096),
                (base + 4096, 904),
                (base + 4100, 900)
            ]
        );
        let mut nothing = TestCmdline {
            read: cmdline_memory(base, &with_nul),
            out: Vec::new(),
            writable: 0,
        };
        assert_eq!(
            read_cmdline(&area, 0, 10, &mut nothing),
            Err(reverie::syscalls::Errno::EFAULT)
        );
        assert_eq!(read_cmdline(&area, 0, 0, &mut nothing), Ok(0));
        assert_eq!(read_cmdline(&area, 6000, 10, &mut nothing), Ok(0));
        // A title copied out to a buffer that takes nothing is EFAULT too.
        let titled_area = CmdlineArea {
            arg_end: base + 10,
            env_start: base + 10,
            env_end: base + 10,
            ..area
        };
        assert_eq!(
            read_cmdline(&titled_area, 0, 10, &mut nothing),
            Err(reverie::syscalls::Errno::EFAULT)
        );
    }

    /// Linux's `environ_read` (fs/proc/base.c:1006-1067, 6.17): the
    /// environment area from `env_start + pos`, at any count, a page at a
    /// time; nothing before the image is laid out or at the area's end; a
    /// read that reads nothing ends the call with 0, even after a page was
    /// copied; a short copy out is EFAULT.
    #[test]
    fn an_environ_read_is_the_environment_area_at_its_position() {
        let base = 0x7fff_0000_u64;
        let memory = b"prog\0arg\0PATH=/bin\0HOME=/\0".to_vec();
        let area = CmdlineArea {
            arg_start: base,
            arg_end: base + 9,
            env_start: base + 9,
            env_end: base + 26,
        };
        let environ = |pos, count, memory: &[u8]| {
            let mut test = TestCmdline {
                read: cmdline_memory(base, memory),
                out: Vec::new(),
                writable: usize::MAX,
            };
            let copied = read_environ(&area, pos, count, &mut test).unwrap();
            assert_eq!(copied, test.out.len());
            test.out
        };
        assert_eq!(environ(0, usize::MAX, &memory), b"PATH=/bin\0HOME=/\0");
        assert_eq!(environ(5, 4, &memory), b"/bin");
        assert_eq!(environ(16, 100, &memory), b"\0");
        assert_eq!(environ(17, 100, &memory), b"");
        assert_eq!(environ(1000, 100, &memory), b"");
        assert_eq!(environ(0, 0, &memory), b"");
        // An image not yet laid out reads nothing.
        let mut test = TestCmdline {
            read: cmdline_memory(base, &memory),
            out: Vec::new(),
            writable: usize::MAX,
        };
        let unset = CmdlineArea { env_end: 0, ..area };
        assert_eq!(read_environ(&unset, 0, 10, &mut test), Ok(0));
        // Bytes that cannot be read end the call with 0.
        assert_eq!(environ(0, usize::MAX, &memory[..9]), b"");
        // More than a page: page by page, and a page that cannot be read
        // after one that was copied still answers 0 (`ret = retval`).
        let long = CmdlineArea {
            env_end: base + 9 + 5000,
            ..area
        };
        let bytes = [&memory[..9], &[b'E'; 5000][..]].concat();
        let mut test = TestCmdline {
            read: cmdline_memory(base, &bytes),
            out: Vec::new(),
            writable: usize::MAX,
        };
        assert_eq!(read_environ(&long, 0, 6000, &mut test), Ok(5000));
        let mut test = TestCmdline {
            read: cmdline_memory(base, &bytes[..9 + 4096]),
            out: Vec::new(),
            writable: usize::MAX,
        };
        assert_eq!(read_environ(&long, 0, 6000, &mut test), Ok(0));
        // A copy out that copies short is EFAULT.
        let mut test = TestCmdline {
            read: cmdline_memory(base, &memory),
            out: Vec::new(),
            writable: 3,
        };
        assert_eq!(
            read_environ(&area, 0, 10, &mut test),
            Err(reverie::syscalls::Errno::EFAULT)
        );
    }

    /// A record of an image's strings reads as the memory it was copied
    /// from: the argument area, then the environment area straight after it,
    /// so both files' rules read exactly the strings `execve` passed, at any
    /// position, an argument longer than a page and an empty argument vector
    /// included; nothing outside the two areas reads.
    #[test]
    fn recorded_strings_read_as_the_memory_they_came_from() {
        let read = |argv: &[u8], envp: &[u8], environ: bool, pos: u64, count: usize| {
            let mut out = Vec::new();
            let mut recorded = RecordedStrings {
                argv,
                envp,
                copy_out: |offset: usize, bytes: &[u8]| {
                    assert_eq!(offset, out.len(), "copied out in order");
                    out.extend_from_slice(bytes);
                    bytes.len()
                },
            };
            let area = recorded.area();
            let copied = read_exec_strings(environ, &area, pos, count, &mut recorded).unwrap();
            assert_eq!(copied, out.len());
            out
        };
        let argv = b"kid\0alpha\0\0beta gamma\0";
        let envp = b"K1=v1\0EMPTY=\0";
        assert_eq!(read(argv, envp, false, 0, usize::MAX), argv);
        assert_eq!(read(argv, envp, false, 6, 4), b"pha\0");
        assert_eq!(read(argv, envp, true, 0, usize::MAX), envp);
        assert_eq!(read(argv, envp, true, 3, 3), b"v1\0");
        // Linux gives an empty argument vector an empty argv[0].
        assert_eq!(read(b"\0", envp, false, 0, usize::MAX), b"\0");
        // No strings at all: both files are empty.
        assert_eq!(read(b"", b"", false, 0, usize::MAX), b"");
        assert_eq!(read(b"", b"", true, 0, usize::MAX), b"");
        // An argument longer than a page reads whole, across the boundary.
        let long = [&b"kid\0"[..], &[b'y'; 5000][..], b"\0tail\0"].concat();
        assert_eq!(read(&long, envp, false, 0, usize::MAX), long);
        assert_eq!(read(&long, envp, false, 4092, 8), &long[4092..4100]);
        // Outside the areas nothing reads.
        let mut recorded = RecordedStrings {
            argv,
            envp,
            copy_out: |_: usize, bytes: &[u8]| bytes.len(),
        };
        let area = recorded.area();
        let mut buffer = [0_u8; 8];
        assert_eq!(recorded.read(area.arg_start - 1, &mut buffer), 0);
        assert_eq!(recorded.read(area.env_end, &mut buffer), 0);
        assert_eq!(recorded.read(area.env_end - 2, &mut buffer), 2);
        assert_eq!(recorded.read(area.arg_end - 1, &mut buffer), 8);
        assert_eq!(&buffer, b"\0K1=v1\0E");
    }

    /// A process's `environ` is a per-process file Detcore renders, by every
    /// spelling of a task's directory, appended last so the other files keep
    /// their inode numbers. Like `cmdline` it is a plain file read through
    /// `read`, with no `show` method, whose rendered descriptor reads the
    /// process's memory at every read, and a descriptor the kernel opened
    /// stays unclassified.
    #[test]
    fn a_process_environ_is_rendered_at_every_read() {
        for spelling in [
            "/proc/self/environ",
            "/proc/thread-self/environ",
            "/proc/7/environ",
            "/proc/7/task/8/environ",
        ] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(file.per_process_name(), Some("environ"), "{spelling}");
            assert!(file.is_process_environ(), "{spelling}");
            assert!(file.reads_exec_strings(), "{spelling}");
            assert!(!file.kernel_served(), "{spelling}");
            assert!(!file.shows_at_read(), "{spelling}");
            assert!(!file.snapshot_at_first_read(), "{spelling}");
            assert!(!file.has_read_iter(), "{spelling}");
            assert!(!file.reads_memory_at_every_read(), "{spelling}");
        }
        assert!(
            ProcfsFile::from_path(Path::new("/proc/environ"))
                .is_none_or(|file| file.per_process_name().is_none())
        );
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/environ")).unwrap();
        file.bind_task(3, 5);
        file.set_task_incarnation(TaskIncarnation {
            process: 1,
            thread: None,
        });
        let rendered = file.into_rendered();
        assert_eq!(rendered.opened_path(), Some(Path::new("/proc/3/environ")));
        assert!(rendered.rendering_template().is_empty());
        assert!(rendered.reads_memory_at_every_read());
        assert_eq!(rendered.rendered_snapshot(), None);
        assert_eq!(ProcfsFile::PER_PROCESS_NAMES[13], "environ");
    }

    /// A new image's argument and environment areas, from its initial stack,
    /// as `create_elf_tables` lays out the strings: packed from `argv[0]`,
    /// the environment straight after the arguments. Pointers that do not
    /// follow the strings, a string with no NUL that can be read, or an
    /// implausible count give nothing.
    #[test]
    fn the_initial_stack_gives_the_cmdline_areas() {
        let stack = 0x7ffe_0000_u64;
        let strings = 0x7ffe_1000_u64;
        let text = b"prog\0\0two words\0A=1\0B=22\0/exe\0".to_vec();
        let words = |values: &[u64]| {
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (stack + 8 * index as u64, *value))
                .collect::<std::collections::BTreeMap<u64, u64>>()
        };
        let area = |stack_words: &[u64], text: &[u8]| {
            let memory = words(stack_words);
            initial_stack_cmdline_area(
                stack,
                |at| memory.get(&at).copied(),
                cmdline_memory(strings, text),
            )
        };
        let packed = [
            3,
            strings,
            strings + 5,
            strings + 6,
            0,
            strings + 16,
            strings + 20,
            0,
        ];
        assert_eq!(
            area(&packed, &text),
            Some(CmdlineArea {
                arg_start: strings,
                arg_end: strings + 16,
                env_start: strings + 16,
                env_end: strings + 25,
            })
        );
        // No environment: it is empty, at the argument area's end.
        assert_eq!(
            area(&[1, strings, 0, 0], &text),
            Some(CmdlineArea {
                arg_start: strings,
                arg_end: strings + 5,
                env_start: strings + 5,
                env_end: strings + 5,
            })
        );
        // No strings at all: every bound zero.
        assert_eq!(area(&[0, 0, 0], &text), Some(CmdlineArea::default()));
        // A pointer that is not where the previous string ended.
        let mut apart = packed;
        apart[3] = strings + 7;
        assert_eq!(area(&apart, &text), None);
        let mut environment_apart = packed;
        environment_apart[5] = strings + 17;
        assert_eq!(area(&environment_apart, &text), None);
        // A string whose NUL cannot be read.
        assert_eq!(area(&packed, &text[..18]), None);
        // An unreadable word, or a missing NULL after the arguments.
        assert_eq!(area(&packed[..6], &text), None);
        assert_eq!(area(&[1, strings, strings + 5], &text), None);
        // An implausible count.
        assert_eq!(area(&[1 << 21, 0, 0], &text), None);
        // A string reaching the next page is read across the boundary.
        let page_end = 0x7ffe_2000_u64;
        let crossing = b"0123456789\0".to_vec();
        let memory = words(&[1, page_end - 4, 0, 0]);
        assert_eq!(
            initial_stack_cmdline_area(
                stack,
                |at| memory.get(&at).copied(),
                cmdline_memory(page_end - 4, &crossing),
            )
            .map(|area| area.arg_end - area.arg_start),
            Some(11)
        );
    }

    /// Two tasks that held the same pid have cgroup files with one text but
    /// two paths and two inode numbers, and the number lays out the file's
    /// identity: no two files of different tasks can share one (the 28-bit
    /// hash of the text, which system-wide files keep, could: the paths of
    /// 19899 and 172794 collided). A system-wide file keeps its number.
    #[test]
    fn a_process_cgroup_inode_is_its_tasks_identity() {
        let file = |spelling: &str, pid, tid, incarnation| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.bind_task(pid, tid);
            file.set_task_incarnation(incarnation);
            file.into_rendered().opened_path().unwrap()
        };
        let once = TaskIncarnation {
            process: 1,
            thread: None,
        };
        let twice = TaskIncarnation {
            process: 2,
            thread: None,
        };
        let first = file("/proc/self/cgroup", 3, 3, once);
        let second = file("/proc/self/cgroup", 3, 3, twice);
        assert_eq!(first, second, "one text");
        assert!(!std::ptr::eq(first, second), "two files");
        let inode = crate::procfs_inode::rendered_inode;
        assert_ne!(inode(first), inode(second));
        assert_eq!(inode(first), 1 << 63 | 1 << 60 | 3 << 38 | 1 << 8);
        assert_eq!(inode(second), 1 << 63 | 1 << 60 | 3 << 38 | 2 << 8);
        let thread = file(
            "/proc/thread-self/cgroup",
            3,
            5,
            TaskIncarnation {
                process: 1,
                thread: Some(1),
            },
        );
        assert_eq!(
            inode(thread),
            1 << 63 | 1 << 60 | 3 << 38 | 5 << 16 | 1 << 8 | 1
        );
        // The last incarnation an inode number tells apart, for the process
        // and the thread, and the greatest pid and tid Linux gives.
        let last = file(
            "/proc/4194303/task/4194303/cgroup",
            3,
            3,
            TaskIncarnation {
                process: crate::procfs_inode::MAX_INCARNATION,
                thread: Some(crate::procfs_inode::MAX_INCARNATION),
            },
        );
        assert_eq!(
            inode(last),
            1 << 63 | 1 << 60 | 4194303 << 38 | 4194303 << 16 | 255 << 8 | 255
        );
        let a = file("/proc/19899/cgroup", 3, 3, once);
        let b = file("/proc/172794/cgroup", 3, 3, once);
        assert_ne!(inode(a), inode(b));
        assert_eq!(
            crate::procfs_inode::rendered_inode(Path::new("/proc/19899/cgroup")) & 0x0fff_ffff,
            crate::procfs_inode::rendered_inode(Path::new("/proc/172794/cgroup")) & 0x0fff_ffff,
            "the text hash the structured number replaces does collide"
        );
        assert!(crate::procfs_inode::rendered_inode(Path::new("/proc/stat")) < 1 << 32);
        // A rendered file read back from its path is the same task's file.
        let reread = ProcfsFile::from_rendered_path(second).unwrap();
        assert_eq!(reread.task_incarnation(), Some(twice));
    }

    /// A pid beyond Linux's `PID_MAX_LIMIT` does not fit an inode number's
    /// field, and is refused rather than wrapped into another file's number.
    #[test]
    #[should_panic(expected = "does not fit")]
    fn a_process_cgroup_inode_refuses_a_pid_beyond_its_field() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/4194304/cgroup")).unwrap();
        file.bind_task(1, 1);
        file.set_task_incarnation(TaskIncarnation {
            process: 1,
            thread: None,
        });
        let path = file.into_rendered().opened_path().unwrap();
        crate::procfs_inode::rendered_inode(path);
    }

    /// The 256th task to hold a number has no inode number of its own:
    /// Detcore refuses to bind a file to it (`Detcore::bind_task_identity`,
    /// `procfs_inode::incarnation_fits`), and numbering one anyway is a
    /// defect that panics rather than wraps into another task's number.
    #[test]
    #[should_panic(expected = "pid incarnation 256")]
    fn a_process_cgroup_inode_refuses_an_incarnation_beyond_its_field() {
        let mut file = ProcfsFile::from_path(Path::new("/proc/3/cgroup")).unwrap();
        file.bind_task(3, 3);
        let beyond = TaskIncarnation {
            process: crate::procfs_inode::MAX_INCARNATION + 1,
            thread: None,
        };
        assert!(!crate::procfs_inode::incarnation_fits(beyond));
        file.set_task_incarnation(beyond);
        let path = file.into_rendered().opened_path().unwrap();
        crate::procfs_inode::rendered_inode(path);
    }

    /// A descriptor's fdinfo is a per-process file only as Detcore renders
    /// it (package K slice K8-h): `from_path` binds no spelling to a task, so
    /// a descriptor the kernel opened is classified and sanitized as before
    /// (its `read_iter` answer included); `rendered_fdinfo_at` names the task
    /// and the descriptor, by every spelling of a task's directory, and only
    /// a descriptor name Linux's `name_to_int` takes. Bound and rendered, its
    /// path is the task's `fdinfo/<fd>`, it renders at each `show` as a
    /// rendered `stat` does, has no `read_iter` and no kernel bytes, and its
    /// path and its placeholder's name both name it again.
    #[test]
    fn a_descriptors_fdinfo_is_a_per_process_file_only_where_detcore_renders_it() {
        for spelling in [
            "/proc/self/fdinfo/3",
            "/proc/thread-self/fdinfo/3",
            "/proc/7/fdinfo/3",
            "/proc/7/task/8/fdinfo/3",
            "/proc/self/task/8/fdinfo/3",
        ] {
            let kernel = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert!(kernel.is_fdinfo(), "{spelling}");
            assert_eq!(kernel.per_process_name(), None, "{spelling}");
            assert_eq!(kernel.rendered_path(RenderedFiles::ALL), None, "{spelling}");
            assert_eq!(kernel.target_fd(), Some(3), "{spelling}");
            assert!(kernel.has_read_iter(), "{spelling}");
            assert!(!kernel.renders_task_record(), "{spelling}");
            let rendered = ProcfsFile::rendered_fdinfo_at(Path::new(spelling)).unwrap();
            assert_eq!(rendered.per_process_name(), Some("fdinfo/3"), "{spelling}");
            assert_eq!(rendered.rendered_fdinfo_target(), Some(3), "{spelling}");
            assert!(rendered.shows_at_read(), "{spelling}");
            assert!(rendered.snapshot_at_first_read(), "{spelling}");
        }
        for other in [
            "/proc/self/fdinfo/03",
            "/proc/self/fdinfo/+3",
            "/proc/self/fdinfo/2147483648",
            "/proc/self/fdinfo/",
            "/proc/self/fdinfo",
            "/proc/self/fd/3",
            "/proc/self/fdinfo/3/x",
        ] {
            assert!(
                ProcfsFile::rendered_fdinfo_at(Path::new(other)).is_none(),
                "{other}"
            );
        }
        // The task a name that is no descriptor number is looked up in.
        assert_eq!(
            fdinfo_spelling_task(Path::new("/proc/self/fdinfo/03"))
                .and_then(|task| task.bound_for(3, 5)),
            Some(BoundTask {
                process: 3,
                thread: None
            })
        );
        assert_eq!(fdinfo_spelling_task(Path::new("/proc/self/fdinfo")), None);
        for (spelling, path) in [
            ("/proc/self/fdinfo/3", "/proc/3/fdinfo/3"),
            ("/proc/thread-self/fdinfo/3", "/proc/3/task/5/fdinfo/3"),
        ] {
            let mut file = ProcfsFile::rendered_fdinfo_at(Path::new(spelling)).unwrap();
            file.bind_task(3, 5);
            file.set_task_incarnation(TaskIncarnation {
                process: 1,
                thread: file.bound_task().unwrap().thread.map(|_| 1),
            });
            let rendered = file.into_rendered();
            let opened = rendered.opened_path().unwrap();
            assert_eq!(opened, Path::new(path), "{spelling}");
            assert!(rendered_path_is_seq_file(opened), "{spelling}");
            assert!(rendered.renders_task_record(), "{spelling}");
            assert!(!rendered.has_read_iter(), "{spelling}");
            assert_eq!(rendered.target_fd(), None, "{spelling}");
            assert!(rendered.rendering_template().is_empty(), "{spelling}");
            let again = ProcfsFile::from_rendered_path(opened).unwrap();
            assert_eq!(
                again.rendered_path(RenderedFiles::WITHOUT_CPUINFO),
                Some(opened),
                "{spelling}"
            );
            let link = format!("/memfd:{} (deleted)", placeholder_name(opened, b""));
            assert_eq!(
                placeholder_link_path(link.as_bytes(), RenderedFiles::WITHOUT_CPUINFO),
                Some(opened),
                "{spelling}"
            );
        }
    }

    /// Where the guest's procfs is not the kernel's, `/proc/locks` is a file
    /// Detcore renders, from its lock ledger, at each read from its start
    /// (package K slice K8-h); elsewhere the kernel's, filtered as before.
    #[test]
    fn proc_locks_is_rendered_only_where_the_backends_procfs_is_its_own() {
        let file = ProcfsFile::from_path(Path::new("/proc/locks")).unwrap();
        assert!(file.lists_locks());
        assert_eq!(
            file.rendered_path(RenderedFiles::of(true, true, true, false)),
            None
        );
        let backend_procfs = RenderedFiles::of(true, true, true, true);
        assert_eq!(
            file.rendered_path(backend_procfs),
            Some(Path::new("/proc/locks"))
        );
        let rendered = file.into_rendered();
        assert!(rendered.snapshot_at_first_read());
        assert!(rendered.renders_task_record());
        assert!(rendered.rendering_template().is_empty());
        assert!(rendered_path_is_seq_file(Path::new("/proc/locks")));
    }

    /// A task's `statm`, `io` and `arch_status` are per-process files Detcore
    /// renders, by every spelling of a task's directory, named after the
    /// seven that came before them so that each of those keeps its inode
    /// number. Linux serves all three with `single_open` (`ONE()` entries:
    /// `seq_read` without `read_iter`, `seq_lseek`), and finds the task again
    /// at a read. A file the kernel opened is classified and sanitized as
    /// before, except that an `arch_status` describes the virtual CPU wherever
    /// `/proc/cpuinfo` does. `arch_status` is rendered only where
    /// `/proc/cpuinfo` is.
    #[test]
    fn a_task_statm_io_and_arch_status_are_rendered_per_process_files() {
        assert_eq!(
            ProcfsFile::PER_PROCESS_NAMES[7..10],
            ["statm", "io", "arch_status"]
        );
        for name in ["statm", "io", "arch_status"] {
            for spelling in [
                format!("/proc/self/{name}"),
                format!("/proc/thread-self/{name}"),
                format!("/proc/7/{name}"),
                format!("/proc/7/task/8/{name}"),
                format!("/proc/self/task/8/{name}"),
            ] {
                let file = ProcfsFile::from_path(Path::new(&spelling)).unwrap();
                assert_eq!(file.per_process_name(), Some(name), "{spelling}");
                assert!(file.kernel_served(), "{spelling}");
                assert!(file.shows_at_read(), "{spelling}");
                assert!(file.snapshot_at_first_read(), "{spelling}");
                assert!(!file.has_read_iter(), "{spelling}");
                assert!(file.seeks_only_from_start_or_position(), "{spelling}");
                assert!(file.may_be_named_by_provenance(), "{spelling}");
                assert!(!file.renders_host_diskstats(), "{spelling}");
                assert_eq!(file.is_arch_status(), name == "arch_status", "{spelling}");
            }
            for (spelling, path) in [
                (format!("/proc/self/{name}"), format!("/proc/3/{name}")),
                (
                    format!("/proc/thread-self/{name}"),
                    format!("/proc/3/task/5/{name}"),
                ),
                (
                    format!("/proc/7/task/9/{name}"),
                    format!("/proc/7/task/9/{name}"),
                ),
            ] {
                let mut file = ProcfsFile::from_path(Path::new(&spelling)).unwrap();
                file.bind_task(3, 5);
                assert_eq!(
                    file.rendered_path(RenderedFiles::ALL),
                    Some(Path::new(&path)),
                    "{spelling}"
                );
                let without_cpuinfo = file.rendered_path(RenderedFiles::WITHOUT_CPUINFO);
                if name == "arch_status" {
                    assert_eq!(without_cpuinfo, None, "{spelling}");
                } else {
                    assert_eq!(without_cpuinfo, Some(Path::new(&path)), "{spelling}");
                }
                assert!(rendered_path_is_seq_file(Path::new(&path)), "{spelling}");
            }
        }
        // Linux's `name_to_int` refuses these, and no other name is the file.
        for other in [
            "/proc/03/statm",
            "/proc/3/task/05/io",
            "/proc/self/io/x",
            "/proc/thread-self/task/5/arch_status",
        ] {
            assert!(
                ProcfsFile::from_path(Path::new(other))
                    .is_none_or(|file| file.bound_task().is_none()),
                "{other}"
            );
        }
        assert!(
            ProcfsFile::from_path(Path::new("/proc/pressure/io"))
                .unwrap()
                .per_process_name()
                .is_none()
        );
    }

    /// A task's `smaps` and `smaps_rollup` are per-process files
    /// Detcore renders only where the guest's procfs is not the kernel's
    /// (package K slice N4); elsewhere the kernel opens them and Detcore
    /// sanitizes its bytes, as before. Either way the snapshot is taken at
    /// the first read and kept, with no `show` at each rewind, so that every
    /// backend serves them alike.
    #[test]
    fn a_task_smaps_and_rollup_are_rendered_only_where_procfs_is_not_the_kernels() {
        assert_eq!(
            ProcfsFile::PER_PROCESS_NAMES[10..12],
            ["smaps", "smaps_rollup"]
        );
        assert!(!ProcfsFile::PER_PROCESS_NAMES.contains(&"numa_maps"));
        // KVM's session, and ptrace's (the kernel's procfs).
        let backend_procfs = RenderedFiles::of(true, true, false, true);
        let kernel_procfs = RenderedFiles::of(true, true, false, false);
        for (name, file) in [
            ("smaps", AddressSpaceFile::Smaps),
            ("smaps_rollup", AddressSpaceFile::SmapsRollup),
        ] {
            assert_eq!(file.name(), name);
            for (spelling, path) in [
                (format!("/proc/self/{name}"), format!("/proc/3/{name}")),
                (
                    format!("/proc/thread-self/{name}"),
                    format!("/proc/3/task/5/{name}"),
                ),
                (
                    format!("/proc/7/task/9/{name}"),
                    format!("/proc/7/task/9/{name}"),
                ),
            ] {
                let mut procfs = ProcfsFile::from_path(Path::new(&spelling)).unwrap();
                assert_eq!(procfs.per_process_name(), Some(name), "{spelling}");
                assert_eq!(procfs.address_space_file(), Some(file), "{spelling}");
                assert!(procfs.kernel_served(), "{spelling}");
                assert!(!procfs.shows_at_read(), "{spelling}");
                assert!(procfs.snapshot_at_first_read(), "{spelling}");
                assert!(procfs.lists_address_space(), "{spelling}");
                procfs.bind_task(3, 5);
                assert_eq!(
                    procfs.rendered_path(backend_procfs),
                    Some(Path::new(&path)),
                    "{spelling}"
                );
                assert_eq!(procfs.rendered_path(kernel_procfs), None, "{spelling}");
                assert_eq!(
                    procfs.rendered_path(RenderedFiles::WITHOUT_CPUINFO),
                    None,
                    "{spelling}"
                );
                assert!(rendered_path_is_seq_file(Path::new(&path)), "{spelling}");
                let rendered = procfs.into_rendered();
                assert!(rendered.rendering_template().is_empty(), "{spelling}");
                assert!(!rendered.shows_at_read(), "{spelling}");
                assert!(rendered.snapshot_at_first_read(), "{spelling}");
                assert!(!rendered.snapshot_is_rerendered(), "{spelling}");
            }
        }
        assert_eq!(
            ProcfsFile::from_path(Path::new("/proc/self/maps"))
                .unwrap()
                .address_space_file(),
            Some(AddressSpaceFile::Maps)
        );
    }

    /// A task's `maps` is a per-process file Detcore renders only where
    /// the guest's procfs is not the kernel's (package K slice K10);
    /// elsewhere the kernel opens it and Detcore sanitizes its bytes, as
    /// before. Its name goes last, so every earlier file keeps its inode.
    #[test]
    fn a_task_maps_is_rendered_only_where_procfs_is_not_the_kernels() {
        assert_eq!(ProcfsFile::PER_PROCESS_NAMES[14], "maps");
        let backend_procfs = RenderedFiles::of(true, true, false, true);
        let kernel_procfs = RenderedFiles::of(true, true, false, false);
        assert!(backend_procfs.maps);
        assert!(!kernel_procfs.maps);
        const { assert!(!RenderedFiles::WITHOUT_CPUINFO.maps) };
        const { assert!(RenderedFiles::ALL.maps) };
        for (spelling, path) in [
            ("/proc/self/maps", "/proc/3/maps"),
            ("/proc/thread-self/maps", "/proc/3/task/5/maps"),
            ("/proc/7/task/9/maps", "/proc/7/task/9/maps"),
        ] {
            let mut procfs = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(procfs.per_process_name(), Some("maps"), "{spelling}");
            assert_eq!(
                procfs.address_space_file(),
                Some(AddressSpaceFile::Maps),
                "{spelling}"
            );
            assert_eq!(AddressSpaceFile::Maps.name(), "maps");
            assert!(procfs.lists_address_space(), "{spelling}");
            procfs.bind_task(3, 5);
            assert_eq!(
                procfs.rendered_path(backend_procfs),
                Some(Path::new(path)),
                "{spelling}"
            );
            assert_eq!(procfs.rendered_path(kernel_procfs), None, "{spelling}");
            assert_eq!(
                procfs.rendered_path(RenderedFiles::WITHOUT_CPUINFO),
                None,
                "{spelling}"
            );
            assert!(rendered_path_is_seq_file(Path::new(path)), "{spelling}");
            let rendered = procfs.into_rendered();
            assert!(rendered.rendering_template().is_empty(), "{spelling}");
            assert!(rendered.snapshot_at_first_read(), "{spelling}");
        }
    }

    /// A rendered `statm` and `io` are the kernel's files with every count
    /// zero, the bytes their sanitizers make of any kernel file, so a file
    /// Detcore renders and one the kernel opened read alike.
    #[test]
    fn a_rendered_statm_and_io_are_their_sanitized_zeros() {
        let render = |spelling: &str| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.bind_task(3, 3);
            file.set_task_incarnation(TaskIncarnation {
                process: 1,
                thread: None,
            });
            let mut file = file.into_rendered();
            let template = file.rendering_template().to_vec();
            file.initialize(template, ProcfsSnapshotContext::default());
            file.rendered_snapshot().unwrap().to_vec()
        };
        let kernel = |spelling: &str, contents: &[u8]| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            file.initialize(contents.to_vec(), ProcfsSnapshotContext::default());
            file.take(usize::MAX).unwrap()
        };
        let statm = render("/proc/self/statm");
        assert_eq!(statm, b"0 0 0 0 0 0 0\n");
        assert_eq!(
            kernel("/proc/self/statm", b"62203 7952 5707 4033 0 3255 0\n"),
            statm
        );
        let io = render("/proc/self/io");
        assert_eq!(
            io,
            b"rchar: 0\nwchar: 0\nsyscr: 0\nsyscw: 0\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n"
        );
        assert_eq!(
            kernel(
                "/proc/self/io",
                b"rchar: 4567\nwchar: 89\nsyscr: 12\nsyscw: 3\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n"
            ),
            io
        );
    }

    /// A process's `uid_map` and `gid_map` are classified by every spelling
    /// of a task's directory, stay the kernel's files (no rendered path, so
    /// the kernel keeps their writes), and read as `seq_read` without
    /// `.read_iter` does.
    #[test]
    fn id_maps_are_kernel_files_classified_by_every_task_spelling() {
        for (spelling, map) in [
            ("/proc/self/uid_map", IdMapFile::Uid),
            ("/proc/thread-self/uid_map", IdMapFile::Uid),
            ("/proc/12/uid_map", IdMapFile::Uid),
            ("/proc/12/task/34/uid_map", IdMapFile::Uid),
            ("/proc/self/task/34/uid_map", IdMapFile::Uid),
            ("/proc/self/gid_map", IdMapFile::Gid),
            ("/proc/thread-self/gid_map", IdMapFile::Gid),
            ("/proc/12/gid_map", IdMapFile::Gid),
            ("/proc/12/task/34/gid_map", IdMapFile::Gid),
        ] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert_eq!(
                file.kind,
                ProcfsKind::IdMap(map, IdMapView::Kernel),
                "{spelling}"
            );
            assert!(file.is_id_map(), "{spelling}");
            assert!(file.kernel_served(), "{spelling}");
            assert_eq!(file.per_process_name(), None, "{spelling}");
            assert_eq!(file.rendered_path(RenderedFiles::ALL), None, "{spelling}");
            assert!(!file.has_read_iter(), "{spelling}");
            assert!(ProcfsFile::of_kernel_open(Path::new(spelling), 1).is_some());
        }
        for other in [
            "/proc/uid_map",
            "/proc/self/projid_map",
            "/proc/self/setgroups",
            "/proc/self/task/uid_map",
            "/proc/self/net/uid_map",
            "/proc/x/uid_map",
        ] {
            assert!(
                ProcfsFile::from_path(Path::new(other)).is_none_or(|file| !file.is_id_map()),
                "{other}"
            );
        }
    }

    /// The task an id map belongs to, as its open finds it: the caller's
    /// process for `self`, the caller for `thread-self`, the thread below
    /// `task/`, else the task at the top of `/proc`.
    #[test]
    fn an_id_map_belongs_to_the_task_its_spelling_names() {
        let task = |spelling: &str| id_map_task_at(Path::new(spelling), 7, 9);
        assert_eq!(task("/proc/self/uid_map"), Some(7));
        assert_eq!(task("/proc/thread-self/gid_map"), Some(9));
        assert_eq!(task("/proc/12/uid_map"), Some(12));
        assert_eq!(task("/proc/12/task/34/gid_map"), Some(34));
        assert_eq!(task("/proc/self/task/34/uid_map"), Some(34));
        assert_eq!(task("/proc/self/../self/uid_map"), Some(7));
        assert_eq!(task("/proc/self/setgroups"), None);
        assert_eq!(task("/proc/self/statm"), None);
    }

    /// The task a `self` or `thread-self` spelling names, as
    /// `Detcore::selector_opener` records it ([`OpenerTask`]): Detcore's
    /// process `process` and thread `thread`, which the task's own PID
    /// namespace numbers `pid` and `tid`.
    fn id_map_opener(process: i32, thread: i32, pid: i32, tid: i32) -> Option<OpenerTask> {
        Some(OpenerTask {
            process: DetTid::from_raw(process),
            thread: DetTid::from_raw(thread),
            pid,
            tid,
            ppid: 0,
        })
    }

    /// An id map classified by its spelling stays one only where the link of
    /// the descriptor the kernel opened names the same map of the same task
    /// by number (`id_map_link_confirms_spelling`). An ordinary file called
    /// `uid_map`, as after a `dup2` of an ordinary directory over the
    /// directory descriptor while the opener waited for its turn, another
    /// task's map, a thread's map for a process's, the other map, a selector,
    /// no link, a spelling that names no map, and a selector for which no
    /// task was found confirm nothing.
    #[test]
    fn an_id_map_spelling_stands_only_where_the_opened_link_names_its_map() {
        // The caller, process 5 and thread 6, outside a nested PID namespace,
        // where Detcore's numbers and its own are the same.
        let caller = id_map_opener(5, 6, 5, 6);
        for (spelling, link, confirmed) in [
            ("/proc/self/uid_map", Some("/proc/5/uid_map"), true),
            ("/proc/self/gid_map", Some("/proc/5/gid_map"), true),
            ("/proc/5/uid_map", Some("/proc/5/uid_map"), true),
            ("/proc/6/uid_map", Some("/proc/6/uid_map"), true),
            (
                "/proc/thread-self/uid_map",
                Some("/proc/5/task/6/uid_map"),
                true,
            ),
            (
                "/proc/self/task/6/gid_map",
                Some("/proc/5/task/6/gid_map"),
                true,
            ),
            (
                "/proc/5/task/6/uid_map",
                Some("/proc/5/task/6/uid_map"),
                true,
            ),
            ("/proc/self/../self/uid_map", Some("/proc/5/uid_map"), true),
            // An ordinary file called uid_map.
            ("/proc/self/uid_map", Some("/tmp/swapped/uid_map"), false),
            ("/proc/5/uid_map", Some("/tmp/swapped/uid_map"), false),
            // Another task's map, or another thread's.
            ("/proc/self/uid_map", Some("/proc/4/uid_map"), false),
            ("/proc/5/uid_map", Some("/proc/4/uid_map"), false),
            (
                "/proc/thread-self/uid_map",
                Some("/proc/5/task/7/uid_map"),
                false,
            ),
            // A thread's map for a process's, and the reverse.
            ("/proc/self/uid_map", Some("/proc/5/task/5/uid_map"), false),
            ("/proc/thread-self/uid_map", Some("/proc/5/uid_map"), false),
            // The other map, or another file of the same task.
            ("/proc/self/uid_map", Some("/proc/5/gid_map"), false),
            ("/proc/self/uid_map", Some("/proc/5/setgroups"), false),
            // A link names its task by number, never by a selector.
            ("/proc/5/uid_map", Some("/proc/self/uid_map"), false),
            (
                "/proc/self/uid_map",
                Some("/proc/5/uid_map (deleted)"),
                false,
            ),
            ("/proc/self/uid_map", Some("uid_map"), false),
            ("/proc/self/uid_map", None, false),
            // A spelling that names no id map.
            ("/tmp/swapped/uid_map", Some("/tmp/swapped/uid_map"), false),
            ("/proc/self/status", Some("/proc/5/status"), false),
        ] {
            assert_eq!(
                id_map_link_confirms_spelling(
                    Path::new(spelling),
                    link.map(Path::new),
                    caller,
                    true
                ),
                confirmed,
                "{spelling} opened as {link:?}"
            );
        }
        // A selector for which no task was found confirms nothing.
        assert!(!id_map_link_confirms_spelling(
            Path::new("/proc/self/uid_map"),
            Some(Path::new("/proc/5/uid_map")),
            None,
            true
        ));
    }

    /// A caller in a nested PID namespace, which numbers it its own way,
    /// still confirms its own map through `self` or `thread-self`: the task
    /// `Detcore::selector_opener` records is identified by Detcore's numbers,
    /// which the procfs mount the guest reaches, the container's, gives it.
    /// So the map stays classified by its spelling, the id-map guard finds it
    /// the opener's own without a request, and it reads `0 0 1`. Another
    /// task's map, an ordinary file, and a numbered spelling, whose numbers
    /// there are not known to be the link's, confirm nothing.
    #[test]
    fn a_nested_pid_namespace_callers_selector_id_map_still_reads_root_to_root() {
        const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
        // Detcore's process 9 and thread 10, which its namespace numbers 1
        // and 2.
        let nested = id_map_opener(9, 10, 1, 2);
        for (spelling, link, confirmed) in [
            ("/proc/self/uid_map", "/proc/9/uid_map", true),
            ("/proc/thread-self/gid_map", "/proc/9/task/10/gid_map", true),
            // Another task's map, or an ordinary file.
            ("/proc/self/uid_map", "/proc/3/uid_map", false),
            ("/proc/self/uid_map", "/tmp/swapped/uid_map", false),
            // A numbered spelling.
            ("/proc/1/uid_map", "/proc/1/uid_map", false),
            ("/proc/9/uid_map", "/proc/9/uid_map", false),
        ] {
            assert_eq!(
                id_map_link_confirms_spelling(
                    Path::new(spelling),
                    Some(Path::new(link)),
                    nested,
                    false
                ),
                confirmed,
                "{spelling} opened as {link}"
            );
        }
        // Confirmed, the open stays classified by its spelling, which the
        // id-map guard (`Detcore::handle_openat`) requires; the guard finds
        // the opener's own process, binds the container's own view for a
        // caller in the container's user namespace, and the kernel's
        // `0 <host id> 1` reads `0 0 1`.
        let spelling = Path::new("/proc/self/uid_map");
        let task = id_map_task(spelling, nested, DetTid::from_raw(9), None);
        assert_eq!(task, IdMapTask::OpenersOwn);
        let view = id_map_view_at_open(true, task, None);
        assert_eq!(view, IdMapView::ContainerOwn);
        let mut file = ProcfsFile::of_kernel_open(spelling, 1).unwrap();
        file.bind_id_map_view(view);
        file.initialize(
            b"         0     123456          1\n".to_vec(),
            ProcfsSnapshotContext::default(),
        );
        assert_eq!(file.take(usize::MAX).unwrap(), ROOT_TO_ROOT);
    }

    /// The task a `self` or `thread-self` spelling names is identified by
    /// Detcore's numbers alone, never by the injected `getpid` and `gettid`
    /// answers its [`OpenerTask`] also records, as for a `stat` the kernel
    /// opened ([`ProcfsFile::kernel_stat_task`]). In a nested PID namespace
    /// those answers are the namespace's numbers, which in Detcore's table
    /// belong to other tasks: a link naming, by number, the task that holds
    /// the opener's injected number names that other task's map, and
    /// confirms nothing, whether or not numbered spellings are Detcore's.
    #[test]
    fn an_id_map_link_naming_the_openers_injected_number_confirms_nothing() {
        // Detcore's process 9 and thread 10, which its namespace numbers 1
        // and 2: Detcore's 1 and 2 are other tasks.
        let nested = id_map_opener(9, 10, 1, 2);
        for (spelling, link) in [
            ("/proc/self/uid_map", "/proc/1/uid_map"),
            ("/proc/self/gid_map", "/proc/1/gid_map"),
            ("/proc/thread-self/uid_map", "/proc/1/task/2/uid_map"),
            ("/proc/thread-self/gid_map", "/proc/9/task/2/gid_map"),
            ("/proc/thread-self/gid_map", "/proc/1/task/10/gid_map"),
            ("/proc/self/task/2/uid_map", "/proc/1/task/2/uid_map"),
        ] {
            for numbers_are_detcores in [false, true] {
                assert!(
                    !id_map_link_confirms_spelling(
                        Path::new(spelling),
                        Some(Path::new(link)),
                        nested,
                        numbers_are_detcores
                    ),
                    "{spelling} opened as {link}"
                );
            }
        }
        // By Detcore's numbers the opener's own map confirms.
        assert!(id_map_link_confirms_spelling(
            Path::new("/proc/self/uid_map"),
            Some(Path::new("/proc/9/uid_map")),
            nested,
            false
        ));
    }

    /// Below a `/proc/self` or `/proc/thread-self` directory another task
    /// opened, where Detcore keeps the open's spelling as written (no
    /// `procfs_reached`, as in a nested PID namespace), the selector names
    /// the task that directory's open named, as Linux resolved it then:
    /// `Detcore::selector_opener` gives the directory's recorded opener
    /// (`SelectorTask::below`), and only that task's map confirms the
    /// spelling, never the caller's own.
    #[test]
    fn an_id_map_below_another_tasks_selector_directory_is_that_tasks() {
        // The caller is process 5, thread 6. Process 9 opened one directory
        // (`/proc/self`), and thread 7 of the caller's process the other
        // (`/proc/thread-self`).
        let parents = SelectorTask {
            opener: id_map_opener(9, 9, 9, 9).unwrap(),
            thread_self: false,
            depth: 0,
        };
        let siblings = SelectorTask {
            opener: id_map_opener(5, 7, 5, 7).unwrap(),
            thread_self: true,
            depth: 0,
        };
        let below = |directory: SelectorTask, name: &str| {
            directory.below(Path::new(name)).map(|task| task.opener)
        };
        for (spelling, selector, link, confirmed) in [
            (
                "/proc/self/uid_map",
                below(parents, "uid_map"),
                "/proc/9/uid_map",
                true,
            ),
            (
                "/proc/self/uid_map",
                below(parents, "uid_map"),
                "/proc/5/uid_map",
                false,
            ),
            (
                "/proc/thread-self/gid_map",
                below(siblings, "gid_map"),
                "/proc/5/task/7/gid_map",
                true,
            ),
            (
                "/proc/thread-self/gid_map",
                below(siblings, "gid_map"),
                "/proc/5/task/6/gid_map",
                false,
            ),
        ] {
            assert_eq!(
                id_map_link_confirms_spelling(
                    Path::new(spelling),
                    Some(Path::new(link)),
                    selector,
                    true
                ),
                confirmed,
                "{spelling} opened as {link}"
            );
        }
        // A lookup that climbs out of the directory resolves its selector
        // again, for whoever looks it up: no recorded task, and
        // `selector_opener` then finds the caller.
        assert_eq!(below(parents, "../self/uid_map"), None);
    }

    /// An ordinary file called `uid_map` that an open returned after another
    /// thread moved an ordinary directory over its directory descriptor
    /// during the open's scheduler turn, while the stale spelling named the
    /// caller's own map: by that spelling alone, the container's view would
    /// rewrite the file's `0 42 1` to `0 0 1`, and the map's iterator would
    /// serve its reads and seeks. Its link names the ordinary file, which
    /// confirms no spelling and classifies nothing
    /// (`ProcfsFile::of_kernel_open`, by which an unconfirmed open is
    /// classified): the open is no procfs file, and the kernel serves its
    /// bytes and its position, as
    /// `an_ordinary_uid_map_keeps_its_bytes_when_a_dup2_moves_the_directory`
    /// in hermit-cli/tests/cli.rs checks end to end.
    #[test]
    fn an_ordinary_uid_map_opened_after_a_dup2_is_no_procfs_file() {
        const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
        let swapped = Path::new("/tmp/swapped/uid_map");
        // What the stale spelling alone would have served.
        let mut stale = ProcfsFile::of_kernel_open(Path::new("/proc/self/uid_map"), 1).unwrap();
        assert!(stale.id_map_read_state().is_some());
        stale.bind_id_map_view(IdMapView::ContainerOwn);
        stale.initialize(b"0 42 1\n".to_vec(), ProcfsSnapshotContext::default());
        assert_eq!(stale.take(usize::MAX).unwrap(), ROOT_TO_ROOT);
        // What the descriptor's link says.
        let caller = id_map_opener(5, 6, 5, 6);
        for spelling in [
            "/proc/self/uid_map",
            "/proc/thread-self/uid_map",
            "/proc/5/uid_map",
        ] {
            assert!(
                !id_map_link_confirms_spelling(Path::new(spelling), Some(swapped), caller, true),
                "{spelling}"
            );
        }
        assert!(ProcfsFile::of_kernel_open(swapped, 1).is_none());
    }

    /// Below a `/proc/self` directory that a process in another user
    /// namespace opened (one a guest made with `clone(CLONE_NEWUSER)`),
    /// `self` names that process, whose map holds the guest's own choice of
    /// id. The link confirms the map, and the id-map guard asks Detcore's
    /// record where that process's namespace is ([`IdMapTask::Other`]):
    /// anywhere but the opener's own, the map keeps the kernel's bytes, never
    /// `0 0 1`. The same open below the directory of a process in the
    /// opener's namespace reads `0 0 1`, and so does the opener's own process,
    /// which needs no request.
    #[test]
    fn an_id_map_below_another_namespaces_selector_directory_keeps_the_kernels_bytes() {
        use crate::scheduler::user_namespaces::UserNamespaceRelation;
        use crate::scheduler::user_namespaces::UserNamespaces;
        const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
        let theirs: &[u8] = b"         0       1000          1\n";
        let pid = DetTid::from_raw;
        // The opener, process 5 (thread 6), in the container's namespace;
        // its child 9 in a namespace the child's clone made; its child 7 in
        // the container's.
        let mut record = UserNamespaces::default();
        record.inherit(pid(5), None);
        record.inherit(pid(9), Some(pid(5)));
        record.enter_new(pid(9));
        record.inherit(pid(7), Some(pid(5)));
        let spelling = Path::new("/proc/self/uid_map");
        let read = |view: IdMapView| {
            let mut file = ProcfsFile::of_kernel_open(spelling, 1).unwrap();
            file.bind_id_map_view(view);
            file.initialize(theirs.to_vec(), ProcfsSnapshotContext::default());
            file.take(usize::MAX).unwrap()
        };
        // Below process 9's directory: its map, in a namespace below the
        // opener's.
        let nine = id_map_opener(9, 9, 9, 9);
        assert!(id_map_link_confirms_spelling(
            spelling,
            Some(Path::new("/proc/9/uid_map")),
            nine,
            true
        ));
        let task = id_map_task(spelling, nine, pid(5), Some((5, 6)));
        assert_eq!(task, IdMapTask::Other(pid(9)));
        let relation = record.relation(pid(5), pid(9));
        assert_eq!(relation, UserNamespaceRelation::Below);
        let view = id_map_view_at_open(true, task, Some(relation));
        assert_eq!(view, IdMapView::Kernel);
        assert_eq!(read(view), theirs);
        // Below process 7's: in the opener's namespace.
        let task = id_map_task(spelling, id_map_opener(7, 7, 7, 7), pid(5), Some((5, 6)));
        assert_eq!(task, IdMapTask::Other(pid(7)));
        let relation = record.relation(pid(5), pid(7));
        assert_eq!(relation, UserNamespaceRelation::Same);
        assert_eq!(
            read(id_map_view_at_open(true, task, Some(relation))),
            ROOT_TO_ROOT
        );
        // The opener's own process, by construction, and where no task was
        // asked for (no link fact to check), as before the check.
        for selector in [id_map_opener(5, 6, 5, 6), None] {
            let task = id_map_task(spelling, selector, pid(5), Some((5, 6)));
            assert_eq!(task, IdMapTask::OpenersOwn);
            assert_eq!(read(id_map_view_at_open(true, task, None)), ROOT_TO_ROOT);
        }
        // Another task with no answer, and a caller outside the container's
        // namespace, keep the kernel's view; a numbered spelling in a nested
        // PID namespace names no task.
        assert_eq!(
            id_map_view_at_open(true, IdMapTask::Other(pid(9)), None),
            IdMapView::Kernel
        );
        assert_eq!(
            id_map_view_at_open(false, IdMapTask::OpenersOwn, None),
            IdMapView::Kernel
        );
        assert_eq!(
            id_map_task(Path::new("/proc/9/uid_map"), None, pid(5), None),
            IdMapTask::Unknown
        );
    }

    /// The container namespace's own map, opened from inside that namespace
    /// ([`IdMapView::ContainerOwn`]), drops the host's id: `0 <host id> 1`
    /// reads `0 0 1`, in Linux's `"%10u %10u %10u\n"`. The open decides, never
    /// a later reader: Linux prints the map for the file's `f_cred`. Every
    /// other view keeps the kernel's bytes, a guest's own nested map among
    /// them (https://github.com/facebookexperimental/hermit/issues/439).
    #[test]
    fn the_containers_own_id_map_drops_the_host_id() {
        const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
        let read = |spelling: &str, kernel: &[u8], view: Option<IdMapView>| {
            let mut file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            if let Some(view) = view {
                file.bind_id_map_view(view);
            }
            file.initialize(kernel.to_vec(), ProcfsSnapshotContext::default());
            file.take(usize::MAX).unwrap()
        };
        let host = b"         0     123456          1\n";
        for spelling in [
            "/proc/self/uid_map",
            "/proc/thread-self/gid_map",
            "/proc/1/uid_map",
        ] {
            // Opened in the container: whoever reads the descriptor first (a
            // child it passed to a namespace of its own, say), the kernel's
            // bytes name the host's id, and they read `0 0 1`.
            assert_eq!(
                read(spelling, host, Some(IdMapView::ContainerOwn)),
                ROOT_TO_ROOT,
                "{spelling}"
            );
            // An open that could not tell, or that bound the kernel's view,
            // keeps the kernel's bytes.
            assert_eq!(read(spelling, host, None), host, "{spelling}");
            assert_eq!(
                read(spelling, host, Some(IdMapView::Kernel)),
                host,
                "{spelling}"
            );
        }
        // A namespace a guest made two levels below the container's (its
        // parent maps `1000 0 1`, it maps `0 1000 1`): its own map, opened
        // there, holds the guest's own choice of id, not a host id. Its open
        // binds the kernel's view, and it stays.
        let nested = b"         0       1000          1\n";
        assert_eq!(
            read("/proc/self/uid_map", nested, Some(IdMapView::Kernel)),
            nested
        );
        // Opened from a namespace a guest made below the container's, the
        // container's map names that namespace's id for the container's root,
        // never the host's; it stays.
        let from_below = b"         0       1000          1\n";
        assert_eq!(
            read("/proc/1/uid_map", from_below, Some(IdMapView::Kernel)),
            from_below
        );
        for kept in [
            // A map that already sends root to root.
            ROOT_TO_ROOT,
            // A namespace a guest made below the container's: its outside id
            // is the container's root, 0.
            b"      1000          0          1\n",
            // The initial namespace's whole range (a run without a user
            // namespace of its own).
            b"         0          0 4294967295\n",
            // More than one extent, or more than one id.
            b"         0     123456          1\n         1     100000      65536\n",
            b"         0     100000      65536\n",
            // Not a map Linux prints.
            b"",
            b"0 123456\n",
            b"         0     123456          1",
            b"\xff 123456 1\n",
        ] {
            assert_eq!(
                read("/proc/self/uid_map", kept, Some(IdMapView::ContainerOwn)),
                kept
            );
        }
    }

    /// Reads `file`, a process's `uid_map` or `gid_map`, as
    /// `Detcore::read_id_map` does: up to `len` bytes through its iterator,
    /// over `rendered`, at `position`, or at the file position, which such a
    /// read moves.
    fn read_id_map(
        file: &mut ProcfsFile,
        rendered: &[u8],
        position: Option<usize>,
        len: usize,
    ) -> Vec<u8> {
        let (mut cursor, offset, _) = file.id_map_read_state().unwrap();
        let start = position.unwrap_or(offset);
        let mut out = Vec::new();
        let copied = cursor
            .read(rendered, start, len, |bytes| {
                out.extend_from_slice(bytes);
                bytes.len()
            })
            .unwrap();
        file.note_id_map_read(cursor, position.is_none().then_some(start + copied));
        out
    }

    /// A process's `uid_map` or `gid_map` reads through Linux's seq_file
    /// iterator ([`seq_file::SeqCursor`]), over the map as each read or seek
    /// takes it, in the opener's view. A write the kernel took moves the file
    /// position alone, to the bytes written (`*ppos = count`); a positioned
    /// read moves the iterator alone; a seek elsewhere traverses at the seek.
    #[test]
    fn an_id_map_reads_through_its_iterator_over_the_map_as_it_is_now() {
        const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
        let host = b"         0     123456          1\n".to_vec();
        let mut file = ProcfsFile::from_path(Path::new("/proc/self/uid_map")).unwrap();
        file.bind_id_map_view(IdMapView::ContainerOwn);
        let records = |file: &mut ProcfsFile, raw: &[u8]| {
            file.initialize(raw.to_vec(), ProcfsSnapshotContext::default());
            file.take_id_map_records().unwrap()
        };
        // A child's map, read before it is written: empty.
        let empty = records(&mut file, b"");
        assert_eq!(read_id_map(&mut file, &empty, None, 64), b"");
        // A write the kernel took: the position is at the bytes written.
        file.note_id_map_written(std::num::NonZeroUsize::new(6).unwrap());
        assert_eq!(file.position(), (6, None));
        // A positioned read at 5 traverses the map as written, in the
        // opener's view, and leaves the position at 6.
        let written = records(&mut file, &host);
        assert_eq!(written, ROOT_TO_ROOT);
        assert_eq!(
            read_id_map(&mut file, &written, Some(5), 64),
            &ROOT_TO_ROOT[5..]
        );
        assert_eq!(file.position(), (6, None));
        // A read at the position traverses there in turn.
        assert_eq!(
            read_id_map(&mut file, &written, None, 64),
            &ROOT_TO_ROOT[6..]
        );
        assert_eq!(file.position(), (ROOT_TO_ROOT.len(), None));
        // A seek elsewhere traverses, and reads continue it.
        assert!(file.id_map_seek_traverses(10));
        file.seek_id_map(&written, 10);
        assert_eq!(file.position(), (10, None));
        assert_eq!(
            read_id_map(&mut file, &written, None, 5),
            &ROOT_TO_ROOT[10..15]
        );
        assert_eq!(
            read_id_map(&mut file, &written, None, 64),
            &ROOT_TO_ROOT[15..]
        );
        // A seek to where the iterator is does not traverse.
        assert!(!file.id_map_seek_traverses(ROOT_TO_ROOT.len()));
    }

    /// Where a fork copies a process's `uid_map` or `gid_map` and the tool
    /// runs in each guest process, the iterator is the record sequence the
    /// copies share: the copy that takes what the other stored continues
    /// the other's reads. A description a fork copies while its iterator is
    /// where the sequence cannot carry it is refused by name, in every copy.
    #[test]
    fn an_id_maps_iterator_is_the_sequence_a_fork_shares() {
        const ROW: &[u8] = b"         0          0          1\n";
        let mut parent = ProcfsFile::from_path(Path::new("/proc/self/uid_map")).unwrap();
        assert_eq!(read_id_map(&mut parent, ROW, None, 5), &ROW[..5]);
        assert!(parent.share_sequence());
        let mut child = parent.clone();
        assert!(child.id_map_read_state().unwrap().2);
        // The child reads the rest and stores the sequence; the parent takes
        // it, and reads the end of the file.
        assert_eq!(read_id_map(&mut child, ROW, None, 64), &ROW[5..]);
        parent.adopt_sequence(child.sequence());
        assert_eq!(parent.position(), (ROW.len(), None));
        assert_eq!(read_id_map(&mut parent, ROW, None, 64), b"");
        assert_eq!(parent.sanitize_refusal(), None);
        // A seek to 5 over a map not yet written, then a read of 10 bytes
        // once it is, which shows the first extent from its start.
        let mut file = ProcfsFile::from_path(Path::new("/proc/12/uid_map")).unwrap();
        file.seek_id_map(b"", 5);
        assert_eq!(read_id_map(&mut file, ROW, None, 10), &ROW[..10]);
        assert!(!file.share_sequence());
        assert!(
            file.clone()
                .sanitize_refusal()
                .is_some_and(|reason| reason.contains("uid_map or gid_map"))
        );
    }

    /// A process's `uid_map` and `gid_map` seek as Linux's `seq_lseek`, which
    /// `proc_uid_map_operations` uses: from the start or the position only,
    /// so SEEK_END, SEEK_DATA and SEEK_HOLE are EINVAL before and after the
    /// first read.
    #[test]
    fn an_id_map_seeks_only_from_its_start_or_position() {
        for spelling in ["/proc/self/uid_map", "/proc/12/task/34/gid_map"] {
            let file = ProcfsFile::from_path(Path::new(spelling)).unwrap();
            assert!(file.seeks_only_from_start_or_position(), "{spelling}");
        }
    }

    /// A spelling of the caller's own process's map, through `self` or
    /// `thread-self`, needs no question about namespaces at the open: the
    /// opener lives in that process's namespace. Any numbered process, even
    /// the caller's own number, is asked about.
    #[test]
    fn an_id_map_through_self_names_the_callers_process() {
        for spelling in [
            "/proc/self/uid_map",
            "/proc/thread-self/gid_map",
            "/proc/self/task/34/uid_map",
            "/proc/self/../self/gid_map",
        ] {
            assert!(id_map_names_caller(Path::new(spelling)), "{spelling}");
        }
        for spelling in [
            "/proc/1/uid_map",
            "/proc/12/task/34/gid_map",
            "/proc/self/statm",
            "/proc/self/setgroups",
        ] {
            assert!(!id_map_names_caller(Path::new(spelling)), "{spelling}");
        }
    }

    /// A rendered `arch_status` is the virtual CPU's, which the caller
    /// supplies (`InterceptedCpuid::arch_status`): nothing for a CPU without
    /// AVX-512F, as Linux prints for one, and the line with the sanitized
    /// value for a CPU with it. One the kernel opened is the virtual CPU's
    /// too where the caller supplies it, and otherwise the host's, sanitized.
    #[test]
    fn arch_status_is_the_virtual_cpus_however_it_is_opened() {
        let render = |virtual_arch_status: Vec<u8>| {
            let mut file = ProcfsFile::from_path(Path::new("/proc/self/arch_status")).unwrap();
            file.bind_task(3, 3);
            file.set_task_incarnation(TaskIncarnation {
                process: 1,
                thread: None,
            });
            let mut file = file.into_rendered();
            assert!(file.is_arch_status());
            assert_eq!(file.rendering_template(), b"");
            file.initialize(
                Vec::new(),
                ProcfsSnapshotContext {
                    virtual_arch_status: Some(virtual_arch_status),
                    ..Default::default()
                },
            );
            file.rendered_snapshot().unwrap().to_vec()
        };
        let none = crate::cpuid::InterceptedCpuid::new().arch_status();
        assert_eq!(none, b"");
        assert_eq!(render(none), b"");
        assert_eq!(
            render(b"AVX512_elapsed_ms:\t0\n".to_vec()),
            b"AVX512_elapsed_ms:\t0\n"
        );
        let kernel = |virtual_arch_status: Option<Vec<u8>>| {
            let mut file = ProcfsFile::from_path(Path::new("/proc/self/arch_status")).unwrap();
            assert!(file.is_arch_status());
            file.initialize(
                b"AVX512_elapsed_ms:\t1234\n".to_vec(),
                ProcfsSnapshotContext {
                    virtual_arch_status,
                    ..Default::default()
                },
            );
            file.take(usize::MAX).unwrap()
        };
        // The host's AVX-512 line does not show through a virtual CPU
        // without AVX-512F.
        assert_eq!(kernel(Some(Vec::new())), b"");
        // Where the guest sees the host's CPU, it sees the host's file.
        assert_eq!(kernel(None), b"AVX512_elapsed_ms:\t0\n");
    }

    /// `/proc/diskstats` is a system-wide file Detcore renders: its snapshot
    /// starts from the host's file as the run first read it, which the caller
    /// asks the coordinator for, and the sanitizer gives every device its
    /// fixed counters. Its table would not fit a placeholder's name, so a new
    /// image renders it again, from the same table.
    #[test]
    fn a_rendered_diskstats_is_the_hosts_devices_with_fixed_counters() {
        let file = ProcfsFile::from_path(Path::new("/proc/diskstats")).unwrap();
        assert_eq!(
            file.rendered_path(RenderedFiles::WITHOUT_CPUINFO),
            Some(Path::new("/proc/diskstats"))
        );
        assert_eq!(file.per_process_name(), None);
        assert!(file.snapshot_is_rerendered());
        assert!(!file.snapshot_is_fixed());
        assert!(!file.snapshot_at_first_read());
        assert!(!file.renders_host_diskstats());
        let mut rendered = file.into_rendered();
        assert!(rendered.renders_host_diskstats());
        assert_eq!(rendered.rendering_template(), b"");
        let host = b"259 0 nvme0n1 1486559228 164922235 44049211672 167657039 6000498482 133176807 228996891904 1978102505 0 108878019 2181171797 161425629 57411256 60763108800 35412252 0 0\n   7       0 loop0 31 0 64 7 0 0 0 0 0 4 7 0 0 0 0 0 0\n";
        rendered.initialize(host.to_vec(), ProcfsSnapshotContext::default());
        assert_eq!(
            rendered.rendered_snapshot().unwrap(),
            sanitize_diskstats(host).as_slice()
        );
        assert_eq!(
            rendered.rendered_snapshot().unwrap(),
            b"259 0 nvme0n1 1 0 8 0 1 0 8 0 0 0 0 0 0 0 0 0 0\n7 0 loop0 1 0 8 0 1 0 8 0 0 0 0 0 0 0 0 0 0\n"
        );
    }
}
