/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// RUN: %me
//
// Distinct atime and mtime set through utime must read back exactly from
// stat, and a zero buffer must read back as zero, not as the epoch.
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

    // Explicit distinct values (RED on old code for the atime half):
    // `utime` takes whole seconds, atime from `actime`, mtime from `modtime`.
    let explicit = libc::utimbuf {
        actime: 10,
        modtime: 20,
    };
    assert_eq!(
        unsafe { libc::utime(path.as_ptr(), &explicit as *const libc::utimbuf) },
        0
    );
    if let Some(statbuf) = stat_after("utime(10, 20)") {
        assert_eq!(
            statbuf.st_atime, 10,
            "explicit atime must read back, got {} (epoch is 1767225600)",
            statbuf.st_atime
        );
        assert_eq!(statbuf.st_mtime, 20);
    }

    // Zero buffer: both times to 0. Zero is an explicit value, not
    // "unresolved", so neither field may fall back to the epoch.
    let zero = libc::utimbuf {
        actime: 0,
        modtime: 0,
    };
    assert_eq!(
        unsafe { libc::utime(path.as_ptr(), &zero as *const libc::utimbuf) },
        0
    );
    if let Some(statbuf) = stat_after("utime(0, 0)") {
        assert_eq!(statbuf.st_atime, 0, "zero atime must read back as 0");
        assert_eq!(statbuf.st_mtime, 0, "zero mtime must read back as 0");
    }

    assert_eq! {
        unsafe {
            libc::utime(path.as_ptr(), std::ptr::null_mut())
        },
        0
    }

    if let Some(statbuf) = stat_after("utime(NULL)") {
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

    let utimbuf = libc::utimbuf {
        actime: start.tv_sec + 1,
        modtime: start.tv_sec + 1,
    };

    assert_eq! {
        unsafe {
            libc::utime(path.as_ptr(), &utimbuf as *const libc::utimbuf)
        },
        0
    };
}
