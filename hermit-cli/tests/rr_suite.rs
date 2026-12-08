/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Runs rr's focused syscall edge-case test programs under `hermit run`.
//!
//! This ports the fbsource `RR_TEST_TARGETS` set (see
//! `hermetic_infra/common/wrap_test_suite.bzl`), which wraps the upstream
//! [rr](https://github.com/rr-debugger/rr) `src/test/*.c` programs and runs each
//! under Hermit in strict (deterministic) mode, asserting the expected exit
//! code. The rr sources come from the pinned `third-party/rr` git submodule;
//! initialize it with:
//!
//! ```text
//! git submodule update --init third-party/rr
//! ```
//!
//! Each test compiles its rr `.c` program (rr's test harness needs a couple of
//! generated syscall-enum headers, produced here by rr's `generate_syscalls.py`)
//! and runs it as:
//!
//! ```text
//! hermit run --base-env=minimal --max-timeslice=80000000 -- <program> [args]
//! ```
//!
//! The programs are ptrace-heavy and rely on PMU branch counters plus working
//! user/mount namespaces. Validation runs every one that is not `#[ignore]`d,
//! in the pinned root (test.rr_suite_contract):
//!
//! ```text
//! cargo test -p hermit-run --test rr_suite
//! ```
//!
//! An `#[ignore]` names why its program cannot pass under Hermit today: a
//! refusal by design that an E2E cell already covers, or a gap tracked in
//! https://github.com/rrnewton/hermit/issues/4257. Upstream programs left out
//! of this list are tracked in `docs/rr-test-suite.md`.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

static HERMIT_RUN_LOCK: Mutex<()> = Mutex::new(());
static GENERATED_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Per-test wall-clock cap (argument to `timeout(1)`).
const RR_TEST_TIMEOUT: &str = "120s";

/// Grace period before `timeout(1)` escalates from SIGTERM to SIGKILL.
const RR_TEST_KILL_AFTER: &str = "10s";

/// rr's test harness includes these generated headers (guarded by target arch).
const GENERATED_HEADERS: [&str; 3] = [
    "SyscallEnumsForTestsX64.generated",
    "SyscallEnumsForTestsX86.generated",
    "SyscallEnumsForTestsGeneric.generated",
];

fn command_output(mut command: Command, label: &str) -> Output {
    let rendered = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to start {label}: {rendered}: {error}"));
    assert!(
        output.status.success(),
        "{label} failed: {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn hermit_run_lock() -> MutexGuard<'static, ()> {
    HERMIT_RUN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn repository() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("hermit-cli should be inside the repository")
}

fn rr_root() -> PathBuf {
    repository().join("third-party/rr")
}

/// A directory under `CARGO_TARGET_TMPDIR` that only this test process writes.
/// Nextest runs each test in its own process, several at once, so headers and
/// workloads written to a directory shared by every process could be read
/// half-written by another test's compiler.
fn process_build_root(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(name)
        .join("build")
        .join(std::process::id().to_string())
}

/// Generates rr's syscall-enum headers once per test process and returns the
/// directory holding them (added to the include path when compiling each test
/// program).
fn generated_dir() -> &'static Path {
    GENERATED_DIR.get_or_init(|| {
        let rr = rr_root();
        assert!(
            rr.join("src/test/util.h").is_file(),
            "rr submodule not initialized at {}; run: git submodule update --init third-party/rr",
            rr.display()
        );
        let out = process_build_root("rr-generated");
        fs::create_dir_all(&out).expect("failed to create rr generated-header directory");
        let generator = rr.join("src/generate_syscalls.py");
        for header in GENERATED_HEADERS {
            let mut command = Command::new("python3");
            command.arg(&generator).arg(out.join(header));
            command_output(command, &format!("generate rr header {header}"));
        }
        out
    })
}

/// Compiles the rr `src/test/<basename>.c` program (matching rr's own
/// `RR_TEST_FLAGS`) and returns the resulting binary path.
fn compile_test(basename: &str) -> PathBuf {
    let rr = rr_root();
    let generated = generated_dir();
    let build_root = process_build_root("rr-workloads");
    fs::create_dir_all(&build_root).expect("failed to create rr workload directory");
    let binary = build_root.join(basename);
    // Always rebuild so cached target directories cannot preserve a binary
    // after any input changes.
    let mut command = Command::new("cc");
    command
        .args([
            "-D_FILE_OFFSET_BITS=64",
            "-pthread",
            "-std=gnu11",
            "-g3",
            "-O0",
            "-Wno-error",
        ])
        .arg("-I")
        .arg(rr.join("src/test"))
        .arg("-I")
        .arg(rr.join("src/preload"))
        .arg("-I")
        .arg(rr.join("include"))
        .arg("-I")
        .arg(generated)
        .arg(rr.join("src/test").join(format!("{basename}.c")))
        .arg("-o")
        .arg(&binary)
        .args(["-ldl", "-lrt"]);
    command_output(command, &format!("compile rr test {basename}"));
    binary
}

fn fresh_scratch_dir(basename: &str) -> tempfile::TempDir {
    // Use target/ rather than /tmp because Hermit isolates the guest's /tmp.
    let scratch_root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rr-scratch");
    fs::create_dir_all(&scratch_root).expect("failed to create rr scratch root");
    tempfile::Builder::new()
        .prefix(&format!("{basename}-"))
        .tempdir_in(&scratch_root)
        .expect("failed to create fresh rr scratch directory")
}

#[test]
fn rr_scratch_directories_are_fresh_and_cleaned() {
    let first = fresh_scratch_dir("scratch-regression");
    let first_path = first.path().to_owned();
    fs::write(first.path().join("dummy.txt"), "stale").expect("failed to dirty first scratch");

    let second = fresh_scratch_dir("scratch-regression");
    let second_path = second.path().to_owned();
    assert_ne!(first_path, second_path);
    assert!(!second.path().join("dummy.txt").exists());

    first.close().expect("failed to clean first rr scratch");
    second.close().expect("failed to clean second rr scratch");
    assert!(!first_path.exists());
    assert!(!second_path.exists());
}

/// Keeps the host's core dumps out of a test's guests: the child sets its real
/// RLIMIT_CORE to 1 (or a lower hard limit) before exec, and timeout, Hermit
/// and every guest inherit it. A guest that dies by a core-dumping signal
/// (an rr test's failed test_assert aborts) otherwise waits, before its exit
/// stop, for the kernel to dump it to the host's core_pattern; where that is a
/// pipe to a core-dump helper process the wait is the
/// helper's, outside the test's control, and Hermit waits on the guest. A limit
/// of 1, not 0, because a core_pattern pipe ignores every other limit
/// (fs/coredump.c do_coredump: 1 aborts the dump). Guests do not see it:
/// Detcore keeps RLIMIT_CORE as virtual state (detcore/src/syscalls/sysinfo.rs).
/// Hermit's --fatal-core-dir is the capture path for a test that wants a core.
fn no_host_core_dumps(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: getrlimit and setrlimit on a stack value allocate nothing and are
    // async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_CORE, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let one = limit.rlim_max.min(1);
            let limit = libc::rlimit {
                rlim_cur: one,
                rlim_max: one,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Compiles and runs one rr test program under Hermit, asserting `expected_exit`.
fn run_rr_test(basename: &str, expected_exit: i32, args: &[&str], success_marker: Option<&str>) {
    run_rr_test_logged(basename, expected_exit, args, success_marker, None);
}

/// [`run_rr_test`], with `--log info` where `required_log` names an INFO
/// record the run must emit (on standard error): the evidence that a path of
/// the program ran which its own output does not tell apart from another.
fn run_rr_test_logged(
    basename: &str,
    expected_exit: i32,
    args: &[&str],
    success_marker: Option<&str>,
    required_log: Option<&str>,
) {
    let binary = compile_test(basename);

    let _guard = hermit_run_lock();
    // Every program runs under the PMU timer, so a busy host can deliver its
    // interrupt late enough that Hermit refuses the run (exit 122,
    // cause=skid-overshoot). That measures the host, not the guest, so such an
    // attempt runs again, in a fresh scratch directory; nothing else does.
    let (output, (rendered, scratch)) = hermit_test::hermit_output_with(basename, || {
        // Give every attempt a unique working directory. TempDir removes all files
        // produced by the guest when it is dropped.
        let scratch = fresh_scratch_dir(basename);
        // Bound every test even if Hermit or a tracee ignores timeout's initial SIGTERM.
        let mut command = Command::new("timeout");
        no_host_core_dumps(&mut command);
        command
            .current_dir(scratch.path())
            .args(["--kill-after", RR_TEST_KILL_AFTER, RR_TEST_TIMEOUT])
            .arg(env!("CARGO_BIN_EXE_hermit"));
        if required_log.is_some() {
            command.args(["--log", "info"]);
        }
        command
            .args([
                "run",
                "--base-env=minimal",
                "--max-timeslice=80000000",
                "--",
            ])
            .arg(&binary)
            .args(args);
        let rendered = format!("{command:?}");
        let output = command
            .output()
            .unwrap_or_else(|error| panic!("failed to start {basename}: {rendered}: {error}"));
        (output, (rendered, scratch))
    });
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "rr test {basename} exited unexpectedly (124/137 == timeout/forced kill): {rendered}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    // rr's test_assert prints "FAILED at <file>:<line>: ..." and then raises
    // SIGABRT (util.h `atomic_assert`). A process that does not die of it, a
    // PID namespace's init among them, which ignores the signal, carries on,
    // so the exit status alone can hide a failed assertion: any such line
    // fails the test.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let failed: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("FAILED at "))
        .collect();
    assert!(
        failed.is_empty(),
        "rr test {basename} printed failed assertions: {rendered}\n{}\nstdout:\n{stdout}\nstderr:\n{}",
        failed.join("\n"),
        String::from_utf8_lossy(&output.stderr),
    );
    if let Some(marker) = success_marker {
        assert!(
            stdout.lines().any(|line| line == marker),
            "rr test {basename} did not print success marker {marker:?}: {rendered}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
    if let Some(record) = required_log {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(record),
            "rr test {basename} did not emit the INFO record {record:?}: {rendered}\nstdout:\n{stdout}"
        );
    }
    scratch
        .close()
        .expect("failed to clean rr scratch directory");
}

macro_rules! rr_test {
    (#[ignore = $reason:literal] $name:ident, $base:literal, $exit:literal, $args:expr) => {
        #[test]
        #[ignore = $reason]
        fn $name() {
            run_rr_test($base, $exit, $args, None);
        }
    };
    ($name:ident, $base:literal, $exit:literal, $args:expr) => {
        #[test]
        fn $name() {
            run_rr_test($base, $exit, $args, None);
        }
    };
}

rr_test!(
    rr_args,
    "args",
    0,
    &["-no", "--force-syscall-buffer=foo", "-c", "1000", "hello"]
);
rr_test!(rr_brk, "brk", 0, &[]);
rr_test!(rr_brk2, "brk2", 0, &[]);
rr_test!(rr_exit_group, "exit_group", 0, &[]);
rr_test!(rr_exit_race, "exit_race", 0, &[]);
rr_test!(rr_fadvise, "fadvise", 0, &[]);
rr_test!(
    #[ignore = "gap: rr's fallback opens /proc/<pid>/setgroups and gets ENOENT (nsutils.h:22); https://github.com/rrnewton/hermit/issues/4257"]
    rr_fatal_init_signal,
    "fatal_init_signal",
    0,
    &[]
);
rr_test!(rr_fcntl_dupfd, "fcntl_dupfd", 0, &[]);
rr_test!(rr_fcntl_misc, "fcntl_misc", 0, &[]);
rr_test!(rr_fcntl_rw_hints, "fcntl_rw_hints", 0, &[]);
rr_test!(rr_fcntl_seals, "fcntl_seals", 0, &[]);
rr_test!(rr_fcntl_sig, "fcntl_sig", 0, &[]);
rr_test!(rr_fd_cleanup, "fd_cleanup", 0, &[]);
rr_test!(rr_fd_limit, "fd_limit", 0, &[]);
rr_test!(rr_fds_clean, "fds_clean", 0, &[]);
rr_test!(rr_fork_brk, "fork_brk", 0, &[]);
rr_test!(rr_fork_child_crash, "fork_child_crash", 0, &[]);
rr_test!(rr_fork_many, "fork_many", 0, &[]);
rr_test!(rr_fork_stress, "fork_stress", 0, &[]);
rr_test!(rr_fork_syscalls, "fork_syscalls", 0, &[]);
rr_test!(rr_function_calls, "function_calls", 0, &[]);
rr_test!(rr_getcpu, "getcpu", 0, &[]);
rr_test!(rr_getgroups, "getgroups", 0, &[]);
rr_test!(rr_getpwnam, "getpwnam", 0, &[]);
rr_test!(rr_getrandom, "getrandom", 0, &[]);
rr_test!(rr_getsid, "getsid", 0, &[]);
rr_test!(rr_gettimeofday, "gettimeofday", 0, &[]);
rr_test!(rr_hello, "hello", 0, &[]);
rr_test!(
    #[ignore = "refused (exit 122): ppoll cannot hold a pending SIGCHLD it cannot identify; https://github.com/rrnewton/hermit/issues/4257"]
    rr_intr_ppoll,
    "intr_ppoll",
    0,
    &[]
);
rr_test!(rr_invalid_exec, "invalid_exec", 0, &[]);
rr_test!(rr_invalid_fcntl, "invalid_fcntl", 0, &[]);
rr_test!(rr_invalid_ioctl, "invalid_ioctl", 0, &[]);
rr_test!(rr_io, "io", 0, &[]);
rr_test!(rr_ioctl, "ioctl", 0, &[]);
rr_test!(rr_ioctl_blk, "ioctl_blk", 0, &[]);
rr_test!(rr_ioctl_fb, "ioctl_fb", 0, &[]);
rr_test!(rr_ioctl_fs, "ioctl_fs", 0, &[]);
rr_test!(rr_ioctl_sg, "ioctl_sg", 0, &[]);
rr_test!(rr_ioctl_tty, "ioctl_tty", 0, &[]);
rr_test!(rr_ioctl_vt, "ioctl_vt", 0, &[]);
rr_test!(rr_ioprio, "ioprio", 0, &[]);
rr_test!(rr_join_threads, "join_threads", 0, &[]);
rr_test!(
    #[ignore = "refused by design: keyctl is ENOSYS (cell keyctl-enosys); https://github.com/rrnewton/hermit/issues/4257"]
    rr_keyctl,
    "keyctl",
    0,
    &[]
);
rr_test!(rr_kill_newborn, "kill_newborn", 0, &[]);
rr_test!(rr_large_hole, "large_hole", 0, &[]);
rr_test!(rr_large_write_deadlock, "large_write_deadlock", 0, &[]);
rr_test!(rr_legacy_ugid, "legacy_ugid", 0, &[]);
rr_test!(rr_link, "link", 0, &[]);
rr_test!(rr_madvise, "madvise", 0, &[]);
rr_test!(rr_madvise_wipeonfork, "madvise_wipeonfork", 0, &[]);
rr_test!(rr_map_fixed, "map_fixed", 0, &[]);
rr_test!(rr_map_shared_syscall, "map_shared_syscall", 0, &[]);
rr_test!(rr_membarrier, "membarrier", 0, &[]);
rr_test!(rr_memfd_create, "memfd_create", 0, &[]);
rr_test!(rr_memfd_create_shared, "memfd_create_shared", 0, &[]);
rr_test!(
    rr_memfd_create_shared_huge,
    "memfd_create_shared_huge",
    0,
    &[]
);
rr_test!(rr_mincore, "mincore", 0, &[]);
rr_test!(rr_mknod, "mknod", 0, &[]);
rr_test!(rr_mlock, "mlock", 0, &[]);
rr_test!(
    rr_mmap_adjacent_to_rr_usage,
    "mmap_adjacent_to_rr_usage",
    0,
    &[]
);
rr_test!(rr_mmap_private, "mmap_private", 0, &[]);
rr_test!(
    rr_mmap_private_grow_under_map,
    "mmap_private_grow_under_map",
    0,
    &[]
);
rr_test!(rr_mmap_recycle, "mmap_recycle", 0, &[]);
rr_test!(rr_mmap_ro, "mmap_ro", 0, &[]);
rr_test!(rr_mmap_self_maps_shared, "mmap_self_maps_shared", 0, &[]);
rr_test!(rr_mmap_short_file, "mmap_short_file", 0, &[]);
rr_test!(rr_mmap_shared_dev_zero, "mmap_shared_dev_zero", 0, &[]);
rr_test!(
    rr_mmap_shared_grow_under_map,
    "mmap_shared_grow_under_map",
    0,
    &[]
);
rr_test!(rr_mmap_shared_multiple, "mmap_shared_multiple", 0, &[]);
rr_test!(rr_mmap_shared_write, "mmap_shared_write", 0, &[]);
rr_test!(rr_mmap_shared_write_fork, "mmap_shared_write_fork", 0, &[]);
rr_test!(rr_mmap_write_complex, "mmap_write_complex", 0, &[]);
rr_test!(rr_mmap_zero_size_fd, "mmap_zero_size_fd", 0, &[]);
rr_test!(rr_mprotect, "mprotect", 0, &[]);
rr_test!(rr_mprotect_heterogenous, "mprotect_heterogenous", 0, &[]);
rr_test!(rr_mprotect_none, "mprotect_none", 0, &[]);
rr_test!(rr_mprotect_stack, "mprotect_stack", 0, &[]);
rr_test!(rr_mremap, "mremap", 0, &[]);
rr_test!(rr_mremap_after_coalesce, "mremap_after_coalesce", 0, &[]);
rr_test!(rr_mremap_grow, "mremap_grow", 0, &[]);
rr_test!(rr_mremap_grow_shared, "mremap_grow_shared", 0, &[]);
rr_test!(rr_mremap_non_page_size, "mremap_non_page_size", 0, &[]);
rr_test!(rr_mremap_overwrite, "mremap_overwrite", 0, &[]);
rr_test!(
    rr_mremap_private_grow_under_map,
    "mremap_private_grow_under_map",
    0,
    &[]
);
rr_test!(rr_mremap_shrink, "mremap_shrink", 0, &[]);
rr_test!(rr_msg_trunc, "msg_trunc", 0, &[]);
rr_test!(rr_msync, "msync", 0, &[]);
rr_test!(rr_mtio, "mtio", 0, &[]);
rr_test!(
    rr_multiple_pending_signals,
    "multiple_pending_signals",
    0,
    &[]
);
rr_test!(
    rr_multiple_pending_signals_sequential,
    "multiple_pending_signals_sequential",
    0,
    &[]
);
rr_test!(rr_munmap_discontinuous, "munmap_discontinuous", 0, &[]);
rr_test!(rr_munmap_segv, "munmap_segv", 0, &[]);
rr_test!(rr_netlink_mmap_disable, "netlink_mmap_disable", 0, &[]);
rr_test!(rr_no_mask_timeslice, "no_mask_timeslice", 0, &[]);
rr_test!(
    #[ignore = "gap: Hermit presents a kernel without NUMA, so every memory-policy syscall answers ENOSYS where this test drives a NUMA kernel's policy round-trip; https://github.com/rrnewton/hermit/issues/5269"]
    rr_numa,
    "numa",
    0,
    &[]
);
#[test]
fn rr_pause() {
    run_rr_test("pause", 1, &[], Some("EXIT-SUCCESS"));
}
rr_test!(rr_personality, "personality", 0, &[]);
rr_test!(rr_poll_sig_race, "poll_sig_race", 0, &[]);
rr_test!(rr_ppoll, "ppoll", 0, &[]);
rr_test!(rr_prctl_name, "prctl_name", 0, &[]);
rr_test!(rr_prctl_short_name, "prctl_short_name", 0, &[]);
rr_test!(
    #[ignore = "refused by design: unlisted prctl options are ENOSYS (prctl-option-policy); https://github.com/rrnewton/hermit/issues/4257"]
    rr_prctl_speculation_ctrl,
    "prctl_speculation_ctrl",
    0,
    &[]
);
/// rr's `privileged_net_ioctl` creates a veth link, which Hermit refuses by
/// name (exit 122): the kernel would give the link a random hardware address
/// and IPv6 link-local addresses derived from it, which Hermit does not
/// determinize (b86267b3, "Detcore: refuse network link creation by name").
/// The row asserts exactly that refusal, its exit status and its reason, so
/// any other outcome fails it, success included. Minibeads dh-f02l7m tracks
/// the real fix (deterministic MACs, and a device model that needs no host
/// module or a named host requirement); when it lands this row turns red and
/// goes back to expecting exit 0.
#[test]
fn rr_privileged_net_ioctl() {
    run_rr_test_logged(
        "privileged_net_ioctl",
        122,
        &[],
        None,
        Some(concat!(
            "sendmsg: creating a network link (kind veth) is not supported: the kernel would ",
            "give it a random hardware address, and IPv6 link-local addresses derived from it, ",
            "which Hermit does not determinize (named refusal; with ",
            "--allow-unsupported-syscalls the guest receives EOPNOTSUPP)"
        )),
    );
}
rr_test!(rr_proc_fds, "proc_fds", 0, &[]);
rr_test!(rr_protect_rr_fds, "protect_rr_fds", 0, &[]);
rr_test!(rr_prw, "prw", 0, &[]);
rr_test!(
    rr_pthread_condvar_locking,
    "pthread_condvar_locking",
    0,
    &[]
);
rr_test!(
    rr_pthread_mutex_timedlock,
    "pthread_mutex_timedlock",
    0,
    &[]
);
rr_test!(rr_pthread_rwlocks, "pthread_rwlocks", 0, &[]);
rr_test!(
    #[ignore = "refused by design: quotactl is EPERM (policy, no cell); https://github.com/rrnewton/hermit/issues/4257"]
    rr_quotactl,
    "quotactl",
    0,
    &[]
);
rr_test!(rr_read_large, "read_large", 0, &[]);
rr_test!(rr_read_nothing, "read_nothing", 0, &[]);
rr_test!(rr_read_oversize, "read_oversize", 0, &[]);
rr_test!(rr_readdir, "readdir", 0, &[]);
rr_test!(rr_readlink, "readlink", 0, &[]);
rr_test!(rr_readlinkat, "readlinkat", 0, &[]);
rr_test!(rr_readv, "readv", 0, &[]);
rr_test!(rr_recvfrom, "recvfrom", 0, &[]);
rr_test!(rr_rename, "rename", 0, &[]);
rr_test!(
    #[ignore = "refused by design: setrlimit(RLIMIT_FSIZE) is EPERM (rlimit-identity); https://github.com/rrnewton/hermit/issues/4257"]
    rr_rlimit,
    "rlimit",
    0,
    &[]
);
rr_test!(rr_rusage, "rusage", 0, &[]);
rr_test!(rr_sched_attr, "sched_attr", 0, &[]);
rr_test!(rr_sched_setaffinity, "sched_setaffinity", 0, &[]);
rr_test!(rr_sched_setparam, "sched_setparam", 0, &[]);
rr_test!(
    #[ignore = "gap: thread priorities are not modelled; https://github.com/rrnewton/hermit/issues/4257"]
    rr_sched_yield_to_lower_priority,
    "sched_yield_to_lower_priority",
    0,
    &[]
);
rr_test!(rr_scratch_read, "scratch_read", 0, &[]);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_clone_fail,
    "seccomp_clone_fail",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_cloning,
    "seccomp_cloning",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: installing a seccomp filter is EOPNOTSUPP (cell seccomp-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_desched,
    "seccomp_desched",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_kill_exit,
    "seccomp_kill_exit",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_sigsys_args,
    "seccomp_sigsys_args",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_sigsys_sigtrap,
    "seccomp_sigsys_sigtrap",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_sigsys_syscallbuf,
    "seccomp_sigsys_syscallbuf",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_tsync,
    "seccomp_tsync",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: prctl(PR_SET_NO_NEW_PRIVS) is ENOSYS (cell no-new-privs-refusal); https://github.com/rrnewton/hermit/issues/4257"]
    rr_seccomp_veto_exec,
    "seccomp_veto_exec",
    0,
    &[]
);
rr_test!(rr_self_shebang, "self_shebang", 0, &[]);
rr_test!(rr_sendfile, "sendfile", 0, &[]);
rr_test!(rr_setgid, "setgid", 0, &[]);
rr_test!(
    #[ignore = "known divergence: in Hermit's container Linux gives setgroups EPERM (the namespace denies it); Hermit's virtual root passes that permission check, so it gives 0 for mapped groups and EINVAL for unmapped ones, and rr's test, which expects EPERM for its unmapped groups, fails; https://github.com/rrnewton/hermit/issues/4257"]
    rr_setgroups,
    "setgroups",
    0,
    &[]
);
rr_test!(rr_setitimer, "setitimer", 0, &[]);
rr_test!(rr_setsid, "setsid", 0, &[]);
// In Hermit's container, which maps only 0, setgid to nobody fails with
// EINVAL as under unshare -Ur, and rr's test then does nothing.
rr_test!(rr_setuid, "setuid", 0, &[]);
rr_test!(rr_shared_exec, "shared_exec", 0, &[]);
rr_test!(rr_shared_monitor, "shared_monitor", 0, &[]);
rr_test!(rr_shared_offset, "shared_offset", 0, &[]);
rr_test!(rr_shared_write, "shared_write", 0, &[]);
rr_test!(
    #[ignore = "refused by design: SysV shmget is ENOSYS (cell sysv-shm-enosys); https://github.com/rrnewton/hermit/issues/4257"]
    rr_shm,
    "shm",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: SysV shmget is ENOSYS (cell sysv-shm-enosys); https://github.com/rrnewton/hermit/issues/4257"]
    rr_shm_unmap,
    "shm_unmap",
    0,
    &[]
);
rr_test!(rr_sigaction_old, "sigaction_old", 0, &[]);
rr_test!(rr_sigaltstack, "sigaltstack", 0, &[]);
rr_test!(
    rr_sigchld_interrupt_signal,
    "sigchld_interrupt_signal",
    0,
    &[]
);
rr_test!(rr_sigcont, "sigcont", 0, &[]);
rr_test!(
    rr_sighandler_bad_rsp_sigsegv,
    "sighandler_bad_rsp_sigsegv",
    0,
    &[]
);
rr_test!(rr_sighandler_fork, "sighandler_fork", 0, &[]);
rr_test!(rr_sighandler_mask, "sighandler_mask", 0, &[]);
rr_test!(rr_sigill, "sigill", 0, &[]);
rr_test!(rr_signal_deferred, "signal_deferred", 0, &[]);
rr_test!(
    rr_signal_during_preload_init,
    "signal_during_preload_init",
    0,
    &[]
);
rr_test!(rr_signal_frame, "signal_frame", 0, &[]);
rr_test!(rr_signal_unstoppable, "signal_unstoppable", 0, &[]);
rr_test!(rr_signalfd, "signalfd", 0, &[]);
rr_test!(rr_sigprocmask, "sigprocmask", 0, &[]);
rr_test!(rr_sigprocmask_evil, "sigprocmask_evil", 0, &[]);
rr_test!(
    rr_sigprocmask_in_syscallbuf_sighandler,
    "sigprocmask_in_syscallbuf_sighandler",
    0,
    &[]
);
rr_test!(rr_sigprocmask_syscallbuf, "sigprocmask_syscallbuf", 0, &[]);
rr_test!(rr_sigpwr, "sigpwr", 0, &[]);
rr_test!(rr_sigqueueinfo, "sigqueueinfo", 0, &[]);
rr_test!(rr_sigreturn_reg, "sigreturn_reg", 0, &[]);
rr_test!(rr_sigtrap, "sigtrap", 0, &[]);
rr_test!(rr_small_holes, "small_holes", 0, &[]);
rr_test!(
    #[ignore = "spins past validation's 22 CPU-second per-test budget (exit 124 at 24 s in the pinned root); passes in 43 s on a developer host; https://github.com/rrnewton/hermit/issues/4257"]
    rr_spinlock_priorities,
    "spinlock_priorities",
    0,
    &[]
);
rr_test!(
    #[ignore = "refused by design: splice is ENOSYS (cell splice-enosys); https://github.com/rrnewton/hermit/issues/4257"]
    rr_splice,
    "splice",
    0,
    &[]
);
rr_test!(
    rr_stack_growth_after_syscallbuf,
    "stack_growth_after_syscallbuf",
    0,
    &[]
);
rr_test!(
    rr_stack_growth_syscallbuf,
    "stack_growth_syscallbuf",
    0,
    &[]
);
rr_test!(rr_stack_invalid, "stack_invalid", 0, &[]);
rr_test!(rr_stack_overflow, "stack_overflow", 0, &[]);
rr_test!(
    rr_stack_overflow_altstack,
    "stack_overflow_altstack",
    0,
    &[]
);
rr_test!(
    rr_stack_overflow_with_guard,
    "stack_overflow_with_guard",
    0,
    &[]
);
rr_test!(rr_statx, "statx", 0, &[]);
rr_test!(rr_stdout_child, "stdout_child", 0, &[]);
rr_test!(rr_stdout_cloexec, "stdout_cloexec", 0, &[]);
rr_test!(rr_stdout_dup, "stdout_dup", 0, &[]);
rr_test!(rr_stdout_redirect, "stdout_redirect", 0, &[]);
rr_test!(rr_symlink, "symlink", 0, &[]);
rr_test!(rr_sync, "sync", 0, &[]);
rr_test!(rr_sync_file_range, "sync_file_range", 0, &[]);
rr_test!(rr_syscall_bp, "syscall_bp", 0, &[]);
rr_test!(
    rr_syscall_in_writable_mem,
    "syscall_in_writable_mem",
    0,
    &[]
);
rr_test!(
    rr_syscallbuf_signal_reset,
    "syscallbuf_signal_reset",
    0,
    &[]
);
rr_test!(rr_syscallbuf_sigstop, "syscallbuf_sigstop", 0, &[]);
rr_test!(rr_sysconf_conf, "sysconf_conf", 0, &[]);
rr_test!(rr_sysctl, "sysctl", 0, &[]);
rr_test!(rr_sysemu_singlestep, "sysemu_singlestep", 0, &[]);
rr_test!(rr_sysinfo, "sysinfo", 0, &[]);
rr_test!(rr_tgkill, "tgkill", 0, &[]);
rr_test!(rr_thread_stress, "thread_stress", 0, &[]);
rr_test!(rr_threads, "threads", 0, &[]);
rr_test!(rr_truncate_temp, "truncate_temp", 0, &[]);
/// rr's `tun` test attaches a TAP device with `ioctl(TUNSETIFF)`, which
/// Hermit refuses by name (exit 122): the kernel would give the device a
/// random hardware address and an IPv6 link-local address derived from it,
/// which Hermit does not determinize (32223370, "Detcore: refuse TUN and TAP
/// devices by name"). The row asserts exactly that refusal, its exit status
/// and its reason, so any other outcome fails it, success included.
/// Minibeads dh-f02l7m tracks the real fix; when it lands this row turns red
/// and goes back to expecting exit 0.
#[test]
fn rr_tun() {
    run_rr_test_logged(
        "tun",
        122,
        &[],
        None,
        Some(concat!(
            "ioctl(TUNSETIFF) on fd 3: creating or attaching a TAP device: the kernel would give ",
            "it a random hardware address, and an IPv6 link-local address derived from it, which ",
            "Hermit does not determinize (named refusal; with --allow-unsupported-syscalls the ",
            "guest receives EOPNOTSUPP)"
        )),
    );
}
rr_test!(rr_ulimit_low, "ulimit_low", 0, &[]);
rr_test!(rr_uname, "uname", 0, &[]);
rr_test!(
    #[ignore = "gap: rr's fallback opens /proc/<pid>/setgroups and gets ENOENT (nsutils.h:22); https://github.com/rrnewton/hermit/issues/4257"]
    rr_unexpected_exit_pid_ns,
    "unexpected_exit_pid_ns",
    0,
    &[]
);
rr_test!(rr_unjoined_thread, "unjoined_thread", 0, &[]);
/// rr's `unshare` test must print its `EXIT-SUCCESS` marker, no failed
/// assertion (`run_rr_test_logged` rejects every "FAILED at" line: its later
/// steps run in a PID namespace's init, which ignores the `raise(SIGABRT)` of
/// rr's failed assertions), and must take its full path, which its output
/// does not tell apart from the early bail-outs that also print the marker
/// (unshare.c, where `unshare(CLONE_NEWUSER)` or `unshare(CLONE_NEWPID)`
/// fails): the run must emit the INFO record of `test_setns`'s entry into its
/// parent's UTS namespace (`Detcore::handle_setns`). The marker itself is
/// written last, through the standard output a thread of that process closed
/// after its `unshare(CLONE_FILES)` (`start_thread`): only when the thread's
/// table was its own copy does the write succeed.
#[test]
fn rr_unshare() {
    run_rr_test_logged(
        "unshare",
        0,
        &[],
        Some("EXIT-SUCCESS"),
        Some("setns entered uts namespace"),
    );
}
rr_test!(
    rr_vdso_clock_gettime_stack,
    "vdso_clock_gettime_stack",
    0,
    &[]
);
rr_test!(
    rr_vdso_gettimeofday_stack,
    "vdso_gettimeofday_stack",
    0,
    &[]
);
rr_test!(rr_vdso_parts, "vdso_parts", 0, &[]);
rr_test!(rr_vdso_time_stack, "vdso_time_stack", 0, &[]);
rr_test!(rr_vfork_flush, "vfork_flush", 0, &[]);
rr_test!(
    rr_vfork_read_clone_stress,
    "vfork_read_clone_stress",
    0,
    &[]
);
rr_test!(rr_video_capture, "video_capture", 0, &[]);
rr_test!(
    #[ignore = "refused by design: process_vm_readv is EPERM (cell process-vm-readv-refusal-probe); https://github.com/rrnewton/hermit/issues/4257"]
    rr_vm_readv_writev,
    "vm_readv_writev",
    0,
    &[]
);
rr_test!(rr_wait_for_all, "wait_for_all", 0, &[]);
rr_test!(rr_write_race, "write_race", 0, &[]);
rr_test!(rr_writev, "writev", 0, &[]);
rr_test!(rr_xattr, "xattr", 0, &[]);
rr_test!(rr_zero_length_read, "zero_length_read", 0, &[]);
