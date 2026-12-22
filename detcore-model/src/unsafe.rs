/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The crate's unsafe operations, each behind a safe API whose soundness is
//! argued here, so that the rest of the crate stays under
//! `#![deny(unsafe_code)]`.

/// Whether this host lets a process turn CPUID faulting on: runs
/// `arch_prctl(ARCH_SET_CPUID, 0)` in a forked child, so the parent's own
/// CPUID behaviour never changes. `Ok(())` when the call succeeded,
/// `Err(errno)` (1 to 255) when it failed, and `Err(0)` when the probe itself
/// could not run or its child did not exit normally.
pub(crate) fn arch_prctl_set_cpuid_off() -> Result<(), i32> {
    const ARCH_SET_CPUID: libc::c_int = 0x1012;
    // SAFETY: fork(2) has no memory precondition of its own. The hazard is a
    // child of a possibly multithreaded parent, which may only run
    // async-signal-safe code before it exits. The child below makes one raw
    // syscall, reads errno and `_exit`s, all async-signal-safe: it allocates
    // nothing, takes no lock and never returns into the caller's code.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(0);
    }
    if child == 0 {
        // SAFETY: arch_prctl(ARCH_SET_CPUID, 0) takes two integers and reads
        // or writes no memory; it only changes whether CPUID faults in this
        // forked child.
        let result = unsafe { libc::syscall(libc::SYS_arch_prctl, ARCH_SET_CPUID, 0) };
        let code = if result == 0 {
            0
        } else {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(0)
                .clamp(1, 255)
        };
        // SAFETY: `_exit` ends the forked child at once, without running exit
        // handlers or destructors, which belong to the parent.
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    // SAFETY: `status` is a live, writable `c_int` for the whole call, and
    // `child` is this process's own unreaped child, so waitpid reaps exactly
    // it.
    if unsafe { libc::waitpid(child, &mut status, 0) } != child || !libc::WIFEXITED(status) {
        return Err(0);
    }
    match libc::WEXITSTATUS(status) {
        0 => Ok(()),
        errno => Err(errno),
    }
}
