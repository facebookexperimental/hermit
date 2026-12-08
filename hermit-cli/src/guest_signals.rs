/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A replay's guest starts with the signal state its recording declared.
//!
//! Linux keeps two pieces of a process's signal state across `execve`: which
//! signals are ignored (`SIG_IGN`) and the signal mask. `flush_signal_handlers`
//! (kernel/signal.c, called with `force_default` 0 from `begin_new_exec` in
//! fs/exec.c) sets every other handler to `SIG_DFL` and clears each action's
//! flags and mask. A guest therefore starts with the dispositions the process
//! that launched Hermit left: Hermit records them before it creates any
//! thread and restores exactly those in the guest's launch, so glibc's
//! handlers for Hermit's own threads never reach it, and `nohup hermit run
//! prog` leaves SIGHUP ignored in `prog`
//! (https://github.com/facebookexperimental/hermit/issues/583). The signal
//! MASK is not the launcher's on ptrace: Reverie's launch
//! (`reset_signal_handling`) clears it, so run and record start the guest,
//! and declare it, with an empty mask; whether the guest should inherit the
//! launcher's mask instead is an open decision. Either way the state is an
//! input of the run, which Detcore declares at the guest's first image
//! (`detcore_model::summary::InitialSignals`) and a recording keeps
//! (`Metadata::initial_signals`).
//!
//! A replay replays that input, as it replays the recorded arguments,
//! environment and working directory: [`start_with`] puts the recorded state
//! in place in the replay guest's process just before its program starts, so
//! the replay does not depend on how its own launcher was started.

use detcore_model::summary::InitialSignals;
use reverie::Errno;
use reverie::process::Command;

/// The highest signal number on x86-64 and aarch64 (`_NSIG`).
const LAST_SIGNAL: i32 = 64;

/// The kernel's `struct sigaction` for `rt_sigaction(2)` on x86-64 and
/// aarch64: handler, flags, restorer and a 64-bit mask.
type KernelSigaction = [u64; 4];

/// The bit of `signal` in a signal set, as `/proc/<pid>/status` shows it.
fn bit(signal: i32) -> u64 {
    1 << (signal - 1)
}

/// Starts `command`'s program with `initial` as its signal state: exactly
/// the signals `initial.ignored` names ignored, and `initial.blocked` as its
/// mask. Reverie's preemption signal is Hermit's, not the guest's, and is
/// left as Hermit has it; SIGKILL and SIGSTOP cannot be ignored or blocked.
///
/// The callback runs in the guest's process just before its program starts,
/// before any callback a backend adds when it spawns the command; the
/// backend's own additions (Reverie's ptrace backend ignores SIGTTIN and
/// SIGTTOU) were part of the recorded state too. It uses raw system calls,
/// because glibc refuses signals 32 and 33, which it reserves for itself.
pub fn start_with(command: &mut Command, initial: InitialSignals) {
    // SAFETY: the callback makes only rt_sigaction and rt_sigprocmask system
    // calls with values on its own stack; it allocates nothing and takes no
    // lock, so it is safe between fork and exec.
    unsafe {
        command.pre_exec(move || put_in_place(initial));
    }
}

/// [`start_with`]'s callback.
fn put_in_place(initial: InitialSignals) -> Result<(), Errno> {
    let hermits = reverie::PERF_EVENT_SIGNAL as i32;
    for signal in 1..=LAST_SIGNAL {
        if signal == libc::SIGKILL || signal == libc::SIGSTOP || signal == hermits {
            continue;
        }
        let mut current: KernelSigaction = [0; 4];
        // SAFETY: a null new action makes rt_sigaction a query, and `current`
        // is a correctly sized out-parameter.
        let queried = unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                signal,
                std::ptr::null::<KernelSigaction>(),
                current.as_mut_ptr(),
                8,
            )
        };
        if queried != 0 {
            return Err(Errno::last());
        }
        let ignored = current[0] == libc::SIG_IGN as u64;
        let ignore = initial.ignored & bit(signal) != 0;
        if ignored == ignore {
            // A handler the process installed is left: `execve` sets it to
            // `SIG_DFL`, which is not ignoring the signal.
            continue;
        }
        let handler = if ignore { libc::SIG_IGN } else { libc::SIG_DFL };
        let action: KernelSigaction = [handler as u64, 0, 0, 0];
        // SAFETY: `action` is a complete kernel sigaction that outlives the
        // call, and a null old action asks for nothing back.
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
            return Err(Errno::last());
        }
    }
    let mut mask: u64 = 0;
    // SAFETY: a null new set makes rt_sigprocmask a query of the mask, written
    // to `mask`, a correctly sized out-parameter.
    let queried = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::SIG_BLOCK,
            std::ptr::null::<u64>(),
            &mut mask as *mut u64,
            8,
        )
    };
    if queried != 0 {
        return Err(Errno::last());
    }
    let mask = (mask & bit(hermits)) | (initial.blocked & !bit(hermits));
    // SAFETY: `mask` outlives the call, and a null old set asks for nothing
    // back.
    let set = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::SIG_SETMASK,
            &mask as *const u64,
            std::ptr::null_mut::<u64>(),
            8,
        )
    };
    if set != 0 {
        return Err(Errno::last());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `name` mask a status file shows.
    fn status_mask(status: &str, name: &str) -> u64 {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} line in:\n{status}"));
        u64::from_str_radix(line.trim(), 16).expect("a hexadecimal mask")
    }

    /// A program whose process ignored SIGHUP, SIGUSR1 and signal 33 and
    /// blocked SIGUSR1 in an earlier callback, as a launcher would leave
    /// them, starts with exactly the recorded state once [`start_with`] is
    /// installed after that callback: SIGUSR2 and signal 40 ignored, SIGWINCH
    /// blocked, and nothing else.
    #[tokio::test]
    async fn a_program_starts_with_the_recorded_signal_state() {
        let recorded = InitialSignals {
            ignored: bit(libc::SIGUSR2) | bit(40),
            blocked: bit(libc::SIGWINCH),
        };
        let mut command = Command::new("/bin/cat");
        command.arg("/proc/self/status");
        // SAFETY: the callback makes only rt_sigaction and rt_sigprocmask
        // system calls with values on its own stack.
        unsafe {
            command.pre_exec(|| {
                let ignore: KernelSigaction = [libc::SIG_IGN as u64, 0, 0, 0];
                for signal in [libc::SIGHUP, libc::SIGUSR1, 33] {
                    if libc::syscall(
                        libc::SYS_rt_sigaction,
                        signal,
                        ignore.as_ptr(),
                        std::ptr::null_mut::<KernelSigaction>(),
                        8,
                    ) != 0
                    {
                        return Err(Errno::last());
                    }
                }
                let block = bit(libc::SIGUSR1);
                if libc::syscall(
                    libc::SYS_rt_sigprocmask,
                    libc::SIG_BLOCK,
                    &block as *const u64,
                    std::ptr::null_mut::<u64>(),
                    8,
                ) != 0
                {
                    return Err(Errno::last());
                }
                Ok(())
            });
        }
        start_with(&mut command, recorded);
        let output = command.output().await.expect("run /bin/cat");
        assert!(output.status.success(), "{output:?}");
        let status = String::from_utf8_lossy(&output.stdout);
        let hermits = bit(reverie::PERF_EVENT_SIGNAL as i32);
        assert_eq!(status_mask(&status, "SigIgn:") & !hermits, recorded.ignored);
        assert_eq!(status_mask(&status, "SigBlk:") & !hermits, recorded.blocked);
    }
}
