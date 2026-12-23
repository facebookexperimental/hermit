/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[path = "common/hermit_binary.rs"]
mod hermit_test;

#[path = "common/loader_cache.rs"]
mod loader_cache;

#[path = "common/readonly_proc.rs"]
mod readonly_proc;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::MutexGuard;

use nix::mount::MsFlags;
use nix::mount::mount;
use nix::mount::umount;
use reverie::process::Command as ReverieCommand;
use reverie::process::Mount;
use reverie::process::Namespace;

static HERMIT_RUN_LOCK: Mutex<()> = Mutex::new(());
const RUNS: usize = 5;
const FORCE_READONLY_PROC_ENV: &str = "HERMIT_CHROOT_FORCE_READONLY_PROC";
// The fixed accounting expectations below use this explicit fractional input.
// Other procfs probes continue to exercise the ordinary host-captured default.
const ACCOUNTING_EPOCH: &str = "2026-01-01T00:00:00.123456789Z";

fn compile_c(source: &Path, output: &Path) {
    let rendered = format!("cc -O0 -g {} -o {}", source.display(), output.display());
    let result = Command::new("cc")
        .args(["-O0", "-g"])
        .arg(source)
        .arg("-o")
        .arg(output)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {rendered}: {error}"));
    assert!(
        result.status.success(),
        "guest compilation failed: {rendered}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn compile_freestanding_c(source: &Path, output: &Path) {
    let args = [
        "-O0",
        "-g",
        "-nostdlib",
        "-static",
        "-fno-stack-protector",
        "-fno-pie",
        "-no-pie",
    ];
    let rendered = format!(
        "cc {} {} -o {}",
        args.join(" "),
        source.display(),
        output.display()
    );
    let result = Command::new("cc")
        .args(args)
        .arg(source)
        .arg("-o")
        .arg(output)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {rendered}: {error}"));
    assert!(
        result.status.success(),
        "guest compilation failed: {rendered}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn hermit_run_lock() -> MutexGuard<'static, ()> {
    HERMIT_RUN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_procfs_at_epoch(path: &str, epoch: Option<&str>) -> Vec<u8> {
    read_procfs_with(path, epoch, |_| {})
}

/// The files these tests read that only the `standard` /proc level has
/// (https://github.com/rrnewton/hermit/issues/4266); every other file is
/// read at the default level.
const STANDARD_LEVEL_FILES: &[&str] = &[
    "/proc/1/io",
    "/proc/diskstats",
    "/proc/driver/rtc",
    "/proc/interrupts",
    "/proc/pressure/cpu",
    "/proc/pressure/io",
    "/proc/pressure/memory",
    "/proc/schedstat",
    "/proc/softirqs",
    "/proc/sys/kernel/random/entropy_avail",
    "/proc/vmstat",
    "/proc/zoneinfo",
];

fn read_procfs_with(
    path: &str,
    epoch: Option<&str>,
    configure: impl FnOnce(&mut Command),
) -> Vec<u8> {
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // `--no-virtualize-cpuid` serves the host's CPUID, so the guest sees no
        // profile's table. x86-64-v2 is named because it is the one profile
        // admitted without CPUID virtualization: unnamed, `--cpu-profile=auto`
        // picks x86-64-v3 for a guest that declares it (as CentOS 10 binaries and
        // crt objects do), and v3 is refused without CPUID virtualization.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    if STANDARD_LEVEL_FILES.contains(&path) {
        command.arg("--proc=standard");
    }
    if let Some(epoch) = epoch {
        command.arg(format!("--epoch={epoch}"));
    }
    configure(&mut command);
    command.args(["--", "/bin/cat", path]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "procfs read failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output.stdout
}

/// Run `case` in a mount namespace of its own, made recursively private
/// before the case starts, and return `None` in the process that did that;
/// inside, return the marker the outer half requires.
///
/// The cases that take this compare what two Hermit runs show the guest for
/// mountinfo, byte for byte. Hermit's container mount table
/// already hides every host mount outside the mounts Hermit installed, the
/// base mountpoints and their ancestors, and mount IDs follow first
/// observation, so an unrelated host mount couldn't reach those
/// comparisons. What a hot host could still do between two runs is move a
/// shown row: unmount a base or ancestor path and mount something else
/// there, or make and remove mounts below a directory the case binds
/// recursively, as the `/tmp` bind in `a_user_bind_changes_no_other_rows_root`
/// copies whatever the host has below `/tmp` at that moment. Private
/// propagation stops host mounts, unmounts and per-mount flag changes from
/// reaching this table, which is what makes one comparison enough.
///
/// What it can't stop is what the kernel shares rather than propagates:
/// detaching a mount whose dentry the host removes or renames over,
/// renaming an ancestor directory, and remounting a shown row's
/// superblock. For a base or ancestor row each of those needs host
/// administration during the pair, but a job below `/tmp` that unmounts
/// its own mount and removes the directory is ordinary cleanup on a hot
/// host, and it detaches the copy a recursive bind made here too. That's
/// the residual flake, and its bound is that the cleanup has to land
/// inside one pair. These cases used to read the host's whole
/// mountinfo around each pair instead and retry three times, which could
/// fail any of them for a credential tmpfs the guest never sees, while no
/// number of retries bounded the shown rows either.
///
/// There's no PID namespace and no fresh procfs here. The host's
/// `/proc/self/mountinfo` already describes the caller's namespace, and a
/// fresh procfs would need a host that admits one. `--no-namespace` keeps
/// its meaning inside: Hermit makes no namespace of its own and the guest
/// runs in this one's.
fn private_mount_namespace(case: &str) -> Option<RanMarker<'_>> {
    const INNER: &str = "HERMIT_PROCFS_PRIVATE_MOUNT_NAMESPACE_INNER";
    if let Some(inner) = std::env::var_os(INNER) {
        assert_eq!(
            inner.to_str(),
            Some(case),
            "{INNER} names another case, so this process isn't the re-run it claims to be"
        );
        // The namespace really is private, rather than a slave of the
        // host's that host mounts would keep reaching: no row carries a
        // propagation tag. Without this a comparison could pass on a quiet
        // host while the isolation it relies on wasn't there, and a leaked
        // inner marker on the host's shared table fails here by name.
        let table = fs::read_to_string("/proc/self/mountinfo").expect("read own mountinfo");
        let tagged: Vec<&str> = table
            .lines()
            .filter(|line| {
                line.split(" - ")
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .any(|field| field.starts_with("master:") || field.starts_with("shared:"))
            })
            .collect();
        assert!(
            tagged.is_empty(),
            "this test's mounts carry propagation tags, so host mounts can reach them:\n{}",
            tagged.join("\n")
        );
        return Some(RanMarker { case });
    }

    // The lock belongs here as well as inside. It's process-local, so
    // without this a plain multi-threaded run of the binary would put the
    // inner case's Hermit runs beside other cases' Hermit executions.
    let _guard = hermit_run_lock();
    let mut command = ReverieCommand::new(std::env::current_exe().expect("find test binary"));
    command
        .args(["--exact", case, "--nocapture"])
        .env(INNER, case)
        .map_root()
        .unshare(Namespace::MOUNT)
        .mount(Mount::new("/").rprivate());
    let output = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build namespace test runtime")
        .block_on(command.output())
        .expect("launch private mount namespace");
    assert_eq!(
        output.status,
        reverie::process::ExitStatus::Exited(0),
        "{case} failed in its private mount namespace:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // Libtest exits 0 when an exact filter matches nothing, so the status
    // alone doesn't prove the inner case ran. The inner half prints this
    // marker only when its body finishes without panicking, so a renamed
    // case fails here rather than passing vacuously forever.
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == format!("ran: {case}")),
        "the inner {case} case didn't run:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

/// Proof that an inner case was entered and returned without panicking.
/// Dropping it prints the marker [`private_mount_namespace`] requires,
/// unless the case is panicking. It doesn't prove the assertions ran:
/// `ordered_var_then_nscd_mount_keeps_the_run_nscd_hardening_mount` returns
/// early where the host has no `/var/run/nscd`, and that pre-existing
/// premise skip counts as run here, while no failing case can print the
/// marker.
struct RanMarker<'a> {
    case: &'a str,
}

impl Drop for RanMarker<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            // On a line of its own, after libtest's `test <name> ... `.
            println!("\nran: {}", self.case);
        }
    }
}

/// Run `run` twice and require the same product output, returning the
/// first. This compares directly: it takes no host mount table around the
/// pair and it does not retry, because retrying a non-atomic read of a
/// changing table only waits for luck.
///
/// Which callers need more than that depends on what they compare. A case
/// that compares mountinfo bytes runs inside [`private_mount_namespace`],
/// since shown rows stay host facts and a recursive bind copies whatever
/// the host has below its source; the residue that leaves is named there.
/// The fdinfo cases need no namespace at all. A run clears its mount-ID
/// assignment order and the pool numbers raw IDs in first-observation
/// order, so the raw identity behind a value can change without the value
/// moving, and no host mount, unmount, detach or remount between the
/// closures can move what they compare. Deleting the guard is their whole
/// fix, and they keep running from the runner's ordinary uid.
fn assert_runs_equal<T: Eq + std::fmt::Debug>(mut run: impl FnMut() -> T, label: &str) -> T {
    let first = run();
    let second = run();
    assert_eq!(
        first, second,
        "{label}: product output differed between two runs"
    );
    first
}

fn assert_deterministic(path: &str, validate: impl Fn(&[u8])) {
    assert_deterministic_at_epoch(path, None, validate);
}

fn assert_deterministic_at_epoch(path: &str, epoch: Option<&str>, validate: impl Fn(&[u8])) {
    let _guard = hermit_run_lock();
    let first = read_procfs_at_epoch(path, epoch);
    assert!(!first.is_empty(), "{path} unexpectedly returned no data");
    validate(&first);

    for run in 2..=RUNS {
        let output = read_procfs_at_epoch(path, epoch);
        assert_eq!(
            first,
            output,
            "{path} differed between run 1 and run {run}\nrun 1: {}\nrun {run}: {}",
            String::from_utf8_lossy(&first),
            String::from_utf8_lossy(&output),
        );
    }
}

/// `path` does not exist for the guest, in every run: `cat` fails with
/// ENOENT's text. The absent NUMA surfaces
/// (https://github.com/rrnewton/hermit/issues/5269).
fn assert_absent(path: &str) {
    let _guard = hermit_run_lock();
    for run in 1..=RUNS {
        let mut command = Command::new(hermit_test::hermit_binary());
        command.args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--",
            "/bin/cat",
            path,
        ]);
        hermit_test::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        let output = hermit_test::hermit_output(&rendered, &mut command);
        assert!(
            !output.status.success(),
            "run {run}: {path} read succeeded ({rendered})\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("No such file or directory"),
            "run {run}: {path} did not fail with ENOENT ({rendered}):\n{combined}"
        );
    }
}

/// How many times each batched read below launches Hermit. Two launches
/// keep determinism a pairwise byte-for-byte comparison; RUNS still
/// governs every single-file read in this file.
const BATCHED_RUNS: usize = 2;

/// One file's outcome in a batched read: the `cat` exit status the guest
/// shell reported for it and the bytes it printed.
struct BatchedRead {
    status: i64,
    contents: Vec<u8>,
}

/// The `/bin/sh -c` script reading each of `paths` with `/bin/cat` in one
/// guest, framing every file as an `@@FILE <index> <path>` line, the
/// file's bytes, and an `@@EXIT <index> <status>` line carrying that
/// `cat`'s own exit status, then an `@@END` line. The shell runs on
/// after a failed `cat` and exits 0, so callers must check every
/// `@@EXIT`, as the assertions below do. An absent-file batch
/// (`merge_stderr`) folds each `cat`'s stderr into its frame so the
/// ENOENT text is checked per file.
fn batched_read_script(paths: &[&str], merge_stderr: bool) -> String {
    let mut script = String::new();
    for (index, path) in paths.iter().enumerate() {
        script += &format!(
            "printf '@@FILE {index} %s\\n' '{path}'; /bin/cat '{path}'{}; printf '@@EXIT {index} %s\\n' \"$?\"; ",
            if merge_stderr { " 2>&1" } else { "" }
        );
    }
    script + "printf '@@END\\n'"
}

/// One Hermit launch running `script` in `/bin/sh`, with the flags
/// `read_procfs_with` and `assert_absent` use; `standard_proc` adds the
/// `--proc=standard` those helpers pass for STANDARD_LEVEL_FILES.
fn run_batched_read(script: &str, standard_proc: bool) -> std::process::Output {
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    if standard_proc {
        command.arg("--proc=standard");
    }
    command.args(["--", "/bin/sh", "-c", script]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "batched read failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

/// Splits one batched read's stdout into each file's BatchedRead, in
/// `paths` order. The framing must consume the whole output exactly: a
/// missing, reordered or extra frame fails here rather than letting
/// one file's bytes stand for another's. No framed file's contents
/// contain a line starting `@@FILE`, `@@EXIT` or `@@END`; one that did
/// would still fail, as the frames after it would not line up.
fn parse_batched_reads(paths: &[&str], stdout: &[u8]) -> Vec<BatchedRead> {
    let mut lines = stdout.split_inclusive(|byte| *byte == b'\n');
    let mut reads = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let header = format!("@@FILE {index} {path}\n");
        assert_eq!(
            lines.next(),
            Some(header.as_bytes()),
            "batched read is missing the frame for {path}:\n{}",
            String::from_utf8_lossy(stdout),
        );
        let exit_prefix = format!("@@EXIT {index} ");
        let mut contents = Vec::new();
        let status = loop {
            let line = lines.next().unwrap_or_else(|| {
                panic!(
                    "batched read ended inside {path}:\n{}",
                    String::from_utf8_lossy(stdout)
                )
            });
            if line.starts_with(exit_prefix.as_bytes()) {
                let text = std::str::from_utf8(line).expect("exit frame should be UTF-8");
                break text
                    .trim_end()
                    .strip_prefix(exit_prefix.as_str())
                    .and_then(|status| status.parse::<i64>().ok())
                    .unwrap_or_else(|| panic!("unparseable exit frame {text:?} for {path}"));
            }
            contents.extend_from_slice(line);
        };
        reads.push(BatchedRead { status, contents });
    }
    assert_eq!(
        lines.next(),
        Some(&b"@@END\n"[..]),
        "batched read is missing its end frame:\n{}",
        String::from_utf8_lossy(stdout),
    );
    assert!(
        lines.next().is_none(),
        "batched read printed past its end frame:\n{}",
        String::from_utf8_lossy(stdout),
    );
    reads
}

/// Every file in `paths` read in one guest: each `cat` succeeds, each
/// file validates against its first launch's bytes, and each file
/// reads byte-for-byte the same in the second launch. The batched form
/// of `assert_deterministic` for files sharing one flag set
/// (`standard_proc` batches run with `--proc=standard`).
fn assert_batched_deterministic(
    paths: &[&str],
    standard_proc: bool,
    validate: impl Fn(&str, &[u8]),
) {
    let _guard = hermit_run_lock();
    let script = batched_read_script(paths, false);
    let first = parse_batched_reads(paths, &run_batched_read(&script, standard_proc).stdout);
    for (path, read) in paths.iter().zip(&first) {
        assert_eq!(read.status, 0, "{path} could not be read in the batch");
        assert!(
            !read.contents.is_empty(),
            "{path} unexpectedly returned no data"
        );
        validate(path, &read.contents);
    }
    for run in 2..=BATCHED_RUNS {
        let again = parse_batched_reads(paths, &run_batched_read(&script, standard_proc).stdout);
        for (path, (expected, read)) in paths.iter().zip(first.iter().zip(&again)) {
            assert_eq!(read.status, 0, "{path} could not be read in the batch");
            assert_eq!(
                expected.contents,
                read.contents,
                "{path} differed between run 1 and run {run}\nrun 1: {}\nrun {run}: {}",
                String::from_utf8_lossy(&expected.contents),
                String::from_utf8_lossy(&read.contents),
            );
        }
    }
}

/// `assert_batched_deterministic` with each file's exact bytes as its
/// validation.
fn assert_batched_exact(files: &[(&str, &[u8])], standard_proc: bool) {
    let paths = files.iter().map(|(path, _)| *path).collect::<Vec<_>>();
    assert_batched_deterministic(&paths, standard_proc, |path, contents| {
        let expected = files
            .iter()
            .find(|(candidate, _)| *candidate == path)
            .map(|(_, expected)| *expected)
            .expect("validated a file outside the batch");
        assert_eq!(contents, expected, "{path}");
    });
}

/// No file in `paths` exists for the guest, in either launch: the
/// batched form of `assert_absent`. Each `cat` fails with ENOENT's text
/// in its own frame, and the two launches agree per file.
fn assert_batched_absent(paths: &[&str]) {
    let _guard = hermit_run_lock();
    let script = batched_read_script(paths, true);
    let mut first: Option<Vec<BatchedRead>> = None;
    for run in 1..=BATCHED_RUNS {
        let reads = parse_batched_reads(paths, &run_batched_read(&script, false).stdout);
        for (path, read) in paths.iter().zip(&reads) {
            assert_ne!(read.status, 0, "run {run}: {path} read succeeded");
            let text = String::from_utf8_lossy(&read.contents);
            assert!(
                text.contains("No such file or directory"),
                "run {run}: {path} did not fail with ENOENT:\n{text}"
            );
        }
        if let Some(first) = &first {
            for (path, (expected, read)) in paths.iter().zip(first.iter().zip(&reads)) {
                assert_eq!(expected.status, read.status, "{path}");
                assert_eq!(expected.contents, read.contents, "{path}");
            }
        } else {
            first = Some(reads);
        }
    }
}

/// One CPU's interrupt table (`/proc/interrupts`, `/proc/softirqs`): a
/// `CPU0` header and one zero counter per row, at the kernel's
/// `" %10u"` width.
fn assert_one_cpu_interrupt_table(path: &str, contents: &[u8]) {
    let text = std::str::from_utf8(contents).expect("interrupt table should be UTF-8");
    let header = text.lines().next().expect("interrupt table has a header");
    assert_eq!(
        header.split_whitespace().collect::<Vec<_>>(),
        ["CPU0"],
        "{path}"
    );
    for row in text.lines().skip(1) {
        let (_, counters) = row.split_once(':').expect("interrupt row has a label");
        assert!(counters.starts_with("          0"), "{path}: {row}");
        assert!(
            !counters[11..].starts_with(char::is_numeric),
            "{path}: {row}"
        );
    }
}

fn first_hwmon_input() -> Option<PathBuf> {
    let mut hwmon_dirs = fs::read_dir("/sys/class/hwmon")
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    hwmon_dirs.sort();
    for directory in hwmon_dirs {
        let mut inputs = fs::read_dir(directory)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("_input"))
            })
            .collect::<Vec<_>>();
        inputs.sort();
        if let Some(input) = inputs.into_iter().next() {
            return Some(input);
        }
    }
    None
}

#[test]
fn proc_self_maps_is_deterministic() {
    assert_deterministic("/proc/self/maps", |contents| {
        let text = std::str::from_utf8(contents).expect("maps should be UTF-8");
        let mut previous_start = 0;
        for line in text.lines() {
            let range = line.split_whitespace().next().expect("missing maps range");
            let (start, end) = range.split_once('-').expect("invalid maps range");
            let start = u64::from_str_radix(start, 16).expect("invalid maps start");
            let end = u64::from_str_radix(end, 16).expect("invalid maps end");
            assert!(start < end, "empty or reversed maps range");
            assert!(start >= previous_start, "maps are not address ordered");
            previous_start = start;
        }
    });
}

#[test]
fn proc_self_stat_is_deterministic() {
    assert_deterministic("/proc/self/stat", |contents| {
        let text = std::str::from_utf8(contents).expect("stat should be UTF-8");
        let comm_end = text.rfind(") ").expect("stat has no comm terminator");
        let fields = text[comm_end + 2..].split_whitespace().collect::<Vec<_>>();
        assert!(fields.len() >= 50, "stat has too few fields");
        for field in [10, 11, 12, 13, 21, 24, 39, 42, 43, 44] {
            assert_eq!(fields[field - 3], "0", "stat field {field} is volatile");
        }
        // The start time (field 22) is the task's creation in clock ticks
        // since the virtual boot, which is the epoch less the 120-second
        // uptime offset: `cat`, the run's first task, starts at the epoch.
        assert_eq!(
            fields[22 - 3],
            "12000",
            "stat field 22 is the start since the virtual boot"
        );
        // The CPU times (14-17) are Detcore's CPU accounting, the same in
        // every run, which the comparison of the runs checks.
        for field in 14..=17 {
            fields[field - 3]
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("stat field {field} is not a tick count"));
        }
    });
}

#[test]
fn proc_self_status_is_deterministic() {
    assert_deterministic("/proc/self/status", |contents| {
        let text = std::str::from_utf8(contents).expect("status should be UTF-8");
        let pid = text
            .lines()
            .find_map(|line| line.strip_prefix("Pid:\t"))
            .expect("status has no PID")
            .parse::<u32>()
            .expect("status PID should be numeric");
        assert!(pid > 0);
        assert!(text.contains("Cpus_allowed:\t00000000,00000000,00000000,00000001\n"));
        assert!(text.contains("Cpus_allowed_list:\t0\n"));
        assert!(text.contains("Mems_allowed:\t1\n"));
        assert!(text.contains("Mems_allowed_list:\t0\n"));
        assert!(text.contains("voluntary_ctxt_switches:\t0\n"));
        assert!(text.contains("nonvoluntary_ctxt_switches:\t0\n"));
    });
}

/// The host cgroup path (a launcher's unit name, a CI job's slice) changed the
/// branch counts of Go's GOMAXPROCS probe and so every virtual timestamp after
/// it (https://github.com/rrnewton/hermit/issues/4378). When the test itself
/// already runs in the root cgroup the host path is `/` too, and only the
/// Detcore unit test can tell the rule is missing.
#[test]
fn proc_self_cgroup_reads_as_the_root_cgroup() {
    assert_deterministic("/proc/self/cgroup", |contents| {
        let text = std::str::from_utf8(contents).expect("cgroup should be UTF-8");
        assert!(!text.is_empty(), "cgroup has no hierarchy");
        for line in text.lines() {
            assert!(
                line.ends_with(":/"),
                "cgroup line keeps a host path: {line}"
            );
        }
    });
}

/// A process's `uid_map` and `gid_map`, through the process's and the
/// thread's directory, map the container namespace's root to root, `0 0 1`,
/// whoever runs Hermit: the kernel's showed that user's uid and gid, `0 <uid>
/// 1` (https://github.com/facebookexperimental/hermit/issues/439). Still one
/// id mapped, not the initial namespace's whole range: the guest lives in a
/// user namespace of its own, and the kernel's permission checks treat it so.
#[test]
fn process_id_maps_map_root_to_root_whoever_runs_hermit() {
    // `uid_m_show` and `gid_m_show` (kernel/user_namespace.c) print each
    // extent as "%10u %10u %10u\n".
    const ROOT_TO_ROOT: &[u8] = b"         0          0          1\n";
    assert_batched_exact(
        &[
            ("/proc/self/uid_map", ROOT_TO_ROOT),
            ("/proc/self/gid_map", ROOT_TO_ROOT),
            ("/proc/thread-self/uid_map", ROOT_TO_ROOT),
            ("/proc/thread-self/gid_map", ROOT_TO_ROOT),
        ],
        false,
    );
}

/// Makes `command` run in a user namespace of its own whose caller is the
/// unprivileged user 1000, mapped to this process's effective ids, whatever
/// user runs the suite: root under the pinned-root validation, where
/// Hermit's own namespace would otherwise map root to root and the host's id
/// would never show. Unprivileged Linux allows a process to map its own ids
/// into a namespace it creates, with `setgroups` denied first.
fn in_a_user_namespace_as_user_1000(command: &mut Command) {
    let euid = unsafe { libc::geteuid() };
    let egid = unsafe { libc::getegid() };
    // Everything the child writes is made before the fork: pre_exec runs
    // between fork and exec, where allocating is not safe.
    let uid_map = format!("1000 {euid} 1");
    let gid_map = format!("1000 {egid} 1");
    let writes: [(&'static [u8], Vec<u8>); 3] = [
        (b"/proc/self/setgroups\0", b"deny".to_vec()),
        (b"/proc/self/uid_map\0", uid_map.into_bytes()),
        (b"/proc/self/gid_map\0", gid_map.into_bytes()),
    ];
    // SAFETY: the hook calls only unshare, open, write and close, on buffers
    // made before the fork, and touches only the child.
    unsafe {
        command.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for (path, contents) in &writes {
                let fd = libc::open(path.as_ptr().cast(), libc::O_WRONLY);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let written = libc::write(fd, contents.as_ptr().cast(), contents.len());
                let error = std::io::Error::last_os_error();
                libc::close(fd);
                if written != contents.len() as isize {
                    return Err(error);
                }
            }
            Ok(())
        });
    }
}

/// `tests/c/proc_id_maps.c`, built into a fresh directory under the test
/// target's scratch space.
fn proc_id_maps_guest() -> (tempfile::TempDir, PathBuf) {
    let build = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create guest directory");
    let guest = build.path().join("proc-id-maps");
    compile_c(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli must be inside the repository")
            .join("tests/c/proc_id_maps.c"),
        &guest,
    );
    (build, guest)
}

/// A process's `uid_map` and `gid_map` under a caller that is not root, which
/// the pinned-root validation reaches through a user namespace of its own
/// (`in_a_user_namespace_as_user_1000`). The kernel's files showed `0 1000 1`
/// there (https://github.com/facebookexperimental/hermit/issues/439).
/// `tests/c/proc_id_maps.c` checks:
/// - the container's own maps read `0 0 1`;
/// - a writev of no bytes after a one-byte read leaves the position at 1, so
///   the next read returns the rest of the row;
/// - readv, preadv and preadv2 run the file's plain read once per vector,
///   each continuing the one before; preadv leaves the file position, and
///   preadv2 takes no flag but RWF_HIPRI;
/// - pwritev2 at the file position meets it as write does, and at a position
///   of its own is ESPIPE;
/// - fdinfo shows the file position after a read, a seek and a pread, and
///   after a write the kernel took;
/// - a descriptor passed over SCM_RIGHTS, and one an exec kept, read on from
///   where the sender's or the exec'ing process's read stopped, and the
///   sender then finds the end the receiver's read reached;
/// - a forked child reads on from the parent's partial read, and the parent
///   then reads the end of the file, as both hold one open file description;
/// - a descriptor opened in the container and first read by a child in a
///   namespace of its own (`clone(CLONE_NEWUSER)`) reads the OPENER's view,
///   `0 0 1`, as Linux prints a map for the file's `f_cred`;
/// - SEEK_END, SEEK_DATA and SEEK_HOLE after a read are EINVAL (`seq_lseek`);
/// - a child's map, read while unwritten and then written through the same
///   descriptor, reads the written map wherever seq_file starts it again: a
///   pread at 5, a read where the write left the position (the count
///   written), a pread at 0, a rewind, partial reads, and a seek to 10;
/// - a write to an unwritten map after `lseek(1)` is EINVAL, one at 0 is
///   taken, and a second one at 0 after a read and a rewind is EPERM, as
///   `map_write` decides at the position the guest's reads and seeks left;
/// - a pread at 5 of an unwritten map, and a read and a seek to 5 through a
///   second descriptor, traverse the empty map; once a third descriptor
///   writes it, the pread at 5 and the next read each read the whole first
///   row, as seq_file keeps its record index apart from the position and
///   traverses at the seek;
/// - a map a guest made two namespaces below the container's (`0 1000 1`
///   under `1000 0 1`), read there, keeps its outside id, 1000: the
///   guest's own choice, not a host id.
///
/// Every expected line is Linux's, measured natively with the same namespace
/// layout, except the container's own maps, which Linux shows with the
/// caller's id.
#[test]
fn process_id_maps_are_the_openers_without_the_hosts_id() {
    let _guard = hermit_run_lock();
    let (_build, guest) = proc_id_maps_guest();
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
        "--",
    ]);
    command.arg(&guest);
    hermit_test::configure_guest_execution(&mut command);
    // After configure_guest_execution, which may rebuild the command.
    in_a_user_namespace_as_user_1000(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "id map guest failed: {rendered}\nstatus: {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    const ROOT_TO_ROOT: &str = "[         0          0          1\\n]";
    const NESTED: &str = "[         0       1000          1\\n]";
    // The row from its byte 5, and from its byte 1.
    const FROM_5: &str = "[    0          0          1\\n]";
    const FROM_1: &str = "[        0          0          1\\n]";
    let expected = [
        format!("self_uid={ROOT_TO_ROOT}"),
        format!("self_gid={ROOT_TO_ROOT}"),
        format!("thread_uid={ROOT_TO_ROOT}"),
        format!("zero_writev={FROM_1}"),
        format!("readv_split={ROOT_TO_ROOT}"),
        format!("preadv_at5={FROM_5}"),
        "preadv_kept_pos=7".to_owned(),
        format!("preadv2_cur={ROOT_TO_ROOT}"),
        format!("preadv2_at5_hipri={FROM_5}"),
        "preadv2_nowait=EOPNOTSUPP".to_owned(),
        "pwritev2_cur=EPERM".to_owned(),
        "pwritev2_at0=ESPIPE".to_owned(),
        "fdinfo_pos=5,10,10".to_owned(),
        "fork_parent_head=[     ]".to_owned(),
        format!("fork_child={FROM_5}"),
        "fork_parent_after=[]".to_owned(),
        "seek_end=EINVAL".to_owned(),
        "seek_data=EINVAL".to_owned(),
        "seek_hole=EINVAL".to_owned(),
        format!("scm_rights={FROM_5}"),
        "scm_parent_after=[]".to_owned(),
        format!("exec_kept={FROM_5}"),
        format!("inherited_uid={ROOT_TO_ROOT}"),
        "child_first=[]".to_owned(),
        "child_write=OK".to_owned(),
        "child_pread5=[    0          0          1\\n]".to_owned(),
        "child_after_write=[   0          0          1\\n]".to_owned(),
        format!("child_pread0={ROOT_TO_ROOT}"),
        format!("child_rewind={ROOT_TO_ROOT}"),
        "child_partial_head=[     ]".to_owned(),
        "child_partial_tail=[    0          0          1\\n]".to_owned(),
        "child_seek10=[          0          1\\n]".to_owned(),
        "fresh_first=[]".to_owned(),
        "fresh_write1=EINVAL".to_owned(),
        "fresh_write0=OK".to_owned(),
        "fdinfo_after_write=6".to_owned(),
        format!("fresh_read={ROOT_TO_ROOT}"),
        "fresh_second_write=EPERM".to_owned(),
        "unwritten_pread5=[]".to_owned(),
        "unwritten_read=[]".to_owned(),
        "unwritten_seek5=OK".to_owned(),
        "install=OK".to_owned(),
        format!("installed_pread5={ROOT_TO_ROOT}"),
        format!("installed_after_seek5={ROOT_TO_ROOT}"),
        format!("nested_uid={NESTED}"),
        format!("nested_gid={NESTED}"),
    ];
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected, "{rendered}");
}

/// A process's `uid_map` passed over SCM_RIGHTS to a child forked before the
/// open (`tests/c/proc_id_maps.c --passed-only`) records and replays as the
/// kernel's file. Record and replay leave an id map unclassified at its open,
/// so no holder models its iterator there: the receiver reads on from the
/// sender's 5 bytes in the kernel's file, the sender then finds the end, and
/// the replay serves both reads from the recording. Before, a receipt that
/// joined no modeled open file was marked as one whose sequence Detcore
/// cannot know in every mode, so the record refused the receiver's read by
/// name, and a recording made before that refusal no longer replayed.
#[test]
fn a_received_id_map_records_and_replays_as_the_kernels_file() {
    let _guard = hermit_run_lock();
    let (_build, guest) = proc_id_maps_guest();
    let data =
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create recording directory");
    let mut record = Command::new(hermit_test::hermit_binary());
    record
        .args(["--log=error", "record", "start", "--record-timeout=120"])
        .arg(format!("--data-dir={}", data.path().display()))
        .arg("--")
        .arg(&guest)
        .arg("--passed-only");
    let rendered = format!("{record:?}");
    let recorded = hermit_test::hermit_output(&rendered, &mut record);
    let recorded_stdout = String::from_utf8_lossy(&recorded.stdout).into_owned();
    assert!(
        recorded.status.success(),
        "recording the id map transfer failed: {rendered}\nstatus: {}\nstdout:\n{recorded_stdout}\nstderr:\n{}",
        recorded.status,
        String::from_utf8_lossy(&recorded.stderr),
    );
    // The row from its byte 5, whichever ids the kernel's map shows the
    // recording, then the end: one 33-byte "%10u %10u %10u\n" row, of which
    // the receiver reads the last 28 bytes (escaped `\n` included, 29).
    let lines = recorded_stdout.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "{rendered}\n{recorded_stdout}");
    let received = lines[0]
        .strip_prefix("scm_rights=[")
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or_else(|| panic!("no scm_rights read: {}", lines[0]));
    assert!(
        received.len() == 29 && received.ends_with("1\\n"),
        "the receiver did not read bytes 5 to 33 of one row: {}",
        lines[0]
    );
    assert_eq!(lines[1], "scm_parent_after=[]", "{rendered}");
    let mut replay = Command::new(hermit_test::hermit_binary());
    replay
        .args(["--log=error", "replay", "--autopilot"])
        .arg(format!("--data-dir={}", data.path().display()));
    let rendered = format!("{replay:?}");
    let replayed = hermit_test::hermit_output(&rendered, &mut replay);
    assert!(
        replayed.status.success(),
        "replaying the id map transfer failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        replayed.status,
        String::from_utf8_lossy(&replayed.stdout),
        String::from_utf8_lossy(&replayed.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&replayed.stdout),
        recorded_stdout,
        "{rendered}"
    );
}

/// `tests/c/process_cgroup.c`, built into a fresh directory under the test
/// target's scratch space.
fn process_cgroup_guest() -> (tempfile::TempDir, PathBuf) {
    let build = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create guest directory");
    let guest = build.path().join("process-cgroup");
    compile_c(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli must be inside the repository")
            .join("tests/c/process_cgroup.c"),
        &guest,
    );
    (build, guest)
}

/// Asserts that every cgroup line in `text` has the path `/`.
fn assert_root_cgroup_lines(text: &str) {
    assert!(!text.is_empty(), "cgroup has no hierarchy");
    for line in text.lines() {
        assert!(
            line.ends_with(":/"),
            "cgroup line keeps a host path: {line}"
        );
    }
}

/// The cgroup file seeks as Linux's `seq_lseek` does, before and after its
/// first read: SEEK_END, SEEK_DATA and SEEK_HOLE are EINVAL. Once Detcore
/// served it from a snapshot, they returned the snapshot's length, 0 and the
/// length (Codex review of https://github.com/rrnewton/hermit/pull/4386).
#[test]
fn proc_self_cgroup_seeks_as_a_seq_file() {
    let _guard = hermit_run_lock();
    let (_build, guest) = process_cgroup_guest();
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--",
        ])
        .arg(&guest)
        .arg("seek");
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let rest = stdout
        .strip_prefix(
            "cold: end EINVAL data EINVAL hole EINVAL\n\
             read: end EINVAL data EINVAL hole EINVAL\n\
             again: ",
        )
        .unwrap_or_else(|| panic!("unexpected seeks:\n{stdout}"));
    assert_root_cgroup_lines(rest);
}

/// The real cgroup file bind-mounted at an ordinary path is the cgroup file:
/// its spelling and its descriptor's link both name the bind's mount point,
/// and it read as the launcher's path (Codex review of
/// https://github.com/rrnewton/hermit/pull/4386). The bound process, the
/// shell that made the bind, stays alive through the run. As for
/// [`proc_self_cgroup_reads_as_the_root_cgroup`], a test that already runs in
/// the root cgroup cannot tell.
#[test]
fn a_bind_mounted_cgroup_file_reads_as_the_root_cgroup() {
    let _guard = hermit_run_lock();
    let (build, guest) = process_cgroup_guest();
    let alias = build.path().join("alias");
    fs::write(&alias, b"").expect("create the bind target");
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-c",
            r#"mount --bind "/proc/$$/cgroup" "$1" || exit 3; alias=$1; shift; "$@" read "$alias""#,
            "sh",
        ])
        .arg(&alias)
        .arg(hermit_test::hermit_binary())
        .args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--",
        ])
        .arg(&guest);
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let rest = stdout
        .strip_prefix("procfs 1\n")
        .unwrap_or_else(|| panic!("the alias is not the procfs file:\n{stdout}"));
    assert_root_cgroup_lines(rest);
}

/// Through a bind of the whole of `/proc` at another path, a process's
/// cgroup file reads as the root cgroup too, and a mountinfo file, which
/// Detcore leaves unclassified there, runs to completion: classifying it as
/// the guest's own mountinfo failed its identity check, and Hermit killed the
/// guest (exit 125; Claude re-check of
/// https://github.com/rrnewton/hermit/pull/4386).
#[test]
fn a_bind_of_proc_reads_cgroup_as_root_and_leaves_mountinfo_alone() {
    let _guard = hermit_run_lock();
    let (build, guest) = process_cgroup_guest();
    let copy = build.path().join("proc-copy");
    fs::create_dir(&copy).expect("create the bind target");
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-c",
            r#"mount --rbind /proc "$1" || exit 3; copy=$1; shift
               "$@" read "$copy/1/mountinfo" > /dev/null || exit 4
               "$@" read "$copy/self/cgroup""#,
            "sh",
        ])
        .arg(&copy)
        .arg(hermit_test::hermit_binary())
        .args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--",
        ])
        .arg(&guest);
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let rest = stdout
        .strip_prefix("procfs 1\n")
        .unwrap_or_else(|| panic!("the copy's cgroup file is not procfs:\n{stdout}"));
    assert_root_cgroup_lines(rest);
}

/// A process's status file bind-mounted at an ordinary path keeps Linux's
/// `seq_lseek` answers before and after a read: Detcore leaves it to the
/// kernel, as before. Classifying it by the entry it reaches served it from a
/// snapshot that answered SEEK_END, SEEK_DATA and SEEK_HOLE once read (Codex
/// re-check of https://github.com/rrnewton/hermit/pull/4386).
#[test]
fn a_bind_mounted_status_file_keeps_its_seeks() {
    let _guard = hermit_run_lock();
    let (build, guest) = process_cgroup_guest();
    let alias = build.path().join("alias");
    fs::write(&alias, b"").expect("create the bind target");
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-c",
            r#"mount --bind "/proc/$$/status" "$1" || exit 3; alias=$1; shift; "$@" seek "$alias""#,
            "sh",
        ])
        .arg(&alias)
        .arg(hermit_test::hermit_binary())
        .args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--",
        ])
        .arg(&guest);
    hermit_test::configure_guest_execution(&mut command);
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "status {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.starts_with(
            "cold: end EINVAL data EINVAL hole EINVAL\n\
             read: end EINVAL data EINVAL hole EINVAL\n\
             again: Name:"
        ),
        "{stdout}"
    );
}

#[test]
fn proc_self_cmdline_is_deterministic() {
    assert_deterministic("/proc/self/cmdline", |contents| {
        assert!(contents.contains(&0), "cmdline should be NUL-delimited");
        assert!(
            contents
                .windows(b"/proc/self/cmdline".len())
                .any(|window| window == b"/proc/self/cmdline")
        );
    });
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-843): Review process and system accounting coverage.
#[test]
fn proc_system_cpu_accounting_is_deterministic() {
    // Linux's layout (`show_stat`), with nothing of the host's: one CPU,
    // which spent the whole uptime (120 s) in its first column, in USER_HZ
    // ticks; a count per interrupt number below 16, not one per host
    // interrupt number; the ten softirqs; every count 0
    // (https://github.com/rrnewton/hermit/issues/4213).
    let expected = |ticks: u64| {
        format!(
            "cpu  {ticks} 0 0 0 0 0 0 0 0 0\ncpu0 {ticks} 0 0 0 0 0 0 0 0 0\nintr 0{}\n\
             ctxt 0\nbtime 1767225480\nprocesses 0\nprocs_running 0\nprocs_blocked 0\n\
             softirq 0{}\n",
            " 0".repeat(16),
            " 0".repeat(10),
        )
    };
    assert_deterministic_at_epoch("/proc/stat", Some(ACCOUNTING_EPOCH), |contents| {
        assert_eq!(String::from_utf8_lossy(contents), expected(12_000));
        let text = std::str::from_utf8(contents).expect("stat should be UTF-8");
        let cpu_lines = text
            .lines()
            .filter(|line| line.starts_with("cpu"))
            .collect::<Vec<_>>();
        let cpu_count = cpu_lines.len() - 1;
        assert_eq!(cpu_count, 1, "/proc/stat should list one virtual CPU");
        for line in &cpu_lines {
            let mut fields = line.split_whitespace();
            let name = fields.next().expect("CPU line has no name");
            let counters = fields
                .map(|field| field.parse::<u64>().expect("CPU counter should be numeric"))
                .collect::<Vec<_>>();
            assert!(
                counters
                    .iter()
                    .enumerate()
                    .all(|(index, value)| index == 0 || *value == 0)
            );
            assert_eq!(
                counters[0],
                if name == "cpu" {
                    12_000 * cpu_count as u64
                } else {
                    12_000
                }
            );
        }
        assert!(text.contains("btime 1767225480\n"));
    });
    // Opened, then read 5 seconds later: the snapshot is the read's, as
    // Linux renders the file when it is read.
    assert_eq!(
        read_procfs_at_first_read("/proc/stat"),
        expected(12_500),
        "/proc/stat read 5 seconds after the open"
    );
}

#[test]
fn proc_vm_accounting_is_deterministic() {
    assert_deterministic("/proc/vmstat", |contents| {
        let text = std::str::from_utf8(contents).expect("vmstat should be UTF-8");
        assert!(
            text.lines()
                .all(|line| line.split_whitespace().nth(1) == Some("0"))
        );
    });
}

#[test]
fn proc_pid_stat_accounting_is_deterministic() {
    assert_deterministic("/proc/1/stat", |contents| {
        let text = std::str::from_utf8(contents).expect("process stat should be UTF-8");
        let comm_end = text.rfind(") ").expect("stat has no comm terminator");
        let fields = text[comm_end + 2..].split_whitespace().collect::<Vec<_>>();
        assert_eq!(fields[0], "S");
        assert_eq!(fields[23 - 3], "0");
        assert_eq!(fields[24 - 3], "0");
    });
}

#[test]
fn proc_pid_statm_accounting_is_deterministic() {
    assert_deterministic("/proc/1/statm", |contents| {
        assert_eq!(contents, b"0 0 0 0 0 0 0\n");
    });
}

#[test]
fn proc_pid_status_accounting_is_deterministic() {
    assert_deterministic("/proc/1/status", |contents| {
        let text = std::str::from_utf8(contents).expect("process status should be UTF-8");
        assert!(text.contains("VmSize:\t       0 kB\n"));
        assert!(text.contains("VmRSS:\t       0 kB\n"));
    });
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-861): Review deterministic kernel I/O accounting coverage.
#[test]
fn proc_diskstats_uses_synthetic_counters() {
    assert_deterministic("/proc/diskstats", |contents| {
        let text = std::str::from_utf8(contents).expect("diskstats should be UTF-8");
        for line in text.lines() {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            assert!(fields.len() >= 4, "diskstats line has too few fields");
            for (index, value) in fields[3..].iter().enumerate() {
                let expected = match index {
                    0 | 4 => "1",
                    2 | 6 => "8",
                    _ => "0",
                };
                assert_eq!(*value, expected, "unexpected disk counter {index}");
            }
        }
    });
}

#[test]
fn proc_pid_io_uses_zero_counters() {
    assert_deterministic("/proc/1/io", |contents| {
        let text = std::str::from_utf8(contents).expect("process io should be UTF-8");
        assert!(text.lines().all(|line| line.ends_with(": 0")));
    });
}

#[test]
fn proc_cpuinfo_is_deterministic() {
    assert_deterministic("/proc/cpuinfo", |contents| {
        let text = std::str::from_utf8(contents).expect("cpuinfo should be UTF-8");
        assert!(text.contains("processor\t:"));
        let processors = text
            .lines()
            .filter(|line| line.starts_with("processor"))
            .collect::<Vec<_>>();
        assert_eq!(
            processors,
            ["processor\t: 0"],
            "cpuinfo should describe Hermit's one virtual CPU"
        );
        let frequencies = text
            .lines()
            .filter(|line| line.starts_with("cpu MHz"))
            .collect::<Vec<_>>();
        assert!(
            frequencies
                .iter()
                .all(|line| *line == "cpu MHz\t\t: 1000.000"),
            "cpuinfo contains a volatile frequency"
        );
    });
}

/// What the guest's shell finds of cpu0's `cache` directory, by listing cpu0
/// (`listed=`, getdents) and by looking the directory and a file below it up
/// (`looked-up=`, `size=`, stat), run once with CPUID virtualized under the
/// table `--cpu-profile=auto` selects, or with the host's CPUID
/// (`host_cpuid`).
///
/// The guest is the host's own shell, so the virtual run names auto: on a
/// userland whose C library declares x86-64-v3 (CentOS 10), the guest's
/// loader refuses to start under the x86-64-v2 table, before the probe runs.
/// Every virtual table lists no leaf-4 cache, so auto keeps the absence this
/// test asserts. With the host's CPUID the loader checks the host's CPU, so
/// that control keeps the x86-64-v2 name.
fn cpu0_cache_directory_seen(host_cpuid: bool) -> String {
    let _guard = hermit_run_lock();
    let script = "listed=absent; \
        for entry in /sys/devices/system/cpu/cpu0/*; do \
        [ \"${entry##*/}\" = cache ] && listed=present; done; echo \"listed=$listed\"; \
        if [ -e /sys/devices/system/cpu/cpu0/cache ]; then echo looked-up=present; \
        else echo looked-up=absent; fi; \
        if [ -e /sys/devices/system/cpu/cpu0/cache/index0/size ]; then echo size=present; \
        else echo size=absent; fi";
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args(["--log=error", "run", "--base-env=minimal"]);
    if host_cpuid {
        command.args(["--no-virtualize-cpuid", "--cpu-profile=x86-64-v2"]);
    } else {
        command.arg("--cpu-profile=auto");
    }
    command.args(["--max-timeslice=disabled", "--", "/bin/sh", "-c", script]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "cache probe failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("cache probe output should be UTF-8")
}

/// Where Detcore answers CPUID from a virtual table, cpu0 has no `cache`
/// directory, as Linux has none for that CPU: on GenuineIntel Linux builds
/// it from CPUID leaf 4 alone, and the virtual tables' leaf 4 lists no
/// cache, so `init_cache_level` is -ENOENT (arch/x86/kernel/cpu/cacheinfo.c
/// in v7.3). The host's directory described the host's caches, which
/// differ from host to host and contradict the virtual CPUID
/// (https://github.com/facebookexperimental/hermit/issues/438). With the
/// host's CPUID the host's directory stays.
#[test]
fn a_virtual_cpu_has_no_cache_directory() {
    const ABSENT: &str = "listed=absent\nlooked-up=absent\nsize=absent\n";
    assert_eq!(cpu0_cache_directory_seen(false), ABSENT);
    assert_eq!(cpu0_cache_directory_seen(false), ABSENT);
    if Path::new("/sys/devices/system/cpu/cpu0/cache/index0/size").exists() {
        assert_eq!(
            cpu0_cache_directory_seen(true),
            "listed=present\nlooked-up=present\nsize=present\n"
        );
    }
}

#[test]
fn sys_cpu_lists_report_one_virtual_cpu() {
    // Batched by flag set, two launches each: the CPU-list and mask
    // files at the default /proc level, then the interrupt tables,
    // which only the standard level has, with --proc=standard as
    // before. The tables' counts are fixed at 0 for the one virtual
    // CPU, so reading another file first in the same guest cannot move
    // them.
    assert_batched_exact(
        &[
            ("/sys/devices/system/cpu/online", b"0\n"),
            ("/sys/devices/system/cpu/possible", b"0\n"),
            ("/sys/devices/system/cpu/present", b"0\n"),
            (
                "/sys/devices/system/cpu/cpu0/topology/thread_siblings_list",
                b"0\n",
            ),
            (
                "/sys/devices/system/cpu/cpu0/topology/package_cpus_list",
                b"0\n",
            ),
            (
                "/sys/devices/system/cpu/cpu0/cache/index0/shared_cpu_list",
                b"0\n",
            ),
            (
                "/sys/devices/system/cpu/cpu0/topology/thread_siblings",
                b"1\n",
            ),
        ],
        false,
    );
    assert_batched_deterministic(
        &["/proc/interrupts", "/proc/softirqs"],
        true,
        assert_one_cpu_interrupt_table,
    );
    // The node directory's lists and masks are gone with the directory.
    assert_batched_absent(&[
        "/sys/devices/system/node/node0/cpulist",
        "/sys/devices/system/node/node0/cpumap",
    ]);
}

/// The CPU files that are numbers or flags describe one CPU, as on such a
/// machine: the highest supported CPU number sizes the 128-bit mask
/// `sched_getaffinity` answers with, no SMT sibling is active or supported,
/// and cpu0's topology IDs are 0
/// (https://github.com/rrnewton/hermit/issues/4160). The node files are
/// absent with their directory, as on a kernel without NUMA. A file the
/// host kernel does not have (no SMT control, no cluster ID) is skipped,
/// as the guest cannot open it either.
#[test]
fn sys_cpu_numbers_describe_one_cpu_and_no_node() {
    let mut files = Vec::new();
    for (path, expected) in [
        ("/sys/devices/system/cpu/kernel_max", &b"127\n"[..]),
        ("/sys/devices/system/cpu/enabled", b"0\n"),
        ("/sys/devices/system/cpu/smt/active", b"0\n"),
        ("/sys/devices/system/cpu/smt/control", b"notsupported\n"),
        ("/sys/devices/system/cpu/cpu0/topology/cluster_id", b"0\n"),
        ("/sys/devices/system/cpu/cpu0/topology/core_id", b"0\n"),
        ("/sys/devices/system/cpu/cpu0/topology/die_id", b"0\n"),
        (
            "/sys/devices/system/cpu/cpu0/topology/physical_package_id",
            b"0\n",
        ),
    ] {
        if !Path::new(path).exists() {
            eprintln!("skipping {path}: the host kernel does not have it");
            continue;
        }
        files.push((path, expected));
    }
    if !files.is_empty() {
        assert_batched_exact(&files, false);
    }
    assert_batched_absent(&[
        "/sys/devices/system/node/online",
        "/sys/devices/system/node/possible",
        "/sys/devices/system/node/has_cpu",
        "/sys/devices/system/node/has_memory",
        "/sys/devices/system/node/has_normal_memory",
        "/sys/devices/system/node/has_generic_initiator",
        "/sys/devices/system/node/node0/distance",
    ]);
}

/// `nproc` asks `sched_getaffinity`; `getconf _NPROCESSORS_ONLN` asks glibc's
/// `get_nprocs`, which reads `/sys/devices/system/cpu/online`. A build that
/// sizes its parallelism from either must see the same single CPU, or its
/// behaviour follows the host it ran on.
#[test]
fn cpu_count_queries_agree_on_one_virtual_cpu() {
    let _guard = hermit_run_lock();
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        "--",
        "/bin/sh",
        "-c",
        "nproc; getconf _NPROCESSORS_ONLN",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "CPU-count probe failed: {rendered}\nstatus: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n1\n");
}

/// `nproc --all` and `getconf _NPROCESSORS_CONF` ask glibc's
/// `get_nprocs_conf`, which counts the `cpuN` entries of
/// `/sys/devices/system/cpu`; libnuma counts those and probes
/// `/sys/devices/system/node`. They must list Hermit's one CPU, as
/// `online` does (https://github.com/rrnewton/hermit/issues/4160), and no
/// node directory at all: a kernel without NUMA registers none, so the
/// third count below (the `node` entries of `/sys/devices/system`) is 0.
#[test]
fn cpu_directory_lists_one_cpu_and_no_node_directory() {
    let _guard = hermit_run_lock();
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        "--",
        "/bin/sh",
        "-c",
        "nproc --all; getconf _NPROCESSORS_CONF; \
         ls /sys/devices/system/cpu | grep -c '^cpu[0-9]'; \
         ls /sys/devices/system | grep -c '^node$'; \
         cd /sys/devices/system && ls cpu | grep '^cpu[0-9]'; \
         ls /sys/bus/cpu/devices",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "CPU-listing probe failed: {rendered}\nstatus: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "1\n1\n1\n0\ncpu0\ncpu0\n"
    );
}

/// /proc/loadavg is a fixed file Detcore renders
/// (https://github.com/rrnewton/hermit/issues/4213): its bytes are the same
/// in every run, and a recording of a read of it replays with the same output
/// and log at the strict comparison. Under record/replay Detcore opens the
/// kernel's file and takes the bytes from its fixed table, with no recorded
/// kernel read.
#[test]
fn proc_loadavg_uses_virtual_values() {
    assert_deterministic("/proc/loadavg", |contents| {
        assert_eq!(contents, b"0.00 0.00 0.00 1/1 1\n");
    });

    let _guard = hermit_run_lock();
    let data_dir =
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create recording directory");
    let verdict = data_dir.path().join("verify.json");
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "--log=info",
            "--backend=ptrace",
            "record",
            "start",
            "--strict",
            "--verify",
            "--verify-strict",
            "--record-timeout=30",
        ])
        .arg(format!("--verify-json={}", verdict.display()))
        .arg(format!(
            "--data-dir={}",
            data_dir.path().join("recording").display()
        ))
        .args(["--", "/bin/cat", "/proc/loadavg"])
        .stdin(Stdio::null());
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {rendered}: {error}"));
    hermit_test::abort_on_host_fact_v3_refusal(&rendered, &command, &output);
    assert!(
        output.status.success(),
        "recording a read of /proc/loadavg did not replay: {rendered}\nstatus: {}\n\
         stdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("0.00 0.00 0.00 1/1 1\n"),
        "the recorded read of /proc/loadavg printed something else: {}",
        String::from_utf8_lossy(&output.stdout),
    );
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(&verdict).expect("record/replay wrote no verify JSON"))
            .expect("record/replay verify JSON is not JSON");
    assert_eq!(report["verdict"], serde_json::json!("matched"), "{report}");
    assert_eq!(
        report["bitwise_parity"],
        serde_json::json!(true),
        "{report}"
    );
    for side in ["left", "right"] {
        assert!(
            report["compared_log_messages"][side]
                .as_u64()
                .is_some_and(|count| count > 0),
            "no INFO messages compared on the {side}: {report}"
        );
    }
}

/// A /proc name outside the run's level, reached relative to a /proc
/// descriptor that was itself opened through a descriptor link
/// (`openat(open("/proc/self/fd/<a /proc descriptor>"), "kallsyms")`, and the
/// `/dev/fd/N` spelling), is refused under record and replay as the procfs
/// name it is: ENOENT at `--proc=minimal`, before the open takes a scheduler
/// turn or reaches the kernel, and the recording replays bit for bit. Before
/// Detcore recorded such a descriptor as the path of the descriptor it
/// reopens, the name was looked up below the link's spelling, which names no
/// procfs file, so the open took a turn and reached the kernel before it was
/// refused; that is why RECORD_VERSION moved to 0x167
/// (https://github.com/rrnewton/hermit/issues/4213).
///
/// The opens are made by the root process, by a thread of a process created
/// with `CLONE_FILES` and without `CLONE_THREAD` (which leads its own group
/// and holds a table made for its creator), and by a thread of an image a
/// thread that did not lead its process executed (whose table exec made
/// before that thread took over as leader). Each of those threads holds the
/// table its process holds, so `/proc/self/fd/N` is its own descriptor.
/// The log check's pattern is shown to appear where an open must take a
/// turn: the guest's `--control`, an existing file named `kallsyms` below a
/// directory outside `/proc`.
#[test]
fn a_name_outside_the_level_through_a_directory_alias_is_refused_before_its_turn() {
    let _guard = hermit_run_lock();
    let build = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create guest directory");
    let guest = build.path().join("proc-directory-alias-level");
    compile_c(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli must be inside the repository")
            .join("tests/c/proc_directory_alias_level.c"),
        &guest,
    );
    let expected = "openat(/proc/self/fd/3, \"kallsyms\"): No such file or directory\n\
                    openat(/dev/fd/3, \"kallsyms\"): No such file or directory\n\
                    thread of a CLONE_FILES process: \
                    openat(/proc/self/fd/3, \"kallsyms\"): No such file or directory\n\
                    thread of a CLONE_FILES process: \
                    openat(/dev/fd/3, \"kallsyms\"): No such file or directory\n\
                    thread after a non-leader exec: \
                    openat(/proc/self/fd/3, \"kallsyms\"): No such file or directory\n\
                    thread after a non-leader exec: \
                    openat(/dev/fd/3, \"kallsyms\"): No such file or directory\n";
    let record = |data_dir: &Path, verify_json: Option<&Path>, control: bool| {
        let mut command = Command::new(hermit_test::hermit_binary());
        command.args([
            "--log=info",
            "--backend=ptrace",
            "record",
            "start",
            "--strict",
            "--proc=minimal",
            "--record-timeout=30",
        ]);
        if let Some(verdict) = verify_json {
            command
                .args(["--verify", "--verify-strict"])
                .arg(format!("--verify-json={}", verdict.display()));
        }
        command
            .arg(format!("--data-dir={}", data_dir.display()))
            .arg("--")
            .arg(&guest)
            .args(control.then_some("--control"))
            .stdin(Stdio::null());
        let rendered = format!("{command:?}");
        let output = command
            .output()
            .unwrap_or_else(|error| panic!("failed to run {rendered}: {error}"));
        hermit_test::abort_on_host_fact_v3_refusal(&rendered, &command, &output);
        assert!(
            output.status.success(),
            "{rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            if control {
                "openat(<directory>, \"kallsyms\"): opened\n"
            } else {
                expected
            },
            "{rendered}"
        );
        output
    };

    let data_dir =
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create recording directory");
    let verdict = data_dir.path().join("verify.json");
    record(&data_dir.path().join("verified"), Some(&verdict), false);
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(&verdict).expect("record/replay wrote no verify JSON"))
            .expect("record/replay verify JSON is not JSON");
    assert_eq!(report["verdict"], serde_json::json!("matched"), "{report}");
    assert_eq!(
        report["bitwise_parity"],
        serde_json::json!(true),
        "{report}"
    );
    for side in ["left", "right"] {
        assert!(
            report["compared_log_messages"][side]
                .as_u64()
                .is_some_and(|count| count > 0),
            "no INFO messages compared on the {side}: {report}"
        );
    }

    // The recording's own log: every open is answered, and none takes a
    // scheduler turn for the name.
    let turn = "Path(\"kallsyms\")";
    let output = record(&data_dir.path().join("logged"), None, false);
    let log = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        log.matches("\"kallsyms\", OFlag(O_CLOEXEC)) = Err(Errno(ENOENT))")
            .count(),
        6,
        "the recording's log does not show all six refusals:\n{log}"
    );
    assert!(
        !log.contains(turn),
        "an alias-reached name outside the level took a scheduler turn:\n{log}"
    );
    // The pattern is the one an open of the name that takes its turn logs.
    let output = record(&data_dir.path().join("control"), None, true);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains(turn),
        "an open of an existing file named kallsyms logged no {turn} turn, so the check \
         above could not see one:\n{log}"
    );
}

/// /proc/uptime shows the virtual uptime, to the centisecond as Linux's
/// `uptime_proc_show` prints it, and the one of the read: opened, then read 5
/// seconds later, it shows the later uptime, as Linux renders it when it is
/// read (https://github.com/rrnewton/hermit/issues/4213). Its value is the
/// virtual time since the epoch at the read, which lies between the guest's
/// CLOCK_REALTIME reads just before and just after it, plus the 120-second
/// offset of the virtual boot; the idle time is 0. Before the uptime was
/// printed to the centisecond, cat read `120.00 0.00` and the fixture
/// `125.00 0.00`: whole seconds, `.00` whatever the virtual time.
#[test]
fn proc_uptime_uses_virtual_time() {
    assert_deterministic_at_epoch("/proc/uptime", Some(ACCOUNTING_EPOCH), |contents| {
        // cat's read comes well inside the first virtual second.
        let text = std::str::from_utf8(contents).expect("/proc/uptime is UTF-8");
        let (seconds, centiseconds) = uptime_field(text);
        assert_eq!(seconds, 120, "{text:?}");
        assert!(centiseconds < 100, "{text:?}");
    });
    let (uptime, clock) = read_procfs_at_first_read_with_clock("/proc/uptime");
    let (seconds, centiseconds) = uptime_field(&uptime);
    let ticks = (seconds - 120) * 100 + centiseconds;
    let realtime_ticks = |label: &str| -> u64 {
        let line = clock
            .lines()
            .find_map(|line| line.strip_prefix(label))
            .unwrap_or_else(|| panic!("no {label} line in the fixture's stderr:\n{clock}"));
        let (seconds, nanoseconds) = line.trim().split_once('.').unwrap();
        let nanos =
            seconds.parse::<u128>().unwrap() * 1_000_000_000 + nanoseconds.parse::<u128>().unwrap();
        // ACCOUNTING_EPOCH, 2026-01-01T00:00:00.123456789Z, in nanoseconds
        // as the virtual clock starts it: to the microsecond (detcore-model's
        // `DetTime::starting_micros`), where uptime counts from.
        let epoch: u128 = 1_767_225_600_123_456_000;
        u64::try_from((nanos - epoch) / 10_000_000).unwrap()
    };
    let (before, after) = (
        realtime_ticks("realtime-before"),
        realtime_ticks("realtime-after"),
    );
    assert!(
        (500..600).contains(&before),
        "the read 5 seconds after the open: {before} ticks past the epoch"
    );
    assert!(
        (before..=after).contains(&ticks),
        "{uptime:?} is {ticks} ticks past the epoch, not within the guest's clock reads \
         {before}..={after} around the read"
    );
}

/// `/proc/uptime`'s first field, the whole seconds and the two digits of
/// centiseconds, from a file whose idle time is 0.
fn uptime_field(contents: &str) -> (u64, u64) {
    let (seconds, centiseconds) = contents
        .strip_suffix(" 0.00\n")
        .and_then(|field| field.split_once('.'))
        .unwrap_or_else(|| panic!("not an uptime with an idle time of 0: {contents:?}"));
    assert_eq!(centiseconds.len(), 2, "{contents:?}");
    (seconds.parse().unwrap(), centiseconds.parse().unwrap())
}

/// What the guest reads from `path` opened at the accounting epoch and read
/// 5 seconds later (`tests/fixtures/procfs_at_first_read.c`).
fn read_procfs_at_first_read(path: &str) -> String {
    read_procfs_at_first_read_with_clock(path).0
}

/// [`read_procfs_at_first_read`], and the fixture's stderr, which holds its
/// CLOCK_REALTIME reads just before and just after the read.
fn read_procfs_at_first_read_with_clock(path: &str) -> (String, String) {
    let _guard = hermit_run_lock();
    let build =
        tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create guest build directory");
    let guest = build.path().join("procfs-at-first-read");
    compile_c(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/procfs_at_first_read.c"),
        &guest,
    );
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
        ])
        .arg(format!("--epoch={ACCOUNTING_EPOCH}"))
        .arg("--")
        .arg(&guest)
        .arg(path);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to run {rendered}: {error}"));
    assert!(
        output.status.success(),
        "{path} probe failed: {rendered}\nstatus: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    (
        String::from_utf8(output.stdout).expect("procfs contents are UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn proc_entropy_available_is_deterministic() {
    assert_deterministic("/proc/sys/kernel/random/entropy_avail", |contents| {
        let _entropy = std::str::from_utf8(contents)
            .expect("entropy_avail should be UTF-8")
            .trim()
            .parse::<u32>()
            .expect("entropy_avail should be numeric");
    });
}

#[test]
fn proc_pressure_uses_virtual_zero_values() {
    for path in [
        "/proc/pressure/cpu",
        "/proc/pressure/io",
        "/proc/pressure/memory",
    ] {
        assert_deterministic(path, |contents| {
            let text = std::str::from_utf8(contents).expect("pressure data should be UTF-8");
            assert!(text.lines().next().is_some());
            for line in text.lines() {
                let mut fields = line.split_whitespace();
                assert!(matches!(fields.next(), Some("some" | "full")));
                assert_eq!(fields.next(), Some("avg10=0.00"));
                assert_eq!(fields.next(), Some("avg60=0.00"));
                assert_eq!(fields.next(), Some("avg300=0.00"));
                assert_eq!(fields.next(), Some("total=0"));
                assert_eq!(fields.next(), None);
            }
        });
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-883): Review interrupt, softirq, and module snapshot coverage.
#[test]
fn proc_interrupt_accounting_is_deterministic() {
    for path in ["/proc/interrupts", "/proc/softirqs"] {
        assert_deterministic(path, |contents| {
            let text = std::str::from_utf8(contents).expect("interrupt table should be UTF-8");
            assert!(text.contains("CPU0"));
            for line in text.lines().filter(|line| line.contains(':')) {
                let (_, values) = line
                    .split_once(':')
                    .expect("interrupt row should have a label");
                for token in values.split_whitespace() {
                    if !token.bytes().all(|byte| byte.is_ascii_digit()) {
                        break;
                    }
                    assert!(token.bytes().all(|byte| byte == b'0'));
                }
            }
        });
    }
}

#[test]
fn proc_schedstat_uses_virtual_zero_values() {
    // The machine has one CPU (https://github.com/rrnewton/hermit/issues/4266):
    // one zeroed `cpu0` line and, as Linux shows for one CPU, no scheduling
    // domains.
    assert_deterministic("/proc/schedstat", |contents| {
        let text = std::str::from_utf8(contents).expect("schedstat should be UTF-8");
        let mut saw_timestamp = false;
        let mut cpus = Vec::new();

        for line in text.lines() {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            match fields.first().copied() {
                Some("version") => {
                    assert_eq!(fields.len(), 2);
                    fields[1].parse::<u32>().expect("invalid schedstat version");
                }
                Some("timestamp") => {
                    assert_eq!(fields, ["timestamp", "0"]);
                    saw_timestamp = true;
                }
                Some(label) if is_numbered_label(label, "cpu") => {
                    assert!(fields[1..].iter().all(|field| *field == "0"));
                    cpus.push(label.to_owned());
                }
                Some(label) => panic!("unexpected schedstat row {label}: {line}"),
                None => {}
            }
        }

        assert!(saw_timestamp);
        assert_eq!(cpus, ["cpu0"], "{text}");
    });
}

fn is_numbered_label(label: &str, prefix: &str) -> bool {
    label.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[test]
fn proc_zoneinfo_uses_virtual_zero_values() {
    assert_deterministic("/proc/zoneinfo", |contents| {
        let text = std::str::from_utf8(contents).expect("zoneinfo should be UTF-8");
        let mut saw_node = false;
        let mut saw_cpu = false;
        let mut saw_accounting = false;

        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("Node ") {
                assert!(trimmed.contains(", zone"));
                saw_node = true;
            } else if let Some(cpu) = trimmed.strip_prefix("cpu: ") {
                cpu.parse::<u32>().expect("invalid zoneinfo CPU label");
                saw_cpu = true;
            } else {
                assert!(
                    trimmed
                        .bytes()
                        .filter(u8::is_ascii_digit)
                        .all(|byte| byte == b'0'),
                    "zoneinfo retained a nonzero host quantity: {line}"
                );
                saw_accounting |= trimmed.starts_with("nr_inactive_anon ");
            }
        }

        assert!(saw_node);
        assert!(saw_cpu);
        assert!(saw_accounting);
    });
}

#[test]
fn proc_rtc_tracks_custom_epoch_and_virtual_time() {
    let _guard = hermit_run_lock();
    let epoch = "2000-12-31T23:59:59+00:00";
    let initial = read_procfs_at_epoch("/proc/driver/rtc", Some(epoch));
    let initial = std::str::from_utf8(&initial).expect("rtc should be UTF-8");
    assert!(initial.contains("rtc_time\t: 23:59:59\n"));
    assert!(initial.contains("rtc_date\t: 2000-12-31\n"));
    assert!(initial.contains("alarm_IRQ\t: no\n"));

    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
        "--proc=standard",
        "--epoch=2000-12-31T23:59:59+00:00",
        "--",
        "/usr/bin/python3",
        "-c",
        "import time; time.sleep(2); print(open('/proc/driver/rtc').read(), end='')",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "RTC virtual-time probe failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let advanced = String::from_utf8(output.stdout).expect("rtc should be UTF-8");
    let advanced_time = advanced
        .lines()
        .find_map(|line| line.strip_prefix("rtc_time\t: "))
        .expect("RTC output omitted rtc_time");
    assert_ne!(
        advanced_time, "23:59:59",
        "RTC did not advance with virtual time:\n{advanced}"
    );
    assert!(
        advanced.contains("rtc_date\t: 2001-01-01\n"),
        "RTC did not cross the configured epoch day:\n{advanced}"
    );
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-873): Review mountinfo and UUID snapshots.
#[test]
fn proc_self_mountinfo_is_deterministic() {
    let Some(_namespace) = private_mount_namespace("proc_self_mountinfo_is_deterministic") else {
        return;
    };
    let _guard = hermit_run_lock();
    let host_tmpdir = tempfile::tempdir().expect("host TMPDIR");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.env("TMPDIR", host_tmpdir.path());
        })
    };
    // Every run must match byte for byte. The private mount namespace is
    // what lets the case ask that of one batch pair, rather than reading
    // the host's whole table around batches and discarding the ones a
    // mount the guest never sees moved under.
    let runs = assert_runs_equal(
        || (0..RUNS).map(|_| read()).collect::<Vec<_>>(),
        "mountinfo changed across runs",
    );
    let first = &runs[0];
    for (index, contents) in runs.iter().enumerate().skip(1) {
        assert_eq!(first, contents, "mountinfo differed on run {}", index + 1);
    }
    {
        let contents = first;
        let text = std::str::from_utf8(contents).expect("mountinfo should be UTF-8");
        // The host TMPDIR holding the run's staged /etc reaches the guest by
        // no name, its own or any the stage's directory takes in it.
        let host = host_tmpdir.path();
        let host_name = host.file_name().unwrap().to_str().unwrap();
        assert!(
            !text.contains(host_name) && !text.contains(".hermit-etc-"),
            "the host TMPDIR {} reached the guest's mountinfo:\n{text}",
            host.display()
        );
        assert!(!text.contains("/tmpvol/.tmp"));
        assert!(text.lines().all(|line| line.contains(" - ")));
        assert!(text.contains(" /tmpvol/.hermit/"));
    }
}

/// A user's bind mount shows its target as its root, not the host source path
/// (owner rule of Oct 13: Detcore is the only /proc authority and the guest
/// never sees host paths, https://github.com/rrnewton/hermit/issues/4266).
/// Before, this test required the source's name in the root; it still
/// requires that the mount not be shown as one of Hermit's own.
#[test]
fn proc_self_mountinfo_shows_a_user_mount_at_its_target_not_as_hermit_owned() {
    let _guard = hermit_run_lock();
    let mut user_group = tempfile::Builder::new()
        .prefix(".tmp")
        .rand_bytes(6)
        .tempfile_in("/tmp")
        .expect("create user-controlled tempfile-shaped group file");
    writeln!(user_group, "root:x:0:").expect("populate user group file");
    let contents = read_procfs_with("/proc/self/mountinfo", None, |command| {
        command.arg(format!(
            "--mount=type=bind,source={},target=/etc/group",
            user_group.path().display()
        ));
    });
    let text = std::str::from_utf8(&contents).expect("mountinfo should be UTF-8");
    let group_rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/etc/group"))
        .collect::<Vec<_>>();
    assert!(!group_rows.is_empty(), "mountinfo must contain /etc/group");
    assert!(
        group_rows
            .iter()
            .all(|row| !row.contains("/tmpvol/.hermit/etc/group")),
        "a user-supplied mount must not be represented as Hermit-owned: {group_rows:?}"
    );
    let source_name = user_group.path().file_name().unwrap().to_str().unwrap();
    assert!(
        group_rows.iter().all(|row| !row.contains(source_name)),
        "the user mount's host source path reached the guest: {group_rows:?}"
    );
    let top = group_rows.last().unwrap();
    assert_eq!(
        top.split(' ').nth(3),
        Some("/etc/group"),
        "the user mount's root is not its target: {top}"
    );
}

/// After the guest's own `chroot`, its `mountinfo` is the kernel's view,
/// sanitized: there a staged bind (a `--bind` below `/tmp`, as DBT's
/// statistics bind is) still shows its target as its root, at every layer,
/// and its host source never reaches the guest
/// (https://github.com/rrnewton/hermit/issues/4213, K3a). The container mount
/// table, which the guest reads before any `chroot`, leaves a backend's own
/// bind out; this checks the root rewrite that still serves the kernel path.
#[test]
fn a_staged_binds_root_rewrite_holds_on_the_kernel_path_after_chroot() {
    let _guard = hermit_run_lock();
    let chroot = [
        "/usr/sbin/chroot",
        "/usr/bin/chroot",
        "/sbin/chroot",
        "/bin/chroot",
    ]
    .into_iter()
    .find(|path| Path::new(path).exists())
    .expect("a chroot command");
    let source = tempfile::tempdir().expect("create the bind source");
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args(["--log=error", "run", "--base-env=minimal"])
        .arg(format!(
            "--bind={}:/tmp/k3-staged-bind",
            source.path().display()
        ))
        .args(["--", chroot, "/", "/bin/cat", "/proc/self/mountinfo"]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "{rendered}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let text = String::from_utf8(output.stdout).expect("mountinfo should be UTF-8");
    let rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/tmp/k3-staged-bind"))
        .collect::<Vec<_>>();
    assert!(
        !rows.is_empty(),
        "the kernel view has no row for the bind:\n{text}"
    );
    for row in &rows {
        assert_eq!(row.split(' ').nth(3), Some("/tmp/k3-staged-bind"), "{row}");
    }
    let source_name = source.path().file_name().unwrap().to_str().unwrap();
    assert!(
        !text.contains(source_name),
        "the bind's host source leaked:\n{text}"
    );
}

/// A bind recorded where the kernel put it when the container's setup
/// installed it stays the plan's, through the real setup path (`--mount`
/// here; `--bind` is its general shorthand): the second of three binds names
/// opt/x, which crosses the symbolic link x -> foo in the
/// first bind at opt, so the kernel mounts it at foo; the third bind replaces
/// opt with a directory whose x links to bar. The row at foo is still shown,
/// and the run is not refused (round 2 of
/// https://github.com/rrnewton/hermit/issues/4213, K3a: provenance by
/// install-time resolution, not by how a target resolves at the end).
#[test]
fn a_bind_through_a_symbolic_link_stays_shown_after_a_later_bind_replaces_it() {
    let _guard = hermit_run_lock();
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create scratch");
    let root = fs::canonicalize(scratch.path()).expect("resolve scratch");
    for dir in ["a", "c", "item", "foo", "bar", "opt"] {
        fs::create_dir(root.join(dir)).expect("create a bind directory");
    }
    std::os::unix::fs::symlink(root.join("foo"), root.join("a/x")).expect("link a/x");
    std::os::unix::fs::symlink(root.join("bar"), root.join("c/x")).expect("link c/x");
    let path = |name: &str| root.join(name).to_str().expect("UTF-8 path").to_owned();
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args(["--log=error", "run", "--base-env=minimal"])
        .arg(format!(
            "--mount=type=bind,source={},target={}",
            path("a"),
            path("opt")
        ))
        .arg(format!(
            "--mount=type=bind,source={},target={}",
            path("item"),
            path("opt/x")
        ))
        .arg(format!(
            "--mount=type=bind,source={},target={}",
            path("c"),
            path("opt")
        ))
        .args(["--", "/bin/cat", "/proc/self/mountinfo"]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "{rendered}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let text = String::from_utf8(output.stdout).expect("mountinfo should be UTF-8");
    let at = |mountpoint: &str| {
        text.lines()
            .filter(|line| line.split(' ').nth(4) == Some(mountpoint))
            .count()
    };
    assert_eq!(
        at(&path("foo")),
        1,
        "the bind through the link is gone:\n{text}"
    );
    assert_eq!(at(&path("opt")), 2, "both binds at opt are shown:\n{text}");
}

fn mountinfo_and_stat_proc_device(no_virtualize_metadata: bool, stat_first: bool) -> (u64, u64) {
    let script = if stat_first {
        "/usr/bin/stat -c '__STAT__ %d' /proc; cat /proc/self/mountinfo"
    } else {
        "cat /proc/self/mountinfo; /usr/bin/stat -c '__STAT__ %d' /proc"
    };
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    if no_virtualize_metadata {
        command.arg("--no-virtualize-metadata");
    }
    command.args(["--", "/bin/sh", "-c", script]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "mountinfo/stat probe failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let text = std::str::from_utf8(&output.stdout).expect("probe output should be UTF-8");
    let stat_device = text
        .lines()
        .find_map(|line| line.strip_prefix("__STAT__ "))
        .expect("probe omitted stat device")
        .parse::<u64>()
        .expect("stat device should be decimal");
    let mount_devices = text
        .lines()
        .filter_map(|line| {
            let fields = line.split(' ').collect::<Vec<_>>();
            (fields.get(4) == Some(&"/proc")).then_some(fields)
        })
        .map(|fields| {
            let (major, minor) = fields[2]
                .split_once(':')
                .expect("mountinfo device should be major:minor");
            libc::makedev(
                major.parse().expect("mountinfo major should be decimal"),
                minor.parse().expect("mountinfo minor should be decimal"),
            )
        })
        .collect::<Vec<_>>();
    let mounted_device = *mount_devices
        .last()
        .expect("probe omitted the effective /proc mount row");
    // A mount namespace may retain covered lower rows. Linux reports them all
    // in stacking order; pathname lookup and stat observe the final/top row.
    (mounted_device, stat_device)
}

#[test]
fn mountinfo_device_agrees_with_stat_with_and_without_metadata_virtualization() {
    let _guard = hermit_run_lock();
    for no_virtualize_metadata in [false, true] {
        for stat_first in [false, true] {
            let (mountinfo_device, stat_device) =
                mountinfo_and_stat_proc_device(no_virtualize_metadata, stat_first);
            assert_eq!(
                mountinfo_device, stat_device,
                "mountinfo and stat disagreed when no_virtualize_metadata={no_virtualize_metadata}, \
                 stat_first={stat_first}"
            );
        }
    }
}

/// A user mount over /tmp replaces the private /tmp and shows /tmp as its
/// root, not the host source path (https://github.com/rrnewton/hermit/issues/4266).
#[test]
fn proc_self_mountinfo_shows_a_user_mount_over_private_tmp_at_its_target() {
    let Some(_namespace) = private_mount_namespace(
        "proc_self_mountinfo_shows_a_user_mount_over_private_tmp_at_its_target",
    ) else {
        return;
    };
    let _guard = hermit_run_lock();
    let user_tmp = tempfile::Builder::new()
        .prefix(".tmp")
        .rand_bytes(6)
        .tempdir_in("/tmp")
        .expect("create user-controlled tempfile-shaped tmp directory");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!(
                "--mount=type=bind,source={},target=/tmp",
                user_tmp.path().display()
            ));
        })
    };
    let contents = assert_runs_equal(
        read,
        "user mount at /tmp exposed Hermit's random staging mountpoint",
    );
    let text = std::str::from_utf8(&contents).expect("mountinfo should be UTF-8");
    let tmp_rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/tmp"))
        .collect::<Vec<_>>();
    assert!(!tmp_rows.is_empty(), "mountinfo must expose /tmp");
    assert!(
        tmp_rows
            .iter()
            .all(|row| !row.contains("/tmpvol/.hermit/tmp")),
        "a user mount over /tmp must discard private-tmp provenance: {tmp_rows:?}"
    );
    let effective_tmp = tmp_rows
        .last()
        .expect("nonempty /tmp mount rows should have a top mount");
    let source_name = user_tmp.path().file_name().unwrap().to_str().unwrap();
    assert!(
        tmp_rows.iter().all(|row| !row.contains(source_name)),
        "the user mount's host source path reached the guest: {tmp_rows:?}"
    );
    assert_eq!(
        effective_tmp.split(' ').nth(3),
        Some("/tmp"),
        "the user mount over /tmp does not show its target as its root: {effective_tmp}"
    );
}

/// A `--bind` over /tmp shows /tmp as its root and mountpoint, not the host
/// source path or Hermit's staging path (https://github.com/rrnewton/hermit/issues/4266).
#[test]
fn proc_self_mountinfo_shows_a_user_bind_over_private_tmp_at_its_target() {
    let Some(_namespace) = private_mount_namespace(
        "proc_self_mountinfo_shows_a_user_bind_over_private_tmp_at_its_target",
    ) else {
        return;
    };
    let _guard = hermit_run_lock();
    let user_tmp = tempfile::Builder::new()
        .prefix(".tmp")
        .rand_bytes(6)
        .tempdir_in("/tmp")
        .expect("create user-controlled bind source");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!("--bind={}:/tmp", user_tmp.path().display()));
        })
    };
    let first = assert_runs_equal(read, "exact /tmp bind changed across runs");
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    let effective_tmp = text
        .lines()
        .rfind(|line| line.split(' ').nth(4) == Some("/tmp"))
        .expect("mountinfo must expose /tmp");
    let source_name = user_tmp.path().file_name().unwrap().to_str().unwrap();
    assert!(
        !text.contains(source_name),
        "the bind's host source path reached the guest:\n{text}"
    );
    assert_eq!(
        effective_tmp.split(' ').nth(3),
        Some("/tmp"),
        "the exact /tmp bind does not show its target as its root: {effective_tmp}"
    );
    assert_eq!(
        effective_tmp.split(' ').nth(4),
        Some("/tmp"),
        "the exact /tmp bind exposed Hermit's random staging mountpoint"
    );
}

/// #4799 end-to-end: a host rename replacing /etc/ld.so.cache while the
/// guest runs (ldconfig's shape) must not change what the guest reads, and
/// a host entry created mid-run must not appear. Hermit itself runs inside
/// a private mount namespace whose /etc is a sandbox copy, so the rename
/// the trigger performs is over the very dentries Hermit's setup froze
/// from, without touching the host's real /etc. The sandbox's loader cache
/// is one the test builds with ldconfig (common/loader_cache.rs), not a
/// copy of the host's, which a host may not have.
#[test]
fn guest_etc_survives_a_host_rename_of_ld_so_cache() {
    let _guard = hermit_run_lock();
    // Outside /tmp: Hermit's private /tmp would cover the sandbox (and the
    // guest script in it) exactly as mount_target_outside_tmp avoids.
    let sandbox = tempfile::Builder::new()
        .prefix("rename-sandbox-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("create rename sandbox");
    let etc = sandbox.path().join("etc");
    fs::create_dir(&etc).unwrap();
    let v1 = loader_cache::build(&etc.join("ld.so.cache"))
        .unwrap_or_else(|reason| panic!("cannot build the sandbox's loader cache: {reason}"));
    fs::copy("/etc/group", etc.join("group")).unwrap();
    fs::copy("/etc/hosts", etc.join("hosts")).unwrap();
    let mut v2 = v1.clone();
    v2.push(b'X');
    fs::write(sandbox.path().join("newcache"), &v2).unwrap();
    fs::write(
        sandbox.path().join("guest.sh"),
        "#!/bin/sh\n\
         cat /etc/ld.so.cache > \"$1/first.bin\"\n\
         : > \"$1/guest-ready\"\n\
         i=0; while [ ! -e \"$1/go\" ] && [ $i -lt 2000 ]; do sleep 0.05; i=$((i+1)); done\n\
         if [ -e \"$1/go\" ]; then echo yes > \"$1/saw-go\"; else echo no > \"$1/saw-go\"; fi\n\
         cat /etc/ld.so.cache > \"$1/second.bin\"\n\
         ls /etc > \"$1/entries.txt\"\n",
    )
    .unwrap();
    // A process, not a thread: the trigger must rename from this namespace
    // while Hermit and its guest run in theirs.
    let mut trigger = Command::new("/bin/sh")
        .arg("-c")
        .arg(
            "i=0; while [ ! -e \"$SB/guest-ready\" ] && [ $i -lt 600 ]; do \
             sleep 0.05; i=$((i+1)); done; \
             mv \"$SB/newcache\" \"$SB/etc/ld.so.cache\"; \
             echo NEW > \"$SB/etc/hermit-midrun-new\"; touch \"$SB/go\"",
        )
        .env("SB", sandbox.path())
        .spawn()
        .unwrap();
    let mut command = Command::new("unshare");
    command
        .args(["-rm", "/bin/sh", "-c"])
        .arg(
            "mount --bind \"$SB/etc\" /etc || exit 9; \
             exec \"$HERMIT\" --log=error run --base-env=minimal \
             --no-virtualize-cpuid --cpu-profile=x86-64-v2 \
             --max-timeslice=disabled --strict -- /bin/sh \"$SB/guest.sh\" \"$SB\"",
        )
        .env("SB", sandbox.path())
        .env("HERMIT", hermit_test::hermit_binary());
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output_attempts(&rendered, 1, &mut command);
    trigger.wait().unwrap();
    assert!(
        output.status.success(),
        "rename-survival run failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        fs::read(sandbox.path().join("first.bin")).unwrap(),
        v1,
        "first guest read is the frozen cache"
    );
    assert_eq!(
        fs::read(sandbox.path().join("second.bin")).unwrap(),
        v1,
        "guest still reads the frozen cache after the host rename"
    );
    assert_eq!(
        fs::read(etc.join("ld.so.cache")).unwrap(),
        v2,
        "the trigger really renamed the host cache under the running guest"
    );
    assert_eq!(
        fs::read_to_string(sandbox.path().join("saw-go"))
            .unwrap()
            .trim(),
        "yes",
        "the guest waited for, and saw, the post-rename signal"
    );
    let entries = fs::read_to_string(sandbox.path().join("entries.txt")).unwrap();
    assert!(
        !entries.lines().any(|line| line == "hermit-midrun-new"),
        "a host entry created mid-run must not appear in the guest /etc:\n{entries}"
    );
}

/// A directory the test makes outside /tmp for a `--mount` target: Hermit
/// creates a missing target only under /tmp, and a host directory such as
/// /mnt need not exist where the test runs (the validation's pinned root has
/// none).
fn mount_target_outside_tmp() -> tempfile::TempDir {
    let target = tempfile::Builder::new()
        .prefix("mountinfo-target-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("create a mount target");
    assert!(
        !target.path().starts_with("/tmp"),
        "{} is under /tmp, where Hermit stages binds",
        target.path().display()
    );
    target
}

/// Two runs whose user binds have different host sources see the same
/// mountinfo, byte for byte: every row of each bind, including a layer a
/// later bind covers and a copy staged under Hermit's private /tmp, shows the
/// bind's target as its root (https://github.com/rrnewton/hermit/issues/4266).
/// The binds: a `--bind` under /tmp, a `--bind` of a subdirectory of its
/// source, the same source bound again elsewhere, two binds stacked at one
/// target, a `--mount` of type bind under /tmp and one outside it, at a
/// directory the test makes.
#[test]
fn user_binds_with_different_sources_show_identical_mountinfo() {
    let Some(_namespace) =
        private_mount_namespace("user_binds_with_different_sources_show_identical_mountinfo")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let outside = mount_target_outside_tmp();
    let outside = outside.path().display().to_string();
    let first = tempfile::tempdir().expect("create the first run's sources");
    let second = tempfile::tempdir().expect("create the second run's sources");
    for sources in [&first, &second] {
        for name in ["home/sub", "lower", "upper", "data", "staged"] {
            fs::create_dir_all(sources.path().join(name)).expect("create a bind source");
        }
    }
    let targets = [
        "/tmp/e2e/home",
        "/tmp/e2e/sub",
        "/tmp/e2e/again",
        "/tmp/e2e/layer",
        "/tmp/e2e/mounted",
        &outside,
    ];
    let read = |sources: &tempfile::TempDir| {
        let source = |name: &str| sources.path().join(name).display().to_string();
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command
                .arg(format!("--bind={}:/tmp/e2e/home", source("home")))
                .arg(format!("--bind={}:/tmp/e2e/sub", source("home/sub")))
                .arg(format!("--bind={}:/tmp/e2e/again", source("home")))
                .arg(format!("--bind={}:/tmp/e2e/layer", source("lower")))
                .arg(format!("--bind={}:/tmp/e2e/layer", source("upper")))
                .arg(format!(
                    "--mount=type=bind,source={},target=/tmp/e2e/mounted",
                    source("staged")
                ))
                .arg(format!(
                    "--mount=type=bind,source={},target={outside}",
                    source("data")
                ));
        })
    };
    let (one, two) = assert_runs_equal(
        || (read(&first), read(&second)),
        "paired bind runs changed with the host mount table",
    );
    let one_text = std::str::from_utf8(&one).expect("mountinfo should be UTF-8");
    let two_text = std::str::from_utf8(&two).expect("mountinfo should be UTF-8");
    for (text, sources) in [(one_text, &first), (two_text, &second)] {
        // The sources' unique directory name, which any spelling of a source
        // path contains, whatever subvolume or mount it is reached through.
        let source = sources.path().file_name().unwrap().to_str().unwrap();
        assert!(
            !text.contains(source),
            "a bind's host source {source} reached the guest:\n{text}"
        );
        for target in targets {
            let rows = text
                .lines()
                .filter(|line| line.split(' ').nth(4) == Some(target))
                .collect::<Vec<_>>();
            assert!(
                !rows.is_empty(),
                "mountinfo has no row at {target}:\n{text}"
            );
            // No target is a host mountpoint (Hermit's private /tmp holds
            // only these binds, and the test made the other target), so every
            // row at a target is one of the binds.
            for row in &rows {
                assert_eq!(row.split(' ').nth(3), Some(target), "{row}");
            }
        }
        let layers = text
            .lines()
            .filter(|line| line.split(' ').nth(4) == Some("/tmp/e2e/layer"))
            .count();
        assert!(layers >= 2, "the covered bind's layer is missing:\n{text}");
    }
    assert_eq!(
        one_text, two_text,
        "mountinfo depends on the binds' host sources"
    );
}

/// A user bind rewrites only its own rows. Host /tmp may be the root of a
/// btrfs subvolume (`/tmpvol` on the development hosts), as other host mounts are;
/// binding it at a directory the test makes must not change the root of any
/// other row. The bind may add rows, but only the host mounts above its
/// target, which the guest's container mount table shows because they hold a
/// mount Hermit installed (https://github.com/rrnewton/hermit/issues/4213,
/// K3a); every row the guest sees without the bind keeps its root.
#[test]
fn a_user_bind_changes_no_other_rows_root() {
    let Some(_namespace) = private_mount_namespace("a_user_bind_changes_no_other_rows_root") else {
        return;
    };
    let _guard = hermit_run_lock();
    let target = mount_target_outside_tmp();
    let target = target.path().display().to_string();
    let below = format!("{target}/");
    // Every row's root, in order, per mountpoint, covered layers included,
    // outside the target (where the bind and the submounts it copies sit).
    let roots = |text: &str| {
        let mut roots = std::collections::BTreeMap::<String, Vec<String>>::new();
        for line in text.lines() {
            let fields = line.split(' ').collect::<Vec<_>>();
            if fields[4] != target && !fields[4].starts_with(&below) {
                roots
                    .entry(fields[4].to_owned())
                    .or_default()
                    .push(fields[3].to_owned());
            }
        }
        roots
    };
    let (plain, bound) = assert_runs_equal(
        || {
            let plain = read_procfs_with("/proc/self/mountinfo", None, |_| {});
            let bound = read_procfs_with("/proc/self/mountinfo", None, |command| {
                command.arg(format!("--mount=type=bind,source=/tmp,target={target}"));
            });
            (plain, bound)
        },
        "the bind comparison changed with the host mount table",
    );
    let plain = std::str::from_utf8(&plain).expect("mountinfo should be UTF-8");
    let bound = std::str::from_utf8(&bound).expect("mountinfo should be UTF-8");
    let (plain_roots, mut bound_roots) = (roots(plain), roots(bound));
    bound_roots.retain(|mountpoint, _| {
        plain_roots.contains_key(mountpoint) || {
            let above = format!("{}/", mountpoint.trim_end_matches('/'));
            assert!(
                target.starts_with(&above),
                "binding /tmp at {target} added a row at {mountpoint}, which is not above it:\n{bound}"
            );
            false
        }
    });
    assert_eq!(
        bound_roots, plain_roots,
        "binding /tmp at {target} changed another row:\n{bound}"
    );
    let row = bound
        .lines()
        .rfind(|line| line.split(' ').nth(4) == Some(target.as_str()))
        .unwrap_or_else(|| panic!("mountinfo has no row at {target}:\n{bound}"));
    assert_eq!(row.split(' ').nth(3), Some(target.as_str()), "{row}");
}

/// User mounts are installed in order, so an earlier one can change what a
/// later one's source names (review of the mountinfo bind change,
/// https://github.com/rrnewton/hermit/issues/4266). The first bind, whose
/// source is a symbolic link, covers a directory the test makes (`covered`);
/// the second binds `covered` at another (`copy`), which then mounts the
/// first bind's source, not the host's `covered`. Both show their targets as
/// roots and never the host source. A tmpfs then mounted at `covered` keeps
/// its own root, `/`, above the bind it covers.
#[test]
fn user_binds_show_their_targets_whatever_earlier_mounts_did() {
    let Some(_namespace) =
        private_mount_namespace("user_binds_show_their_targets_whatever_earlier_mounts_did")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let covered = mount_target_outside_tmp();
    let copy = mount_target_outside_tmp();
    let covered = covered.path().display().to_string();
    let copy = copy.path().display().to_string();
    let sources = tempfile::tempdir().expect("create bind sources");
    fs::create_dir_all(sources.path().join("real")).expect("create a link target");
    std::os::unix::fs::symlink("real", sources.path().join("link")).expect("create a link");
    let (plain, text) = assert_runs_equal(
        || {
            let plain = read_procfs_with("/proc/self/mountinfo", None, |_| {});
            let bound = read_procfs_with("/proc/self/mountinfo", None, |command| {
                command
                    .arg(format!(
                        "--mount=type=bind,source={},target={covered}",
                        sources.path().join("link").display()
                    ))
                    .arg(format!("--mount=type=bind,source={covered},target={copy}"))
                    .arg(format!("--mount=type=tmpfs,target={covered}"));
            });
            (plain, bound)
        },
        "the ordered binds changed with the host mount table",
    );
    let plain = std::str::from_utf8(&plain).expect("mountinfo should be UTF-8");
    let text = std::str::from_utf8(&text).expect("mountinfo should be UTF-8");
    // The host's own rows at those mountpoints, if any, keep their roots:
    // the binds only add layers above them.
    for target in [covered.as_str(), copy.as_str()] {
        let roots = |text: &str| {
            text.lines()
                .filter(|line| line.split(' ').nth(4) == Some(target))
                .map(|line| line.split(' ').nth(3).unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let (before, after) = (roots(plain), roots(text));
        assert!(
            after.starts_with(&before) && after.len() > before.len(),
            "the binds changed the host's rows at {target}: {before:?} became {after:?}"
        );
    }
    let name = sources.path().file_name().unwrap().to_str().unwrap();
    assert!(
        !text.contains(name),
        "a host source reached the guest:\n{text}"
    );
    // Above the host's rows: at `copy` the bind; at `covered` the bind,
    // then the tmpfs over it.
    for (target, added) in [
        (copy.as_str(), &[copy.as_str()][..]),
        (covered.as_str(), &[covered.as_str(), "/"][..]),
    ] {
        let roots = text
            .lines()
            .filter(|line| line.split(' ').nth(4) == Some(target))
            .map(|line| line.split(' ').nth(3).unwrap())
            .collect::<Vec<_>>();
        assert!(
            roots.ends_with(added),
            "the mounts at {target} show roots {roots:?}, not ending {added:?}:\n{text}"
        );
    }
}

#[test]
fn ordered_nested_user_mounts_preserve_linux_stacking() {
    let Some(_namespace) =
        private_mount_namespace("ordered_nested_user_mounts_preserve_linux_stacking")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let parent_source = tempfile::tempdir().expect("create parent mount source");
    let child_source = tempfile::tempdir().expect("create child mount source");
    fs::create_dir(parent_source.path().join("child")).expect("create covered child path");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command
                .arg(format!(
                    "--mount=type=bind,source={},target=/tmp/stack/child",
                    child_source.path().display()
                ))
                .arg(format!(
                    "--mount=type=bind,source={},target=/tmp/stack",
                    parent_source.path().display()
                ));
        })
    };
    let first = assert_runs_equal(read, "ordered nested mounts changed across runs");
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    // Each mount, the covered child included, shows its target as its root,
    // not its host source (https://github.com/rrnewton/hermit/issues/4266).
    for source in [&parent_source, &child_source] {
        let name = source.path().file_name().unwrap().to_str().unwrap();
        assert!(
            !text.contains(name),
            "a host source reached the guest:\n{text}"
        );
    }
    for target in ["/tmp/stack/child", "/tmp/stack"] {
        assert!(
            text.lines()
                .any(|line| line.split(' ').nth(4) == Some(target)),
            "mount stacking dropped {target}:\n{text}"
        );
    }
}

/// A user bind that does not replace /tmp (here one into it) leaves the
/// private /tmp, bound at /tmp after the user's mounts, showing its
/// deterministic root.
#[test]
fn a_user_bind_into_private_tmp_keeps_its_provenance() {
    let Some(_namespace) =
        private_mount_namespace("a_user_bind_into_private_tmp_keeps_its_provenance")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let source = tempfile::tempdir().expect("create user bind source");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!(
                "--mount=type=bind,source={},target=/tmp/user-bind",
                source.path().display()
            ));
        })
    };
    let first = assert_runs_equal(
        read,
        "a user bind into /tmp discarded the private /tmp provenance",
    );
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    assert!(
        text.lines().any(|line| {
            line.split(' ').nth(4) == Some("/tmp") && line.contains("/tmpvol/.hermit/tmp")
        }),
        "the active private /tmp row was not canonicalized beside a user bind:\n{text}"
    );
}

#[test]
fn user_var_mount_does_not_shadow_the_run_nscd_alias() {
    let Some(_namespace) =
        private_mount_namespace("user_var_mount_does_not_shadow_the_run_nscd_alias")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let user_var = tempfile::tempdir().expect("create user /var source");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!(
                "--mount=type=bind,source={},target=/var",
                user_var.path().display()
            ));
        })
    };
    let first = assert_runs_equal(read, "user /var mount changed across runs");
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    assert!(
        text.lines()
            .any(|line| line.split(' ').nth(4) == Some("/var")),
        "the user /var mount is absent:\n{text}"
    );
    if PathBuf::from("/var/run/nscd").is_dir()
        && fs::canonicalize("/var/run").ok() == fs::canonicalize("/run").ok()
    {
        assert!(
            text.lines().any(|line| {
                line.split(' ').nth(4) == Some("/run/nscd")
                    && line.contains("/tmpvol/.hermit/run/nscd")
            }),
            "a user /var mount incorrectly discarded the active /run/nscd hardening mount:\n{text}"
        );
    }
}

#[test]
fn ordered_var_then_nscd_mount_keeps_the_run_nscd_hardening_mount() {
    let Some(_namespace) =
        private_mount_namespace("ordered_var_then_nscd_mount_keeps_the_run_nscd_hardening_mount")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    if !PathBuf::from("/var/run/nscd").is_dir()
        || fs::canonicalize("/var/run").ok() != fs::canonicalize("/run").ok()
    {
        return;
    }

    let user_var = tempfile::tempdir().expect("create user /var source");
    fs::create_dir_all(user_var.path().join("run/nscd")).expect("create user /var nscd path");
    fs::write(user_var.path().join("run/nscd/from-var"), b"from-var\n").expect("write /var marker");
    let later_nscd = tempfile::tempdir().expect("create later nscd source");
    fs::write(later_nscd.path().join("from-later"), b"from-later\n").expect("write later marker");
    let build = tempfile::tempdir().expect("create guest build directory");
    let guest = build.path().join("mount-nscd-order");
    compile_c(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli must be inside the repository")
            .join("tests/c/mount_nscd_order.c"),
        &guest,
    );

    let run = || {
        let mut command = Command::new(hermit_test::hermit_binary());
        command
            .args([
                "--log=error",
                "run",
                "--base-env=minimal",
                // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
                "--no-virtualize-cpuid",
                "--cpu-profile=x86-64-v2",
                "--max-timeslice=disabled",
                "--tmp=/tmp",
            ])
            .arg(format!(
                "--mount=type=bind,source={},target=/var",
                user_var.path().display()
            ))
            .arg(format!(
                "--mount=type=bind,source={},target=/var/run/nscd",
                later_nscd.path().display()
            ))
            .arg("--")
            .arg(&guest);
        hermit_test::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        let output = hermit_test::hermit_output(&rendered, &mut command);
        assert!(
            output.status.success(),
            "ordered mount run failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let first = assert_runs_equal(
        run,
        "ordered /var then /var/run/nscd mounts changed across runs",
    );
    let text = std::str::from_utf8(&first).expect("guest output should be UTF-8");
    assert!(
        text.starts_with("from-later\n"),
        "later user mount was absent: {text}"
    );
    assert!(
        text.lines().any(|line| {
            line.split(' ').nth(4) == Some("/run/nscd") && line.contains("/tmpvol/.hermit/run/nscd")
        }),
        "ordered user mounts incorrectly removed the /run/nscd hardening mount:\n{text}"
    );
}

#[test]
fn user_run_mount_shadows_the_run_nscd_identity_mount() {
    let Some(_namespace) =
        private_mount_namespace("user_run_mount_shadows_the_run_nscd_identity_mount")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let user_run = tempfile::tempdir().expect("create user /run source");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!(
                "--mount=type=bind,source={},target=/run",
                user_run.path().display()
            ));
        })
    };
    let first = assert_runs_equal(read, "user /run mount changed across runs");
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    assert!(
        text.lines()
            .any(|line| line.split(' ').nth(4) == Some("/run")),
        "the user /run mount is absent:\n{text}"
    );
    assert!(
        !text.lines().any(|line| {
            line.split(' ').nth(4) == Some("/run/nscd") && line.contains("/tmpvol/.hermit/run/nscd")
        }),
        "the identity-hardening nscd mount survived a later /run mount:\n{text}"
    );
}

fn assert_mountinfo_target_under_private_tmp_is_stable(
    option: impl Fn(&mut Command) + Copy,
    target: &str,
) {
    let read = || read_procfs_with("/proc/self/mountinfo", None, option);
    let first = assert_runs_equal(
        read,
        &format!("mountinfo changed across runs for user target {target}"),
    );
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    let rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some(target))
        .collect::<Vec<_>>();
    assert!(
        !rows.is_empty(),
        "missing canonical mountpoint row for {target}: {text}"
    );
    assert!(
        rows.iter()
            .all(|row| !row.split(' ').nth(3).unwrap().contains("/.tmp")),
        "a mount under the proven private /tmp retained a random backing root: {rows:?}"
    );
}

#[test]
fn user_mount_under_private_tmp_has_a_stable_guest_mountpoint() {
    let Some(_namespace) =
        private_mount_namespace("user_mount_under_private_tmp_has_a_stable_guest_mountpoint")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let option = |command: &mut Command| {
        command.arg("--mount=type=bind,source=/etc/hostname,target=/tmp/user-mount");
    };
    assert_mountinfo_target_under_private_tmp_is_stable(option, "/tmp/user-mount");
}

#[test]
fn user_bind_under_private_tmp_has_a_stable_guest_mountpoint() {
    let Some(_namespace) =
        private_mount_namespace("user_bind_under_private_tmp_has_a_stable_guest_mountpoint")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let option = |command: &mut Command| {
        command.arg("--bind=/etc/hostname:/tmp/user-bind");
    };
    let first = assert_runs_equal(
        || read_procfs_with("/proc/self/mountinfo", None, option),
        "bind mountinfo changed across runs",
    );
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    let rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/tmp/user-bind"))
        .collect::<Vec<_>>();
    assert!(!rows.is_empty(), "missing canonical bind row: {text}");
    assert!(
        rows.iter()
            .all(|row| !row.split(' ').nth(3).unwrap().contains("/.tmp")),
        "a bind under the proven private /tmp retained a random backing root: {rows:?}"
    );
}

/// A general `--bind` at `/etc/group` replaces Hermit's identity mount
/// there, exactly as the same `--mount` does
/// (`proc_self_mountinfo_shows_a_user_mount_at_its_target_not_as_hermit_owned`):
/// the row is the user's bind, at its target, not Hermit-owned and not
/// the private provenance. (Before general binds, a bind outside /tmp
/// was ignored and this test asserted the private provenance survived.)
#[test]
fn a_general_bind_outside_tmp_replaces_private_mount_provenance() {
    let Some(_namespace) =
        private_mount_namespace("a_general_bind_outside_tmp_replaces_private_mount_provenance")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let user_source = tempfile::NamedTempFile::new().expect("general bind source");
    let read = || {
        read_procfs_with("/proc/self/mountinfo", None, |command| {
            command.arg(format!(
                "--bind={}:{}",
                user_source.path().display(),
                "/etc/group"
            ));
        })
    };
    let first = assert_runs_equal(
        read,
        "general outside-/tmp bind destabilized mount provenance",
    );
    let text = std::str::from_utf8(&first).expect("mountinfo should be UTF-8");
    let group_rows = text
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/etc/group"))
        .collect::<Vec<_>>();
    assert!(!group_rows.is_empty(), "mountinfo must contain /etc/group");
    assert!(
        group_rows
            .iter()
            .all(|row| !row.contains("/tmpvol/.hermit/etc/group")),
        "a user bind at /etc/group must replace the private provenance: {group_rows:?}"
    );
    let top = group_rows.last().unwrap();
    assert_eq!(
        top.split(' ').nth(3),
        Some("/etc/group"),
        "the user bind's root is not its target: {top}"
    );
}

fn fdinfo_and_mountinfo_ids() -> (u64, u64, u64, u64) {
    let script = "exec 3</; exec 4</proc; \
                  printf '__ROOT_FD__ '; sed -n 's/^mnt_id:[[:space:]]*//p' /proc/self/fdinfo/3; \
                  printf '__PROC_FD__ '; sed -n 's/^mnt_id:[[:space:]]*//p' /proc/self/fdinfo/4; \
                  cat /proc/self/mountinfo";
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
        "--",
        "/bin/sh",
        "-c",
        script,
    ]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "fdinfo/mountinfo probe failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let text = std::str::from_utf8(&output.stdout).expect("probe output should be UTF-8");
    let tagged = |prefix: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("missing {prefix} in:\n{text}"))
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("invalid {prefix}: {error}"))
    };
    let top_mount = |target: &str| {
        text.lines()
            .filter_map(|line| {
                let fields = line.split(' ').collect::<Vec<_>>();
                (fields.get(4) == Some(&target)).then(|| {
                    fields[0]
                        .parse::<u64>()
                        .expect("mountinfo ID should be decimal")
                })
            })
            .next_back()
            .unwrap_or_else(|| panic!("missing mountinfo target {target} in:\n{text}"))
    };
    (
        tagged("__ROOT_FD__ "),
        tagged("__PROC_FD__ "),
        top_mount("/"),
        top_mount("/proc"),
    )
}

#[test]
fn fdinfo_mount_ids_match_mountinfo_without_aliasing() {
    let _guard = hermit_run_lock();
    let first = assert_runs_equal(
        fdinfo_and_mountinfo_ids,
        "fdinfo/mountinfo identities changed across runs",
    );
    assert_eq!(first.0, first.2, "root fdinfo disagreed with mountinfo");
    assert_eq!(first.1, first.3, "proc fdinfo disagreed with mountinfo");
    assert_ne!(first.0, first.1, "distinct mounts collapsed to one mnt_id");
}

/// The chroot case both wrappers below re-run by name. One string drives
/// both exact filters, the inner marker and the `ran:` line each wrapper
/// requires, so renaming the function without this string fails both
/// cases rather than passing either vacuously.
const CHROOT_MOUNTINFO_CASE: &str = "chroot_mountinfo_subset_keeps_fdinfo_identity_consistent";

/// Require the proof that [`CHROOT_MOUNTINFO_CASE`] ran to its assertions.
///
/// Libtest exits 0 when an exact filter matches nothing, and the runner's
/// logfile guard covers only the wrapper it started, so exit 0 alone
/// doesn't prove an inner case ran. The case prints this marker only
/// after its assertions, and its outer half prints it again once it has
/// required the inner one, which is what lets the read-only wrapper see
/// through the process between them. A line at the end is the right shape
/// here, unlike [`RanMarker`]: this body has no premise return, since the
/// runner gates both cases on a writable procfs and requires them in
/// their RE sibling. No guest can forge the marker, because the compiler
/// and Hermit both capture their output and the body prints none of it.
fn assert_chroot_case_ran(stdout: &[u8], stderr: &[u8]) {
    assert!(
        String::from_utf8_lossy(stdout)
            .lines()
            .any(|line| line == format!("ran: {CHROOT_MOUNTINFO_CASE}")),
        "the inner {CHROOT_MOUNTINFO_CASE} case didn't run:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
}

#[test]
fn chroot_mountinfo_subset_keeps_fdinfo_identity_consistent_with_readonly_proc() {
    // The lock belongs here as well as inside, as in
    // `private_mount_namespace`: it's process-local, so without this a
    // plain multi-threaded run of the binary would put the inner case's
    // Hermit run beside other cases'.
    let _guard = hermit_run_lock();
    let mut command = Command::new(std::env::current_exe().expect("find test binary"));
    command
        .args(["--exact", CHROOT_MOUNTINFO_CASE, "--nocapture"])
        .env(FORCE_READONLY_PROC_ENV, "1");
    // SAFETY: Only this child's descendants inherit the filter; installation
    // uses async-signal-safe syscalls before exec.
    unsafe {
        command.pre_exec(readonly_proc::deny_writable_mounts);
    }
    let output = command
        .output()
        .expect("run chroot mountinfo test with writable mounts denied");
    assert!(
        output.status.success(),
        "chroot mountinfo test failed with writable mounts denied:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_chroot_case_ran(&output.stdout, &output.stderr);
}

#[test]
fn chroot_mountinfo_subset_keeps_fdinfo_identity_consistent() {
    const INNER: &str = "HERMIT_CHROOT_MOUNTINFO_SUBSET_INNER";
    let inner = std::env::var_os(INNER);
    if let Some(inner) = &inner {
        assert_eq!(
            inner.to_str(),
            Some(CHROOT_MOUNTINFO_CASE),
            "{INNER} names another case, so this process isn't the re-run it claims to be"
        );
    }
    if inner.is_none() {
        let _guard = hermit_run_lock();
        let mut command = ReverieCommand::new(std::env::current_exe().expect("find test binary"));
        command
            .args(["--exact", CHROOT_MOUNTINFO_CASE, "--nocapture"])
            .env(INNER, CHROOT_MOUNTINFO_CASE)
            .map_root()
            .unshare(Namespace::MOUNT | Namespace::PID)
            .mount(Mount::proc().allow_readonly_fallback());
        let output = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build chroot namespace test runtime")
            .block_on(command.output())
            .expect("launch chroot namespace test");
        assert_eq!(
            output.status,
            reverie::process::ExitStatus::Exited(0),
            "chroot mountinfo test failed in its private namespace:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_chroot_case_ran(&output.stdout, &output.stderr);
        // The inner output stops here, so this half repeats the marker it
        // just required. That's what lets the read-only wrapper, one
        // process further out, require the same proof.
        println!("\nran: {CHROOT_MOUNTINFO_CASE}");
        return;
    }

    let _guard = hermit_run_lock();
    if std::env::var_os(FORCE_READONLY_PROC_ENV).is_some() {
        readonly_proc::assert_readonly_proc(
            &fs::read_to_string("/proc/mounts").expect("read restricted namespace mounts"),
            &fs::read_to_string("/proc/self/status").expect("read restricted namespace status"),
            1,
        );
    }
    let root = tempfile::tempdir().expect("create chroot");
    let build = tempfile::tempdir().expect("create guest build directory");
    let controller_program = build.path().join("chroot-mountinfo-fdinfo");
    compile_freestanding_c(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("hermit-cli must be inside the repository")
            .join("tests/c/chroot_mountinfo_fdinfo.c"),
        &controller_program,
    );

    // TracerBuilder validates the host pathname before entering the chroot,
    // while exec resolves that same absolute pathname inside the chroot.
    let relative_program = controller_program
        .strip_prefix("/")
        .expect("temporary guest path should be absolute");
    let chroot_program = root.path().join(relative_program);
    fs::create_dir_all(chroot_program.parent().expect("guest must have a parent"))
        .expect("create chroot guest parent");
    fs::copy(&controller_program, &chroot_program).expect("copy guest into chroot");

    let proc_target = root.path().join("proc");
    fs::create_dir(&proc_target).expect("create chroot proc mountpoint");
    mount(
        Some("proc"),
        &proc_target,
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )
    .or_else(|error| match error {
        // Mount::mount is private to Reverie. This fixture must mount in its
        // current namespace before capturing identities, so mirror its opt-in
        // policy here: retry only a denied fresh proc mount, read-only.
        nix::errno::Errno::EPERM => mount(
            Some("proc"),
            &proc_target,
            Some("proc"),
            MsFlags::MS_RDONLY,
            None::<&str>,
        ),
        error => Err(error),
    })
    .expect("mount procfs inside chroot");

    let captured_mount_ids =
        hermit::capture_mountinfo_identity_order().expect("capture producer mount identity order");
    let producer_rows = fs::read_to_string("/proc/self/mountinfo")
        .expect("read producer mountinfo")
        .lines()
        .map(|row| {
            let fields = row.split(' ').collect::<Vec<_>>();
            let id = |index: usize| -> u64 {
                fields[index]
                    .parse()
                    .expect("producer mountinfo ID should be decimal")
            };
            (id(0), id(1), fields[4].to_owned())
        })
        .collect::<Vec<_>>();
    let raw_proc_mount_id = producer_rows
        .iter()
        .find_map(|(raw, _, mountpoint)| {
            (Some(mountpoint.as_str()) == proc_target.to_str()).then_some(*raw)
        })
        .expect("find chroot proc mount in producer mountinfo");
    // Detcore numbers mount IDs in the order the guest first observes them.
    // The guest reads mountinfo before fdinfo, and its chroot view lists only
    // the mounts under the chroot, so that first view numbers its rows in row
    // order and then their outside parents. This oracle deliberately ignores
    // the captured namespace order: the guest cannot see it, so it must not
    // decide any number. Rows outside the chroot get no number.
    let chroot_prefix = format!("{}/", root.path().to_str().expect("UTF-8 chroot path"));
    let expected_proc_mount_id = producer_rows
        .iter()
        .filter(|(_, _, mountpoint)| mountpoint.starts_with(&chroot_prefix))
        .position(|(raw, _, _)| *raw == raw_proc_mount_id)
        .map(|index| index as u64 + 1)
        .expect("proc mount must be a row of the chroot view");

    // The subject is mount identity, not preemption: the guest is a single
    // sequential reader of mountinfo and fdinfo. Request no PMU timeslice
    // explicitly. Unlike `hermit run`, the library API does not downgrade the
    // default timeslice when perf_event_open is unavailable, so leaving the
    // default would make this test depend on the host having a usable PMU.
    let config = hermit::DetConfig {
        mountinfo_mount_ids: captured_mount_ids,
        mountinfo_mount_ids_captured: true,
        max_timeslice: None,
        ..Default::default()
    };
    // Launched from the test's own thread: on ptrace the launch functions run
    // the session on their tracer thread
    // (https://github.com/rrnewton/hermit/issues/4389).
    let mut command = ReverieCommand::new(&controller_program);
    command.chroot(root.path()).current_dir("/");
    let output = hermit::run_with_output(command, config, false, &None);
    umount(&proc_target).expect("unmount chroot procfs");
    let output = output.expect("run chroot guest");
    assert_eq!(
        output.status,
        reverie::process::ExitStatus::Exited(0),
        "chroot guest failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let text = std::str::from_utf8(&output.stdout).expect("procfs output should be UTF-8");
    let (mountinfo, fdinfo) = text
        .strip_prefix("__MOUNTINFO__\n")
        .and_then(|text| text.split_once("__FDINFO__\n"))
        .expect("guest output must separate mountinfo and fdinfo");
    let visible_proc_mount_id = mountinfo
        .lines()
        .find_map(|row| {
            let fields = row.split(' ').collect::<Vec<_>>();
            (fields.get(4) == Some(&"/proc")).then(|| {
                fields[0]
                    .parse::<u64>()
                    .expect("mountinfo ID should be decimal")
            })
        })
        .expect("chroot mountinfo must expose /proc");
    let fdinfo_mount_id = detcore_model::procfs::parse_fdinfo_mount_id(fdinfo.as_bytes())
        .expect("fdinfo must contain one numeric mnt_id");
    assert_eq!(visible_proc_mount_id, expected_proc_mount_id);
    assert_eq!(fdinfo_mount_id, expected_proc_mount_id);
    // The whole first view is numbered from its own text: rows 1..=n in row
    // order, then each outside parent in first-appearance order.
    let visible_rows = mountinfo
        .lines()
        .map(|row| {
            let mut fields = row.split(' ').map(|field| {
                field
                    .parse::<u64>()
                    .expect("mountinfo ID should be decimal")
            });
            (fields.next().unwrap(), fields.next().unwrap())
        })
        .collect::<Vec<_>>();
    let row_ids = visible_rows.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    assert_eq!(
        row_ids,
        (1..=visible_rows.len() as u64).collect::<Vec<_>>(),
        "chroot mountinfo rows must be numbered in row order:\n{mountinfo}"
    );
    let mut outside_parents = Vec::new();
    for (_, parent) in &visible_rows {
        if !row_ids.contains(parent) && !outside_parents.contains(parent) {
            outside_parents.push(*parent);
        }
    }
    assert_eq!(
        outside_parents,
        (visible_rows.len() as u64 + 1..=(visible_rows.len() + outside_parents.len()) as u64)
            .collect::<Vec<_>>(),
        "outside parents must be numbered after the rows, in first-appearance order:\n{mountinfo}"
    );
    assert!(
        !mountinfo.contains(root.path().to_str().expect("UTF-8 chroot path")),
        "chroot mountinfo leaked the host-side chroot path:\n{mountinfo}"
    );
    // On a line of its own, after libtest's `test <name> ... `.
    println!("\nran: {CHROOT_MOUNTINFO_CASE}");
}

fn redirected_regular_stdio_fdinfo() -> Vec<u8> {
    let mut input = tempfile::NamedTempFile::new().expect("redirected stdin file");
    writeln!(input, "unused input").expect("populate redirected stdin");
    let output = tempfile::NamedTempFile::new().expect("redirected stdout file");

    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
        "--",
        "/bin/cat",
        "/proc/self/fdinfo/0",
        "/proc/self/fdinfo/1",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    command
        .stdin(Stdio::from(
            input.reopen().expect("reopen redirected stdin"),
        ))
        .stdout(Stdio::from(
            output.reopen().expect("reopen redirected stdout"),
        ));
    let rendered = format!("{command:?}");
    let result = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        result.status.success(),
        "redirected stdio fdinfo failed: {rendered}\nstatus: {}\nstderr:\n{}",
        result.status,
        String::from_utf8_lossy(&result.stderr),
    );
    let contents = fs::read(output.path()).expect("read redirected fdinfo output");
    assert_eq!(
        contents
            .split(|byte| *byte == b'\n')
            .filter(|line| line.starts_with(b"mnt_id:"))
            .count(),
        2,
        "both redirected stdin and stdout must retain fdinfo mount identities"
    );
    contents
}

fn compile_fdinfo_mount_classes_guest() -> PathBuf {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository")
        .to_path_buf();
    let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("proc-fdinfo-mount-classes-{}", std::process::id()));
    let compile = Command::new("cc")
        .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(repository.join("tests/c/proc_fdinfo_mount_classes.c"))
        .arg("-o")
        .arg(&output)
        .output()
        .expect("compile fdinfo mount-class guest");
    assert!(
        compile.status.success(),
        "failed to compile fdinfo mount-class guest:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    output
}

fn fdinfo_mount_classes_with_stdio(guest: &PathBuf, regular_stdin_and_stderr: bool) -> Vec<u8> {
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
        "--tmp=/tmp",
        "--",
    ]);
    command.arg(guest);
    hermit_test::configure_guest_execution(&mut command);
    if regular_stdin_and_stderr {
        let stdin = tempfile::NamedTempFile::new().expect("create regular stdin");
        let stderr_file = tempfile::NamedTempFile::new().expect("create regular stderr");
        command.stdin(Stdio::from(stdin.reopen().expect("reopen regular stdin")));
        command.stderr(Stdio::from(
            stderr_file.reopen().expect("reopen regular stderr"),
        ));
    }
    let output = hermit_test::hermit_output(&format!("{command:?}"), &mut command);
    assert!(
        output.status.success(),
        "fdinfo mount-class guest failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn guest_pipe_socket_and_anon_fdinfo_ignore_hermit_stdio_shape() {
    let _guard = hermit_run_lock();
    let guest = compile_fdinfo_mount_classes_guest();
    let pair = assert_runs_equal(
        || {
            (
                fdinfo_mount_classes_with_stdio(&guest, false),
                fdinfo_mount_classes_with_stdio(&guest, true),
            )
        },
        "fdinfo class outputs changed across repeated stdio-shape pairs",
    );
    let (piped, regular) = pair;
    assert_eq!(
        piped, regular,
        "guest fdinfo changed with Hermit stdio shape"
    );
    let text = std::str::from_utf8(&piped).expect("fdinfo output should be UTF-8");
    for label in ["[pipe]", "[socket]", "[eventfd]", "[mount-namespace]"] {
        assert!(text.contains(label), "missing {label} in:\n{text}");
    }
    // SAFETY: pidfd_open has no pointer arguments. On a kernel that supports
    // it, the returned descriptor is owned here and closed immediately.
    let host_pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id(), 0) };
    if host_pidfd >= 0 {
        // SAFETY: host_pidfd is a live descriptor returned by pidfd_open above.
        unsafe { libc::close(host_pidfd as i32) };
        assert!(
            text.contains("[pidfd]"),
            "the host supports pidfd_open but the guest omitted pidfs coverage:\n{text}"
        );
    }
    let mount_ids = text
        .lines()
        .filter_map(|line| line.strip_prefix("mnt_id:"))
        .map(|value| value.trim().parse::<u64>().expect("decimal mnt_id"))
        .collect::<Vec<_>>();
    let expected = if text.contains("[pidfd]") { 5 } else { 4 };
    assert_eq!(
        mount_ids.len(),
        expected,
        "each descriptor must retain one mnt_id field:\n{text}"
    );
    assert_eq!(
        mount_ids.iter().copied().collect::<BTreeSet<_>>().len(),
        expected,
        "pipefs, sockfs, anon_inodefs, nsfs, and pidfs must remain distinct:\n{text}"
    );
    assert!(
        text.contains("flags:"),
        "fdinfo flags were dropped:\n{text}"
    );
    assert!(
        text.contains("scm_fds:"),
        "socket fdinfo fields were dropped:\n{text}"
    );
    assert!(
        text.contains("eventfd-count:"),
        "eventfd fields were dropped:\n{text}"
    );
}

fn mount_namespace_fdinfo(no_namespace: bool) -> Vec<u8> {
    let mut command = Command::new(hermit_test::hermit_binary());
    command.args([
        "--log=error",
        "run",
        "--base-env=minimal",
        // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
        "--no-virtualize-cpuid",
        "--cpu-profile=x86-64-v2",
        "--max-timeslice=disabled",
    ]);
    if no_namespace {
        command.arg("--no-namespace");
    }
    command.args([
        "--",
        "/bin/sh",
        "-c",
        "exec 3</proc/self/ns/mnt; cat /proc/self/fdinfo/3",
    ]);
    hermit_test::configure_guest_execution(&mut command);
    let rendered = format!("{command:?}");
    let output = hermit_test::hermit_output(&rendered, &mut command);
    assert!(
        output.status.success(),
        "mount namespace fdinfo failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        detcore_model::procfs::parse_fdinfo_mount_id(&output.stdout).is_some(),
        "mount namespace fdinfo omitted a valid mnt_id: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    output.stdout
}

#[test]
fn mount_namespace_fdinfo_is_stable_with_and_without_namespace_setup() {
    let _guard = hermit_run_lock();
    for no_namespace in [false, true] {
        assert_runs_equal(
            || mount_namespace_fdinfo(no_namespace),
            &format!("nsfs fdinfo changed across runs when no_namespace={no_namespace}"),
        );
    }
}

#[test]
fn no_namespace_mountinfo_and_fdinfo_share_one_mount_identity_map() {
    let Some(_namespace) =
        private_mount_namespace("no_namespace_mountinfo_and_fdinfo_share_one_mount_identity_map")
    else {
        return;
    };
    let _guard = hermit_run_lock();
    let run = || {
        let mut command = Command::new(hermit_test::hermit_binary());
        command.args([
            "--log=error",
            "run",
            "--base-env=minimal",
            // x86-64-v2 beside --no-virtualize-cpuid: see read_procfs_with.
            "--no-virtualize-cpuid",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=disabled",
            "--no-namespace",
            "--",
            "/bin/sh",
            "-c",
            "exec 3</bin/sh; cat /proc/self/mountinfo; printf '__FDINFO__\\n'; cat /proc/self/fdinfo/3",
        ]);
        hermit_test::configure_guest_execution(&mut command);
        let rendered = format!("{command:?}");
        let output = hermit_test::hermit_output(&rendered, &mut command);
        assert!(
            output.status.success(),
            "no-namespace mountinfo/fdinfo read failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output.stdout
    };
    let output = assert_runs_equal(
        run,
        "no-namespace mountinfo/fdinfo identities changed across runs",
    );
    let text = std::str::from_utf8(&output).expect("procfs output should be UTF-8");
    let (mountinfo, fdinfo) = text
        .split_once("__FDINFO__\n")
        .expect("guest output must separate mountinfo and fdinfo");
    let fdinfo_mount_id = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:\t"))
        .expect("namespace fdinfo must contain mnt_id");
    assert!(
        mountinfo.lines().any(|line| {
            line.split_once(' ')
                .is_some_and(|(mount_id, _)| mount_id == fdinfo_mount_id)
        }),
        "no-namespace fdinfo mnt_id {fdinfo_mount_id} is absent from mountinfo:\n{text}"
    );
}

#[test]
fn redirected_regular_stdin_and_stdout_fdinfo_are_stable() {
    let _guard = hermit_run_lock();
    assert_runs_equal(
        redirected_regular_stdio_fdinfo,
        "redirected regular stdio fdinfo changed across runs",
    );
}

#[test]
fn proc_random_uuid_is_deterministic() {
    assert_deterministic("/proc/sys/kernel/random/uuid", |contents| {
        let uuid = contents
            .strip_suffix(b"\n")
            .expect("random UUID should end with a newline");
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid[14], b'4');
        assert!(matches!(uuid[19], b'8' | b'9' | b'a' | b'b'));
        for (index, byte) in uuid.iter().copied().enumerate() {
            if matches!(index, 8 | 13 | 18 | 23) {
                assert_eq!(byte, b'-');
            } else {
                assert!(byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
            }
        }
    });
}

/// The guest sees an empty module table, whatever the host has loaded
/// (https://github.com/rrnewton/hermit/issues/3815). `assert_deterministic`
/// refuses empty output, so this reads the file itself.
#[test]
fn proc_modules_are_deterministic() {
    let _guard = hermit_run_lock();
    for run in 1..=RUNS {
        let contents = read_procfs_at_epoch("/proc/modules", None);
        assert!(
            contents.is_empty(),
            "run {run}: /proc/modules published host modules:\n{}",
            String::from_utf8_lossy(&contents)
        );
    }
}

/// There is no NUMA node accounting to read: the kernel Hermit presents
/// is built without NUMA, so the node directory itself — and every file
/// below it, by either spelling — does not exist for the guest, whatever
/// the host's sysfs holds.
#[test]
fn sysfs_numa_accounting_is_deterministic() {
    assert_absent("/sys/devices/system/node/node0/numastat");
    assert_absent("/sys/devices/system/node/node0/meminfo");
    assert_absent("/sys/devices/system/node");
    assert_absent("/sys/bus/node/devices/node0/numastat");
}

#[test]
fn sysfs_hwmon_input_is_deterministic_when_available() {
    let Some(path) = first_hwmon_input() else {
        return;
    };
    let path = path.to_str().expect("hwmon path should be UTF-8");
    assert_deterministic(path, |contents| assert_eq!(contents, b"0\n"));
}
