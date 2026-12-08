/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The non-mount namespace part of `unshare(2)` (UTS, IPC, PID, network,
//! user, cgroup, time), in two phases around the one real `unshare` the
//! mount-namespace handling performs (`guest_mounts::handle_unshare_mount_ns`):
//! [`Detcore::decide_other_namespaces`] applies Linux's rules and refuses by
//! name what is not supported, before anything is performed;
//! [`Detcore::commit_other_namespaces`] records the outcome after it.
//!
//! STUB(d1): the sibling lane that owns UTS/IPC/PID/cgroup/user namespaces
//! replaces this file with the same two signatures. Until then every
//! non-mount namespace flag is refused by name, so only `CLONE_NEWNS` reaches
//! the kernel.

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::Sysno;

use crate::record_or_replay::RecordOrReplay;
use crate::tool_local::Detcore;

/// What [`Detcore::decide_other_namespaces`] admitted, handed back to
/// [`Detcore::commit_other_namespaces`] after the real call.
#[derive(Debug)]
pub(crate) struct OtherNsPlan {
    /// The non-mount namespace flags admitted (none, in this stub).
    flags: u64,
}

/// `unshare(2)`'s namespace flags other than `CLONE_NEWNS`.
const OTHER_NAMESPACE_FLAGS: u64 = (libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWTIME) as u64;

impl<T: RecordOrReplay> Detcore<T> {
    /// Decide the namespace flags of one `unshare(2)` other than
    /// `CLONE_NEWNS` (which this ignores), before the call is performed. An
    /// `Err` is the call's answer: Linux's errno, or a refusal by name that
    /// has already been reported.
    pub(crate) async fn decide_other_namespaces<G: Guest<Self>>(
        &self,
        guest: &mut G,
        flags: u64,
    ) -> Result<OtherNsPlan, Error> {
        let other = flags & OTHER_NAMESPACE_FLAGS;
        let rest = flags & !(OTHER_NAMESPACE_FLAGS | libc::CLONE_NEWNS as u64);
        if other == 0 && rest == 0 {
            return Ok(OtherNsPlan { flags: 0 });
        }
        let call = Syscall::from_raw(
            Sysno::unshare,
            SyscallArgs::new(flags as usize, 0, 0, 0, 0, 0),
        );
        self.refuse_namespace_operation(guest, call).await?;
        Err(reverie::Errno::EPERM.into())
    }

    /// Record the outcome of the real `unshare(2)` for the flags `plan`
    /// admitted.
    pub(crate) async fn commit_other_namespaces<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        plan: OtherNsPlan,
        _result: &Result<i64, Error>,
    ) -> Result<(), Error> {
        debug_assert_eq!(plan.flags, 0, "the stub admits no other namespace");
        Ok(())
    }
}
