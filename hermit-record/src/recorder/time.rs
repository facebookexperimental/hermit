/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use reverie::Errno;
use reverie::Guest;
use reverie::syscalls::ClockGetres;
use reverie::syscalls::ClockGettime;
use reverie::syscalls::Gettimeofday;
use reverie::syscalls::MemoryAccess;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::Time;
use reverie::syscalls::Timespec;

use super::RecorderWithHost;
use crate::event::SyscallEvent;
use crate::event::TimespecEvent;
use crate::host::RecordHost;

impl<H: RecordHost> RecorderWithHost<H> {
    pub(super) async fn handle_clock_gettime<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: ClockGettime,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        let event = result.and_then(|ret| {
            debug_assert_eq!(ret, 0);
            let timespec: Timespec = guest
                .memory()
                .read_value(syscall.tp().ok_or(Errno::EFAULT)?)?;
            Ok(SyscallEvent::Timespec(TimespecEvent { timespec }))
        });

        self.record_event(guest, event);

        result
    }

    pub(super) async fn handle_clock_getres<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: ClockGetres,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        let event = result.and_then(|ret| match syscall.res() {
            // A NULL `res` is valid: the kernel only validates the clock id.
            None => Ok(SyscallEvent::Return(ret)),
            Some(addr) => {
                let timespec: Timespec = guest.memory().read_value(addr)?;
                Ok(SyscallEvent::Timespec(TimespecEvent { timespec }))
            }
        });

        self.record_event(guest, event);

        result
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_time<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Time,
    ) -> Result<i64, Errno> {
        // No need to record the pointer value since it is the same as the
        // return value. Upon replay, we have to set the pointer as well.
        let result = guest.inject(syscall).await;
        self.record_event(guest, result.map(SyscallEvent::Return));
        result
    }

    pub(super) async fn handle_gettimeofday<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Gettimeofday,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        self.record_event(
            guest,
            result.and_then(|ret| {
                debug_assert_eq!(ret, 0);

                // NOTE: Either `tv` or `tz` can be NULL and not return EFAULT.
                let tv = match syscall.tv() {
                    Some(addr) => guest.memory().read_value(addr)?,
                    None => Default::default(),
                };

                let tz = match syscall.tz() {
                    // SAFETY: `Timezone` holds only two c_ints, so every bit pattern is a valid
                    // value. TODO(zerocopy-mirror): use a derived zerocopy mirror instead.
                    Some(addr) => unsafe { guest.memory().read_value_unchecked(addr) }?,
                    None => Default::default(),
                };

                Ok(SyscallEvent::Timeofday((tv, tz)))
            }),
        );
        result
    }
}
