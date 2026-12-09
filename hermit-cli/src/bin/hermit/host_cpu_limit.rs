/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A CPU-time limit hermit inherits is a launch input of the run, and a
//! SIGXCPU the kernel sends hermit for it ends the run by name (milestone seat
//! A, item D1).
//!
//! Hermit and its guest inherit the `RLIMIT_CPU` of whatever launched hermit,
//! as `ulimit -t` sets it for a CPU-primary test bound. Linux sends a process
//! SIGXCPU when its CPU time reaches the soft limit and SIGKILL at the hard
//! one (`check_process_timers`, kernel/time/posix-cpu-timers.c:937, the sends
//! at :985-986 and :990, at v6.12). A task under a realtime policy
//! (`SCHED_FIFO` or `SCHED_RR`) gets the same for running past its
//! `RLIMIT_RTTIME` without blocking (`check_thread_timers`, :860), and a guest
//! inherits hermit's policy unless it carries `SCHED_RESET_ON_FORK`
//! (`sched_fork`, kernel/sched/core.c:4686-4688). Either moment is one host
//! CPU time decides, so a run that reaches a limit cannot reproduce; one that
//! never does is untouched by it. So a finite limit is not refused, and not
//! changed: the guest starts under it, and Detcore declares it in the run's
//! log (`Detcore::declare_inherited_cpu_limits`). A guest process that
//! reaches one ends the run there, by name, with determinism lost: Detcore
//! ends it for the guest's SIGXCPU, and for a guest's death by a SIGKILL that
//! no guest and no part of Hermit sent (`Scheduler::sigkill_has_an_accounted_sender`).
//! For hermit's own process, this module installs the handler that ends the
//! run for its SIGXCPU; hermit's own SIGKILL at a hard limit cannot be named
//! by hermit, and its launcher sees it, as it always has. A guest cannot
//! change any of this: Detcore refuses `setrlimit` of both limits with EPERM,
//! and keeps scheduling policies virtual (`sched_setscheduler` and
//! `sched_setattr` never reach the kernel). A deadline task, whose overrun
//! also sends SIGXCPU (`check_dl_overrun`, posix-cpu-timers.c:832), cannot
//! fork at all (`sched_fork` returns EAGAIN, core.c:4706-4707). The in-guest
//! backends keep their own launch check instead, which raises the guest's
//! limit to unlimited or refuses (A5 step 3c, D25).

use std::sync::OnceLock;

use hermit::Backend;
use hermit::Error;

/// What hermit's SIGXCPU handler writes before it exits.
static SIGXCPU_REFUSAL: OnceLock<Box<[u8]>> = OnceLock::new();

/// Installs, before a guest is started on `backend`, the handler that ends
/// the run by name when the kernel sends hermit SIGXCPU for a finite soft
/// limit it inherited: `RLIMIT_CPU`, or `RLIMIT_RTTIME` under a realtime
/// policy the guest would inherit. The limits are left as they are. Nothing
/// is done under unlimited soft limits, or for an in-guest backend.
pub(crate) fn prepare(backend: Backend) -> Result<(), Error> {
    if backend.is_in_guest_liteinst() {
        return Ok(());
    }
    let mut finite = Vec::new();
    if let Some(limit) = finite_soft_limit(libc::RLIMIT_CPU)? {
        finite.push(format!(
            "RLIMIT_CPU soft {} hard {}",
            shown(limit.rlim_cur, "s"),
            shown(limit.rlim_max, "s")
        ));
    }
    // SAFETY: sched_getscheduler only reads the caller's policy.
    let policy = unsafe { libc::sched_getscheduler(0) };
    // The policy comes with SCHED_RESET_ON_FORK ORed in when a fork resets it
    // (kernel/sched/syscalls.c:1043), and then matches neither.
    if matches!(policy, libc::SCHED_FIFO | libc::SCHED_RR)
        && let Some(limit) = finite_soft_limit(libc::RLIMIT_RTTIME)?
    {
        finite.push(format!(
            "RLIMIT_RTTIME soft {} hard {} under a realtime policy",
            shown(limit.rlim_cur, "us"),
            shown(limit.rlim_max, "us")
        ));
    }
    if !finite.is_empty() {
        install_sigxcpu_refusal(&sigxcpu_refusal(&finite.join(", ")))?;
    }
    Ok(())
}

/// `value` with its unit, or `unlimited`.
fn shown(value: libc::rlim_t, unit: &str) -> String {
    if value == libc::RLIM_INFINITY {
        "unlimited".to_owned()
    } else {
        format!("{value} {unit}")
    }
}

/// Hermit's limit for `resource` when its soft limit is finite.
fn finite_soft_limit(resource: libc::__rlimit_resource_t) -> Result<Option<libc::rlimit>, Error> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only to `limit`.
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return Err(Error::from(std::io::Error::last_os_error())
            .context("cannot read hermit's CPU-time limit"));
    }
    Ok((limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit))
}

/// The line hermit's SIGXCPU handler writes, for the finite `limits`.
fn sigxcpu_refusal(limits: &str) -> String {
    format!(
        "HERMIT_HOST_TIMED_SIGNAL_REFUSED signum=24 (SIGXCPU) process=hermit: the kernel sent \
         hermit SIGXCPU, so its CPU time reached a limit inherited from whatever launched it \
         ({limits}), at a moment host CPU time decided. The run ends here, with determinism \
         lost. Run hermit with a larger CPU-time limit, or none (ulimit -t).\n"
    )
}

/// Installs the SIGXCPU handler that writes `refusal` to stderr and exits
/// with the policy-refusal status, in hermit and in every process it forks or
/// clones before an `execve` (the container init, where the scheduler runs,
/// among them), and unblocks SIGXCPU in the calling thread, whose mask the
/// threads it starts inherit. A handler, unlike `SIG_DFL`, also makes the
/// signal reach a PID namespace's init, which would otherwise discard it.
fn install_sigxcpu_refusal(refusal: &str) -> Result<(), Error> {
    use hermit::Context as _;
    use nix::sys::signal::SaFlags;
    use nix::sys::signal::SigAction;
    use nix::sys::signal::SigHandler;
    use nix::sys::signal::SigSet;
    use nix::sys::signal::Signal;
    let _ = SIGXCPU_REFUSAL.set(refusal.as_bytes().into());
    let action = SigAction::new(
        SigHandler::Handler(on_sigxcpu),
        SaFlags::empty(),
        SigSet::empty(),
    );
    // SAFETY: the handler is async-signal-safe (`on_sigxcpu`), and the action
    // outlives the call.
    unsafe { nix::sys::signal::sigaction(Signal::SIGXCPU, &action) }
        .context("cannot install hermit's SIGXCPU handler")?;
    let mut unblock = SigSet::empty();
    unblock.add(Signal::SIGXCPU);
    unblock
        .thread_unblock()
        .context("cannot unblock SIGXCPU for hermit's handler")?;
    Ok(())
}

/// Writes [`SIGXCPU_REFUSAL`] to stderr and exits with the policy-refusal
/// status, in hermit or a container process it cloned: a container child's
/// status is all that reaches hermit's classifier (`unrecoverable_shutdown`).
extern "C" fn on_sigxcpu(_signal: libc::c_int) {
    if let Some(refusal) = SIGXCPU_REFUSAL.get() {
        // SAFETY: write(2) is async-signal-safe and reads only the refusal,
        // which is never freed once set.
        let _ = unsafe { libc::write(libc::STDERR_FILENO, refusal.as_ptr().cast(), refusal.len()) };
    }
    // SAFETY: _exit(2) is async-signal-safe.
    unsafe { libc::_exit(detcore_model::HERMIT_POLICY_REFUSAL_EXIT) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sigxcpu_refusal_names_the_signal_and_the_limit() {
        let refusal = sigxcpu_refusal("RLIMIT_CPU soft 600 s hard 600 s");
        assert!(
            refusal.starts_with("HERMIT_HOST_TIMED_SIGNAL_REFUSED signum=24 (SIGXCPU)")
                && refusal.contains("RLIMIT_CPU soft 600 s hard 600 s")
                && refusal.contains("determinism lost")
                && refusal.ends_with('\n'),
            "{refusal}"
        );
        assert_eq!(shown(libc::RLIM_INFINITY, "s"), "unlimited");
        assert_eq!(shown(5, "s"), "5 s");
    }
}
