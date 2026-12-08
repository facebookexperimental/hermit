/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The signal dispositions Hermit's launcher gave it, and the guest's start
//! from exactly those.
//!
//! Linux keeps `SIG_IGN` across `execve` and resets a handler to `SIG_DFL`
//! (`flush_signal_handlers`, kernel/signal.c), so a program starts with the
//! dispositions its launcher ignored: `nohup hermit run prog` leaves SIGHUP
//! ignored in `prog`. Hermit's own process must not change what its guest
//! inherits that way, but it did: glibc installs its SIGSETXID handler
//! (signal 33) at a process's first `pthread_create`, over an inherited
//! `SIG_IGN`. The first run of a Hermit build creates a thread before it
//! clones its guest (the x86-64-v3 XINUSE probe runs on one, on a cache
//! miss), so its guest started with signal 33 at `SIG_DFL` where every later
//! run's guest, launched the same way, started with `SIG_IGN`. A cgo Go
//! runtime reads that disposition at start-up (`initsig`) and takes one
//! retired branch fewer for `SIG_DFL`, which moved podman's virtual time and
//! changed the image a `podman build` produced.
//!
//! So the `hermit` executable records every disposition in its preinit hook
//! ([`capture`]), before its runtime or any library can start a thread, and
//! each guest's launch sets every signal back to what was recorded
//! ([`install`]): ignored stays ignored and everything else is `SIG_DFL`,
//! whatever Hermit's process did in between. Detcore then declares the state
//! the guest starts with, and a replay puts its recording's declared state in
//! place after this restore, so the recording wins. That includes SIGPIPE, which
//! Rust's runtime ignores before `main` and which Reverie's launch had reset
//! to `SIG_DFL` whatever the launcher gave. A backend's own later launch steps
//! still apply: on ptrace, Reverie's tracee start-up ignores SIGTTIN and
//! SIGTTOU after this, as it always has. The raw `rt_sigaction` system call
//! reads and writes all 64 signals: glibc's `sigaction` refuses 32 and 33,
//! which it reserves.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use reverie::process::Command;

/// The highest signal number `rt_sigaction` takes on Linux.
const LAST_SIGNAL: i32 = 64;

/// Whether [`capture`] ran in this process (or in the process this one was
/// forked from).
static CAPTURED: AtomicBool = AtomicBool::new(false);

/// The signals the launcher left ignored: bit `n - 1` for signal `n`.
static IGNORED: AtomicU64 = AtomicU64::new(0);

/// The kernel's `struct sigaction` as `rt_sigaction` takes it with an 8-byte
/// signal set: handler, flags, restorer, mask. A larger buffer than an
/// architecture's own layout is harmless: the kernel copies its own size.
type KernelSigaction = [u64; 4];

/// The signals this process ignores now, as a mask (bit `n - 1` for signal
/// `n`). Async-signal-safe.
fn read_ignored() -> u64 {
    let mut ignored = 0;
    for signal in 1..=LAST_SIGNAL {
        let mut current: KernelSigaction = [0; 4];
        // SAFETY: a null new action makes rt_sigaction a query, and `current`
        // is large enough for the kernel's structure.
        let read = unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                signal,
                std::ptr::null::<KernelSigaction>(),
                current.as_mut_ptr(),
                8,
            )
        };
        if read == 0 && current[0] == libc::SIG_IGN as u64 {
            ignored |= 1 << (signal - 1);
        }
    }
    ignored
}

/// Record the dispositions this process started with. The `hermit`
/// executable calls this from its preinit hook, once, before its runtime or
/// any library starts a thread.
///
/// # Safety
///
/// Call it before any thread exists, so that nothing has changed a
/// disposition the launcher set.
pub unsafe extern "C" fn capture() {
    IGNORED.store(read_ignored(), Ordering::Relaxed);
    CAPTURED.store(true, Ordering::Release);
}

/// The signals the launcher left ignored, if [`capture`] ran.
pub fn launcher_ignored() -> Option<u64> {
    CAPTURED
        .load(Ordering::Acquire)
        .then(|| IGNORED.load(Ordering::Relaxed))
}

/// Set every signal's disposition in the calling process to `SIG_IGN` where
/// `ignored` has its bit and to `SIG_DFL` elsewhere, with no flags and an
/// empty mask. SIGKILL and SIGSTOP cannot change and are left alone, and so
/// is Reverie's preemption signal, which is Hermit's, not the guest's (as in
/// the starting state Detcore declares and a replay restores). For the child
/// of a guest launch, before its exec: async-signal-safe, and it allocates
/// nothing.
pub fn restore(ignored: u64) -> Result<(), reverie::Errno> {
    let hermits = reverie::PERF_EVENT_SIGNAL as i32;
    for signal in 1..=LAST_SIGNAL {
        if signal == libc::SIGKILL || signal == libc::SIGSTOP || signal == hermits {
            continue;
        }
        let handler = if ignored & (1 << (signal - 1)) != 0 {
            libc::SIG_IGN
        } else {
            libc::SIG_DFL
        };
        let action: KernelSigaction = [handler as u64, 0, 0, 0];
        // SAFETY: `action` is a valid kernel sigaction with no handler
        // function, and a null old action asks for nothing back.
        let set = unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                signal,
                action.as_ptr(),
                std::ptr::null_mut::<KernelSigaction>(),
                8,
            )
        };
        if set != 0 {
            return Err(reverie::Errno::last());
        }
    }
    Ok(())
}

/// Make the guest `command` starts with the launcher's dispositions
/// ([`launcher_ignored`]). `pre_exec` callbacks run in the order they were
/// added, so call it before a backend adds its own launch steps (a tracer's
/// stop, a seccomp filter) and before any callback whose state must win over
/// the launcher's: a replay adds the recording's declared starting state after
/// this one (`Metadata::command` in hermit-cli). Without a capture (a library
/// caller with no preinit hook) the launch is left as it was.
pub fn install(command: &mut Command) {
    if let Some(ignored) = launcher_ignored() {
        // SAFETY: `restore` makes only raw system calls and allocates nothing,
        // as a callback between fork and exec must.
        unsafe {
            command.pre_exec(move || restore(ignored));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `child` in a forked child, which reports its outcome by its exit
    /// code; the child makes only raw system calls.
    fn in_forked_child(child: impl FnOnce() -> bool) -> bool {
        // SAFETY: the child calls only async-signal-safe functions and _exit.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let passed = child();
            // SAFETY: _exit ends the child without running the parent's
            // destructors.
            unsafe { libc::_exit(if passed { 0 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: waits for the child forked above.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    fn set(signal: i32, handler: libc::sighandler_t) {
        let action: KernelSigaction = [handler as u64, 0, 0, 0];
        // SAFETY: as in `restore`.
        let set = unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                signal,
                action.as_ptr(),
                std::ptr::null_mut::<KernelSigaction>(),
                8,
            )
        };
        assert_eq!(set, 0);
    }

    extern "C" fn a_handler(_: libc::c_int) {}

    /// The raw call reads glibc's reserved signals too, which `sigaction`
    /// refuses.
    #[test]
    fn read_ignored_sees_glibcs_reserved_signals() {
        assert!(in_forked_child(|| {
            set(33, libc::SIG_IGN);
            set(libc::SIGHUP, libc::SIG_IGN);
            set(libc::SIGTERM, libc::SIG_DFL);
            let ignored = read_ignored();
            ignored & (1 << 32) != 0 && ignored & 1 != 0 && ignored & (1 << 14) == 0
        }));
    }

    /// Restoring gives exactly the recorded dispositions: an ignored signal
    /// is ignored again after a handler replaced it (glibc's SIGSETXID
    /// handler over an inherited `SIG_IGN`), and a signal the launcher left
    /// at the default goes back to it, whatever was installed in between.
    /// Reverie's preemption signal stays as Hermit's process has it.
    #[test]
    fn restore_gives_back_exactly_the_recorded_dispositions() {
        assert!(in_forked_child(|| {
            let launcher = (1 << 32) | 1; // signal 33 and SIGHUP ignored
            set(33, a_handler as *const () as libc::sighandler_t);
            set(libc::SIGHUP, libc::SIG_DFL);
            set(libc::SIGTERM, a_handler as *const () as libc::sighandler_t);
            set(libc::SIGPIPE, libc::SIG_IGN);
            let hermits = reverie::PERF_EVENT_SIGNAL as i32;
            set(hermits, libc::SIG_IGN);
            restore(launcher).is_ok() && read_ignored() == launcher | (1 << (hermits - 1)) && {
                let mut current: KernelSigaction = [0; 4];
                // SAFETY: as in `read_ignored`.
                unsafe {
                    libc::syscall(
                        libc::SYS_rt_sigaction,
                        libc::SIGTERM,
                        std::ptr::null::<KernelSigaction>(),
                        current.as_mut_ptr(),
                        8,
                    )
                };
                current[0] == libc::SIG_DFL as u64
            }
        }));
    }
}
