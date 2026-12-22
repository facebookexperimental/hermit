/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Opt-in core files for guest threads killed by a core-dumping signal.
//!
//! The ptrace backend offers each thread of such a process at its exit stop
//! ([`reverie::GlobalTool::on_fatal_signal_exit`]), after the kernel's fatal
//! decision. The first thread of the process to be offered keeps one core for
//! the whole process, if one of its threads ran the kernel's core dump step
//! ([`Death::of`]); the threads offered after it keep nothing ([`Kept`]). A
//! process the kernel would not dump, for example one that is not dumpable,
//! gets no core. The core holds the registers of every thread the kernel's
//! own dump would hold, the thread that took the signal first ([`gather`]).
//! It is one ELF core, compressed as a sequence of zstd frames, in
//! [`FatalCoreCapture::dir`]. The capture only reads the stopped guest,
//! through procfs and ptrace register reads, so the guest observes nothing and
//! its exit status is already fixed. Each thread's general registers are the
//! ones the backend's tracer holds for it ([`install_register_reader`]), which
//! can be newer than the kernel's copy.
//!
//! The thread's memory is normally still mapped at the exit stop, but nothing
//! pins it: it can be reaped before or during the capture. A page that cannot
//! be read, or reads short, is stored as zeros and the core is kept as a
//! partial one; when `/proc/<tid>/mem` cannot be opened at all, the core holds
//! only the notes and the mapping layout. Neither fails the capture.
//!
//! A core stores only what the kernel's own dump would (see [`dump_rule`]):
//! nothing the guest marked `MADV_DONTDUMP`, nothing of an I/O or raw-PFN
//! mapping, and only the kinds of mapping its `coredump_filter` selects, so
//! shared file mappings are left out by default.
//!
//! Every core gets a name no other core has: the caller's
//! [`FatalCoreCapture::file_prefix`] is unique to the invocation, and a
//! repeated guest process ID within a run gets a numbered name.
//!
//! The capture is best effort and bounded. One core never exceeds
//! `max_core_bytes`; the regular files in the directory never exceed
//! `max_total_bytes` together, counted under a directory lock that every
//! writer takes. It never runs past `time_limit`, nor past `exit.deadline`
//! when the run has already failed and the backend must finish cleaning up.
//! A core that would break either cap, or that takes too long, is retried
//! with less memory: first only the live part of each thread's stack, then
//! only the notes (registers, signal, process identity, auxiliary vector and
//! mapped files) and the mapping layout. A core that cannot fit even then is
//! not written. Once a Full core runs out of time, later captures in the same
//! hermit process start at the Stack tier. The tracer waits for a capture only
//! until its end, even when a read or write blocks in the kernel (see
//! [`capture`]), and a capture deletes temporary files that dead writers left
//! before it sizes the remaining total. Every failure is returned for the
//! caller to log.

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use ::procfs::process::CoredumpFlags;
use ::procfs::process::MMPermissions;
use ::procfs::process::MMapPath;
use ::procfs::process::MemoryMap;
use ::procfs::process::Process;
use ::procfs::process::VmFlags;
use reverie::FatalSignalExit;
use ruzstd::encoding::CompressionLevel;

use crate::config::FatalCoreCapture;

/// Uncompressed bytes per zstd frame.
const CHUNK: usize = 1 << 20;
/// The page size a core's file note and segments are laid out in:
/// `PAGE_SIZE` in `fill_files_note` and `ELF_EXEC_PAGESIZE` in
/// `elf_core_dump` (fs/binfmt_elf.c), which is the host's page size on
/// x86_64 and arm64 alike.
fn core_page() -> u64 {
    crate::page::page_size()
}
/// The bytes below its stack pointer that a function may use without moving
/// it, which the x86-64 System V ABI calls the red zone.
const RED_ZONE: u64 = 128;
static ZEROS: [u8; CHUNK] = [0; CHUNK];

/// Reads the general registers of the traced thread `tid`, held at a ptrace
/// stop, as the backend's tracer holds them, or returns `None` when it cannot.
pub type RegisterReader = fn(tid: i32) -> Option<libc::user_regs_struct>;

static REGISTER_READER: OnceLock<RegisterReader> = OnceLock::new();

/// Installs `read`, which gives a core the general registers of each of its
/// threads but the offered one as the backend's tracer holds them. Returns
/// false if one was installed already. Without one, a core holds the kernel's
/// copy of those registers.
///
/// The two can differ. Reverie's ptrace backend keeps a register write it
/// makes at a stop in its own cache, and hands it to the kernel only when the
/// thread runs again or a request reads the kernel's copy. A thread that
/// Detcore parks after Reverie ran a syscall for it on Reverie's private page
/// keeps that syscall's registers in the kernel, with its instruction pointer
/// in that page, while its own registers wait in the cache; a fatal signal
/// takes it to its exit stop without the write. The offered thread's
/// registers ([`FatalSignalExit::regs`]) already come from that cache. Read
/// from the kernel, every other parked thread's would not, and which thread
/// is offered first is decided by host timing, so two runs of one guest could
/// keep different cores.
///
/// The crate that hosts Detcore on the ptrace backend calls this before the
/// tracer starts.
pub fn install_register_reader(read: RegisterReader) -> bool {
    REGISTER_READER.set(read).is_ok()
}

/// What one [`capture`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A core was written to `path`.
    Written { path: PathBuf },
    /// No tier fitted in `budget` bytes before the capture's end.
    NoRoom { budget: u64 },
}

/// How much memory a core holds. Every tier keeps only what the kernel's own
/// dump would: see [`dump_rule`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tier {
    /// Every mapping the kernel would dump whole, and the first page of each
    /// file mapped from offset 0 (its ELF header).
    Full,
    /// Of those, only the main stack and, of each mapping holding a thread's
    /// stack pointer, the part from just below that pointer up (see
    /// [`Snapshot::stored`]), plus the ELF header pages.
    Stack,
    /// No memory: notes and the mapping layout only.
    NotesOnly,
}

/// Keeps a core for the death of `exit`'s process under `cfg`, if `exit`'s
/// thread is the first of that death to be offered and one of the process's
/// threads ran the kernel's core dump step, and reports the outcome as a
/// notice. Never fails the run.
///
/// The first offer decides for the whole death, so a later offer neither
/// writes a second core nor scans the process's threads again; the core is
/// written while no thread of the process has left its exit stop.
///
/// With a host log file the report goes there as one controller record
/// ([`crate::host_notice`]); without one it goes to stderr exactly as before,
/// once and without waiting. It never goes through the tracing subscriber,
/// whose INFO stream a `--verify` run compares. Hermit's stderr can still be
/// the guest's stderr, which `--verify` also compares, so either way the
/// report names only the dumping thread and the file: the core's size and
/// tier depend on host timing and memory pressure, and so does which thread
/// is offered first, and they would make two identical runs differ.
pub(crate) fn capture_and_log(cfg: &FatalCoreCapture, exit: &FatalSignalExit, kept: &Kept) {
    let Some(process) = ProcessKey::of(exit.tid.as_raw()) else {
        return;
    };
    if !kept.claim(process) {
        return;
    }
    let Some(death) = Death::of(exit, process.tgid) else {
        return;
    };
    let report = match capture(cfg, exit, &death) {
        Ok(Outcome::Written { path }) => format!(
            "kept as {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ),
        Ok(Outcome::NoRoom { .. }) => {
            "not kept: no core fits within its size and time limits".to_string()
        }
        Err(error) => format!("not kept: {error:#}"),
    };
    let line = format!(
        "hermit: fatal core for thread {} ({}): {report}",
        death.dumper, exit.signal
    );
    if !crate::host_notice::to_sink(&line) {
        crate::nonwaiting_write::write_without_waiting(
            libc::STDERR_FILENO,
            format!("{line}\n").as_bytes(),
        );
    }
}

/// A guest process, named by its TGID and its leader's start time
/// (`/proc/<tgid>/stat` field 22), which no later process that reuses the TGID
/// shares. The leader stays readable, as a zombie if need be, until every
/// other thread of the process has exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProcessKey {
    tgid: i32,
    started: u64,
}

impl ProcessKey {
    /// The process of the thread `tid`.
    fn of(tid: i32) -> Option<Self> {
        let tgid = Process::new(tid).ok()?.status().ok()?.tgid;
        let started = Process::new(tgid).ok()?.stat().ok()?.starttime;
        Some(Self { tgid, started })
    }
}

/// The processes whose death this run has already decided on, with or without
/// a core.
#[derive(Debug, Default)]
pub(crate) struct Kept(Mutex<BTreeSet<ProcessKey>>);

impl Kept {
    /// Records `process`, and returns whether it was not recorded before.
    fn claim(&self, process: ProcessKey) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(process)
    }
}

/// A process a core-dumping signal is ending, one of whose threads ran the
/// kernel's core dump step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Death {
    tgid: i32,
    /// The thread that took the signal and ran the core dump step.
    dumper: i32,
}

impl Death {
    /// The death of `exit`'s process `tgid`, if one of its threads ran the
    /// core dump step: `exit`'s own thread, or another one marked
    /// `PF_DUMPCORE`.
    ///
    /// When `exit`'s thread is the first of its process to be offered, no
    /// thread of the process has left its exit stop, so the dumping thread is
    /// still there to be found: the kernel marks it in `zap_threads`
    /// (fs/coredump.c) before any other thread dies. No thread is marked when
    /// the kernel skipped the dump step, for a process that is not dumpable.
    fn of(exit: &FatalSignalExit, tgid: i32) -> Option<Self> {
        let dumper = if exit.dumping {
            exit.tid.as_raw()
        } else {
            dumper_among(thread_ids(tgid), task_flags)?
        };
        Some(Self { tgid, dumper })
    }
}

/// The first of `tids` whose kernel flags, as `flags_of` reads them, carry
/// `PF_DUMPCORE`.
fn dumper_among(
    tids: impl IntoIterator<Item = i32>,
    flags_of: impl Fn(i32) -> Option<u32>,
) -> Option<i32> {
    tids.into_iter()
        .find(|&tid| flags_of(tid).is_some_and(|flags| flags & PF_DUMPCORE != 0))
}

/// Writes one core for `death`, from the thread `exit` names, held at its
/// exit stop as the first of its process to be offered.
///
/// The threads' registers are read here, on the tracing thread, which alone
/// may make ptrace requests of the guest ([`gather`]). The rest of the work
/// runs on a helper thread that the tracer waits for only until the capture's
/// end, plus [`HELPER_SLACK`]. The capture checks its end between frames, but
/// one read of a file mapping on a hung network filesystem, or a write into a
/// core directory on one, can block in the kernel past any check. The tracer
/// then gives up, so the guest waits no longer, and the helper deletes what it
/// was writing if it ever returns.
pub(crate) fn capture(
    cfg: &FatalCoreCapture,
    exit: &FatalSignalExit,
    death: &Death,
) -> anyhow::Result<Outcome> {
    let start = Instant::now();
    let end = capture_end(start, cfg.time_limit, exit.deadline);
    let threads = gather(
        exit,
        death,
        start + end.saturating_duration_since(start) / 10,
    )?;
    let (cfg, exit, death) = (cfg.clone(), *exit, *death);
    run_within(end + HELPER_SLACK, move |abandoned| {
        // A memory that is already gone still leaves the notes worth keeping.
        let mem = File::open(format!("/proc/{}/mem", exit.tid.as_raw())).ok();
        let dying = Dying {
            exit: &exit,
            death: &death,
            threads: &threads,
            start,
        };
        capture_abandonable(&cfg, &dying, mem.as_ref(), &FULL_TIER_TIMED_OUT, abandoned)
    })
}

/// How long past a capture's own end the tracer still waits for it. A healthy
/// capture overruns its end by at most one frame: one read of up to 1 MiB and
/// its compression.
const HELPER_SLACK: Duration = Duration::from_millis(500);

/// Runs `work` on a helper thread and returns its result if it arrives by
/// `end`. Otherwise sets the flag `work` was given and returns an error: the
/// helper is left to finish on its own and must not keep anything once the
/// flag is set. A panic in `work` is an error too, not a tracer panic.
///
/// A helper that finishes in the instant between the timeout and the flag
/// can still keep its core while the report says it was not kept.
fn run_within(
    end: Instant,
    work: impl FnOnce(&AtomicBool) -> anyhow::Result<Outcome> + Send + 'static,
) -> anyhow::Result<Outcome> {
    let abandoned = Arc::new(AtomicBool::new(false));
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let flag = Arc::clone(&abandoned);
    std::thread::Builder::new()
        .name("fatal-core".to_string())
        .spawn(move || {
            let _ = send.send(work(&flag));
        })
        .map_err(|error| anyhow::anyhow!("cannot start the capture thread: {error}"))?;
    receive_by(
        end,
        Instant::now(),
        &abandoned,
        |left| receive.recv_timeout(left),
        || receive.try_recv().ok(),
    )
}

/// [`run_within`]'s receive step, with the current instant and the channel
/// supplied. `receive` is handed exactly the time left until `end`, which
/// is zero once `end` has passed, so a test can record that typed
/// `Duration` from synthetic instants instead of measuring how long a
/// loaded host took to schedule it. On timeout the flag is set before
/// `try_receive` is asked, and a result that arrived in between still wins.
fn receive_by(
    end: Instant,
    now: Instant,
    abandoned: &AtomicBool,
    receive: impl FnOnce(Duration) -> Result<anyhow::Result<Outcome>, RecvTimeoutError>,
    try_receive: impl FnOnce() -> Option<anyhow::Result<Outcome>>,
) -> anyhow::Result<Outcome> {
    match receive(end.saturating_duration_since(now)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            abandoned.store(true, Ordering::SeqCst);
            match try_receive() {
                Some(result) => result,
                None => anyhow::bail!("gave up: a read or write blocked past the time limit"),
            }
        }
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!("the capture thread panicked"),
    }
}

/// Set once a Full core has run out of time in this hermit process. Every
/// capture stops the whole guest, so later crashes then go straight to the
/// smaller tiers instead of each spending most of the time limit again.
static FULL_TIER_TIMED_OUT: AtomicBool = AtomicBool::new(false);

/// What [`capture_abandonable`] writes a core from.
struct Dying<'a> {
    /// The thread held at its exit stop whose memory is read.
    exit: &'a FatalSignalExit,
    death: &'a Death,
    /// The core's threads, in the order the core lists them ([`gather`]).
    threads: &'a [ThreadNotes],
    /// When the capture started; it ends at [`capture_end`] from here.
    start: Instant,
}

/// [`capture`] of a test's own thread, which is the dumping thread of its
/// death, with `mem`, or `None` when memory cannot be read at all, in which
/// case only the notes and the mapping layout are kept. `full_timed_out` is
/// [`FULL_TIER_TIMED_OUT`] outside tests. Tests call it directly; [`capture`]
/// goes through [`capture_abandonable`].
#[cfg(test)]
fn capture_from(
    cfg: &FatalCoreCapture,
    exit: &FatalSignalExit,
    mem: Option<&File>,
    full_timed_out: &AtomicBool,
) -> anyhow::Result<Outcome> {
    let death = Death::of(exit, std::process::id() as i32).expect("not a dumping thread");
    let threads = gather(exit, &death, Instant::now())?;
    let dying = Dying {
        exit,
        death: &death,
        threads: &threads,
        start: Instant::now(),
    };
    capture_abandonable(cfg, &dying, mem, full_timed_out, &AtomicBool::new(false))
}

/// [`capture_from`] for a helper the tracer may give up on: once `abandoned`
/// is set, a finished core is deleted instead of kept.
fn capture_abandonable(
    cfg: &FatalCoreCapture,
    dying: &Dying<'_>,
    mem: Option<&File>,
    full_timed_out: &AtomicBool,
    abandoned: &AtomicBool,
) -> anyhow::Result<Outcome> {
    let end = capture_end(dying.start, cfg.time_limit, dying.exit.deadline);
    let snapshot = Snapshot::read(dying)?;
    fs::create_dir_all(&cfg.dir)?;
    let _lock = DirLock::acquire(&cfg.dir, end)?;
    remove_orphaned_temps(&cfg.dir, cfg.time_limit * 2)?;
    let used = regular_file_bytes(&cfg.dir)?;
    let budget = cfg
        .max_core_bytes
        .min(cfg.max_total_bytes.saturating_sub(used));
    let stem = format!(
        "{}core.{}.{}.{}",
        cfg.file_prefix,
        dying.death.tgid,
        dying.death.dumper,
        dying.exit.signal.as_str()
    );
    let name = free_name(&cfg.dir, &stem)?;
    let path = cfg.dir.join(&name);
    let temp = cfg.dir.join(format!(".{name}.tmp"));
    let written = try_tiers(
        mem.is_some(),
        full_timed_out,
        dying.start,
        end,
        |tier, deadline| {
            let segments = snapshot.segments(tier);
            let result = write_core(&temp, budget, deadline, &snapshot, &segments, mem);
            if result.is_err() {
                let _ = fs::remove_file(&temp);
            }
            result
        },
    )?;
    if written.is_some() {
        if abandoned.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&temp);
            anyhow::bail!("the tracer gave up on this capture");
        }
        fs::rename(&temp, &path)?;
        return Ok(Outcome::Written { path });
    }
    Ok(Outcome::NoRoom { budget })
}

/// Try the existing capture tiers and remember only a Full deadline failure.
/// The attempt owns writing and cleaning up its temporary file; returning the
/// successful tier lets the unit fixture prove what it actually wrote.
fn try_tiers(
    has_memory: bool,
    full_timed_out: &AtomicBool,
    start: Instant,
    end: Instant,
    mut attempt: impl FnMut(Tier, Instant) -> Result<u64, WriteError>,
) -> std::io::Result<Option<(Tier, u64)>> {
    let span = end.saturating_duration_since(start);
    let tiers: &[(Tier, u32)] = match has_memory {
        true if !full_timed_out.load(Ordering::Relaxed) => {
            &[(Tier::Full, 7), (Tier::Stack, 9), (Tier::NotesOnly, 10)]
        }
        true => &[(Tier::Stack, 9), (Tier::NotesOnly, 10)],
        false => &[(Tier::NotesOnly, 10)],
    };
    for &(tier, tenths) in tiers {
        let deadline = start + span * tenths / 10;
        match attempt(tier, deadline) {
            Ok(bytes) => return Ok(Some((tier, bytes))),
            Err(error) => match error {
                WriteError::Deadline if tier == Tier::Full => {
                    full_timed_out.store(true, Ordering::Relaxed);
                }
                WriteError::OverBudget | WriteError::Deadline => {}
                WriteError::Io(error) => return Err(error),
            },
        }
    }
    Ok(None)
}

/// When a capture started at `start` must be over: after `time_limit`, or at
/// the backend's cleanup `deadline` if that comes first.
fn capture_end(start: Instant, time_limit: Duration, deadline: Option<Instant>) -> Instant {
    let limit = start + time_limit;
    deadline.map_or(limit, |deadline| deadline.min(limit))
}

/// An exclusive `flock` on the core directory itself, held for the whole
/// sizing and writing of one core, so two writers cannot both spend the same
/// remaining total. Locking the directory leaves no lock file behind.
struct DirLock {
    _held: File,
}

impl DirLock {
    fn acquire(dir: &Path, deadline: Instant) -> anyhow::Result<Self> {
        let file = File::open(dir)?;
        loop {
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _held: file });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(error.into());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("timed out waiting for the lock on {}", dir.display());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// `<stem>.zst`, or `<stem>.<n>.zst` for the first `n` that names no file yet,
/// so a core never replaces another: a guest process ID can be reused within
/// a run. Called under [`DirLock`], so two writers cannot pick the same name.
fn free_name(dir: &Path, stem: &str) -> std::io::Result<String> {
    let mut name = format!("{stem}.zst");
    for n in 1u32.. {
        if !dir.join(&name).try_exists()? {
            break;
        }
        name = format!("{stem}.{n}.zst");
    }
    Ok(name)
}

/// Removes the temporary files of writers that died mid-core, so they stop
/// counting against `max_total_bytes`. Every writer creates its temp only while
/// it holds [`DirLock`], so one found while the caller holds the lock has no
/// live writer on this host. Only hermit's own core temp names
/// (`.hermit-*core.*.zst.tmp`) are touched, and only ones last written at
/// least `min_age` ago, which also covers a writer on another host whose lock
/// this host cannot see on some network filesystems. A temp that cannot be
/// removed, such as another user's in a sticky directory, is skipped: it keeps
/// counting, but it never stops this capture.
fn remove_orphaned_temps(dir: &Path, min_age: Duration) -> std::io::Result<()> {
    let now = SystemTime::now();
    // Listed without the C library's heap (util::find_in_directory): this
    // can run in the guest's process. As with std's read_dir, a directory
    // that cannot be opened is the caller's error, and a listing error ends
    // the cleanup without failing the capture.
    drop(crate::util::RawFd::open(
        dir,
        libc::O_RDONLY | libc::O_DIRECTORY,
    )?);
    let _ = crate::util::find_in_directory(dir, |name| {
        let text = name.to_string_lossy();
        if !(text.starts_with(".hermit-") && text.contains("core.") && text.ends_with(".zst.tmp")) {
            return None::<()>;
        }
        let path = dir.join(name);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return None;
        };
        let old = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= min_age);
        if metadata.is_file() && old {
            let _ = fs::remove_file(&path);
        }
        None
    });
    Ok(())
}

/// Bytes held by the regular files directly in `dir`.
fn regular_file_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    let failed =
        crate::util::find_in_directory(dir, |name| match fs::symlink_metadata(dir.join(name)) {
            Ok(metadata) => {
                if metadata.file_type().is_file() {
                    total = total.saturating_add(metadata.len());
                }
                None
            }
            Err(error) => Some(error),
        })?;
    match failed {
        Some(error) => Err(error),
        None => Ok(total),
    }
}

/// `PF_DUMPCORE` and `PF_SIGNALED` from include/linux/sched.h: the kernel
/// marks the thread that ran the core dump step, and every thread a fatal
/// signal ends.
const PF_DUMPCORE: u32 = 0x200;
const PF_SIGNALED: u32 = 0x400;

/// One thread's part of a core: the fields of its `NT_PRSTATUS` that are its
/// own, and the further register notes the kernel writes for it.
struct ThreadNotes {
    tid: i32,
    regs: libc::user_regs_struct,
    /// Its own pending signals (`SigPnd`, without the process's shared ones)
    /// and its blocked ones, as `fill_prstatus` (fs/binfmt_elf.c) takes them.
    sigpend: u64,
    sighold: u64,
    /// Its regset notes after `NT_PRSTATUS`, in the kernel's regset order.
    regsets: Vec<RegsetNote>,
}

/// One note holding a regset as `PTRACE_GETREGSET` returns it.
struct RegsetNote {
    kind: u32,
    name: &'static [u8],
    desc: Vec<u8>,
}

/// The threads of `death` a core holds, each read at its exit stop, with
/// the dumping thread first and the others by TID.
///
/// They are the threads the kernel's own dump holds: those that waited in
/// `coredump_task_exit` (kernel/exit.c) during the dump, which are the ones
/// marked `PF_SIGNALED`. `exit`'s thread, which the backend has already found
/// to be one, is always among them. The kernel lists the dumping thread first
/// and the others in the order they reached that wait (`fill_note_info`,
/// fs/binfmt_elf.c), which host timing decides; ordering them by TID instead
/// makes the list a function of the guest's schedule.
///
/// Runs on the tracing thread, whose ptrace requests the guest's threads
/// answer. The dumping thread wakes the others from that wait
/// (`coredump_finish`, fs/coredump.c) and goes on to exit, so each of them
/// reaches its exit stop without the tracer, and none leaves it while the
/// tracer is held here: their registers are read there. Their general
/// registers come from the same source as the offered thread's, the backend's
/// tracer ([`install_register_reader`]), so the core does not depend on which
/// thread was offered. Another thread not held by `deadline` is left out, and
/// so is a regset ptrace refuses, as the kernel leaves out an inactive one. A
/// dumping thread not held by then fails the capture: without it the core
/// would name another thread as the one that took the signal.
fn gather(
    exit: &FatalSignalExit,
    death: &Death,
    deadline: Instant,
) -> anyhow::Result<Vec<ThreadNotes>> {
    let read = REGISTER_READER.get().copied();
    let offered = exit.tid.as_raw();
    let mut tids: Vec<i32> = thread_ids(death.tgid)
        .into_iter()
        .filter(|&tid| {
            tid != offered && task_flags(tid).is_some_and(|flags| flags & PF_SIGNALED != 0)
        })
        .collect();
    tids.push(offered);
    let threads: Vec<ThreadNotes> = in_core_order(tids, death.dumper)
        .into_iter()
        .filter_map(|tid| {
            let regs = if tid == offered {
                exit.regs
            } else {
                regs_at_exit_stop(tid, deadline, read)?
            };
            let status = Process::new(tid).and_then(|thread| thread.status()).ok();
            Some(ThreadNotes {
                tid,
                regs,
                sigpend: status.as_ref().map_or(0, |status| status.sigpnd),
                sighold: status.as_ref().map_or(0, |status| status.sigblk),
                regsets: arch::REGSETS
                    .iter()
                    .filter_map(|&(kind, name)| {
                        let desc = getregset(tid, kind).ok()?;
                        Some(RegsetNote { kind, name, desc })
                    })
                    .collect(),
            })
        })
        .collect();
    if threads.first().map(|thread| thread.tid) != Some(death.dumper) {
        anyhow::bail!(
            "the dumping thread {} was not held at its exit stop",
            death.dumper
        );
    }
    Ok(threads)
}

/// `tids` with `dumper` first and the others by TID.
fn in_core_order(mut tids: Vec<i32>, dumper: i32) -> Vec<i32> {
    tids.sort_by_key(|&tid| (tid != dumper, tid));
    tids
}

/// The TIDs listed in `/proc/<tgid>/task`, or none when it cannot be read.
fn thread_ids(tgid: i32) -> Vec<i32> {
    let mut tids = Vec::new();
    let _ = crate::util::find_in_directory(Path::new(&format!("/proc/{tgid}/task")), |name| {
        tids.extend(name.to_str().and_then(|name| name.parse::<i32>().ok()));
        None::<()>
    });
    tids
}

/// The kernel's `task_struct::flags` of `tid`.
fn task_flags(tid: i32) -> Option<u32> {
    Some(Process::new(tid).ok()?.stat().ok()?.flags)
}

/// `tid`'s general registers once it is held at its exit stop, as
/// [`tracer_view`] gives them, or `None` when it is gone or still not held at
/// `deadline`. Until it stops, a ptrace request of it fails, as of any thread
/// that is not stopped, so a read of the kernel's copy tells when it is held.
fn regs_at_exit_stop(
    tid: i32,
    deadline: Instant,
    read: Option<RegisterReader>,
) -> Option<libc::user_regs_struct> {
    loop {
        if let Ok(kernel) = general_regs(tid) {
            return Some(tracer_view(tid, kernel, read));
        }
        let gone = Process::new(tid)
            .and_then(|thread| thread.stat())
            .map_or(true, |stat| matches!(stat.state, 'Z' | 'X'));
        if gone || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// The general registers of `tid`, held at a ptrace stop, as `read` (see
/// [`install_register_reader`]) gives them, or `kernel`, the kernel's copy,
/// when there is no `read` or it cannot read them.
fn tracer_view(
    tid: i32,
    kernel: libc::user_regs_struct,
    read: Option<RegisterReader>,
) -> libc::user_regs_struct {
    read.and_then(|read| read(tid)).unwrap_or(kernel)
}

/// Bytes [`getregset`] offers the kernel: more than any x86-64 regset needs,
/// the largest being the XSAVE area, under 12 KiB even with AMX tile data.
const REGSET_BUFFER: usize = 32 << 10;

/// The regset `kind` of `tid`, a thread this thread traces and holds at a
/// ptrace stop, as `PTRACE_GETREGSET` returns it.
fn getregset(tid: i32, kind: u32) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; REGSET_BUFFER];
    let len = getregset_into(tid, kind, &mut bytes)?;
    bytes.truncate(len);
    Ok(bytes)
}

/// `tid`'s general registers, the regset `NT_PRSTATUS` stores.
fn general_regs(tid: i32) -> std::io::Result<libc::user_regs_struct> {
    let mut bytes = [0u8; std::mem::size_of::<libc::user_regs_struct>()];
    if getregset_into(tid, NT_PRSTATUS, &mut bytes)? != bytes.len() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    // SAFETY: user_regs_struct is plain old data of exactly these bytes.
    Ok(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) })
}

/// `PTRACE_GETREGSET` of `kind` into `buf`; returns the bytes written.
fn getregset_into(tid: i32, kind: u32, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: the kernel writes at most `iov_len` bytes to `buf`, which is
    // writable for that long, and stores how many it wrote in `iov_len`.
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGSET,
            tid,
            kind as usize as *mut libc::c_void,
            &mut iov as *mut libc::iovec,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(iov.iov_len)
}

/// Everything a core needs except memory contents, read before writing.
struct Snapshot {
    /// Every thread's stack pointer, for [`Tier::Stack`].
    stack_pointers: Vec<u64>,
    notes: Vec<u8>,
    maps: Vec<MemoryMap>,
    /// What may be stored of each of `maps`, by [`dump_rule`].
    rules: Vec<Dump>,
}

impl Snapshot {
    /// Reads the process through `dying.exit`'s thread, held at its exit stop.
    /// The other threads of the process may still be on their way to theirs,
    /// but they share its memory and mappings.
    fn read(dying: &Dying<'_>) -> anyhow::Result<Self> {
        let tid = dying.exit.tid.as_raw();
        let process = Process::new(tid)?;
        // smaps carries the kernel's VmFlags, which say what a dump must skip;
        // without them, keep the layout and store no memory at all.
        let (maps, flags_known) = match process.smaps() {
            Ok(maps) => (maps.0, true),
            Err(_) => (process.maps()?.0, false),
        };
        let filter = coredump_filter(tid);
        let rules = maps
            .iter()
            .map(|map| {
                let flags = map.extension.vm_flags;
                dump_rule(
                    map,
                    (flags_known && !flags.is_empty()).then_some(flags),
                    filter,
                )
            })
            .collect();
        let cmdline = process.cmdline().unwrap_or_default().join(" ");
        let auxv = fs::read(format!("/proc/{tid}/auxv")).ok();
        let identity = Identity::read(dying.death, cmdline)?;
        let mut notes = Vec::new();
        for (index, thread) in dying.threads.iter().enumerate() {
            note(
                &mut notes,
                CORE,
                NT_PRSTATUS,
                &arch::prstatus(dying.exit.signal as i32, &identity, thread),
            );
            // The process-wide notes follow the first thread's NT_PRSTATUS
            // (`write_note_info`, fs/binfmt_elf.c).
            if index == 0 {
                note(&mut notes, CORE, NT_PRPSINFO, &prpsinfo(&identity));
                if let Some(auxv) = &auxv {
                    note(&mut notes, CORE, NT_AUXV, auxv);
                }
                note(&mut notes, CORE, NT_FILE, &nt_file(&maps));
            }
            for regset in &thread.regsets {
                note(&mut notes, regset.name, regset.kind, &regset.desc);
            }
        }
        Ok(Self {
            stack_pointers: dying
                .threads
                .iter()
                .map(|thread| arch::stack_pointer(&thread.regs))
                .collect(),
            notes,
            maps,
            rules,
        })
    }

    /// One `PT_LOAD` per mapping, holding the bytes [`Snapshot::stored`]
    /// keeps from its start, and a second, unstored one before it for the
    /// bottom of a mapping kept only from part way up.
    fn segments(&self, tier: Tier) -> Vec<Segment> {
        let mut segments = Vec::new();
        for (map, rule) in self.maps.iter().zip(&self.rules) {
            if !dumpable(map) {
                continue;
            }
            let (start, end) = map.address;
            let stored = self.stored(map, *rule, tier);
            let flags = segment_flags(map.perms);
            if stored.start > start {
                segments.push(Segment {
                    vaddr: start,
                    memsz: stored.start - start,
                    filesz: 0,
                    flags,
                });
            }
            segments.push(Segment {
                vaddr: stored.start,
                memsz: end - stored.start,
                filesz: stored.end - stored.start,
                flags,
            });
        }
        segments
    }

    /// The bytes of `map` that `tier` stores. The Stack tier keeps the main
    /// stack whole, and a mapping that holds a thread's stack pointer from
    /// just below that pointer (its red zone included, rounded down to a page)
    /// to its top: the part that holds the thread's frames.
    fn stored(&self, map: &MemoryMap, rule: Dump, tier: Tier) -> Range<u64> {
        let (start, end) = map.address;
        let from = match tier {
            _ if !rule.whole => None,
            Tier::Full => Some(start),
            Tier::Stack if matches!(map.pathname, MMapPath::Stack) => Some(start),
            Tier::Stack => self
                .stack_pointers
                .iter()
                .filter(|sp| (start..end).contains(*sp))
                .min()
                .map(|sp| (sp.saturating_sub(RED_ZONE) / core_page() * core_page()).max(start)),
            Tier::NotesOnly => None,
        };
        match from {
            Some(from) => from..end,
            None if tier != Tier::NotesOnly && rule.elf_header => {
                start..start + (end - start).min(core_page())
            }
            None => start..start,
        }
    }
}

/// What a core may store of one mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dump {
    /// All of it.
    whole: bool,
    /// Its first page, the ELF header of a file mapped from offset 0.
    elf_header: bool,
}

/// What the kernel's own dump (`vma_dump_size` in fs/coredump.c) would keep of
/// `map`, given its VmFlags (`None` when unknown, which keeps nothing) and the
/// process's `coredump_filter`:
///
/// - nothing of a mapping the guest excluded with `MADV_DONTDUMP` (`dd`), or
///   of an I/O or raw-PFN mapping (`io`, `pf`), whose read could touch a
///   device;
/// - hugetlb and shared mappings only if the filter bit for their kind is set
///   (shared file mappings are off by default);
/// - anonymous memory, and a private file mapping that is writable or holds
///   pages the guest wrote, under the anonymous-private bit. The kernel keeps
///   a private mapping whole once it has an `anon_vma`, which its first
///   written page creates; smaps shows written pages as anonymous (see
///   [`holds_anonymous_pages`]). That covers a table the dynamic linker
///   relocated and then made read-only, such as the executable's `.dynamic`,
///   through which a debugger finds the loaded libraries. Any other private
///   file mapping is kept under the file-private bit (off by default);
/// - the first page of a file mapped from offset 0 under the ELF-headers bit.
fn dump_rule(map: &MemoryMap, flags: Option<VmFlags>, filter: CoredumpFlags) -> Dump {
    const NOTHING: Dump = Dump {
        whole: false,
        elf_header: false,
    };
    let Some(flags) = flags else {
        return NOTHING;
    };
    if flags.intersects(VmFlags::DD | VmFlags::IO | VmFlags::PF) {
        return NOTHING;
    }
    let file = matches!(map.pathname, MMapPath::Path(_));
    let shared = flags.contains(VmFlags::SH);
    let whole = if flags.contains(VmFlags::HT) {
        filter.contains(if shared {
            CoredumpFlags::SHARED_HUGEPAGES
        } else {
            CoredumpFlags::PROVATE_HUGEPAGES
        })
    } else if shared {
        filter.contains(if file {
            CoredumpFlags::FILEBACKED_SHARED_MAPPINGS
        } else {
            CoredumpFlags::ANONYMOUS_SHARED_MAPPINGS
        })
    } else if !file || map.perms.contains(MMPermissions::WRITE) || holds_anonymous_pages(map) {
        filter.contains(CoredumpFlags::ANONYMOUS_PRIVATE_MAPPINGS)
            || (file && filter.contains(CoredumpFlags::FILEBACKED_PRIVATE_MAPPINGS))
    } else {
        filter.contains(CoredumpFlags::FILEBACKED_PRIVATE_MAPPINGS)
    };
    Dump {
        whole,
        elf_header: file && map.offset == 0 && filter.contains(CoredumpFlags::ELF_HEADERS),
    }
}

/// Whether smaps counts anonymous pages in `map`: pages the guest wrote to a
/// private file mapping. Such a page means the mapping has an `anon_vma`, but
/// not the other way round: a mapping keeps its `anon_vma` after
/// `MADV_DONTNEED` drops its pages, and shares it when `mprotect` splits it,
/// so this misses a written mapping that holds no written page now.
fn holds_anonymous_pages(map: &MemoryMap) -> bool {
    map.extension
        .map
        .get("Anonymous")
        .is_some_and(|&bytes| bytes > 0)
}

/// The thread's `/proc/<tid>/coredump_filter`, or the kernel default (0x33:
/// anonymous private and shared, ELF headers, private hugetlb) when it cannot
/// be read. Unknown bits are ignored.
fn coredump_filter(tid: i32) -> CoredumpFlags {
    fs::read_to_string(format!("/proc/{tid}/coredump_filter"))
        .ok()
        .and_then(|text| u32::from_str_radix(text.trim(), 16).ok())
        .map_or(
            CoredumpFlags::from_bits_truncate(0x33),
            CoredumpFlags::from_bits_truncate,
        )
}

/// Whether a mapping can appear in a core: procfs cannot read the vsyscall
/// page or the vvar pages, and an unreadable mapping has nothing to read.
fn dumpable(map: &MemoryMap) -> bool {
    map.perms.contains(MMPermissions::READ)
        && !matches!(map.pathname, MMapPath::Vvar | MMapPath::Vsyscall)
        && !matches!(&map.pathname, MMapPath::Other(name) if name.starts_with("vvar"))
}

fn segment_flags(perms: MMPermissions) -> u32 {
    let mut flags = 0;
    if perms.contains(MMPermissions::EXECUTE) {
        flags |= PF_X;
    }
    if perms.contains(MMPermissions::WRITE) {
        flags |= PF_W;
    }
    if perms.contains(MMPermissions::READ) {
        flags |= PF_R;
    }
    flags
}

/// One `PT_LOAD`: `filesz` bytes from `vaddr` are stored, the rest of
/// `memsz` is described but not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    vaddr: u64,
    memsz: u64,
    filesz: u64,
    flags: u32,
}

const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const NT_PRSTATUS: u32 = 1;
const NT_PRPSINFO: u32 = 3;
const NT_AUXV: u32 = 6;
const NT_FILE: u32 = 0x4649_4c45;
/// The name of the notes every architecture shares, with the terminating NUL
/// its size counts.
const CORE: &[u8] = b"CORE\0";
const EHDR_SIZE: u64 = 64;
const PHDR_SIZE: u64 = 56;

/// The fields of the notes that describe the process rather than one thread.
/// `NT_PRPSINFO` describes the thread group leader (`fill_psinfo`,
/// fs/binfmt_elf.c), and every thread's `NT_PRSTATUS` names the same parent,
/// process group and session.
struct Identity {
    tgid: i32,
    ppid: i32,
    pgrp: i32,
    sid: i32,
    uid: u32,
    gid: u32,
    /// `pr_state` and `pr_sname`: see [`leader_state`].
    state: (u8, u8),
    nice: i64,
    flags: u32,
    comm: String,
    cmdline: String,
}

impl Identity {
    /// Reads the leader of `death`'s process, with the process's `cmdline`.
    fn read(death: &Death, cmdline: String) -> anyhow::Result<Self> {
        let leader = Process::new(death.tgid)?;
        let status = leader.status()?;
        let stat = leader.stat()?;
        Ok(Self {
            tgid: death.tgid,
            ppid: stat.ppid,
            pgrp: stat.pgrp,
            sid: stat.session,
            uid: status.ruid,
            gid: status.rgid,
            state: leader_state(death, stat.flags),
            nice: stat.nice,
            flags: stat.flags,
            comm: stat.comm,
            cmdline,
        })
    }
}

/// `pr_state` and `pr_sname` of the leader as the kernel's dump records them
/// (`fill_psinfo`, fs/binfmt_elf.c): 0 (`R`) when the leader runs the dump,
/// 2 (`D`) when it waits in `coredump_task_exit` (`TASK_IDLE`), and 8 (`.`,
/// `TASK_DEAD`) when it exited before the signal. Taken from the leader's
/// part in the dump rather than its state now, which is its exit stop's once
/// it gets there, so it does not depend on when the capture looks.
fn leader_state(death: &Death, leader_flags: u32) -> (u8, u8) {
    if death.dumper == death.tgid {
        (0, b'R')
    } else if leader_flags & PF_SIGNALED != 0 {
        (2, b'D')
    } else {
        (8, b'.')
    }
}

fn note(out: &mut Vec<u8>, name: &[u8], kind: u32, desc: &[u8]) {
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(name);
    pad4(out);
    out.extend_from_slice(desc);
    pad4(out);
}

fn pad4(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

fn put(out: &mut [u8], offset: usize, bytes: &[u8]) {
    out[offset..offset + bytes.len()].copy_from_slice(bytes);
}

/// `struct elf_prpsinfo` for a 64-bit process (136 bytes). Its `pr_zomb`
/// stays 0: the kernel sets it only for a `pr_sname` of `Z`, which
/// [`leader_state`] never gives.
fn prpsinfo(id: &Identity) -> Vec<u8> {
    let mut out = vec![0u8; 136];
    (out[0], out[1]) = id.state;
    out[3] = id.nice as i8 as u8;
    put(&mut out, 8, &u64::from(id.flags).to_le_bytes());
    put(&mut out, 16, &id.uid.to_le_bytes());
    put(&mut out, 20, &id.gid.to_le_bytes());
    put(&mut out, 24, &id.tgid.to_le_bytes());
    put(&mut out, 28, &id.ppid.to_le_bytes());
    put(&mut out, 32, &id.pgrp.to_le_bytes());
    put(&mut out, 36, &id.sid.to_le_bytes());
    let comm = id.comm.as_bytes();
    put(&mut out, 40, &comm[..comm.len().min(15)]);
    let args = id.cmdline.as_bytes();
    put(&mut out, 56, &args[..args.len().min(79)]);
    out
}

/// `NT_FILE`: the file-backed mappings, so a debugger can find the files.
fn nt_file(maps: &[MemoryMap]) -> Vec<u8> {
    let files: Vec<(&MemoryMap, &Path)> = maps
        .iter()
        .filter_map(|map| match &map.pathname {
            MMapPath::Path(path) => Some((map, path.as_path())),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&(files.len() as u64).to_le_bytes());
    out.extend_from_slice(&core_page().to_le_bytes());
    for (map, _) in &files {
        out.extend_from_slice(&map.address.0.to_le_bytes());
        out.extend_from_slice(&map.address.1.to_le_bytes());
        out.extend_from_slice(&(map.offset / core_page()).to_le_bytes());
    }
    for (_, path) in &files {
        use std::os::unix::ffi::OsStrExt;
        out.extend_from_slice(path.as_os_str().as_bytes());
        out.push(0);
    }
    out
}

/// The fields of `struct elf_prstatus_common` (include/linux/elfcore.h) that
/// precede `pr_reg` and do not come from registers, at the same offsets on
/// every 64-bit architecture: `pr_info.si_signo`, `pr_cursig`, the pending
/// and blocked signal sets, then the thread's, parent's, process group's and
/// session's IDs. The four times after them stay zero.
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(dead_code, reason = "no other architecture has a prstatus layout here")
)]
fn prstatus_common(out: &mut [u8], signal: i32, id: &Identity, thread: &ThreadNotes) {
    put(out, 0, &signal.to_le_bytes()); // pr_info.si_signo
    put(out, 12, &(signal as i16).to_le_bytes()); // pr_cursig
    put(out, 16, &thread.sigpend.to_le_bytes());
    put(out, 24, &thread.sighold.to_le_bytes());
    put(out, 32, &thread.tid.to_le_bytes());
    put(out, 36, &id.ppid.to_le_bytes());
    put(out, 40, &id.pgrp.to_le_bytes());
    put(out, 44, &id.sid.to_le_bytes());
}

#[cfg(target_arch = "x86_64")]
mod arch {
    use super::Identity;
    use super::ThreadNotes;
    use super::put;

    pub(super) const MACHINE: u16 = 62; // EM_X86_64

    pub(super) const NT_PRFPREG: u32 = 2;
    const NT_386_IOPERM: u32 = 0x201;
    pub(super) const NT_X86_XSTATE: u32 = 0x202;
    const NT_X86_SHSTK: u32 = 0x204;
    /// The name the kernel gives every regset note but `NT_PRFPREG`.
    pub(super) const LINUX: &[u8] = b"LINUX\0";

    /// The regsets after `NT_PRSTATUS` that the kernel's x86-64 dump writes
    /// for each thread, in its order (`x86_64_regsets`,
    /// arch/x86/kernel/ptrace.c), with their note names. It writes one only
    /// while it is active, which for each of these is exactly when
    /// `PTRACE_GETREGSET` returns it.
    pub(super) const REGSETS: &[(u32, &[u8])] = &[
        (NT_PRFPREG, super::CORE),
        (NT_386_IOPERM, LINUX),
        (NT_X86_XSTATE, LINUX),
        (NT_X86_SHSTK, LINUX),
    ];

    pub(super) fn stack_pointer(regs: &libc::user_regs_struct) -> u64 {
        regs.rsp
    }

    /// `struct elf_prstatus` for x86-64 (336 bytes), as `fill_prstatus`
    /// (fs/binfmt_elf.c) fills it, without the CPU times: every thread's
    /// `pr_cursig` is the signal ending the process.
    pub(super) fn prstatus(signal: i32, id: &Identity, thread: &ThreadNotes) -> Vec<u8> {
        const REGS: usize = std::mem::size_of::<libc::user_regs_struct>();
        const _: () = assert!(REGS == 216);
        let mut out = vec![0u8; 336];
        super::prstatus_common(&mut out, signal, id, thread);
        // SAFETY: user_regs_struct is plain old data of exactly REGS bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts(&thread.regs as *const _ as *const u8, REGS) };
        put(&mut out, 112, bytes);
        let fpvalid = thread
            .regsets
            .iter()
            .any(|regset| regset.kind == NT_PRFPREG);
        put(&mut out, 328, &i32::from(fpvalid).to_le_bytes()); // pr_fpvalid
        out
    }
}

#[cfg(target_arch = "aarch64")]
mod arch {
    use super::Identity;
    use super::ThreadNotes;
    use super::put;

    pub(super) const MACHINE: u16 = 183; // EM_AARCH64

    /// The regsets after `NT_PRSTATUS` written for each thread: none on
    /// arm64 yet, so its core holds each thread's general registers alone.
    pub(super) const REGSETS: &[(u32, &[u8])] = &[];

    pub(super) fn stack_pointer(regs: &libc::user_regs_struct) -> u64 {
        regs.sp
    }

    /// `struct elf_prstatus` for arm64 (392 bytes): the common fields, then
    /// `pr_reg`, the 34 words of `struct user_pt_regs` (x0-x30, sp, pc,
    /// pstate), then `pr_fpvalid`.
    pub(super) fn prstatus(signal: i32, id: &Identity, thread: &ThreadNotes) -> Vec<u8> {
        const REGS: usize = std::mem::size_of::<libc::user_regs_struct>();
        const _: () = assert!(REGS == 272);
        let mut out = vec![0u8; 392];
        super::prstatus_common(&mut out, signal, id, thread);
        // SAFETY: user_regs_struct is plain old data of exactly REGS bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts(&thread.regs as *const _ as *const u8, REGS) };
        put(&mut out, 112, bytes);
        out
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod arch {
    use super::Identity;
    use super::ThreadNotes;

    pub(super) const MACHINE: u16 = 0;

    pub(super) const REGSETS: &[(u32, &[u8])] = &[];

    pub(super) fn stack_pointer(regs: &libc::user_regs_struct) -> u64 {
        regs.sp
    }

    pub(super) fn prstatus(_: i32, _: &Identity, _: &ThreadNotes) -> Vec<u8> {
        Vec::new()
    }
}

#[derive(Debug)]
enum WriteError {
    OverBudget,
    Deadline,
    Io(std::io::Error),
}

impl From<std::io::Error> for WriteError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Compresses what is pushed into zstd frames of [`CHUNK`] bytes and appends
/// them to a file, refusing any frame that would pass `budget` or start after
/// `deadline`.
struct Compressed {
    file: File,
    buf: Vec<u8>,
    written: u64,
    budget: u64,
    deadline: Instant,
}

impl Compressed {
    fn push(&mut self, mut data: &[u8]) -> Result<(), WriteError> {
        while !data.is_empty() {
            let take = data.len().min(CHUNK - self.buf.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == CHUNK {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn push_zeros(&mut self, mut len: u64) -> Result<(), WriteError> {
        while len > 0 {
            let take = len.min(CHUNK as u64) as usize;
            self.push(&ZEROS[..take])?;
            len -= take as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), WriteError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        if Instant::now() >= self.deadline {
            return Err(WriteError::Deadline);
        }
        let frame = ruzstd::encoding::compress_to_vec(&self.buf[..], CompressionLevel::Fastest);
        self.buf.clear();
        if self.written + frame.len() as u64 > self.budget {
            return Err(WriteError::OverBudget);
        }
        self.file.write_all(&frame)?;
        self.written += frame.len() as u64;
        Ok(())
    }
}

/// The ELF header and program headers for `segments`, with their stored
/// bytes laid out page-aligned after `notes_len` bytes of notes.
fn headers(notes_len: u64, segments: &[Segment]) -> (Vec<u8>, u64) {
    let phnum = 1 + segments.len() as u64;
    let notes_offset = EHDR_SIZE + PHDR_SIZE * phnum;
    let data_offset = (notes_offset + notes_len).next_multiple_of(core_page());
    let mut out = Vec::with_capacity(notes_offset as usize);
    out.extend_from_slice(b"\x7fELF\x02\x01\x01");
    out.resize(16, 0);
    out.extend_from_slice(&4u16.to_le_bytes()); // e_type: ET_CORE
    out.extend_from_slice(&arch::MACHINE.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // e_version
    out.extend_from_slice(&0u64.to_le_bytes()); // e_entry
    out.extend_from_slice(&EHDR_SIZE.to_le_bytes()); // e_phoff
    out.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    out.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    out.extend_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    out.extend_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    out.extend_from_slice(&(phnum as u16).to_le_bytes());
    out.extend_from_slice(&[0; 6]); // e_shentsize, e_shnum, e_shstrndx
    let mut phdr =
        |kind: u32, flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64, align: u64| {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&vaddr.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes()); // p_paddr
            out.extend_from_slice(&filesz.to_le_bytes());
            out.extend_from_slice(&memsz.to_le_bytes());
            out.extend_from_slice(&align.to_le_bytes());
        };
    phdr(PT_NOTE, 0, notes_offset, 0, notes_len, 0, 4);
    let mut offset = data_offset;
    for segment in segments {
        phdr(
            PT_LOAD,
            segment.flags,
            offset,
            segment.vaddr,
            segment.filesz,
            segment.memsz,
            core_page(),
        );
        offset += segment.filesz.next_multiple_of(core_page());
    }
    (out, data_offset)
}

fn write_core(
    temp: &Path,
    budget: u64,
    deadline: Instant,
    snapshot: &Snapshot,
    segments: &[Segment],
    mem: Option<&File>,
) -> Result<u64, WriteError> {
    let _ = fs::remove_file(temp);
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)?;
    let mut out = Compressed {
        file,
        buf: Vec::with_capacity(CHUNK),
        written: 0,
        budget,
        deadline,
    };
    let (headers, data_offset) = headers(snapshot.notes.len() as u64, segments);
    out.push(&headers)?;
    out.push(&snapshot.notes)?;
    out.push_zeros(data_offset - headers.len() as u64 - snapshot.notes.len() as u64)?;
    let mut page = vec![0u8; CHUNK];
    for segment in segments {
        match mem {
            Some(mem) => copy_memory(&mut out, mem, segment.vaddr, segment.filesz, &mut page)?,
            None => out.push_zeros(segment.filesz)?,
        }
        out.push_zeros(segment.filesz.next_multiple_of(core_page()) - segment.filesz)?;
    }
    out.flush()?;
    Ok(out.written)
}

/// Pushes `len` bytes of guest memory from `addr`; a page procfs cannot read
/// is stored as zeros.
fn copy_memory(
    out: &mut Compressed,
    mem: &File,
    mut addr: u64,
    len: u64,
    buf: &mut [u8],
) -> Result<(), WriteError> {
    let end = addr + len;
    while addr < end {
        let want = (end - addr).min(buf.len() as u64) as usize;
        match read_fully(mem, &mut buf[..want], addr) {
            Ok(()) => out.push(&buf[..want])?,
            Err(_) => {
                for page in buf[..want].chunks_mut(core_page() as usize) {
                    let page_addr = addr;
                    addr += page.len() as u64;
                    if read_fully(mem, page, page_addr).is_err() {
                        page.fill(0);
                    }
                }
                out.push(&buf[..want])?;
                continue;
            }
        }
        addr += want as u64;
    }
    Ok(())
}

fn read_fully(mem: &File, buf: &mut [u8], addr: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match mem.read_at(&mut buf[done..], addr + done as u64)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The TGID of this test process, whose threads the tests offer.
    fn own_tgid() -> i32 {
        std::process::id() as i32
    }

    /// The number of names in `dir`, read with std as an independent oracle.
    #[allow(clippy::disallowed_methods)]
    fn entries(dir: &std::path::Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn headers_lay_out_notes_then_page_aligned_segments() {
        let segments = [
            Segment {
                vaddr: 0x1000,
                memsz: 0x3000,
                filesz: 0x3000,
                flags: PF_R | PF_W,
            },
            Segment {
                vaddr: 0x10000,
                memsz: 0x2000,
                filesz: 0,
                flags: PF_R,
            },
            Segment {
                vaddr: 0x20000,
                memsz: 0x5000,
                filesz: 0x1000,
                flags: PF_R | PF_X,
            },
        ];
        let (bytes, data_offset) = headers(100, &segments);
        assert_eq!(bytes.len() as u64, EHDR_SIZE + 4 * PHDR_SIZE);
        assert_eq!(data_offset, core_page());
        assert_eq!(&bytes[..4], b"\x7fELF");
        let u16_at = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
        assert_eq!(u16_at(16), 4, "e_type is ET_CORE");
        assert_eq!(u16_at(56), 4, "e_phnum");
        let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let phdr = |i: u64| (EHDR_SIZE + i * PHDR_SIZE) as usize;
        // PT_NOTE right after the program headers.
        assert_eq!(u64_at(phdr(0) + 8), EHDR_SIZE + 4 * PHDR_SIZE);
        assert_eq!(u64_at(phdr(0) + 32), 100);
        // Stored segments follow each other at page granularity; an empty
        // one takes no file space.
        assert_eq!(u64_at(phdr(1) + 8), core_page());
        assert_eq!(u64_at(phdr(2) + 8), core_page() + 0x3000);
        assert_eq!(u64_at(phdr(3) + 8), core_page() + 0x3000);
        assert_eq!(u64_at(phdr(3) + 32), 0x1000);
        assert_eq!(u64_at(phdr(3) + 40), 0x5000);
    }

    #[test]
    fn notes_are_four_byte_aligned() {
        let mut notes = Vec::new();
        note(&mut notes, CORE, NT_AUXV, &[1, 2, 3]);
        assert_eq!(notes.len(), 12 + 8 + 4);
        assert_eq!(&notes[12..17], b"CORE\0");
        assert_eq!(&notes[20..23], &[1, 2, 3]);
    }

    fn compressed(dir: &Path, budget: u64, deadline: Instant) -> Compressed {
        Compressed {
            file: File::create(dir.join("out")).unwrap(),
            buf: Vec::new(),
            written: 0,
            budget,
            deadline,
        }
    }

    #[test]
    fn frames_decode_back_to_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = compressed(
            dir.path(),
            u64::MAX,
            Instant::now() + Duration::from_secs(60),
        );
        let input: Vec<u8> = (0..(CHUNK * 2 + 77)).map(|i| (i % 251) as u8).collect();
        out.push(&input).unwrap();
        out.flush().unwrap();
        let stored = fs::read(dir.path().join("out")).unwrap();
        assert_eq!(stored.len() as u64, out.written);
        // One frame per chunk: decode them all.
        let mut decoded = Vec::with_capacity(input.len());
        ruzstd::decoding::FrameDecoder::new()
            .decode_all_to_vec(&stored, &mut decoded)
            .unwrap();
        assert_eq!(decoded, input);
    }

    #[test]
    fn a_frame_past_the_budget_is_refused_and_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = compressed(dir.path(), 64, Instant::now() + Duration::from_secs(60));
        let noise: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        out.push(&noise).unwrap();
        assert!(matches!(out.flush(), Err(WriteError::OverBudget)));
        assert_eq!(fs::metadata(dir.path().join("out")).unwrap().len(), 0);
    }

    #[test]
    fn a_frame_after_the_deadline_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = compressed(dir.path(), u64::MAX, Instant::now());
        out.push(b"late").unwrap();
        assert!(matches!(out.flush(), Err(WriteError::Deadline)));
    }

    #[test]
    fn the_capture_ends_at_the_earlier_of_its_time_limit_and_the_cleanup_deadline() {
        let start = Instant::now();
        let limit = Duration::from_secs(10);
        assert_eq!(capture_end(start, limit, None), start + limit);
        let soon = start + Duration::from_secs(2);
        assert_eq!(capture_end(start, limit, Some(soon)), soon);
        let late = start + Duration::from_secs(60);
        assert_eq!(capture_end(start, limit, Some(late)), start + limit);
    }

    fn config(dir: &Path) -> FatalCoreCapture {
        FatalCoreCapture {
            dir: dir.to_path_buf(),
            file_prefix: "test-".to_string(),
            max_core_bytes: 64 << 20,
            max_total_bytes: 64 << 20,
            time_limit: Duration::from_secs(10),
        }
    }

    /// An exit for this test's own thread, which procfs can describe and read
    /// like a stopped guest's.
    fn own_exit(dumping: bool, deadline: Option<Instant>) -> FatalSignalExit {
        // SAFETY: gettid has no preconditions.
        let tid = reverie::Pid::from_raw(unsafe { libc::gettid() });
        // SAFETY: user_regs_struct is plain old data; zero is a valid value.
        let regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        let status = reverie::ExitStatus::Signaled(reverie::Signal::SIGSEGV, false);
        FatalSignalExit::new(tid, status, dumping, deadline, regs).unwrap()
    }

    /// The decompressed core at `path` and the bytes of memory its `PT_LOAD`
    /// segments store.
    fn stored_memory(path: &Path) -> u64 {
        use std::io::Read;
        let stored = fs::read(path).unwrap();
        let mut rest = stored.as_slice();
        let mut core = Vec::new();
        while !rest.is_empty() {
            ruzstd::decoding::StreamingDecoder::new(&mut rest)
                .unwrap()
                .read_to_end(&mut core)
                .unwrap();
        }
        let u16_at = |at: usize| u16::from_le_bytes(core[at..at + 2].try_into().unwrap());
        let u32_at = |at: usize| u32::from_le_bytes(core[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(core[at..at + 8].try_into().unwrap());
        assert_eq!(u16_at(16), 4, "not an ET_CORE file");
        (0..u64::from(u16_at(56)))
            .map(|i| (EHDR_SIZE + i * PHDR_SIZE) as usize)
            .filter(|&phdr| u32_at(phdr) == PT_LOAD)
            .map(|phdr| u64_at(phdr + 32))
            .sum()
    }

    fn map(pathname: MMapPath, perms: MMPermissions, offset: u64) -> MemoryMap {
        MemoryMap {
            address: (0x1000, 0x3000),
            perms,
            offset,
            dev: (0, 0),
            inode: u64::from(matches!(pathname, MMapPath::Path(_))),
            pathname,
            extension: Default::default(),
        }
    }

    #[test]
    fn the_dump_rule_keeps_what_the_kernel_would() {
        use MMPermissions as P;
        let default = CoredumpFlags::from_bits_truncate(0x33);
        let rd = VmFlags::RD | VmFlags::MR;
        let rw = rd | VmFlags::WR | VmFlags::MW;
        let lib = || MMapPath::Path("/lib/libc.so.6".into());
        let whole = |m: &MemoryMap, flags, filter| dump_rule(m, Some(flags), filter).whole;
        let heap = map(MMapPath::Heap, P::READ | P::WRITE | P::PRIVATE, 0);
        assert!(whole(&heap, rw, default), "anonymous private memory");
        assert!(!whole(&heap, rw | VmFlags::DD, default), "MADV_DONTDUMP");
        assert!(!whole(&heap, rw | VmFlags::IO, default), "an I/O mapping");
        assert!(
            !whole(&heap, rw | VmFlags::PF, default),
            "a raw-PFN mapping"
        );
        assert!(!whole(&heap, rw, CoredumpFlags::empty()), "filter 0");
        assert_eq!(
            dump_rule(&heap, None, default),
            dump_rule(&heap, Some(rw | VmFlags::DD), default)
        );
        let shared_file = map(lib(), P::READ | P::WRITE | P::SHARED, 0);
        assert!(
            !whole(&shared_file, rw | VmFlags::SH, default),
            "shared file, default"
        );
        assert!(whole(
            &shared_file,
            rw | VmFlags::SH,
            default | CoredumpFlags::FILEBACKED_SHARED_MAPPINGS
        ));
        let data = map(lib(), P::READ | P::WRITE | P::PRIVATE, 0x2000);
        assert!(whole(&data, rw, default), "a written private file mapping");
        let text = map(lib(), P::READ | P::EXECUTE | P::PRIVATE, 0);
        let rule = dump_rule(&text, Some(rd | VmFlags::EX), default);
        assert!(!rule.whole && rule.elf_header, "{rule:?}");
        let mut relro = map(lib(), P::READ | P::PRIVATE, 0x3000);
        assert!(
            !whole(&relro, rd, default),
            "an unwritten read-only file mapping"
        );
        relro.extension.map.insert("Anonymous".to_string(), 4096);
        assert!(
            whole(&relro, rd, default),
            "a read-only file mapping the guest wrote, such as relocated .dynamic"
        );
        let no_headers = default - CoredumpFlags::ELF_HEADERS;
        assert!(!dump_rule(&text, Some(rd | VmFlags::EX), no_headers).elf_header);
        assert!(!dump_rule(&text, Some(rd | VmFlags::DD), default).elf_header);
    }

    #[test]
    fn the_lock_wait_gives_up_at_the_deadline() {
        const CHILD: &str = "HERMIT_TEST_DIR_LOCK_DEADLINE_CHILD";
        const CASE: &str = "fatal_core::tests::the_lock_wait_gives_up_at_the_deadline";
        if std::env::var_os(CHILD).is_none() {
            // The last acquisition below allows no wait at all, so it only
            // succeeds if the dropped lock is really gone. A sibling test in
            // this binary that forks while this lock is held leaves the
            // descriptor open in its child and keeps the flock taken, so
            // the sequence runs in an isolated child process.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CASE, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let held = DirLock::acquire(dir.path(), Instant::now()).unwrap();
        let start = Instant::now();
        let error = DirLock::acquire(dir.path(), start + Duration::from_millis(50))
            .err()
            .expect("a second writer took a held lock");
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(start.elapsed() >= Duration::from_millis(50));
        drop(held);
        DirLock::acquire(dir.path(), Instant::now()).unwrap();
    }

    #[test]
    fn a_repeated_process_id_gets_a_new_name_instead_of_being_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let exit = own_exit(true, None);
        let fresh = AtomicBool::new(false);
        let mut paths = Vec::new();
        for _ in 0..2 {
            let Outcome::Written { path } = capture_from(&cfg, &exit, None, &fresh).unwrap() else {
                panic!("the second core of a repeated process ID was not kept");
            };
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);
        assert!(paths.iter().all(|path| path.exists()));
        let name = paths[1].file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.ends_with(".SIGSEGV.1.zst"), "{name}");
    }

    #[test]
    fn after_a_full_core_runs_out_of_time_later_cores_start_smaller() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        // Fixed readable memory, independent of this test process's mappings,
        // coredump_filter, allocations and the cost of compressing them all.
        let mem = tempfile::tempfile().unwrap();
        let mut heap = map(
            MMapPath::Heap,
            MMPermissions::READ | MMPermissions::WRITE | MMPermissions::PRIVATE,
            0,
        );
        heap.address = (core_page(), 2 * core_page());
        let mut stack = heap.clone();
        stack.pathname = MMapPath::Stack;
        stack.address = (2 * core_page(), 3 * core_page());
        mem.write_all_at(&vec![0x5a; core_page() as usize], core_page())
            .unwrap();
        mem.write_all_at(&vec![0xa5; core_page() as usize], 2 * core_page())
            .unwrap();
        let snapshot = Snapshot {
            stack_pointers: vec![2 * core_page()],
            notes: Vec::new(),
            maps: vec![heap, stack],
            rules: vec![
                Dump {
                    whole: true,
                    elf_header: false,
                };
                2
            ],
        };
        let capture = |name: &str, flag: &AtomicBool, mut full_failure: Option<WriteError>| {
            let path = dir.path().join(name);
            let start = Instant::now();
            let mut attempted = Vec::new();
            let (tier, _) = try_tiers(
                true,
                flag,
                start,
                start + cfg.time_limit,
                |tier, deadline| {
                    attempted.push(tier);
                    let tenths = match tier {
                        Tier::Full => 7,
                        Tier::Stack => 9,
                        Tier::NotesOnly => 10,
                    };
                    assert_eq!(deadline, start + cfg.time_limit * tenths / 10);
                    if tier == Tier::Full
                        && let Some(error) = full_failure.take()
                    {
                        return Err(error);
                    }
                    write_core(
                        &path,
                        cfg.max_core_bytes,
                        deadline,
                        &snapshot,
                        &snapshot.segments(tier),
                        Some(&mem),
                    )
                },
            )
            .unwrap()
            .expect("the bounded fixture did not produce a core");
            assert!(full_failure.is_none(), "the Full attempt was skipped");
            (path, tier, attempted)
        };

        let fresh = AtomicBool::new(false);
        let (big, tier, attempted) = capture("full", &fresh, None);
        assert_eq!(tier, Tier::Full, "the reference core fell back");
        assert_eq!(attempted, [Tier::Full]);
        assert!(!fresh.load(Ordering::Relaxed));
        assert_eq!(stored_memory(&big), 2 * core_page());

        let flag = AtomicBool::new(false);
        let (_, tier, attempted) = capture("timed-out", &flag, Some(WriteError::Deadline));
        assert_eq!(tier, Tier::Stack);
        assert_eq!(attempted, [Tier::Full, Tier::Stack]);
        assert!(
            flag.load(Ordering::Relaxed),
            "a timed-out Full core was not remembered"
        );
        let (small, tier, attempted) = capture("after-timeout", &flag, None);
        assert_eq!(tier, Tier::Stack);
        assert_eq!(attempted, [Tier::Stack], "a later capture retried Full");
        assert_eq!(stored_memory(&small), core_page());
        assert!(
            stored_memory(&small) < stored_memory(&big),
            "the core after a timeout was not smaller"
        );

        // A capacity failure may fall back, but must not disable future Full
        // attempts as a Full deadline does.
        let budget_flag = AtomicBool::new(false);
        let (_, tier, attempted) =
            capture("over-budget", &budget_flag, Some(WriteError::OverBudget));
        assert_eq!(tier, Tier::Stack);
        assert_eq!(attempted, [Tier::Full, Tier::Stack]);
        assert!(!budget_flag.load(Ordering::Relaxed));
        let (_, tier, attempted) = capture("after-budget", &budget_flag, None);
        assert_eq!(tier, Tier::Full);
        assert_eq!(attempted, [Tier::Full]);
    }

    #[test]
    fn a_process_without_a_dumping_thread_gets_no_core() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path().join("cores");
        let exit = own_exit(false, None);
        assert_eq!(
            Death::of(&exit, own_tgid()),
            None,
            "this process has no dumping thread"
        );
        capture_and_log(&config(&cores), &exit, &Kept::default());
        assert!(
            !cores.exists(),
            "a process without a dumping thread created the directory"
        );
    }

    #[test]
    fn a_death_keeps_one_core_however_many_of_its_threads_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let exit = own_exit(true, None);
        let kept = Kept::default();
        capture_and_log(&cfg, &exit, &kept);
        capture_and_log(&cfg, &exit, &kept);
        assert_eq!(entries(dir.path()), 1, "a second offer kept another core");
        // A new run's registry knows nothing of this death.
        capture_and_log(&cfg, &exit, &Kept::default());
        assert_eq!(entries(dir.path()), 2);
    }

    #[test]
    fn the_dumping_thread_is_the_one_marked_pf_dumpcore() {
        let flags = |tid| Some(PF_SIGNALED | if tid == 5 { PF_DUMPCORE } else { 0 });
        assert_eq!(dumper_among([3, 5, 7], flags), Some(5));
        assert_eq!(dumper_among([3, 7], flags), None);
        assert_eq!(dumper_among([5], |_| None), None, "unreadable flags");
    }

    #[test]
    fn the_stack_tier_keeps_every_threads_frames() {
        let mapping = |pathname, start: u64| {
            let mut stack = map(
                pathname,
                MMPermissions::READ | MMPermissions::WRITE | MMPermissions::PRIVATE,
                0,
            );
            stack.address = (start, start + 4 * core_page());
            stack
        };
        let whole = Dump {
            whole: true,
            elf_header: false,
        };
        let snapshot = Snapshot {
            // A thread deep in its stack, one whose red zone reaches into the
            // page below, and one whose red zone reaches below its mapping.
            stack_pointers: vec![0x12100, 0x22040, 0x30040],
            notes: Vec::new(),
            maps: vec![
                mapping(MMapPath::Anonymous, 0x10000),
                mapping(MMapPath::Anonymous, 0x20000),
                mapping(MMapPath::Anonymous, 0x30000),
                mapping(MMapPath::Anonymous, 0x40000),
                mapping(MMapPath::Stack, 0x50000),
            ],
            rules: vec![whole; 5],
        };
        let layout = |tier| -> Vec<(u64, u64, u64)> {
            snapshot
                .segments(tier)
                .iter()
                .map(|segment| (segment.vaddr, segment.memsz, segment.filesz))
                .collect()
        };
        assert_eq!(
            layout(Tier::Stack),
            [
                (0x10000, 0x2000, 0),
                (0x12000, 0x2000, 0x2000),
                (0x20000, 0x1000, 0),
                (0x21000, 0x3000, 0x3000),
                (0x30000, 0x4000, 0x4000),
                (0x40000, 0x4000, 0),
                (0x50000, 0x4000, 0x4000),
            ]
        );
        assert!(
            layout(Tier::Full)
                .iter()
                .all(|&(_, memsz, filesz)| memsz == 4 * core_page() && filesz == memsz)
        );
    }

    #[test]
    fn a_reused_tgid_is_a_new_process() {
        let kept = Kept::default();
        let process = ProcessKey {
            tgid: 3,
            started: 100,
        };
        assert!(kept.claim(process));
        assert!(!kept.claim(process));
        assert!(kept.claim(ProcessKey {
            started: 200,
            ..process
        }));
    }

    #[test]
    fn the_dumping_thread_comes_first_and_the_others_by_tid() {
        assert_eq!(in_core_order(vec![9, 3, 12, 5], 9), [9, 3, 5, 12]);
        assert_eq!(in_core_order(vec![12, 5, 3], 3), [3, 5, 12]);
    }

    #[test]
    fn the_leaders_state_is_its_part_in_the_dump() {
        let death = |dumper| Death { tgid: 3, dumper };
        assert_eq!(leader_state(&death(3), PF_SIGNALED), (0, b'R'));
        assert_eq!(leader_state(&death(5), PF_SIGNALED), (2, b'D'));
        assert_eq!(leader_state(&death(5), 0), (8, b'.'));
    }

    /// The `(name, type, contents)` of each note in `notes`.
    #[cfg(target_arch = "x86_64")]
    fn parse_notes(mut notes: &[u8]) -> Vec<(Vec<u8>, u32, Vec<u8>)> {
        let mut parsed = Vec::new();
        let u32_at = |bytes: &[u8], at: usize| {
            u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
        };
        while !notes.is_empty() {
            let (namesz, descsz) = (u32_at(notes, 0), u32_at(notes, 4));
            let kind = u32_at(notes, 8) as u32;
            let desc = 12 + namesz.next_multiple_of(4);
            parsed.push((
                notes[12..12 + namesz].to_vec(),
                kind,
                notes[desc..desc + descsz].to_vec(),
            ));
            notes = &notes[desc + descsz.next_multiple_of(4)..];
        }
        parsed
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn notes_follow_the_kernels_order_with_every_thread() {
        use super::arch::LINUX;
        use super::arch::NT_PRFPREG;
        use super::arch::NT_X86_XSTATE;
        let exit = own_exit(true, None);
        let death = Death::of(&exit, own_tgid()).unwrap();
        let thread = |tid, r12, regsets| {
            // SAFETY: user_regs_struct is plain old data; zero is a valid value.
            let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
            regs.r12 = r12;
            ThreadNotes {
                tid,
                regs,
                sigpend: 0,
                sighold: u64::from(r12 as u32),
                regsets,
            }
        };
        let fp = |byte| RegsetNote {
            kind: NT_PRFPREG,
            name: CORE,
            desc: vec![byte; 512],
        };
        let xstate = |byte| RegsetNote {
            kind: NT_X86_XSTATE,
            name: LINUX,
            desc: vec![byte; 832],
        };
        let threads = [
            thread(death.dumper, 0xd0, vec![fp(1), xstate(2)]),
            thread(death.dumper + 1, 0xd1, vec![fp(3), xstate(4)]),
            thread(death.dumper + 2, 0xd2, Vec::new()),
        ];
        let dying = Dying {
            exit: &exit,
            death: &death,
            threads: &threads,
            start: Instant::now(),
        };
        let snapshot = Snapshot::read(&dying).unwrap();
        let notes = parse_notes(&snapshot.notes);
        let layout: Vec<(&[u8], u32)> = notes
            .iter()
            .map(|(name, kind, _)| (name.as_slice(), *kind))
            .collect();
        assert_eq!(
            layout,
            [
                (CORE, NT_PRSTATUS),
                (CORE, NT_PRPSINFO),
                (CORE, NT_AUXV),
                (CORE, NT_FILE),
                (CORE, NT_PRFPREG),
                (LINUX, NT_X86_XSTATE),
                (CORE, NT_PRSTATUS),
                (CORE, NT_PRFPREG),
                (LINUX, NT_X86_XSTATE),
                (CORE, NT_PRSTATUS),
            ]
        );
        let i32_at =
            |desc: &[u8], at: usize| i32::from_le_bytes(desc[at..at + 4].try_into().unwrap());
        let statuses: Vec<&Vec<u8>> = notes
            .iter()
            .filter(|(_, kind, _)| *kind == NT_PRSTATUS)
            .map(|(_, _, desc)| desc)
            .collect();
        for (status, thread) in statuses.iter().zip(&threads) {
            assert_eq!(status.len(), 336);
            assert_eq!(i32_at(status, 32), thread.tid, "pr_pid");
            assert_eq!(i32_at(status, 0), libc::SIGSEGV, "pr_info.si_signo");
            assert_eq!(i32_at(status, 24), thread.sighold as i32, "pr_sighold");
            let r12 = u64::from_le_bytes(status[112 + 3 * 8..112 + 4 * 8].try_into().unwrap());
            assert_eq!(r12, thread.regs.r12);
            assert_eq!(
                i32_at(status, 328),
                i32::from(!thread.regsets.is_empty()),
                "pr_fpvalid"
            );
        }
        let (_, _, fp_of_second) = &notes[7];
        assert_eq!(
            fp_of_second,
            &vec![3u8; 512],
            "a thread's FP state went to another"
        );
    }

    #[test]
    fn a_core_without_its_dumping_thread_is_refused() {
        let exit = own_exit(false, None);
        // A dumping thread that never reaches an exit stop this test holds.
        let death = Death {
            tgid: own_tgid(),
            dumper: i32::MAX,
        };
        let error = gather(&exit, &death, Instant::now())
            .err()
            .expect("a core without its dumping thread was gathered");
        assert!(error.to_string().contains("dumping thread"), "{error:#}");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_offered_thread_is_kept_with_its_backend_registers() {
        let mut exit = own_exit(true, None);
        exit.regs.r12 = 0x1234;
        let death = Death::of(&exit, own_tgid()).unwrap();
        // This test process has no thread a fatal signal ended.
        let threads = gather(&exit, &death, Instant::now()).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].tid, exit.tid.as_raw());
        assert_eq!(threads[0].regs.r12, 0x1234);
    }

    /// The thread whose registers [`cached_for_7`] holds.
    #[cfg(target_arch = "x86_64")]
    const CACHED_TID: i32 = 7;

    /// A tracer that holds registers, r12 = 0xcace, for thread
    /// [`CACHED_TID`] alone.
    #[cfg(target_arch = "x86_64")]
    fn cached_for_7(tid: i32) -> Option<libc::user_regs_struct> {
        (tid == CACHED_TID).then(|| {
            // SAFETY: user_regs_struct is plain old data; all zeros is valid.
            let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
            regs.r12 = 0xcace;
            regs
        })
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_held_thread_keeps_the_registers_its_tracer_holds() {
        // SAFETY: user_regs_struct is plain old data; all zeros is valid.
        let mut kernel: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        // The private page's syscall return address, as the kernel's copy of
        // a parked thread can still hold it.
        kernel.rip = 0x7100_0002;
        kernel.r12 = 0xdead;
        let view = tracer_view(CACHED_TID, kernel, Some(cached_for_7));
        assert_eq!(
            (view.r12, view.rip),
            (0xcace, 0),
            "the tracer's view was not kept"
        );
        // The tracer cannot read another thread, and there may be no tracer
        // at all: the kernel's copy is all there is.
        let other = tracer_view(CACHED_TID + 1, kernel, Some(cached_for_7));
        assert_eq!((other.r12, other.rip), (0xdead, 0x7100_0002));
        let without = tracer_view(CACHED_TID, kernel, None);
        assert_eq!((without.r12, without.rip), (0xdead, 0x7100_0002));
    }

    #[test]
    fn unreadable_memory_still_keeps_the_notes() {
        let dir = tempfile::tempdir().unwrap();
        let Outcome::Written { path } = capture_from(
            &config(dir.path()),
            &own_exit(true, None),
            None,
            &AtomicBool::new(false),
        )
        .unwrap() else {
            panic!("no core was kept without memory");
        };
        assert_eq!(
            stored_memory(&path),
            0,
            "memory was stored without a mem file"
        );
    }

    #[test]
    fn readable_memory_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let exit = own_exit(true, None);
        let Outcome::Written { path } = capture(
            &config(dir.path()),
            &exit,
            &Death::of(&exit, own_tgid()).unwrap(),
        )
        .unwrap() else {
            panic!("no core was kept");
        };
        assert!(stored_memory(&path) > 0, "the core stores no memory");
    }

    #[test]
    fn a_passed_cleanup_deadline_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // A local flag, so this timeout leaves the process-wide one alone.
        let mem = File::open("/proc/self/mem").unwrap();
        let flag = AtomicBool::new(false);
        let late = own_exit(true, Some(Instant::now()));
        let outcome = capture_from(&config(dir.path()), &late, Some(&mem), &flag).unwrap();
        assert!(matches!(outcome, Outcome::NoRoom { .. }), "{outcome:?}");
        assert_eq!(entries(dir.path()), 0);
        assert!(
            flag.load(Ordering::Relaxed),
            "a timed-out Full core was not remembered"
        );
    }

    #[test]
    fn a_dead_writers_temp_file_stops_counting_against_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let orphan = dir
            .path()
            .join(".hermit-1-0000000000000000-core.3.3.SIGSEGV.zst.tmp");
        let unrelated = dir.path().join(".someone-else.tmp");
        let not_a_core = dir.path().join(".hermit-notes.tmp");
        let young = dir
            .path()
            .join(".hermit-2-0000000000000000-core.4.4.SIGSEGV.zst.tmp");
        fs::write(&orphan, vec![0u8; 1 << 20]).unwrap();
        for path in [&unrelated, &not_a_core, &young] {
            fs::write(path, b"x").unwrap();
        }
        // Written longer ago than twice the time limit, so certainly dead.
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        for path in [&orphan, &unrelated, &not_a_core] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        }
        let cfg = FatalCoreCapture {
            max_total_bytes: 1 << 20,
            ..config(dir.path())
        };
        let outcome = capture_from(&cfg, &own_exit(true, None), None, &AtomicBool::new(false));
        assert!(
            matches!(outcome, Ok(Outcome::Written { .. })),
            "the orphan still took the whole total: {outcome:?}"
        );
        assert!(!orphan.exists(), "the orphaned temp file was kept");
        assert!(
            unrelated.exists(),
            "a file that is not hermit's was removed"
        );
        assert!(
            not_a_core.exists(),
            "a hermit file that is not a core temp was removed"
        );
        assert!(young.exists(), "a temp written just now was removed");
    }

    #[test]
    fn the_tracer_stops_waiting_at_the_end_and_the_helper_then_keeps_nothing() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (tell, told) = std::sync::mpsc::channel();
        let start = Instant::now();
        let outcome = run_within(start + Duration::from_millis(100), move |abandoned| {
            // Stands in for a read blocked in the kernel: it cannot finish
            // until the test releases it, and the test does that only after
            // `run_within` returns. Returning at all therefore proves the
            // tracer gave up on the helper, with no bound on how long a
            // loaded host takes to schedule either thread. A `run_within`
            // that waited for the helper would deadlock here, which the
            // runner's own timeout reports.
            let _ = released.recv();
            tell.send(abandoned.load(Ordering::SeqCst)).unwrap();
            Ok(Outcome::NoRoom { budget: 0 })
        });
        let error = outcome.expect_err("a blocked capture was reported as done");
        assert!(error.to_string().contains("gave up"), "{error:#}");
        release.send(()).unwrap();
        assert!(
            told.recv().unwrap(),
            "the helper was not told it was abandoned"
        );
    }

    #[test]
    fn the_receive_is_handed_exactly_the_time_left_until_the_end() {
        // Time is an input here, not a measurement. The recording receiver
        // doesn't wait, so host load can't move the result and no margin is
        // needed, while a give-up 30 s past the end fails on the value it
        // was handed rather than by reaching the runner's timeout. The
        // channel test above proves the tracer returns; this one proves
        // the receive it returns from was bounded by the end itself.
        let now = Instant::now() + Duration::from_secs(60);
        for (end, expected) in [
            (now + Duration::from_millis(100), Duration::from_millis(100)),
            (now + Duration::from_secs(30), Duration::from_secs(30)),
            (now, Duration::ZERO),
            (now - Duration::from_secs(5), Duration::ZERO),
        ] {
            let abandoned = AtomicBool::new(false);
            let mut handed = None;
            let outcome = receive_by(
                end,
                now,
                &abandoned,
                |left| {
                    handed = Some(left);
                    Err(RecvTimeoutError::Timeout)
                },
                || None,
            );
            assert_eq!(
                handed,
                Some(expected),
                "the receive was not handed the time left until the end"
            );
            let error = outcome.expect_err("a timed-out capture was reported as done");
            assert!(error.to_string().contains("gave up"), "{error:#}");
            assert!(
                abandoned.load(Ordering::SeqCst),
                "the helper was not told it was abandoned"
            );
        }
    }

    #[test]
    fn a_result_that_arrives_with_the_timeout_still_wins() {
        let now = Instant::now();
        let abandoned = AtomicBool::new(false);
        let mut flag_when_asked_again = None;
        let outcome = receive_by(
            now + Duration::from_millis(100),
            now,
            &abandoned,
            |_| Err(RecvTimeoutError::Timeout),
            || {
                flag_when_asked_again = Some(abandoned.load(Ordering::SeqCst));
                Some(Ok(Outcome::NoRoom { budget: 0 }))
            },
        );
        assert_eq!(
            flag_when_asked_again,
            Some(true),
            "the flag was not set before the channel was asked again"
        );
        assert_eq!(outcome.unwrap(), Outcome::NoRoom { budget: 0 });
    }

    #[test]
    fn a_capture_that_finishes_in_time_is_returned_and_a_panic_is_an_error() {
        let done = run_within(Instant::now() + Duration::from_secs(5), |_| {
            Ok(Outcome::NoRoom { budget: 0 })
        });
        assert_eq!(done.unwrap(), Outcome::NoRoom { budget: 0 });
        let panicked = run_within(Instant::now() + Duration::from_secs(5), |_| panic!("boom"));
        assert!(panicked.unwrap_err().to_string().contains("panicked"));
    }

    #[test]
    fn an_abandoned_capture_deletes_its_core_instead_of_keeping_it() {
        let dir = tempfile::tempdir().unwrap();
        let abandoned = AtomicBool::new(true);
        let exit = own_exit(true, None);
        let death = Death::of(&exit, own_tgid()).unwrap();
        let threads = gather(&exit, &death, Instant::now()).unwrap();
        let dying = Dying {
            exit: &exit,
            death: &death,
            threads: &threads,
            start: Instant::now(),
        };
        let outcome = capture_abandonable(
            &config(dir.path()),
            &dying,
            None,
            &AtomicBool::new(false),
            &abandoned,
        );
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(entries(dir.path()), 0, "an abandoned capture left a file");
    }

    #[test]
    fn regular_file_bytes_counts_only_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), [0u8; 10]).unwrap();
        fs::write(dir.path().join("b"), [0u8; 5]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c"), [0u8; 100]).unwrap();
        assert_eq!(regular_file_bytes(dir.path()).unwrap(), 15);
    }
}
