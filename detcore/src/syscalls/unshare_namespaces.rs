/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `unshare(2)` for the namespace kinds other than mount namespaces, and the
//! UTS namespace's `sethostname(2)` and `setdomainname(2)`.
//!
//! The `unshare` handler asks two questions of this module around the one
//! real `unshare` it performs with the guest's whole mask (Linux applies every
//! bit of one call together, so the kernel beneath the backend then holds the
//! real namespaces):
//!
//! - [`Detcore::decide_other_namespaces`], before: Linux's own errors for the
//!   bits this module owns, and a named refusal for the kinds Detcore does not
//!   record. It returns an [`OtherNsPlan`].
//! - [`Detcore::commit_other_namespaces`], after, with the plan and the
//!   performed call's result: Detcore's records follow what the kernel did
//!   (`scheduler::other_namespaces`), and only a success changes them.
//!
//! The mount part (`CLONE_NEWNS`) is decided and committed by the mount model,
//! not here; this module ignores that bit.
//!
//! **Kinds.** `CLONE_NEWUTS`, `CLONE_NEWIPC`, `CLONE_NEWCGROUP` and
//! `CLONE_NEWNET` give the caller a new namespace of the kind, numbered by the
//! record. `CLONE_NEWPID`
//! does not move the caller: its next child is the init, pid 1, of a new PID
//! namespace, and its later children join that namespace, recorded at every
//! level as a `clone(CLONE_NEWPID)` child is (`scheduler::pid_namespaces`).
//! What Detcore renders needs nothing else from these kinds: it refuses System
//! V IPC and POSIX message queues (`is_unsupported_async_ipc_syscall`), so it
//! keeps no IPC state to key by namespace, and it renders every
//! `/proc/<pid>/cgroup` relative to the root (`0::/`), which a new cgroup
//! namespace's root is. A new network namespace gets its own binding space
//! and `SO_NETNS_COOKIE` for the sockets made in it, while sockets the caller
//! made before keep the namespace they were made in
//! (`syscalls::net_namespaces`); the kernel gives it its own loopback
//! interface, down, which the guest's own `ioctl` or rtnetlink brings up.
//!
//! **Refused by name** ([`Detcore::refuse_unserviceable_operation_because`]):
//! `CLONE_NEWTIME` (Detcore's virtual clock is one for the run) and
//! `CLONE_NEWUSER` (Detcore's credential view and user-namespace record follow
//! only `clone`). A mask naming any of the flags that unshare no namespace
//! (`CLONE_THREAD`, `CLONE_FS`, `CLONE_SIGHAND`, `CLONE_VM`, `CLONE_FILES`,
//! `CLONE_SYSVSEM`) keeps the answer Detcore gave before, `EPERM`
//! (`unshare_answer`'s named residual).
//!
//! **Errors the kernel decides.** Linux checks `CAP_SYS_ADMIN` over the
//! caller's user namespace (`unshare_nsproxy_namespaces`) before it refuses a
//! second `CLONE_NEWPID` (`copy_pid_ns`), so those answers, and the resource
//! limits (`ENOSPC`, `ENOMEM`), are the performed call's. The commit checks
//! the one Detcore can predict: a performer that reports a success Linux would
//! refuse is a named divergence.

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Addr;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::detlog;
use crate::record_or_replay::RecordOrReplay;
use crate::syscall_classification::UNSHARE_FLAGS;
use crate::syscall_histogram;
use crate::tool_local::Detcore;

/// The namespace flags this module records once an `unshare` performs them.
pub(crate) const OTHER_NAMESPACE_FLAGS: u64 = (libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWNET) as u64;

/// `CLONE_NEWTIME`, which the libc crate does not name.
const CLONE_NEWTIME: u64 = 0x80;

/// The namespace flags refused by name, with the reason each names.
const REFUSED_NAMESPACE_FLAGS: [(u64, &str); 2] = [
    (
        libc::CLONE_NEWUSER as u64,
        "unshare(CLONE_NEWUSER): a guest-made user namespace by unshare is not supported; Detcore's credential view and user-namespace record follow only clone(CLONE_NEWUSER)",
    ),
    (
        CLONE_NEWTIME,
        "unshare(CLONE_NEWTIME): time namespaces are not supported; Detcore's virtual clock is one for the whole run",
    ),
];

/// The `unshare` flags that unshare no namespace.
const TASK_SHARING_FLAGS: u64 = (libc::CLONE_THREAD
    | libc::CLONE_FS
    | libc::CLONE_SIGHAND
    | libc::CLONE_VM
    | libc::CLONE_FILES
    | libc::CLONE_SYSVSEM) as u64;

/// What [`Detcore::decide_other_namespaces`] admitted, for
/// [`Detcore::commit_other_namespaces`] once the call has been performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "an admitted unshare must be committed with its result"]
pub(crate) struct OtherNsPlan {
    /// The bits of [`OTHER_NAMESPACE_FLAGS`] the call asks for.
    flags: u64,
    /// The caller's children PID namespace already differed from its own
    /// before the call, so Linux refuses `CLONE_NEWPID` (`copy_pid_ns`).
    children_differed: bool,
}

/// The names of the kinds `flags` asks for, for a log line.
fn kinds_named(flags: u64) -> String {
    crate::scheduler::other_namespaces::NamespaceKind::of_flags(flags)
        .iter()
        .map(|kind| kind.link_name())
        .collect::<Vec<_>>()
        .join(",")
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Decide, before it is performed, the part of `unshare(flags)` that is
    /// not the mount namespace's (module documentation): `Ok` with the plan
    /// to commit once the call has run, or `Err` with the guest's answer,
    /// either one of Linux's errors or a named refusal (which ends a
    /// fail-closed run). Linux validates the mask before anything else
    /// (`check_unshare_flags`, kernel/fork.c), so a bit no unshare flag uses
    /// is `EINVAL` whatever else the call asks.
    pub(crate) async fn decide_other_namespaces<G: Guest<Self>>(
        &self,
        guest: &mut G,
        flags: u64,
    ) -> Result<OtherNsPlan, Error> {
        let dettid = guest.thread_state().dettid;
        if flags & !UNSHARE_FLAGS != 0 {
            return Err(Errno::EINVAL.into());
        }
        if flags & TASK_SHARING_FLAGS != 0 {
            detlog!(
                "[dtid {}] unshare({:#x}) names a flag that unshares no namespace: EPERM, as before",
                dettid,
                flags
            );
            syscall_histogram::mark_refused::<T, _>(guest);
            return Err(Errno::EPERM.into());
        }
        for (flag, reason) in REFUSED_NAMESPACE_FLAGS {
            if flags & flag != 0 {
                detlog!(
                    "[dtid {}] unshare({:#x}) refused: {}",
                    dettid,
                    flags,
                    reason
                );
                syscall_histogram::mark_refused::<T, _>(guest);
                return Err(self
                    .refuse_unserviceable_operation_because(
                        guest,
                        Sysno::unshare,
                        Errno::EPERM,
                        reason,
                    )
                    .await
                    .err()
                    .unwrap_or_else(|| Errno::EPERM.into()));
            }
        }
        // A flag inside `UNSHARE_FLAGS` that names no namespace this module
        // or the mount model handles (for example a newer kernel's
        // `UNSHARE_EMPTY_MNTNS`, 0x0010_0000) is refused by name, never
        // performed: the injected unshare carries the guest's whole mask.
        let unmodeled = flags & !(OTHER_NAMESPACE_FLAGS | libc::CLONE_NEWNS as u64);
        if unmodeled != 0 {
            let call = Syscall::from_raw(
                Sysno::unshare,
                reverie::syscalls::SyscallArgs::new(flags as usize, 0, 0, 0, 0, 0),
            );
            return Err(self
                .refuse_namespace_operation(guest, call)
                .await
                .err()
                .unwrap_or_else(|| Errno::EPERM.into()));
        }
        let plan = OtherNsPlan {
            flags: flags & OTHER_NAMESPACE_FLAGS,
            children_differed: guest.thread_state().pid_for_children_unshared,
        };
        if plan.flags != 0 {
            detlog!(
                "[dtid {}] unshare({:#x}) admitted for namespaces [{}]",
                dettid,
                flags,
                kinds_named(plan.flags)
            );
        }
        Ok(plan)
    }

    /// Commit `plan` with `result`, the performed `unshare`'s: on success the
    /// caller's new namespaces are recorded and numbered
    /// (`scheduler::other_namespaces`), and with `CLONE_NEWPID` its next
    /// child becomes that namespace's init. A failure records nothing. A
    /// success Linux would have refused (a second `CLONE_NEWPID`) is a named
    /// divergence, and an `ENOSYS`, which Linux never answers, a named
    /// refusal of the performer; either ends a fail-closed run.
    pub(crate) async fn commit_other_namespaces<G: Guest<Self>>(
        &self,
        guest: &mut G,
        plan: OtherNsPlan,
        result: &Result<i64, Error>,
    ) -> Result<(), Error> {
        if plan.flags == 0 {
            return Ok(());
        }
        let dettid = guest.thread_state().dettid;
        // Linux always has unshare(2), so ENOSYS is never its answer: it is a
        // Linux provider beneath the backend that does not perform the call
        // (KVM's LinuxEmu has no unshare), which is refused by name rather
        // than handed to the guest as if Linux had answered.
        if matches!(result, Err(Error::Errno(Errno::ENOSYS))) {
            let reason = format!(
                "unshare of namespaces [{}]: the Linux provider beneath this backend does not perform unshare(2) (it answered ENOSYS, which Linux never does)",
                kinds_named(plan.flags)
            );
            detlog!("[dtid {}] {}", dettid, reason);
            syscall_histogram::mark_refused::<T, _>(guest);
            return self
                .refuse_unserviceable_operation_because(
                    guest,
                    Sysno::unshare,
                    Errno::ENOSYS,
                    &reason,
                )
                .await
                .map(|_| ());
        }
        if let Err(error) = result {
            detlog!(
                "[dtid {}] unshare of namespaces [{}] failed ({:?}): nothing recorded",
                dettid,
                kinds_named(plan.flags),
                error
            );
            return Ok(());
        }
        if plan.flags & libc::CLONE_NEWPID as u64 != 0 && plan.children_differed {
            let reason = "unshare(CLONE_NEWPID) succeeded for a task whose children PID namespace already differed from its own, which Linux refuses (copy_pid_ns): the performer and Detcore's record disagree";
            detlog!("[dtid {}] {}", dettid, reason);
            return self
                .refuse_unserviceable_operation_because(
                    guest,
                    Sysno::unshare,
                    Errno::EINVAL,
                    reason,
                )
                .await
                .map(|_| ());
        }
        let Some(made) = crate::tool_global::unshare_namespaces(guest, plan.flags).await else {
            return Ok(());
        };
        let state = guest.thread_state_mut();
        state.namespaces_differ = true;
        if plan.flags & libc::CLONE_NEWPID as u64 != 0 {
            state.pid_for_children_unshared = true;
        }
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-X2): the caller moves to the new
        // network namespace; sockets it made before stay in theirs
        // (`syscalls::net_namespaces`). Its view is asked of the record the
        // next time it makes a socket.
        if plan.flags & libc::CLONE_NEWNET as u64 != 0 {
            state.net_namespace = crate::scheduler::other_namespaces::TaskNetNamespace::AskRecord;
        }
        for (kind, id) in made {
            detlog!(
                "[dtid {}] unshare made {} namespace {} ({}:[{}])",
                dettid,
                kind.link_name(),
                id,
                kind.link_name(),
                kind.inode(id)
            );
        }
        Ok(())
    }

    /// `unshare(flags)` for a mask without `CLONE_NEWNS`, whose admitted part
    /// is this module's alone: decided, performed as one real `unshare` with
    /// the guest's own mask in the calling task, and committed.
    ///
    /// TEMPORARY (nested-containers lane, d2): the mount model's `unshare`
    /// arm calls [`Self::decide_other_namespaces`] and
    /// [`Self::commit_other_namespaces`] around its own performer for every
    /// mask, `CLONE_NEWNS` included; until it lands this serves the masks it
    /// does not need.
    pub(crate) async fn handle_unshare_without_mount<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        flags: u64,
    ) -> Result<i64, Error> {
        debug_assert_eq!(flags & libc::CLONE_NEWNS as u64, 0);
        let plan = self.decide_other_namespaces(guest, flags).await?;
        let result = guest.inject(call).await.map_err(Error::from);
        self.commit_other_namespaces(guest, plan, &result).await?;
        result
    }

    /// `sethostname(name, len)` and `setdomainname(name, len)`: performed in
    /// the caller's UTS namespace by the kernel beneath the backend, which
    /// checks Linux's rules in Linux's order (`EINVAL` for a length outside
    /// 0..=64, `EFAULT` for an unreadable name, `EPERM` without
    /// `CAP_SYS_ADMIN` over the namespace's owner; kernel/sys.c). On success
    /// Detcore records the name for that namespace
    /// (`scheduler::other_namespaces::OtherNamespaces::set_uts_name`), so
    /// `uname` and `/proc/sys/kernel/{hostname,domainname}`, which the same
    /// kernel answers, agree with its record. The container's names are
    /// untouched for a guest that never calls these.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-d2): guest-set host and domain names
    // in the caller's UTS namespace, recorded per namespace.
    pub(crate) async fn handle_set_uts_name<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let (sysno, args) = call.into_parts();
        let domain = sysno == Sysno::setdomainname;
        let result = self.passthrough(guest, call).await?;
        // The kernel copied exactly `len` bytes, at most `__NEW_UTS_LEN`
        // (64), from the guest's buffer before it succeeded.
        let len = args.arg1;
        let mut name = vec![0u8; len];
        if len > 0 {
            let address = Addr::<u8>::from_raw(args.arg0).ok_or(Errno::EFAULT)?;
            guest.memory().read_exact(address, &mut name)?;
        }
        let dettid = guest.thread_state().dettid;
        if let Some(namespace) = crate::tool_global::set_uts_name(guest, domain, name.clone()).await
        {
            detlog!(
                "[dtid {}] {} set UTS namespace {}'s {} to {:?}",
                dettid,
                sysno,
                namespace,
                if domain { "domain name" } else { "host name" },
                String::from_utf8_lossy(&name)
            );
        }
        Ok(result)
    }
}
