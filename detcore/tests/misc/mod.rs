/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! misc syscall tests

#![allow(
    unexpected_cfgs,
    reason = "`fbcode_build` is supplied by the internal Buck build"
)]

mod cpuinfo_sessions;
mod fs_ioc_getversion;
mod ignored_signal_waits;
mod inode_reuse;
mod notification_fds;
mod post_crash;
mod proc_stat_lifecycle;
mod procfs_caller_buffer;
mod procfs_inode;
mod property_snapshot;
mod raw_clone;
mod readdir_order;
mod scm_rights;
mod subreaper;
mod tight_stack_openat;
mod tight_stack_received_inotify;
mod untraced_clone;
mod vfork;

use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::time::Duration;

use detcore_testutils::emit_line;
use nix::unistd;
use reverie::Error;
use reverie::ExitStatus;
use reverie::Guest;
use reverie::Subscription;
use reverie::Tool;
use reverie::syscalls::Syscall;

#[global_allocator]
static ALLOC: test_allocator::Global = test_allocator::Global;

/// An oracle for a guest that promises result lines: the run must
/// succeed, and stdout must carry a line starting with each prefix in
/// `lines`, with something after the prefix. Without this, a guest
/// whose printing the runner swallowed still passes wherever the
/// repetition harness compares stdout, because empty stdout agrees
/// with itself whatever the guest read. The prefixes name the lines
/// rather than merely requiring non-empty output, so a stray line
/// can't stand in for a missing result.
fn expect_guest_lines(
    lines: &'static [&'static str],
) -> impl Fn(&reverie::process::Output, detcore::GlobalState) {
    move |output, state| {
        detcore_testutils::expect_success(output, state);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let missing: Vec<_> = lines
            .iter()
            .copied()
            .filter(|prefix| {
                !stdout
                    .lines()
                    .any(|line| line.starts_with(prefix) && line.len() > prefix.len())
            })
            .collect();
        if !missing.is_empty() {
            // The forked driver reports a child panic without its
            // message, so write the reason to stderr directly.
            let why = format!(
                "guest lines {missing:?} didn't reach the harness, so \
                 their output can't be compared: {stdout:?}"
            );
            let _ = writeln!(std::io::stderr().lock(), "{why}");
            panic!("{why}");
        }
    }
}

/// Test-only inner tool that turns an otherwise inert getter into a raw kernel
/// timer-slack observation. Detcore handles the virtual getter itself, so the
/// bracket needs this lower layer to observe the physical tracee value.
#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
struct PhysicalTimerSlackProbe;

#[reverie::tool]
impl Tool for PhysicalTimerSlackProbe {
    type GlobalState = detcore::GlobalState;
    type ThreadState = ();

    fn subscriptions(_config: &detcore::Config) -> Subscription {
        Subscription::none()
    }

    async fn handle_syscall_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let call = match call {
            Syscall::Prctl(call) if call.option() == libc::PR_GET_DUMPABLE => {
                Syscall::Prctl(call.with_option(libc::PR_GET_TIMERSLACK))
            }
            call => call,
        };
        Ok(guest.inject(call).await?)
    }
}

#[repr(C)]
struct TimerSlackBracketState {
    stage: AtomicU8,
    physical_before: AtomicI32,
    physical_after: AtomicI32,
}

#[derive(Clone, Copy)]
struct HardwareRandomFeatures {
    rdrand: bool,
    rdseed: bool,
}

fn hardware_random_features() -> HardwareRandomFeatures {
    let cpuid = raw_cpuid::CpuId::new();
    HardwareRandomFeatures {
        rdrand: cpuid.get_feature_info().is_some_and(|f| f.has_rdrand()),
        rdseed: cpuid
            .get_extended_feature_info()
            .is_some_and(|f| f.has_rdseed()),
    }
}

fn cpuid_faulting_supported() -> bool {
    const ARCH_SET_CPUID: libc::c_int = 0x1012;

    let child = unsafe { libc::fork() };
    assert!(child >= 0, "failed to fork CPUID capability probe");
    if child == 0 {
        let result = unsafe { libc::syscall(libc::SYS_arch_prctl, ARCH_SET_CPUID, 0) };
        unsafe { libc::_exit(i32::from(result != 0)) };
    }

    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
}

fn det_test_fn_without_pmu<F>(f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    det_test_fn_without_pmu_with_oracle(f, detcore_testutils::expect_success)
}

/// As [`det_test_fn_without_pmu`], for a guest that promises result
/// lines: every repetition's stdout must carry them.
fn det_test_fn_without_pmu_expecting<F>(lines: &'static [&'static str], f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    det_test_fn_without_pmu_with_oracle(f, expect_guest_lines(lines))
}

fn det_test_fn_without_pmu_with_oracle<F, O>(f: F, oracle: O)
where
    F: Fn() + Send + Sync + 'static,
    O: Fn(&reverie::process::Output, detcore::GlobalState),
{
    let config = detcore::Config {
        max_timeslice: None,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(true, f, config, oracle)
}

fn det_test_fn_sequential_without_pmu<F>(f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    det_test_fn_sequential_without_pmu_with_post_fork(detcore::RunsPostFork::Child, f);
}

/// As [`det_test_fn_sequential_without_pmu`], for a guest that promises
/// result lines: every repetition's stdout must carry them.
fn det_test_fn_sequential_without_pmu_expecting<F>(lines: &'static [&'static str], f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    det_test_fn_sequential_without_pmu_with_post_fork_and_oracle(
        detcore::RunsPostFork::Child,
        f,
        expect_guest_lines(lines),
    );
}

/// As [`det_test_fn_sequential_without_pmu`], at the `standard` /proc level,
/// for a guest that reads a name only that level has.
fn det_test_fn_sequential_without_pmu_at_standard<F>(f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        proc_level: detcore_model::config::ProcLevel::Standard,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(true, f, config, detcore_testutils::expect_success)
}

fn det_test_fn_sequential_without_pmu_with_post_fork<F>(runs_post_fork: detcore::RunsPostFork, f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    det_test_fn_sequential_without_pmu_with_post_fork_and_oracle(
        runs_post_fork,
        f,
        detcore_testutils::expect_success,
    )
}

fn det_test_fn_sequential_without_pmu_with_post_fork_and_oracle<F, O>(
    runs_post_fork: detcore::RunsPostFork,
    f: F,
    oracle: O,
) where
    F: Fn() + Send + Sync + 'static,
    O: Fn(&reverie::process::Output, detcore::GlobalState),
{
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        runs_post_fork,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(true, f, config, oracle)
}

/// As [`det_test_fn_sequential_without_pmu`], with the ptrace backend's
/// own capabilities, as a real run prepares them. The default
/// configuration is unprepared and claims no host task reads, so a guest
/// whose wait resolves a descriptor through the host kernel would refuse
/// there for a reason the product doesn't have.
fn det_test_fn_sequential_ptrace<F>(f: F)
where
    F: Fn() + Send + Sync + 'static,
{
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        backend: <reverie_ptrace::PtraceBackend as reverie::Backend>::capabilities(),
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(true, f, config, detcore_testutils::expect_success)
}

fn madvise_result(address: *mut libc::c_void, len: usize, advice: libc::c_int) -> Result<(), i32> {
    let result = unsafe { libc::madvise(address, len, advice) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .expect("madvise failure must set errno"))
    }
}

fn run_madvise_policy_test(passthru_opt: bool) {
    let config = detcore::Config {
        max_timeslice: None,
        passthru_opt,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(
        true,
        || {
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            assert!(page_size > 0, "sysconf(_SC_PAGESIZE) should succeed");
            let page_size = page_size as usize;
            let mapping = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(mapping, libc::MAP_FAILED, "anonymous mmap should succeed");

            let byte = mapping.cast::<u8>();
            unsafe {
                byte.write(0x5a);
            }

            assert_eq!(
                madvise_result(mapping, page_size, libc::MADV_NORMAL),
                Ok(())
            );
            assert_eq!(
                madvise_result(mapping, page_size, libc::MADV_WILLNEED),
                Ok(())
            );
            assert_eq!(
                madvise_result(unsafe { byte.add(1) }.cast(), page_size, libc::MADV_FREE),
                Err(libc::EINVAL),
                "ignored advice must still validate page alignment"
            );
            assert_eq!(
                madvise_result(unsafe { byte.add(1) }.cast(), 0, libc::MADV_FREE),
                Err(libc::EINVAL),
                "zero length does not waive address alignment"
            );
            assert_eq!(madvise_result(mapping, page_size, libc::MADV_FREE), Ok(()));
            assert_eq!(madvise_result(mapping, page_size, libc::MADV_COLD), Ok(()));
            assert_eq!(
                unsafe { byte.read() },
                0x5a,
                "ignored advice changed memory"
            );

            for advice in [
                libc::MADV_POPULATE_READ,
                libc::MADV_POPULATE_WRITE,
                libc::MADV_COLLAPSE,
            ] {
                assert_eq!(
                    madvise_result(mapping, page_size, advice),
                    Err(libc::EINVAL)
                );
                assert_eq!(
                    madvise_result(std::ptr::null_mut(), 0, advice),
                    Ok(()),
                    "known zero-length advice should succeed"
                );
            }
            for advice in [libc::MADV_HWPOISON, libc::MADV_SOFT_OFFLINE] {
                assert_eq!(madvise_result(mapping, page_size, advice), Err(libc::EPERM));
                assert_eq!(
                    madvise_result(std::ptr::null_mut(), 0, advice),
                    Ok(()),
                    "known zero-length advice should succeed"
                );
            }
            assert_eq!(
                madvise_result(
                    unsafe { byte.add(1) }.cast(),
                    page_size,
                    libc::MADV_HWPOISON
                ),
                Err(libc::EINVAL),
                "common validation precedes the fixed policy error"
            );
            assert_eq!(
                madvise_result(std::ptr::null_mut(), 0, i32::MAX),
                Err(libc::EINVAL),
                "zero length must not make unknown advice valid"
            );

            assert_eq!(
                madvise_result(mapping, page_size, libc::MADV_DONTNEED),
                Ok(())
            );
            assert_eq!(unsafe { byte.read() }, 0, "MADV_DONTNEED was not forwarded");
            assert_eq!(unsafe { libc::munmap(mapping, page_size) }, 0);

            assert_eq!(
                madvise_result(mapping, page_size, libc::MADV_FREE),
                Ok(()),
                "normalized advice does not consult backend-specific mapping state"
            );

            let shared = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(shared, libc::MAP_FAILED, "shared mmap should succeed");
            let shared_byte = shared.cast::<u8>();
            unsafe { shared_byte.write(0xa5) };
            assert_eq!(
                madvise_result(shared, page_size, libc::MADV_FREE),
                Ok(()),
                "normalized reclaim advice has a fixed no-op contract"
            );
            assert_eq!(unsafe { shared_byte.read() }, 0xa5);
            assert_eq!(unsafe { libc::munmap(shared, page_size) }, 0);
        },
        config,
        detcore_testutils::expect_success,
    );
}

/// A guest's first thread gets the calling test thread's stack, and the guest
/// closure must not be on it. The guest is forked from detcore-testutils'
/// session thread, so in the guest glibc counts the test thread as gone and
/// marks its stack free in its stack cache (glibc 2.34 `reclaim_stacks`). A
/// thread the guest starts with the same stack size, Rust's default, as this
/// one is, takes that stack, and writing over it here overwrites what the
/// test thread had near its top. On exit the thread hands it back, and glibc
/// unmaps it when the cache passes its 40 MiB limit, as one 64 MiB
/// `RUST_MIN_STACK` stack does. A closure kept on the test thread's stack, or
/// data it borrowed from there, was then overwritten or unmapped: the marker
/// below read as the fill byte, or faulted. That needs the test thread's stack
/// to be the one glibc hands out, as when the test runs alone in its process
/// (nextest); with this fix the marker is on the heap either way.
#[test]
fn a_guest_thread_on_the_callers_stack_leaves_the_guest_closure_intact() {
    const MARKER: u64 = 0x5a5a_1234_5678_5a5a;
    let marker = [MARKER; 64];
    det_test_fn_without_pmu(move || {
        std::thread::spawn(|| {
            // A quarter of a default 2 MiB stack, from near its top: far
            // deeper than the test thread's frames down to the closure.
            let mut fill = [0xa5_u8; 512 << 10];
            std::hint::black_box(&mut fill);
        })
        .join()
        .unwrap();
        assert!(
            marker.iter().all(|word| *word == MARKER),
            "the guest closure's capture changed under its thread: {:#x}",
            marker[0]
        );
    });
}

#[test]
fn madvise_policy_is_deterministic_and_preserves_semantic_advice() {
    run_madvise_policy_test(false);
}

#[test]
fn passthru_opt_still_intercepts_madvise() {
    run_madvise_policy_test(true);
}

#[test]
fn prctl_keepcaps_round_trips_deterministically() {
    // `setpriv` (used by the `date` privilege-drop wrapper) sets and reads the
    // per-thread PR_SET_KEEPCAPS flag during startup. Detcore must support it
    // instead of returning ENOSYS, which made setpriv abort with
    // "keep process capabilities failed: Function not implemented". The flag is
    // process-local, so the set/get round trip is deterministic regardless of
    // the initial state.
    det_test_fn_sequential_without_pmu(|| unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_KEEPCAPS, 1), 0);
        assert_eq!(libc::prctl(libc::PR_GET_KEEPCAPS), 1);
        assert_eq!(libc::prctl(libc::PR_SET_KEEPCAPS, 0), 0);
        assert_eq!(libc::prctl(libc::PR_GET_KEEPCAPS), 0);
    });
}

#[cfg_attr(
    fbcode_build,
    ignore = "fbsource-disabled: sandcastle-env: /proc/<pid>/timerslack_ns is not writable"
)]
#[test]
fn timer_slack_prctl_and_procfs_share_virtual_state() {
    const DEFAULT_TIMER_SLACK_NS: libc::c_int = 50_000;
    det_test_fn_sequential_without_pmu_at_standard(|| unsafe {
        assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), DEFAULT_TIMER_SLACK_NS);

        // Detcore exposes one guest scheduling policy (SCHED_OTHER). Even a
        // successful request for an RT policy therefore cannot reach Linux's
        // physical RT/DL special case that forces timer slack to zero.
        let param = libc::sched_param { sched_priority: 1 };
        assert_eq!(libc::sched_setscheduler(0, libc::SCHED_FIFO, &param), 0);
        assert_eq!(libc::sched_getscheduler(0), libc::SCHED_OTHER);

        const REQUESTED_SLACK_NS: libc::c_int = 1_000_000;
        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, REQUESTED_SLACK_NS), 0);
        assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), REQUESTED_SLACK_NS);
        assert_eq!(
            std::fs::read_to_string("/proc/self/timerslack_ns")
                .unwrap()
                .trim(),
            REQUESTED_SLACK_NS.to_string()
        );

        let tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
        assert_eq!(
            std::fs::read_to_string(format!("/proc/{tid}/timerslack_ns"))
                .unwrap()
                .trim(),
            REQUESTED_SLACK_NS.to_string()
        );
        for absent in [
            "/proc/thread-self/timerslack_ns".to_owned(),
            format!("/proc/self/task/{tid}/timerslack_ns"),
            format!("/proc/{tid}/task/{tid}/timerslack_ns"),
        ] {
            assert_eq!(
                std::fs::File::open(absent).unwrap_err().raw_os_error(),
                Some(libc::ENOENT)
            );
        }

        let read_only = std::fs::File::open("/proc/self/timerslack_ns").unwrap();
        assert_eq!(
            libc::write(read_only.as_raw_fd(), b"1".as_ptr().cast(), 1),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        let write_only = std::fs::OpenOptions::new()
            .write(true)
            .open("/proc/self/timerslack_ns")
            .unwrap();
        let mut denied = [0_u8; 1];
        assert_eq!(
            libc::read(
                write_only.as_raw_fd(),
                denied.as_mut_ptr().cast(),
                denied.len(),
            ),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );

        let mut writable = std::fs::OpenOptions::new()
            .write(true)
            .open("/proc/self/timerslack_ns")
            .unwrap();
        writable.write_all(b"222222\n").unwrap();
        assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 222_222);

        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 333_333), 0);
        let mut readable = std::fs::File::open("/proc/self/timerslack_ns").unwrap();
        assert_eq!(
            libc::read(readable.as_raw_fd(), std::ptr::null_mut(), 1),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT)
        );
        assert_eq!(
            libc::lseek(readable.as_raw_fd(), 0, libc::SEEK_CUR),
            0,
            "a failed copy must not advance the procfs cursor"
        );

        let mut prefix = [0_u8; 2];
        readable.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"33");
        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 444_444), 0);
        let mut suffix = String::new();
        readable.read_to_string(&mut suffix).unwrap();
        assert_eq!(suffix, "3333\n", "partial reads retain one snapshot");
        readable.seek(SeekFrom::Start(0)).unwrap();
        let mut rewound = String::new();
        readable.read_to_string(&mut rewound).unwrap();
        assert_eq!(rewound, "444444\n", "rewind regenerates the snapshot");

        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 555_555), 0);
        let mut positioned = [0_u8; 6];
        assert_eq!(
            libc::pread(
                readable.as_raw_fd(),
                positioned.as_mut_ptr().cast(),
                positioned.len(),
                1,
            ),
            positioned.len() as isize
        );
        assert_eq!(&positioned, b"55555\n");

        let mut writable = std::fs::OpenOptions::new()
            .write(true)
            .open("/proc/self/timerslack_ns")
            .unwrap();
        writable.write_all(b"0\n").unwrap();
        assert_eq!(
            libc::prctl(libc::PR_GET_TIMERSLACK),
            DEFAULT_TIMER_SLACK_NS,
            "zero restores the thread's inherited default"
        );
    });
}

#[cfg_attr(
    fbcode_build,
    ignore = "fbsource-disabled: sandcastle-env: /proc/<pid>/timerslack_ns is not writable"
)]
#[test]
fn timer_slack_procfs_vector_io_matches_linux() {
    det_test_fn_sequential_without_pmu_at_standard(|| unsafe {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/proc/self/timerslack_ns")
            .unwrap();
        let fd = file.as_raw_fd();

        let first = b"343";
        let second = b"434\n";
        let writes = [
            libc::iovec {
                iov_base: first.as_ptr().cast_mut().cast(),
                iov_len: first.len(),
            },
            libc::iovec {
                iov_base: second.as_ptr().cast_mut().cast(),
                iov_len: second.len(),
            },
        ];
        assert_eq!(libc::writev(fd, writes.as_ptr(), writes.len() as i32), 7);
        assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 434);

        assert_eq!(file.seek(SeekFrom::Start(0)).unwrap(), 0);
        let mut left = [0_u8; 2];
        let mut right = [0_u8; 8];
        let reads = [
            libc::iovec {
                iov_base: left.as_mut_ptr().cast(),
                iov_len: left.len(),
            },
            libc::iovec {
                iov_base: right.as_mut_ptr().cast(),
                iov_len: right.len(),
            },
        ];
        assert_eq!(libc::readv(fd, reads.as_ptr(), reads.len() as i32), 4);
        assert_eq!(&left, b"43");
        assert_eq!(&right[..2], b"4\n");

        assert_eq!(file.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 246_810), 0);
        let mut untouched = [0_u8; 2];
        let bad_first = [
            libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 1,
            },
            libc::iovec {
                iov_base: untouched.as_mut_ptr().cast(),
                iov_len: untouched.len(),
            },
        ];
        assert_eq!(
            libc::readv(fd, bad_first.as_ptr(), bad_first.len() as i32),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT)
        );
        assert_eq!(
            libc::lseek(fd, 0, libc::SEEK_CUR),
            0,
            "a failed first iovec must not advance the procfs cursor"
        );

        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 987_654), 0);
        let mut partial = [0_u8; 2];
        let bad_second = [
            libc::iovec {
                iov_base: partial.as_mut_ptr().cast(),
                iov_len: partial.len(),
            },
            libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 1,
            },
        ];
        assert_eq!(
            libc::readv(fd, bad_second.as_ptr(), bad_second.len() as i32),
            partial.len() as isize
        );
        assert_eq!(&partial, b"98");
        assert_eq!(libc::lseek(fd, 0, libc::SEEK_CUR), 2);
        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 111_111), 0);
        let mut retained = String::new();
        file.read_to_string(&mut retained).unwrap();
        assert_eq!(
            retained, "7654\n",
            "a later failed iovec retains only the successfully copied prefix"
        );

        let pfirst = b"515";
        let psecond = b"151\n";
        let pwrites = [
            libc::iovec {
                iov_base: pfirst.as_ptr().cast_mut().cast(),
                iov_len: pfirst.len(),
            },
            libc::iovec {
                iov_base: psecond.as_ptr().cast_mut().cast(),
                iov_len: psecond.len(),
            },
        ];
        assert_eq!(
            libc::pwritev(fd, pwrites.as_ptr(), pwrites.len() as i32, -1),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            libc::syscall(
                libc::SYS_pwritev2,
                fd,
                pwrites.as_ptr(),
                pwrites.len(),
                u64::MAX,
                0_u64,
                libc::RWF_HIPRI,
            ),
            7
        );
        assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 151);
        assert_eq!(
            libc::pwritev(fd, pwrites.as_ptr(), pwrites.len() as i32, 0),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESPIPE)
        );
        assert_eq!(libc::pwrite(fd, first.as_ptr().cast(), first.len(), -1), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 987_654), 0);
        let mut pleft = [0_u8; 2];
        let mut pright = [0_u8; 4];
        let preads = [
            libc::iovec {
                iov_base: pleft.as_mut_ptr().cast(),
                iov_len: pleft.len(),
            },
            libc::iovec {
                iov_base: pright.as_mut_ptr().cast(),
                iov_len: pright.len(),
            },
        ];
        assert_eq!(
            libc::preadv(fd, preads.as_ptr(), preads.len() as i32, -1),
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(file.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert_eq!(
            libc::syscall(
                libc::SYS_preadv2,
                fd,
                preads.as_ptr(),
                preads.len(),
                u64::MAX,
                0_u64,
                libc::RWF_HIPRI,
            ),
            6
        );
        assert_eq!(&pleft, b"98");
        assert_eq!(&pright, b"7654");
        pleft.fill(0);
        pright.fill(0);
        assert_eq!(libc::preadv(fd, preads.as_ptr(), preads.len() as i32, 1), 6);
        assert_eq!(&pleft, b"87");
        assert_eq!(&pright, b"654\n");
    });
}

#[cfg_attr(
    fbcode_build,
    ignore = "fbsource-disabled: sandcastle-env: /proc/<pid>/timerslack_ns is not writable"
)]
#[test]
fn timer_slack_procfs_binds_target_at_open() {
    det_test_fn_sequential_without_pmu_at_standard(|| unsafe {
        const PARENT_SLACK_NS: libc::c_int = 1_000_000;
        assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, PARENT_SLACK_NS), 0);

        let (tid_send, tid_recv) = std::sync::mpsc::channel();
        let (file_send, file_recv) = std::sync::mpsc::channel::<std::fs::File>();
        let (back_send, back_recv) = std::sync::mpsc::channel::<std::fs::File>();
        let worker = std::thread::spawn(move || {
            let tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
            tid_send.send(tid).unwrap();
            let mut file = file_recv.recv().unwrap();

            assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), PARENT_SLACK_NS);
            assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, 0), 0);
            assert_eq!(
                libc::prctl(libc::PR_GET_TIMERSLACK),
                PARENT_SLACK_NS,
                "a new thread resets to its inherited current value"
            );
            assert_eq!(
                std::fs::read_to_string("/proc/self/timerslack_ns")
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EPERM),
                "/proc/self remains bound to the process leader"
            );

            file.seek(SeekFrom::Start(0)).unwrap();
            let mut inherited = String::new();
            file.read_to_string(&mut inherited).unwrap();
            assert_eq!(inherited.trim(), PARENT_SLACK_NS.to_string());
            let mut own = std::fs::OpenOptions::new()
                .write(true)
                .open(format!("/proc/{tid}/timerslack_ns"))
                .unwrap();
            own.write_all(b"777777\n").unwrap();
            assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 777_777);
            file.seek(SeekFrom::Start(0)).unwrap();
            back_send.send(file).unwrap();
        });

        let tid = tid_recv.recv().unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/{tid}/timerslack_ns"))
            .unwrap();
        let mut byte = [0_u8; 1];
        assert_eq!(libc::read(file.as_raw_fd(), byte.as_mut_ptr().cast(), 0), 0);
        assert_eq!(
            libc::pread(file.as_raw_fd(), byte.as_mut_ptr().cast(), 0, 0),
            0
        );
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET), 0);
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_CUR), 0);
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            file.read(&mut byte).unwrap_err().raw_os_error(),
            Some(libc::EPERM),
            "a live other task requires CAP_SYS_NICE"
        );
        file_send.send(file).unwrap();
        let mut file = back_recv.recv().unwrap();
        worker.join().unwrap();
        assert_eq!(libc::read(file.as_raw_fd(), byte.as_mut_ptr().cast(), 0), 0);
        assert_eq!(
            libc::pread(file.as_raw_fd(), byte.as_mut_ptr().cast(), 0, 0),
            0
        );
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET), 0);
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_CUR), 0);
        assert_eq!(libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            file.read(&mut byte).unwrap_err().raw_os_error(),
            Some(libc::ESRCH),
            "the open description retains the exited task incarnation"
        );
        assert_eq!(
            libc::prctl(libc::PR_GET_TIMERSLACK),
            PARENT_SLACK_NS,
            "the worker's write must not disturb the leader"
        );
    });
}

#[cfg_attr(
    fbcode_build,
    ignore = "fbsource-disabled: sandcastle-env: /proc/<pid>/timerslack_ns is not writable"
)]
#[test]
fn timer_slack_is_mediated_under_passthru_opt() {
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        passthru_opt: true,
        proc_level: detcore_model::config::ProcLevel::Standard,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(
        true,
        || unsafe {
            assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 50_000);
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/proc/self/timerslack_ns")
                .unwrap();
            file.write_all(b"123456\n").unwrap();
            assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 123_456);
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut value = String::new();
            file.read_to_string(&mut value).unwrap();
            assert_eq!(value, "123456\n");
        },
        config,
        detcore_testutils::expect_success,
    );
}

#[test]
fn timer_slack_virtual_state_is_isolated_from_physical_tracee() {
    // This test drives `spawn_fn_with_config` directly instead of through
    // detcore-testutils, so it runs on a thread with an explicit stack
    // here: a debug Detcore session overflows the test thread's default
    // 2 MiB stack under plain `cargo test`.
    std::thread::Builder::new()
        .name("timer_slack_virtual_state_is_isolated_from_physical_tracee".to_owned())
        .stack_size(16 << 20)
        .spawn(timer_slack_virtual_state_is_isolated_from_physical_tracee_body)
        .unwrap()
        .join()
        .unwrap();
}

fn timer_slack_virtual_state_is_isolated_from_physical_tracee_body() {
    const PHYSICAL_SENTINEL_NS: libc::c_int = 7_654_321;
    const VIRTUAL_REQUEST_NS: libc::c_int = 1_000_000_000;
    const VIRTUAL_PROC_REQUEST_NS: libc::c_int = 888_888_888;

    struct RestoreTimerSlack(libc::c_int);
    impl Drop for RestoreTimerSlack {
        fn drop(&mut self) {
            assert_eq!(unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, self.0) }, 0);
        }
    }

    let original = unsafe { libc::prctl(libc::PR_GET_TIMERSLACK) };
    assert!(original >= 0);
    let _restore = RestoreTimerSlack(original);
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, PHYSICAL_SENTINEL_NS) },
        0
    );

    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            std::mem::size_of::<TimerSlackBracketState>(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    let bracket = mapping.cast::<TimerSlackBracketState>();
    unsafe {
        bracket.write(TimerSlackBracketState {
            stage: AtomicU8::new(0),
            physical_before: AtomicI32::new(-1),
            physical_after: AtomicI32::new(-1),
        })
    };

    let config = detcore_testutils::prepare_ptrace_timer_config(detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        proc_level: detcore_model::config::ProcLevel::Standard,
        ..Default::default()
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let tracer = reverie_ptrace::spawn_fn_with_config::<
            detcore::Detcore<detcore::SeededMode<PhysicalTimerSlackProbe>>,
            _,
        >(
            move || unsafe {
                let bracket = &*bracket;
                assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), 50_000);
                assert_eq!(
                    std::fs::read_to_string("/proc/self/timerslack_ns")
                        .unwrap()
                        .trim(),
                    "50000"
                );
                bracket
                    .physical_before
                    .store(libc::prctl(libc::PR_GET_DUMPABLE), Ordering::Release);
                bracket.stage.store(1, Ordering::Release);
                while bracket.stage.load(Ordering::Acquire) != 2 {
                    std::hint::spin_loop();
                }

                assert_eq!(libc::prctl(libc::PR_SET_TIMERSLACK, VIRTUAL_REQUEST_NS), 0);
                assert_eq!(libc::prctl(libc::PR_GET_TIMERSLACK), VIRTUAL_REQUEST_NS);
                assert_eq!(
                    std::fs::read_to_string("/proc/self/timerslack_ns")
                        .unwrap()
                        .trim(),
                    VIRTUAL_REQUEST_NS.to_string()
                );
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/proc/self/timerslack_ns")
                    .unwrap()
                    .write_all(b"888888888\n")
                    .unwrap();
                assert_eq!(
                    libc::prctl(libc::PR_GET_TIMERSLACK),
                    VIRTUAL_PROC_REQUEST_NS
                );
                bracket
                    .physical_after
                    .store(libc::prctl(libc::PR_GET_DUMPABLE), Ordering::Release);
                bracket.stage.store(3, Ordering::Release);
                while bracket.stage.load(Ordering::Acquire) != 4 {
                    std::hint::spin_loop();
                }
            },
            config,
            true,
        )
        .await
        .unwrap();
        let bracket = unsafe { &*bracket };

        async fn await_stage(stage: &AtomicU8, expected: u8) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while stage.load(Ordering::Acquire) != expected {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("tracee did not reach stage {expected}"));
        }

        let controller = async {
            await_stage(&bracket.stage, 1).await;
            assert_eq!(
                bracket.physical_before.load(Ordering::Acquire),
                PHYSICAL_SENTINEL_NS,
                "the launcher's physical timer slack must not seed virtual state"
            );
            bracket.stage.store(2, Ordering::Release);

            await_stage(&bracket.stage, 3).await;
            assert_eq!(
                bracket.physical_after.load(Ordering::Acquire),
                PHYSICAL_SENTINEL_NS,
                "a virtual timer-slack update must not mutate the physical tracee"
            );
            bracket.stage.store(4, Ordering::Release);
        };
        let ((), trace_result) = tokio::join!(controller, tracer.wait_with_output());
        let (output, _) = trace_result.unwrap();
        assert_eq!(output.status, ExitStatus::Exited(0));
    });

    assert_eq!(
        unsafe { libc::munmap(mapping, std::mem::size_of::<TimerSlackBracketState>()) },
        0
    );
}

#[test]
fn sched_affinity_is_normalized_to_virtual_cpu_zero() {
    det_test_fn_sequential_without_pmu(|| {
        const VIRTUAL_CPUSET_BYTES: usize = 16;

        let mut mask = [0xaa_u8; 32];
        let result = unsafe {
            libc::syscall(
                libc::SYS_sched_getaffinity,
                0,
                mask.len(),
                mask.as_mut_ptr(),
            )
        };
        assert_eq!(result, VIRTUAL_CPUSET_BYTES as libc::c_long);
        assert_eq!(mask[0], 1);
        assert!(mask[1..VIRTUAL_CPUSET_BYTES].iter().all(|byte| *byte == 0));
        assert!(
            mask[VIRTUAL_CPUSET_BYTES..]
                .iter()
                .all(|byte| *byte == 0xaa),
            "sched_getaffinity must not overwrite bytes beyond its return value"
        );

        // An 8-byte set, which CPU_ALLOC gives for the one CPU that
        // _SC_NPROCESSORS_CONF reports, covers the one virtual CPU: Linux
        // copies min(len, its mask size) and returns that count.
        mask.fill(0xaa);
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0, 8, mask.as_mut_ptr()) },
            8
        );
        assert_eq!(mask[0], 1);
        assert!(mask[1..8].iter().all(|byte| *byte == 0));
        assert!(
            mask[8..].iter().all(|byte| *byte == 0xaa),
            "sched_getaffinity must not overwrite bytes beyond its return value"
        );
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_sched_getaffinity, 0, 0, mask.as_mut_ptr()) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        let mut short_mask = [0_u8; VIRTUAL_CPUSET_BYTES - 1];
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_getaffinity,
                    0,
                    short_mask.len(),
                    short_mask.as_mut_ptr(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_getaffinity,
                    0,
                    VIRTUAL_CPUSET_BYTES + 1,
                    mask.as_mut_ptr(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_getaffinity,
                    0,
                    short_mask.len(),
                    std::ptr::null_mut::<u8>(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_getaffinity,
                    0,
                    VIRTUAL_CPUSET_BYTES,
                    std::ptr::null_mut::<u8>(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT)
        );

        let requested = [1_u8 << 1];
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_setaffinity,
                    0,
                    requested.len(),
                    requested.as_ptr(),
                )
            },
            0
        );

        assert_eq!(
            unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0, 0, requested.as_ptr(),) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_setaffinity,
                    0,
                    requested.len(),
                    std::ptr::null::<u8>(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT)
        );

        let empty_request = [0_u8];
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_setaffinity,
                    0,
                    empty_request.len(),
                    empty_request.as_ptr(),
                )
            },
            0,
            "even an empty requested set is normalized to virtual CPU 0"
        );

        mask.fill(0xaa);
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_sched_getaffinity,
                    0,
                    mask.len(),
                    mask.as_mut_ptr(),
                )
            },
            VIRTUAL_CPUSET_BYTES as libc::c_long
        );
        assert_eq!(mask[0], 1);
        assert!(mask[1..VIRTUAL_CPUSET_BYTES].iter().all(|byte| *byte == 0));
    });
}

#[test]
fn waitid_polls_until_child_exit_and_supports_wnohang() {
    det_test_fn_sequential_without_pmu(|| {
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);

        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork should succeed");
        if child == 0 {
            unsafe {
                libc::close(pipe[1]);
                let mut byte = 0_u8;
                let read = libc::read(pipe[0], (&mut byte as *mut u8).cast(), 1);
                libc::close(pipe[0]);
                libc::_exit(if read == 1 { 42 } else { 1 });
            }
        }

        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        usage.ru_maxrss = 123;
        unsafe {
            libc::close(pipe[0]);
        }

        let mut invalid_options_info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PID,
                    child,
                    &mut invalid_options_info,
                    0,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            -1,
            "no event option is EINVAL, with the six zeroed fields stored"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PID,
                    child,
                    std::ptr::null_mut::<libc::siginfo_t>(),
                    libc::WEXITED | libc::WNOHANG,
                    &mut usage,
                )
            },
            0
        );
        assert_eq!(usage.ru_maxrss, 123);

        // With a status destination even a no-event poll must be able
        // to write the empty result.
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PID,
                    child,
                    std::ptr::without_provenance_mut::<libc::siginfo_t>(1),
                    libc::WEXITED | libc::WNOHANG,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT),
            "a faulting infop faults; it isn't an argument error"
        );

        let mut pgrp_info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PGID,
                    0,
                    &mut pgrp_info,
                    libc::WEXITED | libc::WNOHANG,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            0
        );
        assert_eq!(unsafe { pgrp_info.si_pid() }, 0);

        let pidfd =
            unsafe { libc::syscall(libc::SYS_pidfd_open, child, libc::O_NONBLOCK) } as libc::c_int;
        assert!(pidfd >= 0, "pidfd_open with O_NONBLOCK should succeed");
        let mut pidfd_info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let pidfd_wait = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                pidfd,
                &mut pidfd_info,
                libc::WEXITED,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        assert_eq!(pidfd_wait, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EAGAIN)
        );
        // With WNOHANG, the same O_NONBLOCK pidfd keeps Linux's no-event
        // answer: 0, with infop's fields stored as zeros. The sentinel fill
        // makes those zero checks fail unless waitid stores them.
        let mut pidfd_nohang_info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        unsafe {
            std::ptr::write_bytes(
                (&mut pidfd_nohang_info as *mut libc::siginfo_t).cast::<u8>(),
                0xa5,
                std::mem::size_of::<libc::siginfo_t>(),
            )
        };
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PIDFD,
                    pidfd,
                    &mut pidfd_nohang_info,
                    libc::WEXITED | libc::WNOHANG,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            0
        );
        assert_eq!(unsafe { pidfd_nohang_info.si_pid() }, 0);
        assert_eq!(pidfd_nohang_info.si_signo, 0);
        assert_eq!(unsafe { libc::close(pidfd) }, 0);

        // The blocking P_PIDFD form now waits for its child; see
        // waitid_blocking_pidfd_waits_for_child_exit.

        // Linux kernel/exit.c, SYSCALL_DEFINE5(waitid), returns the wait
        // result without copying siginfo when the caller omits it.
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PID,
                    child,
                    std::ptr::null_mut::<libc::siginfo_t>(),
                    libc::WEXITED | libc::WNOHANG,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            0,
            "a null infop copies nothing and keeps the no-event answer"
        );

        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let no_event = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PID,
                child,
                &mut info,
                libc::WEXITED | libc::WNOHANG,
                &mut usage,
            )
        };
        assert_eq!(no_event, 0);
        assert_eq!(unsafe { info.si_pid() }, 0);
        assert_eq!(usage.ru_maxrss, 123);

        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(pipe[1], (&byte as *const u8).cast(), 1) },
            1
        );
        unsafe {
            libc::close(pipe[1]);
        }

        let waited = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PID,
                child,
                &mut info,
                libc::WEXITED,
                &mut usage,
            )
        };
        assert_eq!(waited, 0);
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
        assert_eq!(unsafe { info.si_utime() }, 0);
        assert_eq!(unsafe { info.si_stime() }, 0);
        assert_eq!(usage.ru_utime.tv_sec, 0);
        assert_eq!(usage.ru_utime.tv_usec, 0);
        assert_eq!(usage.ru_stime.tv_sec, 0);
        assert_eq!(usage.ru_stime.tv_usec, 0);
        assert_eq!(usage.ru_maxrss, 0);
    });
}

#[test]
fn waitid_blocking_pidfd_waits_for_child_exit() {
    det_test_fn_sequential_without_pmu(|| {
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork should succeed");
        if child == 0 {
            // A virtual-time sleep, so the parent's blocking wait parks
            // before the exit it reports; the assertions do not depend on it.
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            };
            unsafe {
                libc::nanosleep(&pause, std::ptr::null_mut());
                libc::_exit(42);
            }
        }
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child, 0) } as libc::c_int;
        assert!(pidfd >= 0, "blocking pidfd_open should succeed");
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PIDFD,
                    pidfd,
                    &mut info,
                    libc::WEXITED,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            },
            0
        );
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
        assert_eq!(unsafe { libc::close(pidfd) }, 0);
    });
}

#[test]
fn waitid_blocking_pidfd_keeps_its_child_when_the_number_is_reused() {
    det_test_fn_sequential_without_pmu(|| {
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork should succeed");
        if child == 0 {
            unsafe {
                libc::close(pipe[1]);
                let mut byte = 0_u8;
                let read = libc::read(pipe[0], (&mut byte as *mut u8).cast(), 1);
                libc::_exit(if read == 1 { 42 } else { 1 });
            }
        }
        unsafe { libc::close(pipe[0]) };
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child, 0) } as libc::c_int;
        assert!(pidfd >= 0, "blocking pidfd_open should succeed");
        let writer = pipe[1];
        let helper = reuse_number_and_release(pidfd, writer);
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                pidfd,
                &mut info,
                libc::WEXITED,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        helper.join().expect("helper thread");
        assert_eq!(
            waited, 0,
            "the retained child, not the reused number, is waited for"
        );
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
        assert_eq!(unsafe { libc::close(pidfd) }, 0);
    });
}

#[test]
fn waitid_wnohang_through_an_untracked_clone_pidfd_reports_its_child() {
    det_test_fn_sequential_without_pmu(|| {
        // Detcore leaves the pidfd of a CLONE_FILES child out of its
        // descriptor model (`clone_pidfd_address`), so this descriptor is
        // open but unknown to Detcore. Linux resolves it, so a polled WNOHANG
        // wait through it reports the child.
        let mut pidfd: libc::c_int = -1;
        let child = unsafe {
            libc::syscall(
                libc::SYS_clone,
                (libc::CLONE_PIDFD | libc::CLONE_FILES | libc::SIGCHLD) as libc::c_ulong,
                0,
                &mut pidfd as *mut libc::c_int,
                0,
                0,
            )
        };
        assert!(child >= 0, "clone should succeed");
        if child == 0 {
            unsafe { libc::_exit(42) };
        }
        let child = child as libc::pid_t;
        assert!(pidfd >= 0, "CLONE_PIDFD should store a pidfd");
        let tick = libc::timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let mut polls = 0;
        loop {
            let polled = unsafe {
                libc::syscall(
                    libc::SYS_waitid,
                    libc::P_PIDFD,
                    pidfd,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG,
                    std::ptr::null_mut::<libc::rusage>(),
                )
            };
            assert_eq!(
                polled,
                0,
                "a WNOHANG wait through the untracked pidfd failed: {}",
                std::io::Error::last_os_error()
            );
            if unsafe { info.si_pid() } != 0 {
                break;
            }
            polls += 1;
            assert!(polls < 10_000, "no WNOHANG poll reported the child's exit");
            unsafe { libc::nanosleep(&tick, std::ptr::null_mut()) };
        }
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
        assert_eq!(unsafe { libc::close(pidfd) }, 0);
    });
}

#[test]
fn waitid_pidfd_answers_einval_for_a_negative_id() {
    det_test_fn_sequential_without_pmu(|| {
        // Linux reads the id as a 32-bit pid_t and refuses a negative
        // P_PIDFD id with EINVAL before it looks up any descriptor
        // (`kernel_waitid_prepare`, kernel/exit.c), in the blocking and the
        // WNOHANG form alike. Each id is a full register: -1 sign-extended,
        // -1 zero-extended (as glibc passes an id_t), and INT_MIN.
        const NEGATIVE_IDS: [libc::c_long; 3] =
            [-1, 0x0000_0000_ffff_ffff, libc::pid_t::MIN as libc::c_long];
        for options in [libc::WEXITED, libc::WEXITED | libc::WNOHANG] {
            for id in NEGATIVE_IDS {
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let result = unsafe {
                    libc::syscall(
                        libc::SYS_waitid,
                        libc::P_PIDFD,
                        id,
                        &mut info,
                        options,
                        std::ptr::null_mut::<libc::rusage>(),
                    )
                };
                assert_eq!(
                    result, -1,
                    "waitid(P_PIDFD, {id:#x}, {options:#x}) unexpectedly succeeded"
                );
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EINVAL),
                    "waitid(P_PIDFD, {id:#x}, {options:#x}) returned the wrong errno"
                );
            }
        }
    });
}

#[test]
fn waitid_pidfd_stop_continue_probe_keeps_its_child_across_a_hand_off() {
    // A pinned schedule seed, so the interleaving the test needs is the same
    // on every run.
    const SEED: u64 = 1;
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        runs_post_fork: detcore::RunsPostFork::Child,
        sched_seed: Some(SEED),
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(
        true,
        waitid_pidfd_stop_continue_probe_body,
        config,
        detcore_testutils::expect_success,
    );
}

/// A stopped or continued state, which the scheduler does not model, is
/// probed in the kernel in one shot, after the probe's resource request has
/// let other threads run. Linux resolves a pidfd once, at entry
/// (`kernel_waitid_prepare`, kernel/exit.c), so the probe must name the
/// pidfd's process and not the guest's descriptor number, which a helper
/// thread here replaces with a pipe end in every round. The child runs,
/// blocked on a pipe, so the probe finds no event.
fn waitid_pidfd_stop_continue_probe_body() {
    const ROUNDS: i32 = 8;
    let mut pipe = [0; 2];
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork should succeed");
    if child == 0 {
        unsafe {
            libc::close(pipe[1]);
            let mut byte = 0_u8;
            let read = libc::read(pipe[0], (&mut byte as *mut u8).cast(), 1);
            libc::_exit(if read == 1 { 42 } else { 1 });
        }
    }
    unsafe { libc::close(pipe[0]) };
    let mut spare = [0; 2];
    assert_eq!(unsafe { libc::pipe(spare.as_mut_ptr()) }, 0);
    let spare_read = spare[0];
    // The round's pidfd number, the round the main thread has begun (-1 to
    // stop), and the last round whose number the helper has replaced.
    let slot = std::sync::Arc::new(AtomicI32::new(-1));
    let go = std::sync::Arc::new(AtomicI32::new(0));
    let done = std::sync::Arc::new(AtomicI32::new(0));
    let helper = {
        let (slot, go, done) = (slot.clone(), go.clone(), done.clone());
        std::thread::spawn(move || {
            let mut seen = 0;
            loop {
                let round = go.load(Ordering::SeqCst);
                if round < 0 {
                    break;
                }
                if round != seen {
                    // dup2 closes the pidfd and reuses its number in one step.
                    let number = slot.load(Ordering::SeqCst);
                    assert_eq!(unsafe { libc::dup2(spare_read, number) }, number);
                    seen = round;
                    done.store(round, Ordering::SeqCst);
                }
                // Nothing preempts a spinning thread without a timeslice
                // bound, so it yields.
                unsafe { libc::sched_yield() };
            }
        })
    };
    let mut inside = 0;
    for round in 1..=ROUNDS {
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child, 0) } as libc::c_int;
        assert!(pidfd >= 0, "round {round}: pidfd_open should succeed");
        slot.store(pidfd, Ordering::SeqCst);
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        go.store(round, Ordering::SeqCst);
        // No syscall between the store and the wait, and no preemption: the
        // helper replaces the number at a hand-off inside the wait, or after.
        let waited = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                pidfd,
                &mut info,
                libc::WSTOPPED | libc::WCONTINUED | libc::WNOHANG,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        let error = std::io::Error::last_os_error();
        if done.load(Ordering::SeqCst) == round {
            inside += 1;
        }
        assert_eq!(
            waited, 0,
            "round {round}: the wait resolved its descriptor after entry, where another thread \
             had replaced it: {error}"
        );
        assert_eq!(
            unsafe { info.si_pid() },
            0,
            "round {round}: a running child has no stop or continue to report"
        );
        while done.load(Ordering::SeqCst) != round {
            unsafe { libc::sched_yield() };
        }
        assert_eq!(unsafe { libc::close(pidfd) }, 0);
    }
    go.store(-1, Ordering::SeqCst);
    helper.join().expect("helper thread");
    assert!(
        inside > 0,
        "no replacement landed inside a wait in {ROUNDS} rounds, so nothing was checked"
    );
    // Release the child and reap it.
    let byte = 1_u8;
    assert_eq!(
        unsafe { libc::write(pipe[1], (&byte as *const u8).cast(), 1) },
        1
    );
    unsafe { libc::close(pipe[1]) };
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 42);
    unsafe {
        libc::close(spare[0]);
        libc::close(spare[1]);
    }
}

#[test]
fn waitid_blocking_through_a_tracked_clone_pidfd_reaps_its_child() {
    det_test_fn_sequential_without_pmu(|| {
        // A CLONE_PIDFD child that shares neither the caller's memory nor its
        // descriptor table: Detcore tracks its pidfd with the child's
        // identity (`register_clone_pidfd`), so a blocking wait through it
        // is retained and reaps the child from the model alone, without
        // asking the host kernel what the descriptor names.
        let mut pidfd: libc::c_int = -1;
        let child = unsafe {
            libc::syscall(
                libc::SYS_clone,
                (libc::CLONE_PIDFD | libc::SIGCHLD) as libc::c_ulong,
                0,
                &mut pidfd as *mut libc::c_int,
                0,
                0,
            )
        };
        assert!(child >= 0, "clone should succeed");
        if child == 0 {
            // A virtual-time sleep, so the parent's blocking wait parks
            // before the exit it reports; the assertions do not depend on it.
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            };
            unsafe {
                libc::nanosleep(&pause, std::ptr::null_mut());
                libc::_exit(42);
            }
        }
        let child = child as libc::pid_t;
        assert!(pidfd >= 0, "CLONE_PIDFD should store a pidfd");
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                pidfd,
                &mut info,
                libc::WEXITED,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        assert_eq!(
            waited,
            0,
            "a blocking wait through the tracked clone pidfd failed: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
        assert_eq!(unsafe { libc::close(pidfd) }, 0);
    });
}

/// A child Detcore leaves the pidfd of out of its model, gated on a pipe
/// the caller releases: `(child, pidfd, gate writer)`. CLONE_FILES is the
/// shape a Rust guest can make safely; Go's vfork shape runs in
/// `tests/c/clone_pidfd.c`, and both reach the wait untracked for the same
/// reason (`clone_pidfd_address`).
fn untracked_clone_child_with(exit_signal: libc::c_int) -> (libc::pid_t, libc::c_int, libc::c_int) {
    let mut gate = [0; 2];
    assert_eq!(unsafe { libc::pipe(gate.as_mut_ptr()) }, 0);
    let mut pidfd: libc::c_int = -1;
    let child = unsafe {
        libc::syscall(
            libc::SYS_clone,
            (libc::CLONE_PIDFD | libc::CLONE_FILES | exit_signal) as libc::c_ulong,
            0,
            &mut pidfd as *mut libc::c_int,
            0,
            0,
        )
    };
    assert!(child >= 0, "clone should succeed");
    if child == 0 {
        unsafe {
            let mut byte = 0_u8;
            let read = libc::read(gate[0], (&mut byte as *mut u8).cast(), 1);
            libc::_exit(if read == 1 { 42 } else { 1 });
        }
    }
    assert!(pidfd >= 0, "CLONE_PIDFD should store a pidfd");
    (child as libc::pid_t, pidfd, gate[1])
}

fn untracked_clone_child() -> (libc::pid_t, libc::c_int, libc::c_int) {
    untracked_clone_child_with(libc::SIGCHLD)
}

/// A helper that replaces `pidfd`'s number with a pipe end while a wait
/// is parked on it, then releases the gated child.
fn reuse_number_and_release(
    pidfd: libc::c_int,
    writer: libc::c_int,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: 10_000_000,
        };
        unsafe { libc::nanosleep(&pause, std::ptr::null_mut()) };
        let mut spare = [0; 2];
        assert_eq!(unsafe { libc::pipe(spare.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::dup2(spare[0], pidfd) }, pidfd);
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(writer, (&byte as *const u8).cast(), 1) },
            1
        );
        unsafe {
            libc::close(spare[0]);
            libc::close(spare[1]);
            libc::close(writer);
        }
    })
}

/// A blocking `waitid(P_PIDFD)` with `info` filled with a sentinel first,
/// so a copyout shows in the six fields and nowhere else.
fn blocking_pidfd_wait_with(
    pidfd: libc::c_int,
    info: &mut libc::siginfo_t,
    options: libc::c_int,
) -> libc::c_long {
    unsafe {
        std::ptr::write_bytes(
            (info as *mut libc::siginfo_t).cast::<u8>(),
            0xa5,
            std::mem::size_of::<libc::siginfo_t>(),
        );
        libc::syscall(
            libc::SYS_waitid,
            libc::P_PIDFD,
            pidfd,
            info,
            options,
            std::ptr::null_mut::<libc::rusage>(),
        )
    }
}

fn blocking_pidfd_wait(pidfd: libc::c_int, info: &mut libc::siginfo_t) -> libc::c_long {
    blocking_pidfd_wait_with(pidfd, info, libc::WEXITED)
}

fn assert_zeroed_waitid_error(info: &libc::siginfo_t) {
    assert_eq!(info.si_signo, 0);
    assert_eq!(info.si_errno, 0);
    assert_eq!(info.si_code, 0);
    assert_eq!(unsafe { info.si_pid() }, 0);
    assert_eq!(unsafe { info.si_uid() }, 0);
    assert_eq!(unsafe { info.si_status() }, 0);
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (info as *const libc::siginfo_t).cast::<u8>(),
            std::mem::size_of::<libc::siginfo_t>(),
        )
    };
    assert_eq!(bytes[12], 0xa5, "the padding is not Linux's to write");
}

#[test]
fn waitid_blocking_through_an_untracked_clone_pidfd_keeps_its_child() {
    det_test_fn_sequential_ptrace(|| {
        // The wait resolves the untracked pidfd at entry, in the caller's
        // turn, and retains the process. A helper then replaces the
        // number with a pipe end while the wait is parked and releases
        // the child, so a wait that polled the number would answer EBADF
        // where Linux reaps the child. Go's os/exec is the real program
        // behind this: its vfork pidfd is untracked for the same reason,
        // and the typed refusal stopped the whole run.
        let (child, pidfd, writer) = untracked_clone_child();
        let helper = reuse_number_and_release(pidfd, writer);
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = blocking_pidfd_wait(pidfd, &mut info);
        let error = std::io::Error::last_os_error();
        helper.join().expect("helper thread");
        assert_eq!(
            waited, 0,
            "the retained child, not the reused number, is waited for: {error}"
        );
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
    });
}

#[test]
fn waitid_blocking_through_a_reaped_untracked_pidfd_answers_echild() {
    det_test_fn_sequential_ptrace(|| {
        // The kernel prints no process for a pidfd whose child was
        // reaped, and Linux answers ECHILD with the zeroed fields rather
        // than refusing a descriptor it can still name.
        let (child, pidfd, writer) = untracked_clone_child();
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(writer, (&byte as *const u8).cast(), 1) },
            1
        );
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(blocking_pidfd_wait(pidfd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_zeroed_waitid_error(&info);
    });
}

#[test]
fn waitid_blocking_through_a_regular_file_answers_ebadf() {
    // One file per test process, named before the helper, as the flock
    // test names its lock file.
    use std::os::unix::ffi::OsStrExt;
    static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut file_path = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    file_path.push(format!(
        "detcore-waitid-regular-{}-{id}",
        std::process::id()
    ));
    let path = std::ffi::CString::new(file_path.as_os_str().as_bytes())
        .expect("file path contains no NUL");
    det_test_fn_sequential_ptrace(move || {
        // Detcore models a regular file without knowing whether it is a
        // pidfd received from outside, so the model alone cannot answer.
        // The host descriptor settles it, and Linux's EBADF stands in
        // place of a refusal.
        let fd = unsafe {
            libc::open(
                path.as_bytes_with_nul().as_ptr().cast(),
                libc::O_CREAT | libc::O_CLOEXEC | libc::O_RDWR | libc::O_TRUNC,
                0o600,
            )
        };
        assert!(fd >= 0, "open errno={:?}", nix::errno::Errno::last());
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(blocking_pidfd_wait(fd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_zeroed_waitid_error(&info);
        // A faulting output wins over the proven errno, as Linux's stores
        // on the way out do.
        let faulted = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                fd,
                1_usize,
                libc::WEXITED,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        assert_eq!(faulted, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EFAULT)
        );
        let path_fd = unsafe {
            libc::open(
                path.as_bytes_with_nul().as_ptr().cast(),
                libc::O_CLOEXEC | libc::O_PATH,
            )
        };
        assert!(path_fd >= 0);
        assert_eq!(blocking_pidfd_wait(path_fd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_zeroed_waitid_error(&info);
        assert_eq!(unsafe { libc::close(path_fd) }, 0);
        // A regular file is unknown to the model, so a nonblocking one
        // reaches the host flags read and then the kernel's one-shot
        // answer, with no classification in between.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        assert_eq!(blocking_pidfd_wait(fd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_zeroed_waitid_error(&info);
        assert_eq!(unsafe { libc::close(fd) }, 0);
        // A closed number, missing from a table the reader can list.
        assert_eq!(blocking_pidfd_wait(fd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_zeroed_waitid_error(&info);
        unsafe { libc::unlink(path.as_bytes_with_nul().as_ptr().cast()) };
    });
}

#[test]
fn waitid_clone_child_through_an_untracked_pidfd_keeps_its_child() {
    det_test_fn_sequential_ptrace(|| {
        // Go's own path, parked. A child with no exit signal isn't a
        // terminal child the scheduler models, so the wait stays on the
        // legacy kernel-poll loop with __WCLONE, while a helper replaces
        // the number and then releases the child. The probes have to name
        // the retained process throughout; the zombie-by-entry guest in
        // clone_pidfd.c can't show that.
        const WCLONE: libc::c_int = 0x8000_0000_u32 as libc::c_int;
        let (child, pidfd, writer) = untracked_clone_child_with(0);
        let helper = reuse_number_and_release(pidfd, writer);
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = blocking_pidfd_wait_with(pidfd, &mut info, libc::WEXITED | WCLONE);
        let error = std::io::Error::last_os_error();
        helper.join().expect("helper thread");
        assert_eq!(
            waited, 0,
            "the parked clone child, not the reused number, is waited for: {error}"
        );
        assert_eq!(unsafe { info.si_pid() }, child);
        assert_eq!(info.si_code, libc::CLD_EXITED);
        assert_eq!(unsafe { info.si_status() }, 42);
    });
}

#[test]
fn waitid_blocking_through_an_autoreaped_untracked_pidfd_answers_echild() {
    det_test_fn_sequential_ptrace(|| {
        // With SIGCHLD ignored the scheduler consumes the exit at the
        // logical exit, while the host task can still be tearing down
        // and its fdinfo can still print the number. The wait has to
        // answer from the scheduler's gone record, not from that race.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        let (_child, pidfd, writer) = untracked_clone_child();
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(writer, (&byte as *const u8).cast(), 1) },
            1
        );
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        unsafe { libc::nanosleep(&pause, std::ptr::null_mut()) };
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        assert_eq!(blocking_pidfd_wait(pidfd, &mut info), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_zeroed_waitid_error(&info);
    });
}

#[test]
fn waitid_thread_pidfd_answers_echild() {
    extern "C" fn gated_thread(gate: *mut libc::c_void) -> libc::c_int {
        let mut byte = 0_u8;
        unsafe {
            libc::read(gate as libc::c_int, (&mut byte as *mut u8).cast(), 1);
        }
        0
    }
    det_test_fn_sequential_ptrace(|| {
        // No thread sits on any process's children list, so Linux's wait
        // through a thread pidfd is ECHILD in every option shape. The
        // clone below is untracked for the same reason Go's is, so the
        // host read is what names it. Glibc's clone wrapper does the
        // spawning, since a raw SYS_clone would return through a stack
        // frame the new thread doesn't have.
        let mut gate = [0; 2];
        assert_eq!(unsafe { libc::pipe(gate.as_mut_ptr()) }, 0);
        let mut stack = vec![0_u8; 1 << 16];
        let top = unsafe { stack.as_mut_ptr().add(stack.len()) };
        let top = (top as usize & !15) as *mut u8;
        let mut pidfd: libc::c_int = -1;
        let thread = unsafe {
            libc::clone(
                gated_thread,
                top.cast(),
                libc::CLONE_PIDFD | libc::CLONE_VM | libc::CLONE_THREAD | libc::CLONE_SIGHAND,
                gate[0] as *mut libc::c_void,
                &mut pidfd,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        assert!(thread > 0, "clone errno={:?}", nix::errno::Errno::last());
        assert!(pidfd >= 0);
        const WCLONE: libc::c_int = 0x8000_0000_u32 as libc::c_int;
        let answers_echild = |options: libc::c_int| {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(blocking_pidfd_wait_with(pidfd, &mut info, options), -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD),
                "options {options:#x}"
            );
            assert_zeroed_waitid_error(&info);
        };
        for options in [
            libc::WEXITED,
            libc::WEXITED | WCLONE,
            libc::WEXITED | 0x4000_0000,
            libc::WSTOPPED,
        ] {
            answers_echild(options);
        }
        // Released and exited, it answers the same. The unit case decides
        // teardown landing between the reads, which a guest can't schedule.
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(gate[1], (&byte as *const u8).cast(), 1) },
            1
        );
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        unsafe { libc::nanosleep(&pause, std::ptr::null_mut()) };
        answers_echild(libc::WEXITED);
        drop(stack);
    });
}

#[test]
fn waitid_untracked_blocking_refuses_where_no_host_read_proves_it() {
    // The default configuration claims no host task reads, as an in-guest
    // backend doesn't. The oracle checks the refusal itself, since the
    // guest errno alone can't tell a named refusal from the narrow
    // EOPNOTSUPP exception.
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config(
        true,
        || {
            let (_child, pidfd, writer) = untracked_clone_child();
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(blocking_pidfd_wait(pidfd, &mut info), -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EOPNOTSUPP)
            );
            assert_zeroed_waitid_error(&info);
            let byte = 1_u8;
            unsafe { libc::write(writer, (&byte as *const u8).cast(), 1) };
        },
        config,
        |output, mut state| {
            assert_eq!(output.status, reverie::ExitStatus::Exited(0));
            assert!(
                state.take_unsupported_syscalls().contains("waitid"),
                "the named refusal fired, not a fail-open errno"
            );
        },
    );
}

#[test]
fn waitid_reads_the_calling_threads_own_table() {
    static RESULT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);
    extern "C" fn waiter(_arg: *mut libc::c_void) -> libc::c_int {
        let (child, pidfd, writer) = untracked_clone_child();
        let byte = 1_u8;
        unsafe { libc::write(writer, (&byte as *const u8).cast(), 1) };
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let waited = blocking_pidfd_wait(pidfd, &mut info);
        let ok =
            waited == 0 && unsafe { info.si_pid() } == child && unsafe { info.si_status() } == 42;
        RESULT.store(i64::from(ok), Ordering::SeqCst);
        0
    }
    det_test_fn_sequential_ptrace(|| {
        // A thread cloned without CLONE_FILES waits on an untracked
        // pidfd its leader doesn't hold. Reading through the leader
        // would answer EBADF for a live child, or retain whatever the
        // leader happened to hold at that number.
        RESULT.store(-1, Ordering::SeqCst);
        let mut stack = vec![0_u8; 1 << 16];
        let top = unsafe { stack.as_mut_ptr().add(stack.len()) };
        let top = (top as usize & !15) as *mut u8;
        let thread = unsafe {
            libc::clone(
                waiter,
                top.cast(),
                libc::CLONE_VM | libc::CLONE_THREAD | libc::CLONE_SIGHAND,
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        assert!(thread > 0, "clone errno={:?}", nix::errno::Errno::last());
        for _ in 0..100 {
            if RESULT.load(Ordering::SeqCst) >= 0 {
                break;
            }
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 10_000_000,
            };
            unsafe { libc::nanosleep(&pause, std::ptr::null_mut()) };
        }
        assert_eq!(RESULT.load(Ordering::SeqCst), 1, "the caller's own pidfd");
    });
}

#[test]
fn wait4_argument_errors_match_linux_and_preserve_children() {
    det_test_fn_sequential_without_pmu(|| {
        // The pid argument is a full register so callers can set its high
        // word; Linux reads only the low 32 bits of this `int` parameter.
        fn wait4_error(pid: libc::c_long, options: libc::c_int, expected: libc::c_int) {
            const STATUS_SENTINEL: libc::c_int = 0x5a5a_5a5a;
            let mut status = STATUS_SENTINEL;
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe {
                std::ptr::write_bytes(
                    (&mut usage as *mut libc::rusage).cast::<u8>(),
                    0x5a,
                    std::mem::size_of::<libc::rusage>(),
                )
            };
            let result = unsafe {
                libc::syscall(
                    libc::SYS_wait4,
                    pid,
                    &mut status,
                    options,
                    &mut usage as *mut libc::rusage,
                )
            };
            assert_eq!(
                result, -1,
                "wait4({pid:#x}, {options:#x}) unexpectedly succeeded"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(expected),
                "wait4({pid:#x}, {options:#x}) returned the wrong errno"
            );
            // Linux copies status and rusage only when wait4 returns a child,
            // so every failure leaves both outputs untouched.
            assert_eq!(
                status, STATUS_SENTINEL,
                "wait4({pid:#x}, {options:#x}) wrote the status output"
            );
            let usage_bytes = unsafe {
                std::slice::from_raw_parts(
                    (&usage as *const libc::rusage).cast::<u8>(),
                    std::mem::size_of::<libc::rusage>(),
                )
            };
            assert!(
                usage_bytes.iter().all(|&byte| byte == 0x5a),
                "wait4({pid:#x}, {options:#x}) wrote the rusage output"
            );
        }
        const INT_MIN: libc::c_long = libc::pid_t::MIN as libc::c_long;
        // INT_MIN above is sign-extended, so its high word is 0xffff_ffff. The
        // values below put INT_MIN in the low 32 bits under high word 0 (INT_MIN
        // zero-extended) or 1, and -1 under high word 1.
        const ZERO_HIGH_WORD_INT_MIN: libc::c_long = 0x0000_0000_8000_0000;
        const HIGH_WORD_INT_MIN: libc::c_long = 0x0000_0001_8000_0000;
        const HIGH_WORD_MINUS_ONE: libc::c_long = 0x0000_0001_ffff_ffff;

        fn spawn_exiting_child(exit_status: libc::c_int) -> libc::pid_t {
            let child = unsafe { libc::fork() };
            assert!(child >= 0, "fork should succeed");
            if child == 0 {
                unsafe { libc::_exit(exit_status) };
            }
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        child as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                },
                0
            );
            assert_eq!(unsafe { info.si_pid() }, child);
            assert_eq!(info.si_code, libc::CLD_EXITED);
            assert_eq!(unsafe { info.si_status() }, exit_status);
            child
        }

        fn reap_child(child: libc::pid_t, exit_status: libc::c_int) {
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
            assert!(libc::WIFEXITED(status));
            assert_eq!(libc::WEXITSTATUS(status), exit_status);
        }

        wait4_error(INT_MIN, 0, libc::ESRCH);
        wait4_error(INT_MIN, libc::WNOHANG, libc::ESRCH);
        wait4_error(ZERO_HIGH_WORD_INT_MIN, 0, libc::ESRCH);
        wait4_error(ZERO_HIGH_WORD_INT_MIN, libc::WNOHANG, libc::ESRCH);
        wait4_error(HIGH_WORD_INT_MIN, 0, libc::ESRCH);
        wait4_error(HIGH_WORD_INT_MIN, libc::WNOHANG, libc::ESRCH);
        // Only INT_MIN is refused. INT_MIN + 1 selects process group INT_MAX,
        // which no process can have, so Linux finds no child to wait for.
        wait4_error(INT_MIN + 1, 0, libc::ECHILD);
        wait4_error(INT_MIN + 1, libc::WNOHANG, libc::ECHILD);
        wait4_error(0, libc::WNOHANG, libc::ECHILD);

        let mut release_pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(release_pipe.as_mut_ptr()) }, 0);
        let running_child = unsafe { libc::fork() };
        assert!(running_child >= 0, "fork should succeed");
        if running_child == 0 {
            unsafe {
                libc::close(release_pipe[1]);
                let mut byte = 0_u8;
                let result = libc::read(release_pipe[0], (&mut byte as *mut u8).cast(), 1);
                libc::_exit(if result == 1 { 31 } else { 126 });
            }
        }
        unsafe { libc::close(release_pipe[0]) };
        wait4_error(INT_MIN, libc::WNOHANG, libc::ESRCH);
        let byte = 1_u8;
        assert_eq!(
            unsafe { libc::write(release_pipe[1], (&byte as *const u8).cast(), 1) },
            1
        );
        unsafe { libc::close(release_pipe[1]) };
        reap_child(running_child, 31);

        let zombie_wnohang = spawn_exiting_child(41);
        wait4_error(INT_MIN, libc::WNOHANG, libc::ESRCH);
        wait4_error(ZERO_HIGH_WORD_INT_MIN, libc::WNOHANG, libc::ESRCH);
        wait4_error(HIGH_WORD_INT_MIN, libc::WNOHANG, libc::ESRCH);
        // The zombie is in this process's group, not group INT_MAX.
        wait4_error(INT_MIN + 1, libc::WNOHANG, libc::ECHILD);
        wait4_error(INT_MIN + 1, 0, libc::ECHILD);
        reap_child(zombie_wnohang, 41);

        let zombie_blocking = spawn_exiting_child(42);
        wait4_error(INT_MIN, 0, libc::ESRCH);
        reap_child(zombie_blocking, 42);

        let zombie_untraced = spawn_exiting_child(51);
        wait4_error(INT_MIN, libc::WUNTRACED | libc::WNOHANG, libc::ESRCH);
        reap_child(zombie_untraced, 51);

        let invalid_options_child = spawn_exiting_child(61);
        wait4_error(INT_MIN, 0x10, libc::EINVAL);
        wait4_error(ZERO_HIGH_WORD_INT_MIN, 0x10, libc::EINVAL);
        wait4_error(HIGH_WORD_INT_MIN, 0x10, libc::EINVAL);
        wait4_error(-1, 0x10, libc::EINVAL);
        reap_child(invalid_options_child, 61);

        for bit in 0..u32::BITS {
            let option = (1_u32 << bit) as libc::c_int;
            let expected = if matches!(bit, 0 | 1 | 3 | 29 | 30 | 31) {
                libc::ECHILD
            } else {
                libc::EINVAL
            };
            wait4_error(-1, option, expected);
            wait4_error(HIGH_WORD_MINUS_ONE, option, expected);
        }
    });
}

#[test]
fn ordinary_clone_child_starts_before_parent_resumes() {
    det_test_fn_sequential_without_pmu(|| {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::Ordering;

        let child_started = Arc::new(AtomicBool::new(false));
        let child_flag = Arc::clone(&child_started);

        let child = std::thread::spawn(move || {
            child_flag.store(true, Ordering::SeqCst);
        });

        assert!(
            child_started.load(Ordering::SeqCst),
            "an ordinary clone child must receive its startup turn before the parent resumes"
        );

        child.join().expect("child thread should exit cleanly");
    });
}

#[test]
fn ordinary_clone_parent_mode_can_resume_before_child() {
    det_test_fn_sequential_without_pmu_with_post_fork(detcore::RunsPostFork::Parent, || {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::Ordering;

        let child_started = Arc::new(AtomicBool::new(false));
        let child_flag = Arc::clone(&child_started);

        let child = std::thread::spawn(move || {
            child_flag.store(true, Ordering::SeqCst);
        });

        assert!(
            !child_started.load(Ordering::SeqCst),
            "parent mode must permit the parent to resume before child startup"
        );

        child.join().expect("child thread should exit cleanly");
    });
}

#[test]
fn dup_shares_status_flags_but_not_cloexec() {
    det_test_fn_sequential_without_pmu(|| {
        let mut sockets = [0; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
                    0,
                    sockets.as_mut_ptr(),
                )
            },
            0
        );

        let duplicate = unsafe { libc::fcntl(sockets[0], libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate >= 0);
        assert_ne!(
            unsafe { libc::fcntl(duplicate, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        assert_eq!(
            unsafe { libc::fcntl(sockets[0], libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_ne!(
            unsafe { libc::fcntl(duplicate, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );

        let mut byte = 0_u8;
        assert_eq!(
            unsafe { libc::read(duplicate, (&mut byte as *mut u8).cast(), 1) },
            -1
        );
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EAGAIN);

        assert_eq!(unsafe { libc::close(duplicate) }, 0);
        assert_eq!(unsafe { libc::close(sockets[0]) }, 0);
        assert_eq!(unsafe { libc::close(sockets[1]) }, 0);
    });
}

#[test]
fn fcntl_advisory_set_lock_succeeds() {
    // One lock file per test process, named before the helper so every guest
    // repetition opens the same immutable path: TMPDIR (or /tmp), this test
    // process's pid and a per-process counter. That isolates the fixture from
    // concurrent test processes on one host; no wall clock reaches the guest.
    use std::os::unix::ffi::OsStrExt;
    static NEXT_LOCK_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT_LOCK_ID.fetch_add(1, Ordering::Relaxed);
    let mut lock_path = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    lock_path.push(format!("detcore-fcntl-lock-{}-{id}", std::process::id()));
    let path = std::ffi::CString::new(lock_path.as_os_str().as_bytes())
        .expect("lock path contains no NUL");
    det_test_fn_sequential_without_pmu(move || {
        let path = path.as_bytes_with_nul();
        let fd = unsafe {
            libc::open(
                path.as_ptr().cast(),
                libc::O_CREAT | libc::O_CLOEXEC | libc::O_RDWR | libc::O_TRUNC,
                0o600,
            )
        };
        assert!(fd >= 0, "open errno={:?}", nix::errno::Errno::last());

        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETLK, &lock) },
            0,
            "F_SETLK F_WRLCK errno={:?}",
            nix::errno::Errno::last()
        );

        lock.l_type = libc::F_UNLCK as libc::c_short;
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETLK, &lock) },
            0,
            "F_SETLK F_UNLCK errno={:?}",
            nix::errno::Errno::last()
        );
        assert_eq!(
            unsafe { libc::close(fd) },
            0,
            "close errno={:?}",
            nix::errno::Errno::last()
        );
        assert_eq!(
            unsafe { libc::unlink(path.as_ptr().cast()) },
            0,
            "unlink errno={:?}",
            nix::errno::Errno::last()
        );
    });
}

#[test]
fn bound_port_survives_closing_dup_alias() {
    const LINUX_PID_LIMIT_EXCLUSIVE: u32 = 1 << 22;

    let host_pid = std::process::id();
    assert!(
        host_pid < LINUX_PID_LIMIT_EXCLUSIVE,
        "host PID {host_pid} exceeds the 22-bit Linux PID limit"
    );
    let loopback_address = [
        127,
        0x80 | ((host_pid >> 16) as u8),
        ((host_pid >> 8) & 0xff) as u8,
        (host_pid & 0xff) as u8,
    ];
    // Every address in 127.0.0.0/8 is loopback on Linux. Use 127.128.0.0/10
    // for this test, encoding every bit of Linux's 22-bit PID limit so
    // independent host test processes do not bind the same address and port.
    // Repetitions inside this test process retain one address and still exercise
    // the same deterministic port sequence.
    det_test_fn_sequential_without_pmu(move || {
        fn bind_loopback(fd: libc::c_int, address_bytes: [u8; 4], port: u16) -> libc::c_int {
            let mut address = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: port.to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(address_bytes),
                },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::bind(
                    fd,
                    (&mut address as *mut libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }

        fn socket_name(fd: libc::c_int) -> ([u8; 4], u16) {
            let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockname(
                        fd,
                        (&mut address as *mut libc::sockaddr_in).cast(),
                        &mut length,
                    )
                },
                0
            );
            assert_eq!(length as usize, std::mem::size_of::<libc::sockaddr_in>());
            assert_eq!(address.sin_family, libc::AF_INET as libc::sa_family_t);
            (
                address.sin_addr.s_addr.to_ne_bytes(),
                address.sin_port.to_be(),
            )
        }

        fn socket_option(fd: libc::c_int, option: libc::c_int) -> libc::c_int {
            let mut value = 0;
            let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        option,
                        (&mut value as *mut libc::c_int).cast(),
                        &mut length,
                    )
                },
                0
            );
            assert_eq!(length as usize, std::mem::size_of::<libc::c_int>());
            value
        }

        fn socket_identity(fd: libc::c_int) -> (libc::dev_t, libc::ino_t) {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::fstat(fd, &mut stat) }, 0);
            (stat.st_dev, stat.st_ino)
        }

        let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(socket >= 0);
        let mut first_bound = false;
        for _ in 0..128 {
            if bind_loopback(socket, loopback_address, 0) == 0 {
                first_bound = true;
                break;
            }
            assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EADDRINUSE);
        }
        assert!(first_bound, "no deterministic ephemeral port was available");
        let first_name = socket_name(socket);
        let first_identity = socket_identity(socket);
        assert_eq!(first_name.0, loopback_address);
        assert_ne!(first_name.1, 0);

        let duplicate = unsafe { libc::dup(socket) };
        assert!(duplicate >= 0);
        assert_eq!(socket_identity(duplicate), first_identity);
        assert_eq!(unsafe { libc::close(socket) }, 0);

        assert_ne!(unsafe { libc::fcntl(duplicate, libc::F_GETFD) }, -1);
        assert_eq!(socket_identity(duplicate), first_identity);
        assert_eq!(socket_name(duplicate), first_name);
        assert_eq!(socket_option(duplicate, libc::SO_TYPE), libc::SOCK_STREAM);
        assert_eq!(socket_option(duplicate, libc::SO_ERROR), 0);

        let second = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(second >= 0);
        let second_bind = bind_loopback(second, loopback_address, 0);
        let second_errno = (second_bind == -1).then(nix::errno::Errno::last);
        assert_eq!(
            second_bind, 0,
            "closing one dup alias must not free its bound port reservation: {second_errno:?}"
        );
        let second_name = socket_name(second);
        assert_eq!(second_name.0, loopback_address);
        assert_ne!(second_name.1, first_name.1);
        eprintln!(
            "bound-port state after first alias close: first={:?}:{}, next={:?}:{}, second_bind={}, second_errno={:?}",
            first_name.0, first_name.1, second_name.0, second_name.1, second_bind, second_errno
        );

        assert_eq!(unsafe { libc::close(duplicate) }, 0);

        let reuse = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(reuse >= 0);
        assert_eq!(
            bind_loopback(reuse, loopback_address, first_name.1),
            0,
            "the kernel must release the bound port after the final alias closes"
        );
        assert_eq!(socket_name(reuse), first_name);

        assert_eq!(unsafe { libc::close(reuse) }, 0);
        assert_eq!(unsafe { libc::close(second) }, 0);
    });
}

#[test]
fn unix_autobind_names_are_deterministic() {
    det_test_fn_sequential_without_pmu_expecting(&["dgram=", "stream=", "seqpacket="], || {
        let mut open_fds = Vec::new();
        let mut names = Vec::new();
        for (socket_type, label) in [
            (libc::SOCK_DGRAM, "dgram"),
            (libc::SOCK_STREAM, "stream"),
            (libc::SOCK_SEQPACKET, "seqpacket"),
        ] {
            let fd = unsafe { libc::socket(libc::AF_UNIX, socket_type, 0) };
            assert!(fd >= 0, "{label} socket creation failed");

            let mut requested: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            requested.sun_family = libc::AF_UNIX as libc::sa_family_t;
            assert_eq!(
                unsafe {
                    libc::bind(
                        fd,
                        (&requested as *const libc::sockaddr_un).cast(),
                        std::mem::offset_of!(libc::sockaddr_un, sun_path) as libc::socklen_t,
                    )
                },
                0,
                "{label} autobind failed"
            );

            let mut observed: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            let mut observed_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockname(
                        fd,
                        (&mut observed as *mut libc::sockaddr_un).cast(),
                        &mut observed_len,
                    )
                },
                0,
                "{label} getsockname failed"
            );

            assert_eq!(observed.sun_family, libc::AF_UNIX as libc::sa_family_t);
            assert_eq!(
                observed_len as usize,
                std::mem::offset_of!(libc::sockaddr_un, sun_path) + 6
            );
            assert_eq!(observed.sun_path[0], 0);
            let name = observed.sun_path[1..6]
                .iter()
                .map(|byte| *byte as u8)
                .collect::<Vec<_>>();
            assert!(
                name.iter()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
            );
            emit_line(format!("{label}={}", String::from_utf8(name).unwrap()));
            open_fds.push(fd);
            names.push(observed.sun_path[1..6].to_vec());
        }

        names.sort_unstable();
        names.dedup();
        assert_eq!(
            names.len(),
            3,
            "live autobind sockets must have unique names"
        );
        for fd in open_fds {
            assert_eq!(unsafe { libc::close(fd) }, 0);
        }
    });
}

#[test]
fn netlink_autobind_port_ids_are_deterministic() {
    det_test_fn_sequential_without_pmu_expecting(&["route=", "usersock=", "generic="], || {
        fn bind_netlink(protocol: libc::c_int) -> (libc::c_int, u32) {
            let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, protocol) };
            assert!(fd >= 0, "Netlink socket creation failed for {protocol}");

            let mut requested: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            requested.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            assert_eq!(
                unsafe {
                    libc::bind(
                        fd,
                        (&requested as *const libc::sockaddr_nl).cast(),
                        std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                    )
                },
                0,
                "Netlink autobind failed for {protocol}"
            );

            let mut observed: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            let mut observed_len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            assert_eq!(
                unsafe {
                    libc::getsockname(
                        fd,
                        (&mut observed as *mut libc::sockaddr_nl).cast(),
                        &mut observed_len,
                    )
                },
                0,
                "Netlink getsockname failed for {protocol}"
            );
            assert_eq!(
                observed_len as usize,
                std::mem::size_of::<libc::sockaddr_nl>()
            );
            assert_eq!(observed.nl_family, libc::AF_NETLINK as libc::sa_family_t);
            assert_ne!(observed.nl_pid, 0);
            assert_eq!(observed.nl_groups, 0);
            (fd, observed.nl_pid)
        }

        for (protocol, label) in [
            (libc::NETLINK_ROUTE, "route"),
            (libc::NETLINK_USERSOCK, "usersock"),
            (libc::NETLINK_GENERIC, "generic"),
        ] {
            let (first_fd, first_port_id) = bind_netlink(protocol);
            let (second_fd, second_port_id) = bind_netlink(protocol);
            assert_ne!(first_port_id, second_port_id);
            emit_line(format!("{label}={first_port_id},{second_port_id}"));
            assert_eq!(unsafe { libc::close(first_fd) }, 0);
            assert_eq!(unsafe { libc::close(second_fd) }, 0);
        }
    });
}

/// A process outside the guest that holds one address on the host until it
/// is dropped. It is a forked child, so neither the test process nor the
/// guest (which inherits the test process's descriptors) holds the socket.
/// The child calls only functions that allocate nothing.
struct HostHolder {
    pid: libc::pid_t,
}

impl HostHolder {
    /// Forks a child that runs `bind` (which makes and binds its socket and
    /// says whether that worked) and then waits to be killed. Returns once
    /// the child holds the address, or panics if it could not bind.
    fn hold(bind: fn() -> bool) -> Self {
        let mut ready = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) },
            0,
            "pipe2: {}",
            std::io::Error::last_os_error()
        );
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            unsafe { libc::close(ready[0]) };
            let status = [u8::from(bind())];
            unsafe {
                libc::write(ready[1], status.as_ptr().cast(), 1);
                libc::close(ready[1]);
                loop {
                    libc::pause();
                }
            }
        }
        unsafe { libc::close(ready[1]) };
        let mut status = [0u8];
        let read = unsafe { libc::read(ready[0], status.as_mut_ptr().cast(), 1) };
        unsafe { libc::close(ready[0]) };
        let holder = HostHolder { pid };
        assert!(
            read == 1 && status[0] == 1,
            "the host holder could not bind its address"
        );
        holder
    }
}

impl Drop for HostHolder {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
        }
    }
}

/// A port the host holds on the guest's address does not change the port
/// Detcore gives the guest: a port-0 bind reads 32768, the first candidate,
/// whatever the host holds. The test runs on the host network on purpose,
/// with 127.0.0.42:32768 held there by a process outside the guest.
#[test]
#[ignore = "https://github.com/facebookexperimental/hermit/issues/592: a port held on the host changes the port a guest's bind to port 0 returns"]
fn host_held_port_changes_the_guest_visible_port() {
    fn bind_port_32768() -> bool {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        let address = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 32768u16.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes([127, 0, 0, 42]),
            },
            sin_zero: [0; 8],
        };
        fd >= 0
            && unsafe {
                libc::bind(
                    fd,
                    (&raw const address).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            } == 0
            && unsafe { libc::listen(fd, 1) } == 0
    }
    let _holder = HostHolder::hold(bind_port_32768);
    let config = detcore::Config {
        sequentialize_threads: true,
        deterministic_io: true,
        max_timeslice: None,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config_repetitions_on_host_network(
        2,
        true,
        || {
            let listener =
                std::net::TcpListener::bind((std::net::Ipv4Addr::new(127, 0, 0, 42), 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            emit_line(format!("guest port: {port}"));
            assert_eq!(port, 32768);
        },
        config,
        expect_guest_lines(&["guest port: "]),
    );
}

/// A netlink autobind succeeds when the host already holds the port id
/// Detcore would hand out first (`0x4000_8000`), as Linux's autobind picks
/// another free id. The test runs on the host network on purpose, with
/// that id held there by a process outside the guest.
#[test]
#[ignore = "https://github.com/facebookexperimental/hermit/issues/593: netlink autobind fails with EADDRINUSE when its deterministic port id is taken on the host"]
fn netlink_autobind_succeeds_when_the_deterministic_id_is_taken() {
    fn bind_first_deterministic_id() -> bool {
        let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) };
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        address.nl_pid = 0x4000_8000;
        fd >= 0
            && unsafe {
                libc::bind(
                    fd,
                    (&raw const address).cast(),
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            } == 0
    }
    let _holder = HostHolder::hold(bind_first_deterministic_id);
    let config = detcore::Config {
        max_timeslice: None,
        sequentialize_threads: true,
        runs_post_fork: detcore::RunsPostFork::Child,
        ..Default::default()
    };
    detcore_testutils::det_test_fn_with_config_repetitions_on_host_network(
        2,
        true,
        || {
            let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) };
            assert!(fd >= 0, "netlink socket creation failed");
            let mut requested: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            requested.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            let bound = unsafe {
                libc::bind(
                    fd,
                    (&raw const requested).cast(),
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            emit_line(format!("guest autobind: {bound}"));
            assert_eq!(bound, 0, "netlink autobind failed");
        },
        config,
        expect_guest_lines(&["guest autobind: "]),
    );
}

/// A `FUTEX_WAKE` of one reaches the longest waiter even when another
/// waiter waits again after every wake it receives. Thread A waits once;
/// thread B waits again each time it is woken; the main thread wakes one
/// waiter at a time. Linux wakes waiters of equal priority in arrival order,
/// so the first wake reaches A. When Detcore woke the most recent waiter, B
/// took every wake and A never ran
/// (https://github.com/rrnewton/hermit/issues/3917).
#[test]
fn a_futex_wake_reaches_the_longest_waiter_while_another_waits_again() {
    det_test_fn_sequential_without_pmu_expecting(&["wakes "], || {
        use std::sync::atomic::AtomicU32;
        static WORD: AtomicU32 = AtomicU32::new(0);
        static A_READY: AtomicU32 = AtomicU32::new(0);
        static A_WOKEN: AtomicU32 = AtomicU32::new(0);
        static B_READY: AtomicU32 = AtomicU32::new(0);
        static B_WAKES: AtomicU32 = AtomicU32::new(0);
        static DONE: AtomicU32 = AtomicU32::new(0);
        fn futex(op: libc::c_int, val: u32) -> libc::c_long {
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    WORD.as_ptr(),
                    op | libc::FUTEX_PRIVATE_FLAG,
                    val,
                    std::ptr::null::<libc::timespec>(),
                )
            }
        }
        fn yield_turns(count: usize) {
            for _ in 0..count {
                assert_eq!(unsafe { libc::sched_yield() }, 0);
            }
        }
        // The word stays 0, so every wait blocks until a wake.
        let a = std::thread::spawn(|| {
            A_READY.store(1, Ordering::SeqCst);
            assert_eq!(futex(libc::FUTEX_WAIT, 0), 0);
            A_WOKEN.store(1, Ordering::SeqCst);
        });
        while A_READY.load(Ordering::SeqCst) == 0 {
            yield_turns(1);
        }
        yield_turns(3);
        let b = std::thread::spawn(|| {
            loop {
                B_READY.store(1, Ordering::SeqCst);
                assert_eq!(futex(libc::FUTEX_WAIT, 0), 0);
                if DONE.load(Ordering::SeqCst) == 1 {
                    break;
                }
                B_WAKES.fetch_add(1, Ordering::SeqCst);
            }
        });
        while B_READY.load(Ordering::SeqCst) == 0 {
            yield_turns(1);
        }
        yield_turns(3);
        let mut wakes = 0;
        while A_WOKEN.load(Ordering::SeqCst) == 0 && wakes < 20 {
            assert_eq!(futex(libc::FUTEX_WAKE, 1), 1);
            wakes += 1;
            yield_turns(3);
        }
        let a_woken = A_WOKEN.load(Ordering::SeqCst);
        emit_line(format!(
            "wakes {wakes}, A woken {a_woken}, B woken {}",
            B_WAKES.load(Ordering::SeqCst)
        ));
        DONE.store(1, Ordering::SeqCst);
        assert_eq!(futex(libc::FUTEX_WAKE, u32::MAX >> 1), 1);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(a_woken, 1, "the longest waiter was never woken");
        assert_eq!(wakes, 1, "the first wake did not reach the longest waiter");
    });
}

#[test]
fn shared_futex_modes_are_supported_and_validate_bitsets() {
    det_test_fn_sequential_without_pmu(|| {
        let futex = 0_u32;
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_futex, &futex, libc::FUTEX_WAKE, 1) },
            0,
            "a shared-mode wake with no waiters should succeed"
        );
        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    &futex,
                    libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                    1,
                    std::ptr::null::<libc::timespec>(),
                    std::ptr::null::<u32>(),
                    0,
                )
            },
            -1
        );
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EINVAL);
    });
}

#[test]
fn shared_anonymous_futex_wakes_across_processes() {
    det_test_fn_sequential_without_pmu(|| {
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        let futex = mapping.cast::<u32>();
        unsafe { futex.write(0) };

        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork should succeed");
        if child == 0 {
            let waited = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    futex,
                    libc::FUTEX_WAIT,
                    0,
                    std::ptr::null::<libc::timespec>(),
                    std::ptr::null::<u32>(),
                    0,
                )
            };
            unsafe { libc::_exit(i32::from(waited != 0)) };
        }

        let mut woke = 0;
        for _ in 0..1024 {
            woke = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    futex,
                    libc::FUTEX_WAKE,
                    1,
                    std::ptr::null::<libc::timespec>(),
                    std::ptr::null::<u32>(),
                    0,
                )
            };
            if woke == 1 {
                break;
            }
            assert_eq!(unsafe { libc::sched_yield() }, 0);
        }
        assert_eq!(
            woke, 1,
            "parent should wake the child through the shared mapping"
        );

        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
        assert_eq!(unsafe { libc::munmap(mapping, 4096) }, 0);
    });
}

#[test]
fn dup2_same_fd_preserves_cloexec() {
    det_test_fn_sequential_without_pmu(|| {
        let path = b"/dev/null\0";
        let fd = unsafe { libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );

        assert_eq!(unsafe { libc::dup2(fd, fd) }, fd);
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0,
            "dup2(fd, fd) must leave descriptor flags unchanged"
        );
        assert_eq!(unsafe { libc::close(fd) }, 0);
    });
}

#[test]
fn failed_exec_preserves_shared_fd_table() {
    det_test_fn_sequential_without_pmu(|| {
        use std::ffi::CString;
        use std::sync::Arc;
        use std::sync::atomic::AtomicI32;
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::sync_channel;

        let path = b"/dev/null\0";
        let original = unsafe { libc::open(path.as_ptr().cast(), libc::O_RDONLY) };
        assert!(original >= 0);

        let shared_fd = Arc::new(AtomicI32::new(-1));
        let worker_fd = Arc::clone(&shared_fd);
        let (exec_failed_tx, exec_failed_rx) = sync_channel(0);
        let (continue_tx, continue_rx) = sync_channel(0);
        let (finished_tx, finished_rx) = sync_channel(0);
        let worker = std::thread::spawn(move || {
            let missing = CString::new("/definitely/missing/hermit-exec").expect("valid path");
            let argv = [missing.as_ptr(), std::ptr::null()];
            let envp: [*const libc::c_char; 1] = [std::ptr::null()];
            assert_eq!(
                unsafe { libc::execve(missing.as_ptr(), argv.as_ptr(), envp.as_ptr()) },
                -1
            );
            assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ENOENT);
            exec_failed_tx.send(()).expect("notify parent");
            continue_rx.recv().expect("wait for sibling mutation");

            let fd = worker_fd.load(Ordering::SeqCst);
            let mut byte = 0_u8;
            assert_eq!(
                unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) },
                0,
                "failed exec must restore the exact CLONE_FILES table"
            );
            finished_tx.send(()).expect("notify parent of completion");
        });

        exec_failed_rx.recv().expect("worker should fail exec");
        let duplicate = unsafe { libc::fcntl(original, libc::F_DUPFD, 0) };
        assert!(duplicate >= 0);
        shared_fd.store(duplicate, Ordering::SeqCst);
        continue_tx.send(()).expect("release worker");
        finished_rx
            .recv()
            .expect("worker should observe the duplicate");
        drop(worker);

        assert_eq!(unsafe { libc::close(duplicate) }, 0);
        assert_eq!(unsafe { libc::close(original) }, 0);
    });
}

#[test]
fn futex_wait_bitset_timeout_is_absolute_and_removes_waiter() {
    det_test_fn_sequential_without_pmu(|| {
        fn as_nanos(ts: libc::timespec) -> i128 {
            i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec)
        }

        let futex = 0_u32;
        let mut before = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut before) },
            0
        );
        let mut deadline = before;
        deadline.tv_nsec += 5_000_000;
        if deadline.tv_nsec >= 1_000_000_000 {
            deadline.tv_sec += 1;
            deadline.tv_nsec -= 1_000_000_000;
        }

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    &futex,
                    libc::FUTEX_WAIT_BITSET | libc::FUTEX_PRIVATE_FLAG,
                    0,
                    &deadline,
                    std::ptr::null::<u32>(),
                    1_u32,
                )
            },
            -1
        );
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::ETIMEDOUT);

        let mut after = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut after) },
            0
        );
        let elapsed = as_nanos(after) - as_nanos(before);
        assert!(
            (5_000_000..1_000_000_000).contains(&elapsed),
            "absolute WAIT_BITSET deadline advanced virtual time by {elapsed}ns"
        );

        assert_eq!(
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    &futex,
                    libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                    1,
                    std::ptr::null::<libc::timespec>(),
                    std::ptr::null::<u32>(),
                    1_u32,
                )
            },
            0,
            "timed-out waiter must not remain in the futex queue"
        );
    });
}

// Interception of getrandom and the random devices needs no timer, so the
// test runs without one: with the default timer it returned early on every
// host without perf counters (every GitHub-hosted runner), and on a host
// whose counters work but whose CPU Reverie has no PMU profile for it would
// have panicked reading the clock.
#[test]
fn getrandom_intercepted() {
    let lines = &[
        "SYS_getrandom 1st result: ",
        "/dev/urandom result: ",
        "/dev/random result: ",
    ];
    det_test_fn_without_pmu_expecting(lines, || {
        let mut got: u64 = 0;
        assert_eq!(
            unsafe { libc::syscall(libc::SYS_getrandom, &mut got as *const u64 as u64, 8, 0) },
            8
        );
        emit_line(format!("SYS_getrandom 1st result: {}", got));

        let dev_urandom = b"/dev/urandom\0";
        let fd = unsafe { libc::open(dev_urandom[..].as_ptr() as *const _, libc::O_RDONLY, 0o644) };
        assert!(fd >= 0);

        assert_eq!(
            unsafe { libc::syscall(libc::SYS_read, fd, &mut got as *const u64 as u64, 8) },
            8
        );
        emit_line(format!("/dev/urandom result: {}", got));
        assert!(unistd::close(fd).is_ok());

        let dev_random = b"/dev/random\0";
        let fd = unsafe { libc::open(dev_random[..].as_ptr() as *const _, libc::O_RDONLY, 0o644) };
        assert!(fd >= 0);

        assert_eq!(
            unsafe { libc::syscall(libc::SYS_read, fd, &mut got as *const u64 as u64, 8) },
            8
        );
        emit_line(format!("/dev/random result: {}", got));
        assert!(unistd::close(fd).is_ok());
    })
}

/// Map two pages, unmap the second, protect the first as `prot`, and return
/// the first page's start and the end of the mapping.
fn page_before_a_hole(prot: i32) -> (*mut u8, *mut u8) {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(mapping, libc::MAP_FAILED);
    let second_page = unsafe { mapping.cast::<u8>().add(page) };
    assert_eq!(unsafe { libc::munmap(second_page.cast(), page) }, 0);
    assert_eq!(unsafe { libc::mprotect(mapping, page, prot) }, 0);
    (mapping.cast(), second_page)
}

const WRITE_ONLY: i32 = libc::PROT_WRITE;
const READ_WRITE: i32 = libc::PROT_READ | libc::PROT_WRITE;

/// A random read into a destination that ends right before an unmapped page
/// gets its bytes, as natively, whether through `readv`, `preadv`, `read` or
/// `getrandom`, and whether the page is readable or write-only. The digest of
/// the moved bytes in the log must read them without crossing into the
/// unmapped page, as an eight-byte `PTRACE_PEEKDATA` at the destination does
/// for 1 or 4 bytes, and without needing `PROT_READ`, as `process_vm_readv`
/// does (https://github.com/rrnewton/hermit/issues/3823).
#[test]
fn random_read_before_an_unmapped_page() {
    det_test_fn_sequential_without_pmu(|| {
        let fd = unsafe { libc::open(c"/dev/urandom".as_ptr(), libc::O_RDONLY) };
        assert!(fd >= 0);
        for prot in [READ_WRITE, WRITE_ONLY] {
            for count in [1_usize, 4, 8, 16] {
                for call in ["readv", "preadv", "read", "getrandom"] {
                    let (mapping, end) = page_before_a_hole(prot);
                    let destination = unsafe { end.sub(count) };
                    let iov = libc::iovec {
                        iov_base: destination.cast(),
                        iov_len: count,
                    };
                    let n = unsafe {
                        match call {
                            "readv" => libc::readv(fd, &iov, 1),
                            "preadv" => libc::preadv(fd, &iov, 1, 0),
                            "read" => libc::read(fd, destination.cast(), count),
                            _ => libc::syscall(libc::SYS_getrandom, destination, count, 0) as isize,
                        }
                    };
                    assert_eq!(n, count as isize, "{call} of {count} bytes, prot {prot}");
                    assert_eq!(
                        unsafe { libc::munmap(mapping.cast(), end as usize - mapping as usize) },
                        0
                    );
                }
            }
        }
        assert!(unistd::close(fd).is_ok());
    })
}

/// A pipe read into a write-only destination, which the digest cannot read
/// with `process_vm_readv`, returns its bytes, as natively, with or without a
/// hole right after it (https://github.com/rrnewton/hermit/issues/3823).
#[test]
fn pipe_read_into_a_write_only_page() {
    det_test_fn_sequential_without_pmu(|| {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        for count in [1_usize, 4, 8, 16, page] {
            for call in ["read", "readv"] {
                let mut fds = [0; 2];
                assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
                let bytes: Vec<u8> = (0..count).map(|i| i as u8).collect();
                let written = unsafe { libc::write(fds[1], bytes.as_ptr().cast(), count) };
                assert_eq!(written, count as isize);
                let (mapping, end) = page_before_a_hole(WRITE_ONLY);
                let destination = unsafe { end.sub(count) };
                let iov = libc::iovec {
                    iov_base: destination.cast(),
                    iov_len: count,
                };
                let n = unsafe {
                    match call {
                        "read" => libc::read(fds[0], destination.cast(), count),
                        _ => libc::readv(fds[0], &iov, 1),
                    }
                };
                assert_eq!(n, count as isize, "{call} of {count} bytes");
                assert_eq!(
                    unsafe { libc::mprotect(mapping.cast(), page, READ_WRITE) },
                    0
                );
                let got = unsafe { std::slice::from_raw_parts(destination, count) };
                assert_eq!(got, bytes.as_slice(), "{call} of {count} bytes");
                assert_eq!(unsafe { libc::munmap(mapping.cast(), page) }, 0);
                assert!(unistd::close(fds[0]).is_ok());
                assert!(unistd::close(fds[1]).is_ok());
            }
        }
    })
}

#[test]
fn has_rdrand_without_detcore() {
    let features = hardware_random_features();
    assert!(
        features.rdrand,
        "ERROR: has_rdrand_without_detcore requires the host to expose RDRAND"
    );

    if !features.rdseed {
        eprintln!("host exposes RDRAND without RDSEED; RDSEED is not required by this host test");
    }
}

#[test]
fn rdrand_rdseed_is_masked() {
    let features = hardware_random_features();
    assert!(
        features.rdrand || features.rdseed,
        "ERROR: rdrand_rdseed_is_masked requires the host to expose RDRAND or RDSEED"
    );
    if !cpuid_faulting_supported() {
        // fbcode CI schedules this test on a mix of hosts, some without CPUID
        // faulting, and has no CPUID-faulting lane to pin it to. Elsewhere a
        // missing capability is a failure, so a CPUID-faulting lane cannot
        // silently skip the test.
        if cfg!(fbcode_build) {
            eprintln!("SKIP: rdrand_rdseed_is_masked: CPUID faulting is unavailable on this host");
            return;
        }
        panic!("ERROR: rdrand_rdseed_is_masked requires host CPUID faulting support");
    }

    det_test_fn_without_pmu(|| {
        let cpuid = raw_cpuid::CpuId::new();
        let feature = cpuid
            .get_feature_info()
            .expect("virtual CPU should expose basic feature information");
        assert!(!feature.has_rdrand());

        let feature_ext = cpuid
            .get_extended_feature_info()
            .expect("virtual CPU should expose extended feature information");
        assert!(!feature_ext.has_rdseed());
    })
}

#[test]
fn network_syscalls_are_deterministic_across_five_runs() {
    let config = detcore::Config {
        sequentialize_threads: true,
        deterministic_io: true,
        max_timeslice: None,
        ..Default::default()
    };

    detcore_testutils::det_test_fn_with_config_repetitions(
        5,
        true,
        || {
            use std::net::Ipv4Addr;
            use std::net::TcpListener;
            use std::net::TcpStream;
            use std::os::fd::AsRawFd;
            use std::os::unix::net::UnixListener;
            use std::os::unix::net::UnixStream;
            use std::sync::Arc;
            use std::sync::Barrier;

            fn send_exact(fd: libc::c_int, bytes: &[u8]) {
                assert_eq!(
                    unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), 0) },
                    bytes.len() as isize
                );
            }

            fn recv_exact(fd: libc::c_int, bytes: &mut [u8]) {
                assert_eq!(
                    unsafe { libc::recv(fd, bytes.as_mut_ptr().cast(), bytes.len(), 0) },
                    bytes.len() as isize
                );
            }

            let socket_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert_eq!(socket_fd, 3);
            assert_eq!(unsafe { libc::close(socket_fd) }, 0);
            println!("socket fd: {socket_fd}");

            let mut pair = [-1; 2];
            assert_eq!(
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) },
                0
            );
            send_exact(pair[0], b"pair");
            let mut pair_payload = [0; 4];
            recv_exact(pair[1], &mut pair_payload);
            println!("socketpair fds: {pair:?}; payload: {pair_payload:?}");
            assert_eq!(unsafe { libc::close(pair[0]) }, 0);
            assert_eq!(unsafe { libc::close(pair[1]) }, 0);

            let temp_dir = tempfile::tempdir().unwrap();
            let socket_path = temp_dir.path().join("network-determinism.sock");
            let unix_listener = UnixListener::bind(&socket_path).unwrap();
            let unix_listener_fd = unix_listener.as_raw_fd();
            let client_path = socket_path.clone();
            let unix_client = std::thread::spawn(move || {
                let client = UnixStream::connect(client_path).unwrap();
                let client_fd = client.as_raw_fd();
                send_exact(client_fd, b"unix");
                let mut ack = [0; 2];
                recv_exact(client_fd, &mut ack);
                (client_fd, ack)
            });
            let (unix_server, _) = unix_listener.accept().unwrap();
            let unix_accepted_fd = unix_server.as_raw_fd();
            let mut unix_payload = [0; 4];
            recv_exact(unix_accepted_fd, &mut unix_payload);
            send_exact(unix_accepted_fd, b"ok");
            let (unix_client_fd, unix_ack) = unix_client.join().unwrap();
            println!(
                "unix fds: listener={unix_listener_fd}, client={unix_client_fd}, accepted={unix_accepted_fd}; payload={unix_payload:?}; ack={unix_ack:?}"
            );
            drop(unix_server);
            drop(unix_listener);
            drop(temp_dir);

            // Stay on loopback while avoiding the address used by other networking tests that
            // may run concurrently.
            let tcp_listener = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 42), 0)).unwrap();
            let tcp_listener_fd = tcp_listener.as_raw_fd();
            let tcp_addr = tcp_listener.local_addr().unwrap();
            assert_eq!(tcp_addr.port(), 32768);

            let barrier = Arc::new(Barrier::new(3));
            let clients: Vec<_> = (*b"AB")
                .into_iter()
                .map(|label| {
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        let client = TcpStream::connect(tcp_addr).unwrap();
                        let client_fd = client.as_raw_fd();
                        send_exact(client_fd, &[label]);
                        let mut ack = [0; 1];
                        recv_exact(client_fd, &mut ack);
                        (label, client_fd, ack[0])
                    })
                })
                .collect();
            barrier.wait();

            let mut accepted_fds = Vec::new();
            let mut accepted_order = Vec::new();
            let mut accepted_connections = Vec::new();
            for _ in 0..clients.len() {
                let (server, _) = tcp_listener.accept().unwrap();
                accepted_fds.push(server.as_raw_fd());
                let mut label = [0; 1];
                recv_exact(server.as_raw_fd(), &mut label);
                accepted_order.push(label[0]);
                send_exact(server.as_raw_fd(), &[label[0].to_ascii_lowercase()]);
                accepted_connections.push(server);
            }
            let client_results: Vec<_> = clients
                .into_iter()
                .map(|client| client.join().unwrap())
                .collect();
            assert_eq!(
                client_results
                    .iter()
                    .map(|(label, _, ack)| (*label, *ack))
                    .collect::<Vec<_>>(),
                vec![(b'A', b'a'), (b'B', b'b')]
            );
            println!(
                "tcp listener: fd={tcp_listener_fd}, addr={tcp_addr}; accepted_fds={accepted_fds:?}; order={accepted_order:?}; clients={client_results:?}"
            );
        },
        config,
        detcore_testutils::expect_success,
    );
}
