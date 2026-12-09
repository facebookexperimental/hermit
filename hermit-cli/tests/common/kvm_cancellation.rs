// Copyright (c) Meta Platforms, Inc. and affiliates.
// All rights reserved.
// Licensed under the BSD-style license in the LICENSE file.

//! Real Detcore RPC cancellation, including cancellation inside an RDTSC posthook.
//! The official runner owns aggregate CPU containment. Agent qualification uses
//! the same 22 CPU-second observer budget; this helper does not replace it with
//! a per-process rlimit. Its wall and output backstops also apply to direct tests.

use std::fs;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use hermit::canonical_verdict::VerificationReport;
use regex::Regex;

const MIB: u64 = 1024 * 1024;
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

struct ProcessGroup {
    child: Child,
    reaped: bool,
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.reaped {
            // Reaping releases ownership of the numeric PID/process-group ID.
            // Never send a signal to that number after it may be reused.
            return;
        }
        // Only this newly created child process group is targeted. The outer
        // official runner retains ownership of its complete descendant cgroup.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

/// A cgroup v2 child of the calling process's own cgroup holding one
/// budgeted command and every process it starts, so that its `cpu.stat`
/// `usage_usec` counts all of them, the short-lived and the reparented ones
/// included, for one small file read per sample (lead-449's ruling,
/// 2026-12-08). The command joins it itself before it executes
/// ([`Self::join_before_exec`]), so no descendant starts outside it.
pub(super) struct BudgetCgroup {
    path: PathBuf,
}

impl BudgetCgroup {
    /// A new, empty child of this process's cgroup, or `None` where none can
    /// be made: no cgroup v2 hierarchy, or one this process may not write.
    fn create() -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let own = fs::read_to_string("/proc/self/cgroup").ok()?;
        let relative = own.lines().find_map(|line| line.strip_prefix("0::"))?;
        let path = Path::new("/sys/fs/cgroup")
            .join(relative.trim_start_matches('/'))
            .join(format!(
                "hermit-test-cpu-budget-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
        fs::create_dir(&path).ok()?;
        let cgroup = Self { path };
        cgroup.usage()?;
        Some(cgroup)
    }

    /// Makes `command`'s process join this cgroup just before it executes.
    /// A join that fails leaves the process where it was, which
    /// [`Self::holds`] then tells.
    fn join_before_exec(&self, command: &mut Command) {
        use std::os::unix::ffi::OsStrExt;
        let procs = std::ffi::CString::new(self.path.join("cgroup.procs").as_os_str().as_bytes())
            .expect("a cgroup path has no NUL byte");
        // SAFETY: open, write and close are async-signal-safe, and the
        // closure allocates nothing: the path was made before the fork.
        unsafe {
            command.pre_exec(move || {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    let _ = libc::write(fd, b"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
                Ok(())
            });
        }
    }

    /// Whether process `pid` is in this cgroup.
    fn holds(&self, pid: u32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|text| {
            text.lines().any(|line| {
                line.strip_prefix("0::").is_some_and(|relative| {
                    Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/')) == self.path
                })
            })
        })
    }

    /// The CPU time every process that has run in this cgroup used.
    fn usage(&self) -> Option<Duration> {
        let stat = fs::read_to_string(self.path.join("cpu.stat")).ok()?;
        let usec = stat
            .lines()
            .find_map(|line| line.strip_prefix("usage_usec "))?
            .trim()
            .parse::<u64>()
            .ok()?;
        Some(Duration::from_micros(usec))
    }
}

impl Drop for BudgetCgroup {
    fn drop(&mut self) {
        // Whatever the command left running dies with the cgroup
        // (`cgroup.kill`), which is then removed once it is empty.
        let _ = fs::write(self.path.join("cgroup.kill"), "1");
        for _ in 0..200 {
            if fs::remove_dir(&self.path).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "kvm_cancellation: could not remove the CPU-budget cgroup {}",
            self.path.display()
        );
    }
}

/// Where a budgeted command's CPU time is read from.
enum CpuSource {
    /// Its own cgroup ([`BudgetCgroup`]).
    Cgroup(BudgetCgroup),
    /// Its process tree in `/proc` ([`process_group_cpu`]), where no cgroup
    /// could be made.
    ProcTree,
}

impl CpuSource {
    fn name(&self) -> &'static str {
        match self {
            Self::Cgroup(_) => "cgroup cpu.stat",
            Self::ProcTree if proc_children_files() => "process tree (children files)",
            Self::ProcTree => "process tree (full /proc scan, stopgap)",
        }
    }
}

/// The CPU time a command and every process it starts have used, read from
/// the command's own cgroup where one can be made and from its process tree
/// otherwise ([`CpuSource`]). [`Self::prepare`] readies the command before it
/// is spawned, and [`Self::of`] makes the meter once it runs. Dropping a
/// meter that read a cgroup kills what is left in it and removes it.
pub(super) struct CpuMeter {
    source: CpuSource,
    root: u32,
    clk_tck: u64,
}

impl CpuMeter {
    /// A new cgroup that `command`'s process joins just before it executes
    /// ([`BudgetCgroup::join_before_exec`]), or `None` where none can be made.
    pub(super) fn prepare(command: &mut Command) -> Option<BudgetCgroup> {
        let cgroup = BudgetCgroup::create()?;
        cgroup.join_before_exec(command);
        Some(cgroup)
    }

    /// The meter of the process `root`, spawned from a command `cgroup` was
    /// prepared for: that cgroup if `root` joined it, `root`'s process tree
    /// otherwise.
    pub(super) fn of(cgroup: Option<BudgetCgroup>, root: u32) -> Self {
        let source = match cgroup {
            Some(cgroup) if cgroup.holds(root) => CpuSource::Cgroup(cgroup),
            _ => CpuSource::ProcTree,
        };
        Self {
            source,
            root,
            clk_tck: clk_tck(),
        }
    }

    /// The CPU time used so far. A cgroup keeps counting the work of
    /// processes that have ended, so a last read after the command exits
    /// covers the whole run.
    pub(super) fn read(&self) -> Duration {
        match &self.source {
            CpuSource::Cgroup(cgroup) => cgroup.usage().unwrap_or_default(),
            CpuSource::ProcTree => process_group_cpu(self.root, self.clk_tck),
        }
    }

    /// How often to read: every 50 ms, except once a second for the full
    /// /proc pass, the stopgap where neither a cgroup nor the `children`
    /// files exist, which is too costly to repeat every 50 ms
    /// (`scanned_tree_cpu`).
    pub(super) fn sample_interval(&self) -> Duration {
        match self.source {
            CpuSource::ProcTree if !proc_children_files() => Duration::from_secs(1),
            _ => Duration::from_millis(50),
        }
    }

    /// Where the reads come from, as a failure names it.
    pub(super) fn source_name(&self) -> &'static str {
        self.source.name()
    }

    /// Whether the reads come from the command's own cgroup, which counts
    /// every process it started, those that ended included.
    pub(super) fn reads_a_cgroup(&self) -> bool {
        matches!(self.source, CpuSource::Cgroup(_))
    }
}

struct CapturedStream<R> {
    pipe: R,
    output: fs::File,
    name: &'static str,
    limit: u64,
    written: u64,
    eof: bool,
}

impl<R: Read + AsRawFd> CapturedStream<R> {
    fn new(pipe: R, directory: &Path, name: &'static str, limit: u64) -> Self {
        // SAFETY: this is the parent's owned pipe read end. Its nonblocking
        // flag does not change the child's separate write end.
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        assert!(
            flags >= 0,
            "read capture flags: {}",
            std::io::Error::last_os_error()
        );
        let changed =
            unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(
            changed,
            0,
            "set capture flags: {}",
            std::io::Error::last_os_error()
        );
        Self {
            pipe,
            output: fs::File::create(directory.join(name)).expect("capture file"),
            name,
            limit,
            written: 0,
            eof: false,
        }
    }

    fn drain(&mut self) {
        if self.eof {
            return;
        }
        let mut buffer = [0; 8192];
        // Bound each poll's work so a continuously writing child cannot keep
        // the other stream, log checks or wall deadline from being serviced.
        for _ in 0..8 {
            let count = match self.pipe.read(&mut buffer) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("read {}: {error}", self.name),
            };
            let keep = count.min((self.limit - self.written) as usize);
            self.output
                .write_all(&buffer[..keep])
                .expect("retain stream");
            self.written += keep as u64;
            // Retained files never exceed their bound. An observed extra byte
            // fails the test and the still-owned ProcessGroup kills/reaps it;
            // truncated output can never be accepted as a successful command.
            assert_eq!(keep, count, "{} exceeded its output bound", self.name);
        }
    }
}

/// How a KVM guest's root ends, as Hermit reports it: an exit code, or death by
/// a signal, which KVM reports as a signal, as ptrace does
/// (https://github.com/rrnewton/hermit/issues/4181).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RootOutcome {
    Exit(i32),
    Signal(i32),
}

impl RootOutcome {
    pub(super) fn exit_code(self) -> Option<i32> {
        match self {
            RootOutcome::Exit(code) => Some(code),
            RootOutcome::Signal(_) => None,
        }
    }

    pub(super) fn signal(self) -> Option<i32> {
        match self {
            RootOutcome::Signal(signal) => Some(signal),
            RootOutcome::Exit(_) => None,
        }
    }
}

pub(super) fn bounded_read(path: &Path, limit: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .expect("read retained artifact");
    assert!(bytes.len() as u64 <= limit, "oversized {}", path.display());
    bytes
}

fn check_outputs(directory: &Path) {
    for (name, limit) in [("stdout", 64 * MIB), ("stderr", 16 * MIB)] {
        assert!(
            fs::metadata(directory.join(name))
                .expect("stream metadata")
                .len()
                <= limit,
            "{name} exceeded its bound; evidence retained at {}",
            directory.display()
        );
    }
    let logs = directory.join("verify-logs");
    if logs.exists() {
        for entry in fs::read_dir(logs).expect("verify log directory") {
            let entry = entry.expect("verify log entry");
            // After a match Hermit deletes run 2's log while the command is
            // still running (the `keep_golden_log_only` branch in
            // `hermit-cli/src/bin/hermit/verify.rs`), so a listed log can be
            // gone by the time it is examined. A deleted log is not retained,
            // and this bound is on retained files.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => panic!("verify log {}: {error}", entry.path().display()),
            };
            assert!(metadata.is_file());
            assert!(metadata.len() <= 64 * MIB);
        }
    }
}

fn bounded_command(command: &mut Command, directory: &Path) -> ExitStatus {
    bounded_command_with_timeout(command, directory, Duration::from_secs(57))
}

pub(super) fn bounded_command_with_timeout(
    command: &mut Command,
    directory: &Path,
    wall_limit: Duration,
) -> ExitStatus {
    bounded_command_polling(command, directory, None, wall_limit, "CPU limit", || {})
}

/// `bounded_command_with_timeout` with a CPU-time primary limit: the command
/// and every process it starts may burn at most `cpu_limit` of CPU, read
/// from a cgroup of the command's own (`BudgetCgroup`), or where none can be
/// made from its process tree (`process_group_cpu`), and
/// `wall_backstop` only catches a hang that makes no CPU progress. Under host
/// load a descheduled command passes wall bounds while doing little work, so
/// wall must not be the primary limit (owner rule, 2026-11-01; donor job
/// eb64ff5f, 2026-11-05: a 0.2 s-CPU fixture compile exceeded a 20 s wall
/// limit at load ~980). A fixture-compile `cpu_limit` is an anti-runaway
/// guard, not a 1.5x measurement allowance: compile CPU inflates under host
/// contention, so callers size it well above loaded observations.
/// `limit_name` names the guard in the failure message.
pub(super) fn bounded_command_with_budgets(
    command: &mut Command,
    directory: &Path,
    cpu_limit: Duration,
    wall_backstop: Duration,
    limit_name: &str,
) -> ExitStatus {
    bounded_command_polling(
        command,
        directory,
        Some(cpu_limit),
        wall_backstop,
        limit_name,
        || {},
    )
}

/// CPU time (user + system, including waited-for children) summed over the
/// process tree rooted at `root`, from `/proc/<pid>/stat`. Walking the tree
/// via each thread's `children` file costs O(tree), unlike a full `/proc`
/// scan, which on a busy host costs more CPU than the command being
/// measured. Reaped descendants are already in an ancestor's cutime/cstime,
/// so summing all four fields over live nodes counts each exited
/// descendant exactly once. A kernel without the `children` files
/// (`CONFIG_PROC_CHILDREN` unset) left only `root` counted, so a budget never
/// saw its descendants' work, such as the Hermit container process where a
/// KVM guest's vCPU runs; there the tree comes from one pass over every
/// `/proc/<pid>/stat` ([`scanned_tree_cpu`]).
fn process_group_cpu(root: u32, clk_tck: u64) -> Duration {
    if !proc_children_files() {
        return scanned_tree_cpu(root, clk_tck);
    }
    let mut ticks: u64 = 0;
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) || seen.len() > 4096 {
            continue;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // Field 2 (comm) is parenthesized and may contain spaces or parens;
        // fields after the last ')' start at field 3 (state).
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() < 15 {
            continue;
        }
        let parse = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok());
        for i in [11, 12, 13, 14] {
            ticks = ticks.saturating_add(parse(i).unwrap_or(0));
        }
        if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                    stack.extend(
                        children
                            .split_whitespace()
                            .filter_map(|text| text.parse::<u32>().ok()),
                    );
                }
            }
        }
    }
    Duration::from_secs_f64(ticks as f64 / clk_tck as f64)
}

/// Whether the kernel has the per-thread `children` files that
/// [`process_group_cpu`] walks (`CONFIG_PROC_CHILDREN`).
fn proc_children_files() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PRESENT.get_or_init(|| Path::new("/proc/thread-self/children").exists())
}

/// [`process_group_cpu`] without the `children` files, a STOPGAP for a
/// command that could get no cgroup of its own ([`BudgetCgroup`]): every
/// `/proc/<pid>/stat` names its process's parent, so one pass over them all
/// gives the tree under `root`, whose four CPU fields are summed as there.
/// Its blind spot: a process that leaves the tree (one reparented to a
/// subreaper outside it, as a daemon is) takes its CPU with it, and one that
/// starts and ends between two passes counts only once a live ancestor in
/// the tree has reaped it. A pass reads one file per process, about 0.1 to
/// 0.35 CPU-s on a host running 5,000 (bead dh-cri87j), so
/// [`bounded_command_polling`] samples it once a second.
fn scanned_tree_cpu(root: u32, clk_tck: u64) -> Duration {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut ticks_of: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Duration::ZERO;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // Field 2 (comm) is parenthesized and may contain spaces or parens;
        // after the last ')' come state, ppid (4), and at 14-17 utime, stime,
        // cutime and cstime.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let Some(parent) = fields.get(1).and_then(|field| field.parse::<u32>().ok()) else {
            continue;
        };
        let ticks = [11, 12, 13, 14]
            .iter()
            .filter_map(|&i| fields.get(i).and_then(|field| field.parse::<u64>().ok()))
            .fold(0u64, u64::saturating_add);
        children.entry(parent).or_default().push(pid);
        ticks_of.insert(pid, ticks);
    }
    let mut total: u64 = 0;
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        total = total.saturating_add(ticks_of.get(&pid).copied().unwrap_or(0));
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids);
        }
    }
    Duration::from_secs_f64(total as f64 / clk_tck as f64)
}

fn clk_tck() -> u64 {
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if tck > 0 { tck as u64 } else { 100 }
}

/// [`bounded_command_with_timeout`] for a `hermit run --verify --keep-logs`
/// command whose `--verify-log-dir` is `directory/verify-logs`. Also returns
/// run 2's log, which Hermit deletes after a match, hard-linked on a poll
/// while the command runs as the `run2_log` module describes.
///
/// The link is `directory/captured-run2.log`. The caller checks it like a
/// retained log and then removes it, so a passing test keeps only the golden
/// log, as Hermit does. `None` means no poll saw a run 2 log.
pub(super) fn bounded_verify_command(
    command: &mut Command,
    directory: &Path,
    wall_limit: Duration,
) -> (ExitStatus, Option<PathBuf>) {
    let logs = directory.join("verify-logs");
    let capture = directory.join("captured-run2.log");
    let mut captured = false;
    let status = bounded_command_polling(command, directory, None, wall_limit, "CPU limit", || {
        if !captured {
            captured = super::run2_log::link_run2_log(&logs, &capture);
        }
    });
    (status, captured.then_some(capture))
}

pub(super) fn bounded_command_polling(
    command: &mut Command,
    directory: &Path,
    cpu_limit: Option<Duration>,
    wall_limit: Duration,
    limit_name: &str,
    mut poll: impl FnMut(),
) -> ExitStatus {
    fs::create_dir_all(directory).expect("create retained command directory");
    fs::write(directory.join("command.txt"), format!("{command:?}\n"))
        .expect("retain actual command");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // Limit the captured streams, not all file descriptors: RLIMIT_FSIZE also
    // rejects the KVM backend's required anonymous memory backing file (the
    // KVM_GUEST_MEMORY_BYTES window).
    let start = Instant::now();
    // The budget reads the command's own cgroup where one can be made, and
    // its process tree otherwise (`CpuMeter`).
    let cgroup = cpu_limit.and_then(|_| CpuMeter::prepare(command));
    let mut child = ProcessGroup {
        child: command.spawn().expect("start bounded command"),
        reaped: false,
    };
    let meter = CpuMeter::of(cgroup, child.child.id());
    let mut stdout = CapturedStream::new(
        child.child.stdout.take().expect("stdout pipe"),
        directory,
        "stdout",
        64 * MIB,
    );
    let mut stderr = CapturedStream::new(
        child.child.stderr.take().expect("stderr pipe"),
        directory,
        "stderr",
        16 * MIB,
    );
    let cpu_sample_interval = meter.sample_interval();
    let mut last_cpu_sample = Instant::now()
        .checked_sub(Duration::from_millis(100))
        .unwrap_or_else(Instant::now);
    let status = loop {
        stdout.drain();
        stderr.drain();
        check_outputs(directory);
        poll();
        if let Some(cpu_limit) = cpu_limit
            && last_cpu_sample.elapsed() >= cpu_sample_interval
        {
            last_cpu_sample = Instant::now();
            let cpu = meter.read();
            assert!(
                cpu < cpu_limit,
                "{limit_name} exceeded: {:.1}-second CPU limit exceeded \
                 ({:.2}s CPU over {:.1}s wall, read from the {}); evidence at {}",
                cpu_limit.as_secs_f64(),
                cpu.as_secs_f64(),
                start.elapsed().as_secs_f64(),
                meter.source_name(),
                directory.display()
            );
        }
        // Do not reap the direct child until both pipes reach EOF. If a
        // descendant retains a write end after the child exits, the unchanged
        // deadline fails while we still own the unreaped process-group ID.
        // There are no reader threads whose join could block after reaping.
        if stdout.eof
            && stderr.eof
            && let Some(status) = child.child.try_wait().expect("poll bounded command")
        {
            child.reaped = true;
            break status;
        }
        assert!(
            start.elapsed() < wall_limit,
            "{}-second wall limit exceeded; evidence at {}",
            wall_limit.as_secs(),
            directory.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    // Fast exit must still pass size and wall checks.
    check_outputs(directory);
    assert!(start.elapsed() < wall_limit);
    fs::write(directory.join("status.txt"), format!("{status}\n")).expect("retain actual status");
    // The cgroup still holds the whole run's CPU after its processes ended,
    // so the budget also holds for the work done after the last sample.
    if let Some(cpu_limit) = cpu_limit
        && meter.reads_a_cgroup()
    {
        let cpu = meter.read();
        fs::write(
            directory.join("cpu.txt"),
            format!(
                "{:.3} s CPU, read from the {}\n",
                cpu.as_secs_f64(),
                meter.source_name()
            ),
        )
        .expect("retain the measured CPU");
        // Also on stderr, with the test's own output (shown for a failure, or
        // for every test under --nocapture): budgets are set from these
        // lines, at about 1.5 times a command's worst case (the testing
        // principles).
        eprintln!(
            "{limit_name}: {:.3} s CPU of a {:.1} s budget, read from the {}",
            cpu.as_secs_f64(),
            cpu_limit.as_secs_f64(),
            meter.source_name()
        );
        assert!(
            cpu < cpu_limit,
            "{limit_name} exceeded: {:.1}-second CPU limit exceeded ({:.2}s CPU for the whole \
             run, read from the {}); evidence at {}",
            cpu_limit.as_secs_f64(),
            cpu.as_secs_f64(),
            meter.source_name(),
            directory.display()
        );
    }
    status
}

fn line_after(lines: &[&str], start: usize, needle: &str) -> usize {
    start
        + lines[start..]
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} after line {}", start + 1))
}

fn number(text: &str, marker: &str) -> u64 {
    let tail = text
        .split_once(marker)
        .unwrap_or_else(|| panic!("missing {marker:?}: {text}"))
        .1;
    let digits: String = tail
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '_')
        .filter(|c| *c != '_')
        .collect();
    digits.parse().expect("numeric trace field")
}

fn seconds_ns(text: &str) -> u64 {
    let value = text
        .split('s')
        .next()
        .expect("seconds field")
        .replace('_', "");
    let (seconds, nanos) = value.split_once('.').expect("nanosecond precision");
    assert_eq!(nanos.len(), 9);
    seconds.parse::<u64>().expect("seconds") * 1_000_000_000
        + nanos.parse::<u64>().expect("nanoseconds")
}

fn assert_mechanism(log: &str, loops: usize, timestamp_rip: u64) {
    let lines: Vec<_> = log.lines().collect();
    // These fixture tasks are identified by the real syscall/clock records,
    // rather than an assumed host PID or a successful final status.
    let leader_re =
        Regex::new(r"\[detcore, dtid (\d+)\] inbound syscall: exit_group\(17\)").unwrap();
    let leader = leader_re.captures(log).expect("leader exit request")[1].to_owned();
    let worker_re = Regex::new(r"\[dtid (\d+)\] inbound rdtsc,").unwrap();
    let worker = worker_re.captures(log).expect("actual worker timestamp")[1].to_owned();
    assert_ne!(leader, worker);
    let (winner, canceled) = if loops == 64 {
        (&worker, &leader)
    } else {
        (&leader, &worker)
    };
    let commit = lines
        .iter()
        .position(|line| {
            line.contains(&format!(
                "dettid {winner} using resources {{Exit {{ group: true"
            ))
        })
        .expect("real winning Exit commit");
    // The response Ivar's Display is a pre-await snapshot, not the wake event.
    // Bind the canceled operation to the scheduler's actual pending request.
    let pending = lines[..commit]
        .iter()
        .rposition(|line| line.contains(&format!(" ==> dtid {canceled}, req <ivar Ok(Resources")))
        .expect("canceled request must be pending before the winning COMMIT");
    let resources = lines[pending]
        .split_once("req <ivar Ok(")
        .unwrap()
        .1
        .split_once(")>, resp <ivar ")
        .expect("pending request and response Ivar")
        .0;
    let publication = lines[..pending]
        .iter()
        .rposition(|line| {
            line.contains(&format!(
                "[detcore, dtid {canceled}] ResourceRequest, filling request into "
            ))
        })
        .expect("canceled request publication");
    let killed = line_after(
        &lines,
        commit + 1,
        &format!("logically_kill: Scheduler removing all knowledge of [det]tid {canceled} "),
    );
    let removed = line_after(
        &lines,
        killed + 1,
        &format!("[detcore, dtid {canceled}] terminating pending request after logical removal"),
    );
    let waits: Vec<_> = lines[publication + 1..removed]
        .iter()
        .filter(|line| {
            line.contains(&format!("[detcore, dtid {canceled}] waiting on <ivar "))
                && line.ends_with(&format!(" for resources: {resources}"))
        })
        .collect();
    assert_eq!(
        waits.len(),
        1,
        "exact canceled request must await its response"
    );
    assert!(
        !lines[publication + 1..removed].iter().any(|line| {
            line.contains(&format!(
                "[detcore, dtid {canceled}] ResourceRequest, filling request into "
            )) || (line.contains(" COMMIT turn ")
                && line.contains(&format!("dettid {canceled} using resources")))
        }),
        "canceled request must not be replaced or granted"
    );
    let terminal = line_after(
        &lines,
        removed + 1,
        &format!("[detcore, dtid {canceled}] exiting after terminal scheduler cancellation"),
    );

    let mut last_deregistration = terminal;
    for tid in [&leader, &worker] {
        let hook = format!("[detcore, dtid {tid}] thread exit hook, deregistering from scheduler.");
        let hooks: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(&hook))
            .collect();
        assert_eq!(hooks.len(), 1, "each task consumes exactly one exit hook");
        if tid == canceled {
            assert!(hooks[0].0 > terminal);
        }
        let deregistered_message =
            format!("[detcore, dtid {tid}] thread deregistered, removed from sched structures.");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains(&deregistered_message))
                .count(),
            1,
            "each task completes deregistration exactly once"
        );
        let deregistered = line_after(&lines, hooks[0].0 + 1, &deregistered_message);
        last_deregistration = last_deregistration.max(deregistered);
    }
    for message in [
        "Global state cleanup, continuing...",
        "detcore shut down, destroying global state",
    ] {
        assert_eq!(
            lines.iter().filter(|line| line.contains(message)).count(),
            1
        );
    }
    let cleanup = line_after(&lines, terminal + 1, "Global state cleanup, continuing...");
    assert!(last_deregistration < cleanup);
    let destroy = line_after(
        &lines,
        cleanup + 1,
        "detcore shut down, destroying global state",
    );
    line_after(&lines, destroy + 1, "reverie-kvm lifecycle phase timings");
    assert!(
        !lines[pending + 1..]
            .iter()
            .any(|line| line.contains(&format!(
                "[detcore, dtid {canceled}] UNBLOCKED, acquired resources:"
            )))
    );

    let callbacks = lines
        .iter()
        .filter(|line| line.contains(&format!("[dtid {worker}] inbound rdtsc,")))
        .count();
    if loops != 512 {
        assert_eq!(callbacks, loops, "all fixed-loop instructions executed");
        for tid in [&leader, &worker] {
            assert!(
                lines[..commit].iter().any(|line| line
                    .contains(&format!("==> dtid {tid}, req <ivar Ok(Resources"))
                    && line.contains("resources: {Exit { group: true")),
                "both Exit requests must be queued before the grant"
            );
        }
        assert!(lines[pending].contains("resources: {Exit { group: true"));
        assert!(lines[..commit].iter().any(|line| line.contains(&format!(
            "[detcore, dtid {worker}] inbound syscall: exit_group(95)"
        ))));
        return;
    }

    assert!(
        callbacks > 0 && callbacks < loops,
        "worker canceled before completing its loop"
    );
    assert!(!log.contains("inbound syscall: exit_group(95)"));
    assert!(lines[pending].contains("resources: {SleepUntil(LogicalTime(0)): W}"));
    let inbound = lines[..commit]
        .iter()
        .rposition(|line| line.contains(&format!("[dtid {worker}] inbound rdtsc,")))
        .unwrap();
    let before = lines[..inbound]
        .iter()
        .rposition(|line| {
            line.contains(&format!(
                "[dtid {worker}] updated rcb clock, new logical time:"
            ))
        })
        .unwrap();
    assert_eq!(
        number(lines[inbound], "nondet_instrs: "),
        number(lines[before], "nondet_instrs: ") + 1
    );
    let pre_time = seconds_ns(lines[before].split_once("i.e. ").unwrap().1);
    let deadline = seconds_ns(lines[before].split_once("timeslice end: ").unwrap().1);
    assert!(
        pre_time < deadline,
        "terminal yield must follow the charge, not precede it"
    );
    let pre_regs = line_after(
        &lines,
        before + 1,
        &format!("DETLOG (pre) registers [dtid {worker}]"),
    );
    assert!(pre_regs < inbound);
    assert!(lines[pre_regs].contains(&format!(" rip {timestamp_rip:#x} ")));
    let tick = line_after(
        &lines,
        inbound + 1,
        &format!("[tid {worker}] ticked its global time component to "),
    );
    let post_time = number(lines[inbound], "starting_micros: ") * 1000
        + number(lines[tick], "global time component to ");
    assert!(post_time > pre_time && post_time >= deadline);
    let reached = line_after(&lines, tick + 1, &format!("[dtid {worker}] logical time "));
    assert!(lines[reached].contains("reached timeslice target"));
    let block = line_after(
        &lines,
        reached + 1,
        &format!("[detcore, dtid {worker}] BLOCKING on resource_request rpc..."),
    );
    assert!(lines[block].contains("resources: {SleepUntil(LogicalTime(0)): W}"));
    assert!(block < commit);
    assert!(!lines[inbound + 1..].iter().any(|line| {
        line.contains(&format!("DETLOG (post) registers [dtid {worker}]"))
            || line.contains(&format!("[dtid {worker}] inbound rdtsc,"))
    }));
}

pub(super) fn run(loops: usize, expected: i32) {
    let _lock = super::hermit_run_guard();
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .expect("this selected KVM regression requires usable /dev/kvm");
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::create_dir_all(env!("CARGO_TARGET_TMPDIR")).expect("fixture parent directory");
    let root = tempfile::Builder::new()
        .prefix(&format!("kvm-cancel-{loops}-"))
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("retained fixture directory")
        .keep();
    eprintln!("KVM cancellation artifacts retained at {}", root.display());
    let guest = root.join("program");
    let fixture = repository.join(format!(
        "hermit-cli/tests/fixtures/kvm_cancellation_{loops}.S"
    ));
    fs::copy(&fixture, root.join("guest.S")).expect("retain exact assembly");
    let status = bounded_command(
        Command::new("cc")
            .args([
                "-nostdinc",
                "-nostdlib",
                "-nostartfiles",
                "-static",
                "-no-pie",
                "-fno-pie",
                "-Wl,--build-id=none",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-o",
            ])
            .arg(&guest)
            .arg(&fixture),
        &root.join("compile"),
    );
    assert!(
        status.success(),
        "guest compiler failed; see {}",
        root.display()
    );
    let elf_bytes = bounded_read(&guest, 16 * MIB);
    let elf = goblin::elf::Elf::parse(&elf_bytes).expect("actual fixture ELF");
    assert_eq!(elf.header.e_type, goblin::elf::header::ET_EXEC);
    assert_eq!(elf.header.e_machine, goblin::elf::header::EM_X86_64);
    assert!(
        elf.interpreter.is_none(),
        "fixture must not execute a dynamic loader"
    );
    let timestamp = elf
        .syms
        .iter()
        .find(|sym| elf.strtab.get_at(sym.st_name) == Some("worker_timestamp"))
        .expect("actual timestamp symbol")
        .st_value;
    let next = elf
        .syms
        .iter()
        .find(|sym| elf.strtab.get_at(sym.st_name) == Some("worker_timestamp_next"))
        .expect("actual next instruction symbol")
        .st_value;
    assert_eq!(next, timestamp + 2);
    let segment = elf
        .program_headers
        .iter()
        .find(|segment| {
            segment.p_type == goblin::elf::program_header::PT_LOAD
                && timestamp >= segment.p_vaddr
                && next <= segment.p_vaddr + segment.p_filesz
        })
        .expect("file-backed timestamp instruction");
    let offset = usize::try_from(segment.p_offset + timestamp - segment.p_vaddr).unwrap();
    assert_eq!(&elf_bytes[offset..offset + 2], &[0x0f, 0x31]);
    let run_dir = root.join("run");
    let logs = run_dir.join("verify-logs");
    fs::create_dir_all(&logs).expect("retained verification logs");
    let report_path = run_dir.join("verification.json");
    let home = root.join("guest-home");
    let config = root.join("guest-config");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&config).unwrap();
    let args = [
        "--log=trace",
        "--backend=kvm",
        "run",
        "--base-env=minimal",
        "--strict",
        "--target-timeslice=6000",
        "--verify-strict",
        "--verify",
        "--verify-allow=failure",
        "--verify-json",
        report_path.to_str().unwrap(),
        "--keep-logs",
        "--verify-log-dir",
        logs.to_str().unwrap(),
        "--mount=type=tmpfs,target=/test",
        "--workdir=/test",
        "--env=LC_ALL=C",
        "--env=TZ=UTC",
        "--env",
        &format!("HOME={}", home.display()),
        "--env",
        &format!("XDG_CONFIG_HOME={}", config.display()),
        "--",
        guest.to_str().unwrap(),
    ];
    let mut command = super::hermit_command(&args);
    command.env("HERMIT_LOG_MAX_BYTES", (64 * MIB).to_string());
    let (status, run2_log) =
        bounded_verify_command(&mut command, &run_dir, Duration::from_secs(57));
    assert_eq!(
        status.code(),
        Some(expected),
        "actual guest status, not Hermit zero-status success"
    );
    let report = VerificationReport::from_json_slice(&bounded_read(&report_path, 16 * MIB))
        .expect("complete typed verification result");
    report
        .require_canonical_match()
        .expect("full nonempty canonical INFO match");
    report
        .require_exact_output_match()
        .expect("exact status/stdout/stderr repeat match");
    assert_eq!(report.guest_exit_code, Some(expected));
    assert!(report.guest_signal.is_none());
    let policy = report.comparison.as_ref().unwrap();
    assert_eq!(policy.display_name.as_deref(), Some("BitwiseInfoV1"));
    assert_eq!(policy.compare_io_buffers, Some(true));
    assert_eq!(policy.virtualize_time, Some(true));
    assert_eq!(policy.strip_lines, Some(false));
    assert_eq!(policy.canonicalize_addresses, Some(true));
    assert_eq!(policy.full_trace, Some(true));
    assert_eq!(policy.exact_remainder, Some(true));
    assert_eq!(policy.ignore_lines, Some(false));
    assert_eq!(policy.skip_commit, Some(false));
    assert_eq!(policy.skip_detlog, Some(false));
    assert_eq!(
        policy.log_scope,
        Some(hermit::canonical_verdict::ComparedLogScope::Info)
    );
    assert_eq!(
        policy.stripped_prefixes.as_deref(),
        Some(["real-wall-clock-prefix/v1".to_owned()].as_slice())
    );
    assert_eq!(
        policy.canonicalizations.as_deref(),
        Some(["host-address-to-first-appearance-ordinal/v1".to_owned()].as_slice())
    );
    for operand in [
        &report.compared_outputs.as_ref().unwrap().left,
        &report.compared_outputs.as_ref().unwrap().right,
    ] {
        assert_eq!((operand.stdout_bytes, operand.stderr_bytes), (0, 0));
        assert_eq!(operand.stdout_sha256, EMPTY_SHA256);
        assert_eq!(operand.stderr_sha256, EMPTY_SHA256);
    }
    let retained = |prefix: &str| -> Vec<_> {
        fs::read_dir(&logs)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(prefix)
            })
            .collect()
    };
    // After a match `--keep-logs` keeps only run 1's log, the golden copy;
    // run 2's log, which matched it, is deleted. Its capture is checked in
    // its place.
    let golden = retained("run1_log_");
    assert_eq!(
        golden.len(),
        1,
        "exactly one retained golden log of the matched run"
    );
    assert!(
        retained("run2_log_").is_empty(),
        "a matched verification must not retain run 2's log"
    );
    let run2_log = run2_log.expect("run 2's log, captured while the command ran");
    for path in [&golden[0], &run2_log] {
        let log = String::from_utf8(bounded_read(path, 16 * MIB)).expect("complete UTF-8 trace");
        assert_mechanism(&log, loops, timestamp);
    }
    fs::remove_file(&run2_log).expect("remove run 2's checked log");
}

#[cfg(test)]
mod cpu_budget_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bounded-cpu-budget-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// The CPU limit is primary: a busy loop is stopped for burning CPU long
    /// before the generous wall backstop could fire.
    #[test]
    #[should_panic(expected = "test CPU budget guard exceeded: 0.2-second CPU limit exceeded")]
    fn cpu_budget_stops_a_busy_loop_before_the_wall_backstop() {
        bounded_command_with_budgets(
            Command::new("sh").args(["-c", "while :; do :; done"]),
            &scratch("busy"),
            Duration::from_millis(200),
            Duration::from_secs(600),
            "test CPU budget guard",
        );
    }

    /// The budget counts the work of the command's descendants, not only
    /// its own: a shell that waits while its child spins is stopped. On a
    /// kernel without the `children` files the old tree walk counted only
    /// the shell, so the spinning child never met the budget.
    #[test]
    #[should_panic(expected = "test CPU budget guard exceeded: 0.2-second CPU limit exceeded")]
    fn cpu_budget_counts_a_childs_work() {
        bounded_command_with_budgets(
            Command::new("sh").args(["-c", "sh -c 'while :; do :; done'; exit 0"]),
            &scratch("child"),
            Duration::from_millis(200),
            Duration::from_secs(60),
            "test CPU budget guard",
        );
    }

    /// The budget counts a short-lived descendant that left the process
    /// tree: a background child of a shell that has already exited, so
    /// reparented to a subreaper outside the tree, spins for one second and
    /// exits, while the command sleeps. Only the command's cgroup still
    /// holds that CPU (`BudgetCgroup`); the /proc scan, the stopgap where no
    /// cgroup can be made, misses it (bead dh-cri87j). Skipped by name where
    /// this process cannot make a cgroup.
    #[test]
    fn cpu_budget_counts_a_short_lived_reparented_childs_work() {
        if BudgetCgroup::create().is_none() {
            crate::record_test_skip(
                "kvm_cancellation::cpu_budget_tests::cpu_budget_counts_a_short_lived_reparented_childs_work",
                "this process cannot make a cgroup v2 child for the command",
            );
            return;
        }
        let stopped = std::panic::catch_unwind(|| {
            bounded_command_with_budgets(
                Command::new("sh").args([
                    "-c",
                    "sh -c 'timeout 1 sh -c \"while :; do :; done\" &'; sleep 3",
                ]),
                &scratch("reparented"),
                Duration::from_millis(500),
                Duration::from_secs(60),
                "test CPU budget guard",
            )
        });
        let message = stopped
            .err()
            .and_then(|panic| panic.downcast::<String>().ok())
            .map(|message| *message)
            .unwrap_or_default();
        assert!(
            message.contains("test CPU budget guard exceeded: 0.5-second CPU limit exceeded")
                && message.contains("read from the cgroup cpu.stat"),
            "the reparented child's second of CPU was not counted: {message:?}"
        );
    }

    /// A command that sleeps (descheduled, as under host load) burns almost
    /// no CPU and must not be failed by the CPU limit.
    #[test]
    fn cpu_budget_lets_a_sleeping_command_finish() {
        let status = bounded_command_with_budgets(
            Command::new("sh").args(["-c", "sleep 2"]),
            &scratch("sleep"),
            Duration::from_millis(200),
            Duration::from_secs(600),
            "test CPU budget guard",
        );
        assert!(status.success(), "{status}");
    }
}
