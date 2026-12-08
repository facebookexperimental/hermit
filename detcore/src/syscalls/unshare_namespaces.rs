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
//! [`decide_other_namespaces`] applies Linux's rules and refuses by name what
//! is not supported, before anything is performed; [`commit_other_namespaces`]
//! records the outcome after it.
//!
//! STUB(d1): the sibling lane that owns UTS/IPC/PID/cgroup/user namespaces
//! replaces this file with the same two signatures. Until then every
//! non-mount namespace flag is refused by name, so only `CLONE_NEWNS` (with
//! `CLONE_FS`/`CLONE_SYSVSEM`) reaches the kernel.

use reverie::Errno;
use reverie::Guest;

use crate::record_or_replay::RecordOrReplay;
use crate::tool_local::Detcore;

/// What [`decide_other_namespaces`] admitted, handed back to
/// [`commit_other_namespaces`] after the real call.
#[derive(Debug)]
pub(crate) struct OtherNsPlan {
    /// The non-mount namespace flags admitted (none, in this stub).
    pub(crate) flags: u64,
}

/// Why [`decide_other_namespaces`] refused.
#[derive(Debug)]
pub(crate) enum OtherNsRefusal {
    /// Linux's own errno for the request; the guest receives it.
    #[allow(dead_code)] // The sibling lane's rules produce it.
    Linux(Errno),
    /// A request Linux would accept that Detcore does not support: refused
    /// by name through the unsupported-operation policy.
    Unsupported(String),
}

/// Decide the non-mount namespace flags `flags` of one `unshare(2)`
/// (`CLONE_NEW*` other than `CLONE_NEWNS`), before the call is performed.
pub(crate) async fn decide_other_namespaces<G, T>(
    _guest: &mut G,
    flags: u64,
) -> Result<OtherNsPlan, OtherNsRefusal>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if flags == 0 {
        return Ok(OtherNsPlan { flags });
    }
    Err(OtherNsRefusal::Unsupported(format!(
        "unsharing namespace flags {flags:#x} beside CLONE_NEWNS is not supported yet"
    )))
}

/// Record the outcome of the real `unshare(2)` for the flags `plan`
/// admitted.
pub(crate) async fn commit_other_namespaces<G, T>(
    _guest: &mut G,
    plan: OtherNsPlan,
    _result: Result<i64, Errno>,
) where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    debug_assert_eq!(plan.flags, 0, "the stub admits no other namespace");
}
