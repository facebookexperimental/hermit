/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What a syscall interrupted for a caught signal gives the guest, by Linux's
//! x86 table (A5 design 16.6 and D40, D43).
//!
//! A wait that Detcore ends because a caught signal is pending ends with one
//! of the kernel's private restart codes. On ptrace the kernel applies the
//! table itself when it builds the handler's frame. Where Detcore ends the
//! wait and the kernel never sees the code (an in-guest backend under its
//! delivery gate, `Config::in_guest_signal_delivery`), Detcore applies the
//! same table, with the action of the first caught delivery at that return,
//! and the backend only writes the registers. Ignored instances ahead of it
//! are discarded without touching the registers, and a later frame at the
//! same return sees the result the first one left (`-EINTR`, or the call's
//! number to run again), which is no longer a restart code.

/// The table itself lives in Reverie's signal crate, which reexports it as
/// `reverie::signal_restart`, so the executor that ends a wait and the
/// backend that writes the registers read one copy of Linux's rows rather
/// than two that could drift. This module keeps Detcore's own account of
/// when it applies them, above, and the tests below pin every row through
/// this path.
pub use reverie::signal_restart::CaughtSignalReturn;
pub use reverie::signal_restart::ERESTART_RESTARTBLOCK;
pub use reverie::signal_restart::ERESTARTNOHAND;
pub use reverie::signal_restart::ERESTARTNOINTR;
pub use reverie::signal_restart::ERESTARTSYS;
pub use reverie::signal_restart::caught_signal_return;

#[cfg(test)]
mod tests {
    use super::*;

    const EINTR: i64 = -(libc::EINTR as i64);
    const SA_RESTART: u64 = libc::SA_RESTART as u32 as u64;
    /// Flags beside `SA_RESTART`, which change no row.
    const OTHER_FLAGS: u64 = (libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER) as u64;

    #[test]
    fn erestart_restartblock_returns_eintr_with_or_without_sa_restart() {
        for flags in [0, SA_RESTART, OTHER_FLAGS | SA_RESTART] {
            assert_eq!(
                caught_signal_return(ERESTART_RESTARTBLOCK, flags),
                CaughtSignalReturn::Returns(EINTR)
            );
        }
    }

    #[test]
    fn erestartnohand_returns_eintr_with_or_without_sa_restart() {
        for flags in [0, SA_RESTART, OTHER_FLAGS | SA_RESTART] {
            assert_eq!(
                caught_signal_return(ERESTARTNOHAND, flags),
                CaughtSignalReturn::Returns(EINTR)
            );
        }
    }

    #[test]
    fn erestartsys_without_sa_restart_returns_eintr() {
        for flags in [0, OTHER_FLAGS] {
            assert_eq!(
                caught_signal_return(ERESTARTSYS, flags),
                CaughtSignalReturn::Returns(EINTR)
            );
        }
    }

    #[test]
    fn erestartsys_with_sa_restart_restarts() {
        for flags in [SA_RESTART, OTHER_FLAGS | SA_RESTART] {
            assert_eq!(
                caught_signal_return(ERESTARTSYS, flags),
                CaughtSignalReturn::Restarts
            );
        }
    }

    #[test]
    fn erestartnointr_restarts_with_or_without_sa_restart() {
        for flags in [0, SA_RESTART, OTHER_FLAGS] {
            assert_eq!(
                caught_signal_return(ERESTARTNOINTR, flags),
                CaughtSignalReturn::Restarts
            );
        }
    }

    /// Results that are not restart codes, including the neighbours of the
    /// codes (515 is `ENOIOCTLCMD`, 517 `EPROBE_DEFER`, both kernel-private
    /// too) and `EINTR` itself, are returned as they are.
    #[test]
    fn any_other_result_is_returned_unchanged() {
        for result in [0, 1, 4096, EINTR, -(libc::EAGAIN as i64), -511, -515, -517] {
            for flags in [0, SA_RESTART] {
                assert_eq!(
                    caught_signal_return(result, flags),
                    CaughtSignalReturn::Returns(result)
                );
            }
        }
    }
}
