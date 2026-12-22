/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What `Detcore::determinize_stat` reads of the configuration: whether the
//! run records or replays (`recordreplay_modes`) and its epoch. It reads them
//! without copying the configuration, whose container mount lists made every
//! stat-family call allocate once per mount.

use std::path::Path;

use chrono::TimeZone;
use chrono::Utc;
use detcore_model::time::LogicalTime;
use reverie::Errno;
use reverie::Error;
use reverie::GlobalRPC;
use reverie::GlobalTool;
use reverie::Guest;
use reverie::Tid;
use reverie::Tool;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::LocalMemory;
use reverie::syscalls::StatxMask;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Timespec;

use super::ProcfsEntry;
use super::rendered_entry;
use super::utimensat_witnessed_time;
use crate::Detcore;
use crate::config::Config;
use crate::procfs::RenderedFiles;
use crate::procfs_inode;
use crate::stat::DetStat;
use crate::tool_global::FileTime;
use crate::tool_global::FileTimeUpdate;
use crate::tool_global::GlobalState;
use crate::tool_global::set_file_times;
use crate::types::DetInode;
use crate::types::DetPid;
use crate::types::RawInode;

/// A thread whose RPCs reach a real global tool, and which does nothing else.
struct StatGuest<'a> {
    config: &'a Config,
    global: &'a GlobalState,
    thread: crate::ThreadState<crate::SeededMode>,
    sender: Tid,
}

struct NoStack;
struct NoStackGuard;
impl Drop for NoStackGuard {
    fn drop(&mut self) {}
}
impl reverie::Stack for NoStack {
    type StackGuard = NoStackGuard;
    fn size(&self) -> usize {
        panic!("determinizing a stat must not use the guest stack")
    }
    fn capacity(&self) -> usize {
        panic!("determinizing a stat must not use the guest stack")
    }
    fn push<'stack, T>(&mut self, _: T) -> Addr<'stack, T> {
        panic!("determinizing a stat must not use the guest stack")
    }
    fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
        panic!("determinizing a stat must not use the guest stack")
    }
    fn commit(self) -> Result<Self::StackGuard, Errno> {
        panic!("determinizing a stat must not use the guest stack")
    }
}

#[reverie::tool]
impl GlobalRPC<GlobalState> for StatGuest<'_> {
    async fn send_rpc(
        &self,
        message: <GlobalState as GlobalTool>::Request,
    ) -> <GlobalState as GlobalTool>::Response {
        self.global.receive_rpc(self.sender, message).await
    }
    fn config(&self) -> &Config {
        self.config
    }
}

#[reverie::tool]
impl Guest<Detcore> for StatGuest<'_> {
    type Memory = LocalMemory;
    type Stack = NoStack;

    fn tid(&self) -> Tid {
        self.sender
    }
    fn pid(&self) -> Tid {
        self.sender
    }
    fn ppid(&self) -> Option<Tid> {
        None
    }
    fn memory(&self) -> Self::Memory {
        LocalMemory::new()
    }
    fn thread_state(&self) -> &crate::ThreadState<crate::SeededMode> {
        &self.thread
    }
    fn thread_state_mut(&mut self) -> &mut crate::ThreadState<crate::SeededMode> {
        &mut self.thread
    }
    async fn regs(&mut self) -> libc::user_regs_struct {
        panic!("determinizing a stat must not read registers")
    }
    async fn stack(&mut self) -> Self::Stack {
        panic!("determinizing a stat must not use the guest stack")
    }
    async fn daemonize(&mut self) {
        panic!("determinizing a stat must not daemonize")
    }
    async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
        panic!("determinizing a stat must not inject {:?}", call.number())
    }
    async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
        panic!("determinizing a stat must not retire the guest")
    }
    fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("determinizing a stat must not set a timer")
    }
    fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("determinizing a stat must not set a timer")
    }
    fn read_clock(&mut self) -> Result<u64, Error> {
        panic!("determinizing a stat must not read the clock")
    }
}

/// The rendered procfs file the cases name, by its path within procfs.
const UUID_WITHIN: &str = "/sys/kernel/random/uuid";

/// A host stat of a rendered procfs file as the kernel reports it: a regular
/// file, mode 0444, one link, and a modification time that is not canonical
/// (`CANONICAL_FILE_MTIME_SECONDS`), so that a file Detcore numbers reports
/// the epoch.
fn host_uuid_stat() -> DetStat {
    let mut stat = DetStat {
        mode: libc::S_IFREG | 0o444,
        dev: 0x16,
        inode: 4242,
        ..DetStat::default()
    };
    let host_time = Timespec {
        tv_sec: 1_700_000_000,
        tv_nsec: 5,
    };
    stat.atime = host_time;
    stat.btime = host_time;
    stat.ctime = host_time;
    stat.mtime = host_time;
    stat
}

/// A configuration like a container's: mount-table rewrites present, which
/// `determinize_stat` must not need, and the two fields it reads.
fn config(recordreplay_modes: bool, epoch: chrono::DateTime<Utc>) -> Config {
    Config {
        recordreplay_modes,
        epoch,
        virtualize_metadata: true,
        mountinfo_device_rewrites: (0..64).map(|i| (i, i + 1000)).collect(),
        mountinfo_mount_ids: (100..164).collect(),
        mount_id_assignment_order: (100..164).collect(),
        ..Config::default()
    }
}

/// `rendered_entry` names a rendered procfs file only outside record and
/// replay, where Detcore renders procfs files at all.
#[test]
fn rendered_entry_names_rendered_files_only_outside_record_and_replay() {
    let procfs = ProcfsEntry::At(UUID_WITHIN.into());
    let stat = host_uuid_stat();
    let path = rendered_entry(&procfs, &stat, false, RenderedFiles::ALL)
        .expect("the uuid file is rendered");
    assert_eq!(path, Path::new("/proc/sys/kernel/random/uuid"));
    assert_eq!(
        rendered_entry(&procfs, &stat, true, RenderedFiles::ALL),
        None
    );
}

/// For each record/replay mode and two epochs, the determinized stat of a
/// rendered procfs file and of a container stdio stream (an inode override):
/// atime, ctime and btime are the configured epoch; the stream keeps its
/// inode and reports the epoch as its mtime; the procfs file reports its
/// rendered inode outside record and replay, and a pool inode in them.
#[tokio::test]
async fn determinize_stat_reads_the_mode_and_epoch_it_is_configured_with() {
    let epochs = [
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(1999, 12, 31, 23, 59, 58).unwrap(),
    ];
    let rendered = procfs_inode::rendered_inode(Path::new("/proc/sys/kernel/random/uuid"));
    for recordreplay_modes in [false, true] {
        for epoch in epochs {
            let config = config(recordreplay_modes, epoch);
            let epoch_tp = Timespec {
                tv_sec: epoch.timestamp(),
                tv_nsec: epoch.timestamp_subsec_nanos() as i64,
            };
            let process = DetPid::from_raw(7);
            let global = GlobalState::init_global_state(&config).await;
            let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
            let mut thread = crate::ThreadState::<crate::SeededMode>::new(process, &config, ());
            thread.detpid = Some(process);
            let mut guest = StatGuest {
                config: &config,
                global: &global,
                thread,
                sender: Tid::from_raw(process.as_raw()),
            };
            let case = format!("recordreplay_modes={recordreplay_modes} epoch={epoch}");

            let stream = tool
                .determinize_stat(
                    &mut guest,
                    host_uuid_stat(),
                    Some(DetInode::mint(3)),
                    ProcfsEntry::NotProcfs,
                )
                .await
                .unwrap();
            assert_eq!(stream.inode, 3, "{case}");
            for (field, time) in [
                ("atime", stream.atime),
                ("btime", stream.btime),
                ("ctime", stream.ctime),
                ("mtime", stream.mtime),
            ] {
                assert_eq!(time, epoch_tp, "stream {field}: {case}");
            }

            let procfs = tool
                .determinize_stat(
                    &mut guest,
                    host_uuid_stat(),
                    None,
                    ProcfsEntry::At(UUID_WITHIN.into()),
                )
                .await
                .unwrap();
            if recordreplay_modes {
                assert_ne!(procfs.inode, rendered, "{case}");
                assert_ne!(procfs.inode, 4242, "a host inode leaked: {case}");
            } else {
                assert_eq!(procfs.inode, rendered, "{case}");
            }
            assert!(procfs.mask.contains(StatxMask::STATX_MTIME), "{case}");
            for (field, time) in [
                ("atime", procfs.atime),
                ("btime", procfs.btime),
                ("ctime", procfs.ctime),
                ("mtime", procfs.mtime),
            ] {
                assert_eq!(time, epoch_tp, "procfs {field}: {case}");
            }
        }
    }
}

/// A Detcore placeholder (a memfd standing in for a rendered procfs file,
/// however the guest reached it) is answered with the rendered file's
/// metadata outside record and replay, and like any other file in them: the
/// third place `determinize_stat` reads the record/replay flag.
///
/// The placeholder registry is per tool process; Nextest runs each test in a
/// process of its own, and the identity below is one no kernel object of the
/// test process has.
#[tokio::test]
async fn determinize_stat_answers_a_placeholder_only_outside_record_and_replay() {
    const PLACEHOLDER_DEV: u64 = 0x0bad_f00d;
    const PLACEHOLDER_INO: u64 = 0x7d00_0001;
    let uuid = Path::new("/proc/sys/kernel/random/uuid");
    super::rendered_procfs::register_placeholder(PLACEHOLDER_DEV, PLACEHOLDER_INO, uuid);
    let rendered = procfs_inode::rendered_inode(uuid);
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let epoch_tp = Timespec {
        tv_sec: epoch.timestamp(),
        tv_nsec: epoch.timestamp_subsec_nanos() as i64,
    };
    for recordreplay_modes in [false, true] {
        let config = config(recordreplay_modes, epoch);
        let process = DetPid::from_raw(7);
        let global = GlobalState::init_global_state(&config).await;
        let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
        let mut thread = crate::ThreadState::<crate::SeededMode>::new(process, &config, ());
        thread.detpid = Some(process);
        let mut guest = StatGuest {
            config: &config,
            global: &global,
            thread,
            sender: Tid::from_raw(process.as_raw()),
        };
        let case = format!("recordreplay_modes={recordreplay_modes}");
        let memfd = DetStat {
            mode: libc::S_IFREG | 0o600,
            dev: PLACEHOLDER_DEV,
            inode: PLACEHOLDER_INO,
            ..host_uuid_stat()
        };
        let stat = tool
            .determinize_stat(&mut guest, memfd, None, ProcfsEntry::NotProcfs)
            .await
            .unwrap();
        if recordreplay_modes {
            assert_ne!(stat.inode, rendered, "{case}");
            assert_ne!(stat.inode, PLACEHOLDER_INO, "a host inode leaked: {case}");
            assert_eq!(stat.mode, libc::S_IFREG | 0o600, "{case}");
        } else {
            assert_eq!(stat.inode, rendered, "{case}");
            assert_eq!(stat.mode & libc::S_IFMT, libc::S_IFREG, "{case}");
            assert_eq!(stat.mode & 0o7777, 0o444, "{case}");
        }
        for (field, time) in [
            ("atime", stat.atime),
            ("btime", stat.btime),
            ("ctime", stat.ctime),
            ("mtime", stat.mtime),
        ] {
            assert_eq!(time, epoch_tp, "placeholder {field}: {case}");
        }
    }
}

/// A directory's host link count is two plus its subdirectory count on
/// file systems that count links, so a shared ancestor such as `/home`
/// reports a different count whenever another process adds or removes a
/// subdirectory. The determinized stat reports 1, as file systems that do
/// not count directory links do; a regular file keeps its host count,
/// which names the guest's own hard links.
#[tokio::test]
async fn determinize_stat_reports_one_link_for_directories_only() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let process = DetPid::from_raw(7);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
    let mut thread = crate::ThreadState::<crate::SeededMode>::new(process, &config, ());
    thread.detpid = Some(process);
    let mut guest = StatGuest {
        config: &config,
        global: &global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    };
    let host_stat = |mode: u32, nlink: u64| {
        let mut stat = host_uuid_stat();
        stat.mode = mode;
        stat.nlink = nlink;
        stat
    };

    let directory = tool
        .determinize_stat(
            &mut guest,
            host_stat(libc::S_IFDIR | 0o755, 5),
            None,
            ProcfsEntry::NotProcfs,
        )
        .await
        .unwrap();
    assert_eq!(
        directory.nlink, 1,
        "directory link count must not leak the host's subdirectory count"
    );
    assert_eq!(directory.size, 4096);

    let file = tool
        .determinize_stat(
            &mut guest,
            host_stat(libc::S_IFREG | 0o644, 3),
            None,
            ProcfsEntry::NotProcfs,
        )
        .await
        .unwrap();
    assert_eq!(
        file.nlink, 3,
        "a regular file's hard-link count is guest-visible semantics"
    );
}

/// Runs one stat through `determinize_stat` under `config`, with the
/// thread's backend-supplied host ID set as a virtual-ID backend sets it.
async fn determinized(
    config: &Config,
    physical_tid: Option<i32>,
    stat: DetStat,
    procfs: ProcfsEntry,
) -> DetStat {
    let process = DetPid::from_raw(7);
    let global = GlobalState::init_global_state(config).await;
    let tool = Detcore::new(Tid::from_raw(process.as_raw()), config);
    let mut thread = crate::ThreadState::<crate::SeededMode>::new(process, config, ());
    thread.detpid = Some(process);
    thread.physical_tid = physical_tid;
    let mut guest = StatGuest {
        config,
        global: &global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    };
    tool.determinize_stat(&mut guest, stat, None, procfs)
        .await
        .unwrap()
}

/// The nlink pin's edges: it follows the statx mask field by field, it
/// preserves a deleted directory's zero, it applies to an autofs-like
/// directory on the DBT path where the size pin abstains, and a proved
/// procfs directory keeps its host count.
#[tokio::test]
async fn determinize_stat_nlink_pin_edges() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let cfg = config(false, epoch);
    let dir_stat = |mask: StatxMask, nlink: u64, size: i64| {
        let mut stat = host_uuid_stat();
        stat.mode = libc::S_IFDIR | 0o755;
        stat.mask = mask;
        stat.nlink = nlink;
        stat.size = size;
        stat.blksize = 1024;
        stat
    };

    // NLINK without SIZE: nlink pinned, size untouched.
    let stat = determinized(
        &cfg,
        None,
        dir_stat(StatxMask::STATX_NLINK, 5, 12_345),
        ProcfsEntry::NotProcfs,
    )
    .await;
    assert_eq!(stat.nlink, 1);
    assert_eq!(stat.size, 12_345, "size pin must not follow the nlink pin");

    // SIZE without NLINK: size pinned, nlink untouched.
    let stat = determinized(
        &cfg,
        None,
        dir_stat(StatxMask::STATX_SIZE, 5, 999),
        ProcfsEntry::NotProcfs,
    )
    .await;
    assert_eq!(stat.size, 4096);
    assert_eq!(stat.blksize, 4096, "the size pin also pins blksize");
    assert_eq!(stat.nlink, 5, "no STATX_NLINK, no nlink pin");

    // A deleted directory (mkdir, open(O_DIRECTORY), rmdir, fstat) keeps 0.
    let stat = determinized(
        &cfg,
        None,
        dir_stat(StatxMask::STATX_BASIC_STATS, 0, 4096),
        ProcfsEntry::NotProcfs,
    )
    .await;
    assert_eq!(
        stat.nlink, 0,
        "a deleted directory's zero must be preserved"
    );

    // An autofs-like directory (anonymous device, 1024-byte blocks) on the
    // DBT path: the size pin abstains (unprovable procfs signature), the
    // nlink pin does not.
    let mut dbt_config = config(false, epoch);
    dbt_config.backend = reverie::BackendCapabilities::DBT;
    let mut autofs = dir_stat(StatxMask::STATX_BASIC_STATS, 3, 1234);
    autofs.dev = libc::makedev(0, 42);
    autofs.blksize = 1024;
    let stat = determinized(&dbt_config, Some(4242), autofs, ProcfsEntry::NotProcfs).await;
    assert_eq!(
        stat.nlink, 1,
        "DBT must pin an autofs-like directory's nlink"
    );
    assert_eq!(stat.size, 1234, "the size pin still abstains on this path");
    assert_eq!(stat.blksize, 1024, "the blksize pin abstains with it");

    // A proved procfs directory keeps its host count: `/proc/<pid>/fd`
    // reports nlink 2 and carries its descriptor count in its size.
    let stat = determinized(
        &cfg,
        None,
        dir_stat(StatxMask::STATX_BASIC_STATS, 2, 7),
        ProcfsEntry::At("/7/fd".into()),
    )
    .await;
    assert_eq!(stat.nlink, 2, "a proved procfs directory keeps its count");
    assert_eq!(stat.size, 7, "a proved procfs directory keeps its size");
}

/// A regular file's block count is derived from its size at a fixed
/// 4096-byte unit, never from the host allocator: the same 91,320-byte
/// file reports 184 whether the host laid it out contiguously (184) or
/// in more than four extents with an extent-tree block (192), the pair
/// that diverged under `--verify` in hermit#462. A sparse file and a
/// fallocate reservation beyond EOF are likewise invisible in the
/// count, and `st_blksize` is pinned to the same unit.
#[tokio::test]
async fn determinize_stat_derives_blocks_from_size() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let cfg = config(false, epoch);
    let reg_stat = |size: i64, blocks: i64, blksize: i64| {
        let mut stat = host_uuid_stat();
        stat.mode = libc::S_IFREG | 0o644;
        stat.size = size;
        stat.blocks = blocks;
        stat.blksize = blksize;
        stat
    };

    for host_blocks in [184, 192] {
        let stat = determinized(
            &cfg,
            None,
            reg_stat(91_320, host_blocks, 1024),
            ProcfsEntry::NotProcfs,
        )
        .await;
        assert_eq!(stat.blocks, 184, "host blocks {host_blocks} must not leak");
        assert_eq!(stat.blksize, 4096);
    }

    // Sparse: 1 MiB with one allocated host block reports dense.
    let stat = determinized(
        &cfg,
        None,
        reg_stat(1 << 20, 8, 4096),
        ProcfsEntry::NotProcfs,
    )
    .await;
    assert_eq!(stat.blocks, 2048);

    // fallocate(KEEP_SIZE) reservation: 4 KiB size, 1 MiB reserved.
    let stat = determinized(
        &cfg,
        None,
        reg_stat(4096, 2048, 4096),
        ProcfsEntry::NotProcfs,
    )
    .await;
    assert_eq!(stat.blocks, 8);

    // Empty files take no blocks, whatever the host still shows.
    let stat = determinized(&cfg, None, reg_stat(0, 8, 4096), ProcfsEntry::NotProcfs).await;
    assert_eq!(stat.blocks, 0);

    // Without STATX_BLOCKS in the mask the field is not reported, so it
    // is left alone; `st_blksize`, always reported, is still pinned.
    let mut unmasked = reg_stat(91_320, 192, 1024);
    unmasked.mask = StatxMask::STATX_SIZE;
    let stat = determinized(&cfg, None, unmasked, ProcfsEntry::NotProcfs).await;
    assert_eq!(stat.blocks, 192, "no STATX_BLOCKS, no blocks pin");
    assert_eq!(stat.blksize, 4096);

    // A proved procfs file keeps the kernel's count and block size.
    let stat = determinized(
        &cfg,
        None,
        reg_stat(0, 0, 1024),
        ProcfsEntry::At("/version".into()),
    )
    .await;
    assert_eq!(stat.blksize, 1024, "a proved procfs file keeps its blksize");

    // Fifos, sockets and devices allocate no file data and report 0,
    // never a host count (ext4 counts an external xattr block in
    // `i_blocks` for every file type).
    for mode in [
        libc::S_IFIFO | 0o644,
        libc::S_IFSOCK | 0o755,
        libc::S_IFCHR | 0o666,
        libc::S_IFBLK | 0o660,
    ] {
        let mut host = reg_stat(0, 8, 4096);
        host.mode = mode;
        let stat = determinized(&cfg, None, host, ProcfsEntry::NotProcfs).await;
        assert_eq!(stat.blocks, 0, "mode {mode:#o} must report 0 blocks");
    }
}

/// A symlink follows ext4's rule whatever the host file system: a
/// target under 60 bytes lives in the inode (0 blocks); a longer one
/// takes one 4096-byte block (8 units).
#[tokio::test]
async fn determinize_stat_symlink_blocks_follow_the_ext4_rule() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let cfg = config(false, epoch);
    let link_stat = |size: i64, blocks: i64| {
        let mut stat = host_uuid_stat();
        stat.mode = libc::S_IFLNK | 0o777;
        stat.size = size;
        stat.blocks = blocks;
        stat.blksize = 1024;
        stat
    };

    let stat = determinized(&cfg, None, link_stat(10, 8), ProcfsEntry::NotProcfs).await;
    assert_eq!(stat.blocks, 0, "a fast symlink takes no block");
    assert_eq!(stat.blksize, 4096);

    let stat = determinized(&cfg, None, link_stat(100, 0), ProcfsEntry::NotProcfs).await;
    assert_eq!(stat.blocks, 8, "a long symlink takes one block");
}

// Virtual-atime cases, on the `StatGuest` harness above: a guest-set atime
// reads back from stat, `UTIME_OMIT` leaves it, `UTIME_NOW` reads as the
// virtual now, and an unset atime reads as the epoch. The epoch-configured
// cases above (stdio stream, rendered procfs file, placeholder) never
// consult the inode pool and keep asserting atime = epoch.

/// A plain host file stat on device 0x16 / inode 4242 (the `host_uuid_stat`
/// identity, but a regular file Detcore numbers through the pool).
fn host_file_stat() -> DetStat {
    let mut stat = host_uuid_stat();
    stat.mode = libc::S_IFREG | 0o644;
    stat
}

#[tokio::test]
async fn determinize_stat_reports_virtual_atime_after_explicit_set() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let process = DetPid::from_raw(7);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
    let mut thread = crate::ThreadState::new(process, &config, ());
    thread.detpid = Some(process);
    let mut guest = StatGuest {
        config: &config,
        global: &global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    };

    let host = host_file_stat();
    let raw = RawInode::new(host.dev, host.inode);

    // utimensat with [atime=10, mtime=20], as the gVisor cases set them.
    set_file_times(
        &mut guest,
        raw,
        Some(FileTimeUpdate::Explicit(FileTime { sec: 10, nsec: 0 })),
        Some(FileTimeUpdate::Explicit(FileTime { sec: 20, nsec: 0 })),
    )
    .await;

    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(
        stat.atime,
        Timespec {
            tv_sec: 10,
            tv_nsec: 0
        },
        "stat must report the virtual atime, not the epoch"
    );
    assert_eq!(
        stat.mtime,
        Timespec {
            tv_sec: 20,
            tv_nsec: 0
        }
    );
    // ctime/btime stay epoch: the kernel owns them and guests cannot set them.
    let epoch_tp = Timespec {
        tv_sec: epoch.timestamp(),
        tv_nsec: epoch.timestamp_subsec_nanos() as i64,
    };
    assert_eq!(stat.ctime, epoch_tp);
    assert_eq!(stat.btime, epoch_tp);

    // UTIME_OMIT shape: atime omitted (None), mtime replaced. Atime survives.
    set_file_times(
        &mut guest,
        raw,
        None,
        Some(FileTimeUpdate::Explicit(FileTime { sec: 30, nsec: 0 })),
    )
    .await;
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(stat.atime.tv_sec, 10, "UTIME_OMIT must leave atime alone");
    assert_eq!(stat.mtime.tv_sec, 30);
}

#[tokio::test]
async fn determinize_stat_reports_epoch_atime_until_one_is_set() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let process = DetPid::from_raw(7);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
    let mut thread = crate::ThreadState::new(process, &config, ());
    thread.detpid = Some(process);
    let mut guest = StatGuest {
        config: &config,
        global: &global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    };

    // No set at all: unresolved atime reads as the epoch. This pins the
    // neighbour behaviour `detcore/tests/lit/fstat` FileChecks
    // (`st_atime: 1767225600` for untouched files).
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(stat.atime.tv_sec, 1_767_225_600);

    // An explicit zero is a value, not "unresolved": it must read back as 0
    // (the `UtimeTest.ZeroAtimeandMtime` shape).
    let host = host_file_stat();
    set_file_times(
        &mut guest,
        RawInode::new(host.dev, host.inode),
        Some(FileTimeUpdate::Explicit(FileTime { sec: 0, nsec: 0 })),
        Some(FileTimeUpdate::Explicit(FileTime { sec: 0, nsec: 0 })),
    )
    .await;
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(
        stat.atime,
        Timespec {
            tv_sec: 0,
            tv_nsec: 0
        }
    );
    assert_eq!(
        stat.mtime,
        Timespec {
            tv_sec: 0,
            tv_nsec: 0
        }
    );
}

#[tokio::test]
async fn determinize_stat_reports_virtual_now_after_utime_now() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let process = DetPid::from_raw(7);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
    let mut thread = crate::ThreadState::new(process, &config, ());
    thread.detpid = Some(process);
    let mut guest = StatGuest {
        config: &config,
        global: &global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    };
    let host = host_file_stat();
    let raw = RawInode::new(host.dev, host.inode);

    // At t0 virtual now is the epoch: UTIME_NOW reads back as the epoch,
    // indistinguishable in value from unset, and must not read as host now.
    set_file_times(
        &mut guest,
        raw,
        Some(FileTimeUpdate::Now),
        Some(FileTimeUpdate::Now),
    )
    .await;
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    let epoch_tp = Timespec {
        tv_sec: epoch.timestamp(),
        tv_nsec: epoch.timestamp_subsec_nanos() as i64,
    };
    assert_eq!(stat.atime, epoch_tp, "UTIME_NOW at t0 must read as epoch");
    assert_eq!(stat.mtime, epoch_tp, "UTIME_NOW at t0 must read as epoch");

    // Advance virtual time past the epoch, then UTIME_NOW on both fields:
    // stat must read that virtual now exactly, never host now.
    let advanced = LogicalTime::from_nanos(
        u64::try_from(epoch.timestamp_nanos_opt().unwrap()).unwrap() + 42_000_000_005,
    );
    guest.thread.thread_logical_time.advance_to(advanced);
    set_file_times(
        &mut guest,
        raw,
        Some(FileTimeUpdate::Now),
        Some(FileTimeUpdate::Now),
    )
    .await;
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    let expected = Timespec {
        tv_sec: epoch.timestamp() + 42,
        tv_nsec: 5,
    };
    assert_eq!(stat.atime, expected, "UTIME_NOW atime must be virtual now");
    assert_eq!(stat.mtime, expected, "UTIME_NOW mtime must be virtual now");
}

// Explicit stored times outside the logical clock's range, on the same
// harness: each field goes through the witness a successful `utimensat`
// applies (`utimensat_witnessed_time`), the SetFileTimes RPC and the stat,
// and reads back as the kernel stored it. The virtual time used to clamp a
// time before 1970 to 0 and saturate one past the clock's range.

/// A thread of process 7 on the `StatGuest` harness.
fn file_guest<'a>(config: &'a Config, global: &'a GlobalState) -> StatGuest<'a> {
    let process = DetPid::from_raw(7);
    let mut thread = crate::ThreadState::new(process, config, ());
    thread.detpid = Some(process);
    StatGuest {
        config,
        global,
        thread,
        sender: Tid::from_raw(process.as_raw()),
    }
}

/// A time half a second before the epoch, as a guest requests it and as a
/// filesystem with nanosecond timestamps stores it.
const BEFORE_1970: Timespec = Timespec {
    tv_sec: -1,
    tv_nsec: 500_000_000,
};

/// An explicit pre-1970 atime with the mtime omitted (`UTIME_OMIT`) is
/// stored and read back exactly, and the mtime stays as it was.
#[tokio::test]
async fn determinize_stat_reports_a_pre_1970_atime_exactly() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(7), &config);
    let mut guest = file_guest(&config, &global);
    let host = host_file_stat();
    let raw = RawInode::new(host.dev, host.inode);

    // A distinct mtime first, so that the unchanged mtime is not the epoch.
    let mtime = Timespec {
        tv_sec: 1_333_333_333,
        tv_nsec: 0,
    };
    set_file_times(
        &mut guest,
        raw,
        None,
        utimensat_witnessed_time(Some(mtime), mtime.tv_sec, mtime.tv_nsec),
    )
    .await;
    let before = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(before.mtime, mtime);

    // The kernel stored the request as it was.
    let atime = utimensat_witnessed_time(Some(BEFORE_1970), -1, 500_000_000);
    assert_eq!(
        atime,
        Some(FileTimeUpdate::Explicit(FileTime {
            sec: -1,
            nsec: 500_000_000,
        })),
        "the witness keeps the stored seconds, negative as they are"
    );
    let omitted = utimensat_witnessed_time(None, mtime.tv_sec, mtime.tv_nsec);
    assert_eq!(omitted, None, "UTIME_OMIT leaves the mtime alone");
    set_file_times(&mut guest, raw, atime, omitted).await;

    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(stat.atime, BEFORE_1970, "the atime is read back exactly");
    assert_eq!(stat.mtime, before.mtime, "the omitted mtime is unchanged");
}

/// The mirror case: an explicit pre-1970 mtime with the atime omitted is
/// stored and read back exactly, and the atime stays as it was.
#[tokio::test]
async fn determinize_stat_reports_a_pre_1970_mtime_exactly() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(7), &config);
    let mut guest = file_guest(&config, &global);
    let host = host_file_stat();
    let raw = RawInode::new(host.dev, host.inode);

    // A distinct atime first, so that the unchanged atime is not the epoch.
    let atime = Timespec {
        tv_sec: 1_111_111_111,
        tv_nsec: 0,
    };
    set_file_times(
        &mut guest,
        raw,
        utimensat_witnessed_time(Some(atime), atime.tv_sec, atime.tv_nsec),
        None,
    )
    .await;
    let before = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(before.atime, atime);

    let omitted = utimensat_witnessed_time(None, atime.tv_sec, atime.tv_nsec);
    assert_eq!(omitted, None, "UTIME_OMIT leaves the atime alone");
    // The kernel stored the request as it was.
    let mtime = utimensat_witnessed_time(Some(BEFORE_1970), -1, 500_000_000);
    assert_eq!(
        mtime,
        Some(FileTimeUpdate::Explicit(FileTime {
            sec: -1,
            nsec: 500_000_000,
        })),
        "the witness keeps the stored seconds, negative as they are"
    );
    set_file_times(&mut guest, raw, omitted, mtime).await;

    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(stat.mtime, BEFORE_1970, "the mtime is read back exactly");
    assert_eq!(stat.atime, before.atime, "the omitted atime is unchanged");
}

/// A stored time past the logical clock's range (its u64 nanoseconds end
/// in 2554) is read back exactly, not saturated, on both fields; and a
/// stored time outside the granularity window below the request is no
/// witness.
#[tokio::test]
async fn determinize_stat_reports_a_far_future_time_unsaturated() {
    let epoch = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = config(false, epoch);
    let global = GlobalState::init_global_state(&config).await;
    let tool = Detcore::new(Tid::from_raw(7), &config);
    let mut guest = file_guest(&config, &global);
    let host = host_file_stat();
    let raw = RawInode::new(host.dev, host.inode);

    let far = Timespec {
        tv_sec: 20_000_000_000,
        tv_nsec: 123,
    };
    let update = utimensat_witnessed_time(Some(far), far.tv_sec, far.tv_nsec);
    assert_eq!(
        update,
        Some(FileTimeUpdate::Explicit(FileTime {
            sec: 20_000_000_000,
            nsec: 123,
        }))
    );
    set_file_times(&mut guest, raw, update, update).await;
    let stat = tool
        .determinize_stat(&mut guest, host_file_stat(), None, ProcfsEntry::NotProcfs)
        .await
        .unwrap();
    assert_eq!(stat.atime, far, "the atime is not saturated");
    assert_eq!(stat.mtime, far, "the mtime is not saturated");

    // Stored a whole second below the request, or above it: no witness.
    assert_eq!(
        utimensat_witnessed_time(Some(far), far.tv_sec - 1, far.tv_nsec),
        None
    );
    assert_eq!(utimensat_witnessed_time(Some(BEFORE_1970), 0, 0), None);
}
