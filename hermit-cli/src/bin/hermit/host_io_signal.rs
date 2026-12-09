/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A SIGIO the kernel sends hermit's own process ends the run by name
//! (milestone seat A, item D1).
//!
//! A terminal makes the owner of its SIGIO itself when a guest turns
//! `O_ASYNC` on for it (`__tty_fasync`, drivers/tty/tty_io.c, at v6.12): its
//! foreground process group, or the calling task. Hermit is in that group
//! whenever it runs in a terminal's foreground (a shell's job, or a session
//! the terminal controls), and the guest starts in hermit's group, so the
//! terminal's input then signals hermit as well as the guest, at a moment
//! host timing decides. SIGIO's default action would end hermit there, by
//! the signal and with no name, before Detcore's refusal of the guest's own
//! copy (`Detcore::host_timed_signal_refusal`) ends the run. Where the guest's
//! threads are threads of hermit's own process (KVM), Detcore refuses that
//! arming by name (`Detcore::refuse_host_timed_producer`), and this handler
//! covers any other owner the kernel signals there, such as one a process
//! outside the run set on a descriptor hermit inherited.
//!
//! The handler writes the refusal and exits with the policy-refusal status,
//! as the SIGXCPU one does (`host_cpu_limit`). A guest never inherits it: an
//! `execve` resets a handler to `SIG_DFL` (`flush_signal_handlers`,
//! kernel/signal.c), a ptrace guest's launch restores the dispositions
//! hermit's launcher gave it (`detcore::launcher_signals`), and a KVM guest's
//! signal state is the backend's own. A SIGIO the launcher left ignored is
//! left so, as hermit then takes none, and the signal mask is not changed.
//! SIGURG needs no handler: its default action ignores it, and Reverie's KVM
//! backend keeps it for its own use. Hermit arms no SIGIO of its own: its
//! performance counters signal with the signal they choose (`F_SETSIG`).

use hermit::Error;

/// What hermit's SIGIO handler writes before it exits.
const SIGIO_REFUSAL: &str = "HERMIT_HOST_TIMED_SIGNAL_REFUSED signum=29 (SIGIO) process=hermit: \
     the kernel sent hermit SIGIO, as the owner, or in the process group that owns, a descriptor \
     armed to send it when data arrives (a terminal the guest turned O_ASYNC on for makes its \
     foreground process group, where hermit runs, the owner), at a moment host timing decided. \
     The run ends here, with determinism lost.\n";

/// Installs, before a guest is started, the handler that ends the run by
/// name when the kernel sends hermit SIGIO, in hermit and in every process it
/// forks or clones before an `execve` (the container init among them). Not
/// installed when hermit's launcher left SIGIO ignored.
pub(crate) fn prepare() -> Result<(), Error> {
    use hermit::Context as _;
    use nix::sys::signal::SaFlags;
    use nix::sys::signal::SigAction;
    use nix::sys::signal::SigHandler;
    use nix::sys::signal::SigSet;
    use nix::sys::signal::Signal;
    // SAFETY: an all-zero sigaction is a valid out-parameter.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action makes sigaction a query, and `current` is a
    // correctly sized out-parameter.
    if unsafe { libc::sigaction(libc::SIGIO, std::ptr::null(), &mut current) } != 0 {
        return Err(Error::from(std::io::Error::last_os_error())
            .context("cannot read hermit's SIGIO disposition"));
    }
    if current.sa_sigaction != libc::SIG_DFL {
        return Ok(());
    }
    let action = SigAction::new(
        SigHandler::Handler(on_sigio),
        SaFlags::empty(),
        SigSet::empty(),
    );
    // SAFETY: the handler is async-signal-safe (`on_sigio`), and the action
    // outlives the call.
    unsafe { nix::sys::signal::sigaction(Signal::SIGIO, &action) }
        .context("cannot install hermit's SIGIO handler")?;
    Ok(())
}

/// Writes [`SIGIO_REFUSAL`] to stderr and exits with the policy-refusal
/// status, in hermit or a container process it cloned: a container child's
/// status is all that reaches hermit's classifier (`unrecoverable_shutdown`).
extern "C" fn on_sigio(_signal: libc::c_int) {
    // SAFETY: write(2) is async-signal-safe and reads only a static string.
    let _ = unsafe {
        libc::write(
            libc::STDERR_FILENO,
            SIGIO_REFUSAL.as_ptr().cast(),
            SIGIO_REFUSAL.len(),
        )
    };
    // SAFETY: _exit(2) is async-signal-safe.
    unsafe { libc::_exit(detcore_model::HERMIT_POLICY_REFUSAL_EXIT) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sigio_refusal_names_the_signal_and_hermit() {
        assert!(
            SIGIO_REFUSAL
                .starts_with("HERMIT_HOST_TIMED_SIGNAL_REFUSED signum=29 (SIGIO) process=hermit")
                && SIGIO_REFUSAL.contains("determinism lost")
                && SIGIO_REFUSAL.ends_with('\n')
                && SIGIO_REFUSAL.matches('\n').count() == 1,
            "{SIGIO_REFUSAL}"
        );
    }
}
