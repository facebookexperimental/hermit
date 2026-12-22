/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// RUN: %me
//
// Explicit atime and mtime set through utimensat must read back exactly
// from stat; `UTIME_NOW` with `UTIME_OMIT` must move only the atime.
//
// With the argument `abstain` (hermit-run.lit's run without sequentialized
// threads) every call must still succeed, but stat must keep reporting the
// atime and mtime it reported before the first call: Detcore leaves its
// virtual file times alone in that mode.

use std::env;
use std::ffi::CString;
use std::io::Write;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;

use nix::sys::stat;
use nix::sys::stat::FileStat;
use tempfile::NamedTempFile;

/// Atime and mtime, seconds and nanoseconds, as stat reports them.
fn file_times(statbuf: &FileStat) -> [(i64, i64); 2] {
    [
        (statbuf.st_atime, statbuf.st_atime_nsec),
        (statbuf.st_mtime, statbuf.st_mtime_nsec),
    ]
}

fn main() {
    let abstain = match env::args().nth(1).as_deref() {
        None => false,
        Some("abstain") => true,
        Some(other) => panic!("unknown mode {other:?}: expected no argument or `abstain`"),
    };

    let mut start: MaybeUninit<libc::timespec> = MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, start.as_mut_ptr()) },
        0
    );
    let start: libc::timespec = unsafe { start.assume_init() };
    let mut file = NamedTempFile::new().unwrap();
    assert!(writeln!(file, "hello, world!").is_ok());

    let path = CString::new(file.path().as_os_str().as_bytes()).unwrap();

    // The stat after a call. In `abstain` mode its times must be the ones
    // stat reported before the first call, and there is nothing more to
    // check; otherwise the caller checks Linux's result.
    let held = file_times(&stat::stat(file.path()).unwrap());
    let stat_after = |call: &str| -> Option<FileStat> {
        let statbuf = stat::stat(file.path()).unwrap();
        if abstain {
            assert_eq!(
                file_times(&statbuf),
                held,
                "{call}: unsequentialized, Detcore must leave its virtual file times alone"
            );
            return None;
        }
        Some(statbuf)
    };

    // Phase 1 (RED on old code): explicit atime=10, mtime=20 via utimensat.
    // Linux sets the two fields independently; both must read back exactly.
    let explicit = [
        libc::timespec {
            tv_sec: 10,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: 20,
            tv_nsec: 0,
        },
    ];
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), explicit.as_ptr(), 0,) },
        0
    );
    if let Some(statbuf) = stat_after("utimensat(10, 20)") {
        assert_eq!(
            statbuf.st_atime, 10,
            "explicit atime must read back, got {} (epoch is 1767225600)",
            statbuf.st_atime
        );
        assert_eq!(statbuf.st_atime_nsec, 0);
        assert_eq!(statbuf.st_mtime, 20);
        assert_eq!(statbuf.st_mtime_nsec, 0);
    }

    // Phase 2: UTIME_NOW on atime with UTIME_OMIT on mtime. Atime takes the
    // virtual now (so it leaves 10 behind); mtime is left at 20. The virtual
    // now is the realtime clock the guest reads, so bracket the call with
    // it: the atime must land between the two readings, never at the epoch
    // (unless the readings themselves are the epoch) and never at host time.
    // The lower reading is CLOCK_REALTIME_COARSE: Linux stamps UTIME_NOW from
    // the coarse clock (current_time), which can trail a fine-grained
    // CLOCK_REALTIME read taken just before the call, but is never later than
    // the stamp. Under Hermit every non-CPU clock reads the same virtual now
    // (handle_clock_gettime), so the bracket is exactly as tight there.
    let clock = |id: libc::clockid_t| {
        let mut ts: MaybeUninit<libc::timespec> = MaybeUninit::uninit();
        assert_eq!(unsafe { libc::clock_gettime(id, ts.as_mut_ptr()) }, 0);
        unsafe { ts.assume_init() }
    };
    let before = clock(libc::CLOCK_REALTIME_COARSE);
    let now_omit = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
    ];
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), now_omit.as_ptr(), 0,) },
        0
    );
    let after = clock(libc::CLOCK_REALTIME);
    if let Some(statbuf) = stat_after("utimensat(UTIME_NOW, UTIME_OMIT)") {
        let atime = (statbuf.st_atime, statbuf.st_atime_nsec);
        assert!(
            atime >= (before.tv_sec, before.tv_nsec) && atime <= (after.tv_sec, after.tv_nsec),
            "UTIME_NOW atime {atime:?} should be the virtual now between {before:?} and {after:?}"
        );
        assert_eq!(
            statbuf.st_mtime, 20,
            "UTIME_OMIT must leave mtime at 20, got {}",
            statbuf.st_mtime
        );
    }

    // Pre-existing NULL-times behaviour (kept): both times go to now.
    assert_eq! {
        unsafe {
            libc::utimes(path.as_ptr(), std::ptr::null_mut())
        },
        0
    }

    if let Some(statbuf) = stat_after("utimes(NULL)") {
        assert!(
            statbuf.st_atime >= start.tv_sec,
            "{} should be >= {}",
            statbuf.st_atime,
            start.tv_sec
        );
        assert!(
            statbuf.st_mtime >= start.tv_sec,
            "{} should be >= {}",
            statbuf.st_mtime,
            start.tv_sec
        );
    }

    let next = libc::timeval {
        tv_sec: 1 + start.tv_sec,
        tv_usec: start.tv_nsec / 1000,
    };

    let tvs = [next, next];

    assert_eq! {
        unsafe {
            libc::utimes(path.as_ptr(), &tvs as *const _)
        },
        0
    };
}
