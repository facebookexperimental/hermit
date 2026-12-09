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
//! real `unshare` it performs with the guest's mask less the UTS bit
//! ([`OtherNsPlan::performed_flags`]; Linux applies every bit of one call
//! together, so the kernel beneath the backend then holds the real
//! namespaces of the other kinds):
//!
//! - [`Detcore::decide_other_namespaces`], before: Linux's own errors for the
//!   bits this module owns, and a named refusal for the kinds Detcore does not
//!   record. It returns an [`OtherNsPlan`].
//! - [`Detcore::commit_other_namespaces`], after, with the plan and the
//!   performed call's result: Detcore's records follow what the kernel did
//!   (`scheduler::other_namespaces`), and only a success changes them.
//!
//! The mount part (`CLONE_NEWNS`, `UNSHARE_EMPTY_MNTNS`) is decided and
//! committed by the mount model, not here; this module ignores those bits,
//! except that `CLONE_NEWNS` implies `CLONE_FS`, whose effect on Detcore's
//! filesystem-sharing records the commit carries.
//!
//! **The UTS namespace is Detcore's alone, on every backend** (a virtual
//! performer; a design choice for the owner, recorded in the change that made
//! it): `unshare(CLONE_NEWUTS)` and the `CLONE_NEWUTS` bit of `clone` and
//! `clone3` make only the record's namespace (the bit is cleared from what the
//! backend is asked to perform), `sethostname` and `setdomainname` change only
//! the record, and `uname` answers from it. The kernel's UTS namespace is
//! never changed by a guest, so a backend whose Linux provider has no UTS
//! namespaces (KVM's) needs none. Detcore makes Linux's checks itself:
//! `CAP_SYS_ADMIN` over the caller's user namespace for a new namespace when
//! no other bit of the call has the kernel check it, and for a name over the
//! user namespace that owns the caller's UTS namespace
//! (`scheduler::other_namespaces::UtsAuthority`), from the caller's effective
//! capabilities as `capget` reports them. The IPC, PID and cgroup kinds stay
//! performed by the kernel (a cgroup2 mount inside a new cgroup namespace
//! needs the kernel's namespace root).
//!
//! **Kinds.** `CLONE_NEWUSER`, `CLONE_NEWUTS`, `CLONE_NEWIPC`,
//! `CLONE_NEWCGROUP` and `CLONE_NEWNET` give the caller a new namespace of
//! the kind, numbered by the record. A new user namespace is also the caller's process's in the
//! record of user namespaces (`scheduler::user_namespaces`), which Linux's
//! procfs access checks read, and from then on the caller's credential
//! queries are the kernel's answers there (`ThreadState::in_guest_user_namespace`):
//! the overflow id 65534 until the guest writes a map. `CLONE_NEWPID`
//! does not move the caller: its next child is the init, pid 1, of a new PID
//! namespace, and its later children join that namespace, recorded at every
//! level as a `clone(CLONE_NEWPID)` child is (`scheduler::pid_namespaces`).
//! What Detcore renders needs nothing else from these kinds: the System V
//! message queues it serves are the kernel's, and it keys its record of their
//! times by the record's IPC namespace number (`syscalls::sysv_ipc`), while it
//! refuses the other System V families and POSIX message queues
//! (`is_unsupported_async_ipc_syscall`), and it renders every
//! `/proc/<pid>/cgroup` relative to the root (`0::/`), which a new cgroup
//! namespace's root is. A new network namespace is performed by the kernel
//! (it gives it its own loopback interface, down, which the guest's own
//! `ioctl` or rtnetlink brings up); Detcore gives the sockets made in it a
//! binding space and an `SO_NETNS_COOKIE` of their own, while sockets the
//! caller made before keep the namespace they were made in
//! (`syscalls::net_namespaces`).
//!
//! **Refused by name**, as every namespace operation Detcore does not model
//! (`syscalls::namespace_refusal`): `CLONE_NEWTIME` (Detcore's virtual clock
//! is one for the run), and any flag of the mask no handler names.
//!
//! **The flags that unshare no namespace** are performed with the rest, as
//! `ksys_unshare` applies them (kernel/fork.c): `CLONE_FILES` gives the
//! caller a copy of its descriptor table if another task shares it
//! (`unshare_fd`), which Detcore's record follows once the call succeeded
//! ([`Detcore::unshare_descriptor_table`]); `CLONE_FS` gives it a copy of
//! its root, working directory and umask (`unshare_fs`), which the
//! filesystem-sharing records follow, as for `CLONE_NEWNS`; `CLONE_SYSVSEM`
//! detaches it from its System V semaphore undo list (`exit_sem`), which
//! Detcore never fills (it refuses System V IPC), so nothing it keeps
//! changes; and `CLONE_THREAD`, `CLONE_SIGHAND` and `CLONE_VM` unshare
//! nothing in Linux, which answers 0 where there is nothing to unshare and
//! `EINVAL` otherwise (`check_unshare_flags`), the performed call's answer.
//!
//! **Errors the kernel decides.** Linux checks `CAP_SYS_ADMIN` over the
//! caller's user namespace (`unshare_nsproxy_namespaces`) before it refuses a
//! second `CLONE_NEWPID` (`copy_pid_ns`), so those answers, and the resource
//! limits (`ENOSPC`, `ENOMEM`), are the performed call's. So are the user
//! namespace's: `CLONE_NEWUSER` implies `CLONE_THREAD` (`EINVAL` for a caller
//! with other threads, `check_unshare_flags`) and `CLONE_FS`, and
//! `create_user_ns` refuses a chrooted caller or one whose ids its namespace
//! does not map (`EPERM`). The commit checks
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
use crate::tool_local::Detcore;

/// The namespace flags this module records once an `unshare` performs them.
pub(crate) const OTHER_NAMESPACE_FLAGS: u64 = (libc::CLONE_NEWUSER
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWNET) as u64;

/// `CLONE_NEWTIME`, which the libc crate does not name.
const CLONE_NEWTIME: u64 = 0x80;

/// The namespace flags Detcore performs itself, on every backend: cleared
/// from what the backend is asked to perform (module documentation).
pub(crate) const VIRTUAL_NAMESPACE_FLAGS: u64 = libc::CLONE_NEWUTS as u64;

/// The namespace flags for which the kernel checks `CAP_SYS_ADMIN` over the
/// caller's user namespace itself when it performs them
/// (`unshare_nsproxy_namespaces`, `copy_namespaces`): with one of them in the
/// performed call, the kernel's answer covers the UTS bit Detcore cleared.
/// `CLONE_NEWUSER` is not among them: it gives the caller every capability in
/// the new user namespace, over which the other kinds are then checked.
pub(crate) const KERNEL_CHECKED_NAMESPACE_FLAGS: u64 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWNET) as u64
    | CLONE_NEWTIME;

/// Linux's `__NEW_UTS_LEN`: the longest host or domain name.
const NEW_UTS_LEN: i32 = 64;

/// The mount namespace's `unshare` flags, `CLONE_NEWNS` and
/// `UNSHARE_EMPTY_MNTNS` (include/uapi/linux/sched.h): decided and committed
/// by the mount model, never by this module.
pub(crate) const MOUNT_NAMESPACE_FLAGS: u64 = libc::CLONE_NEWNS as u64 | 0x0010_0000;

/// Every `unshare` flag that makes a namespace: this module's kinds, the
/// mount namespace's and `CLONE_NEWTIME`. Outside hermit-cli's container
/// (`DetConfig::in_hermit_container`) a mask with any of them that
/// [`refused_outside_hermit_container`] names is refused by name before it is
/// decided.
pub(crate) const NAMESPACE_MAKING_FLAGS: u64 =
    OTHER_NAMESPACE_FLAGS | MOUNT_NAMESPACE_FLAGS | CLONE_NEWTIME;

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-G1): which namespaces a guest may make
// outside Hermit's container.
/// The namespace kinds a guest may make where it does not run in hermit-cli's
/// container (`--no-namespace`, a library caller): those whose records hold
/// for a namespace made below the launcher's namespaces as they do below
/// Hermit's (seat A, round 2, G1, with the lead's ruling):
///
/// - `CLONE_NEWPID`: the record numbers every level from `NSpid`
///   (`scheduler::pid_namespaces`), and the chosen IDs plan each level
///   (`chosen_ids::plan_clone_id`); a `CLONE_NEWPID` child gets its chosen
///   ID at bitwise parity under `--no-namespace`.
/// - `CLONE_NEWUTS`: Detcore's alone (this module's documentation): the
///   kernel's UTS namespace is never changed, and Detcore makes Linux's
///   capability check itself from `capget`.
/// - `CLONE_NEWIPC`: the kernel holds the System V message queues Detcore
///   serves, and Detcore keys its record of their times by the record's IPC
///   namespace number (`syscalls::sysv_ipc`); it refuses the other System V
///   families and POSIX message queues
///   (`syscall_classification::is_unsupported_async_ipc_syscall`).
/// - `CLONE_NEWCGROUP`: every `/proc/<pid>/cgroup` renders relative to the
///   root, `0::/` (`procfs::sanitize_process_cgroup`), which a new cgroup
///   namespace's root is.
/// - `CLONE_NEWNET`: a new namespace gets a binding ledger of its own that
///   starts as Linux starts a new namespace's (`net_binding`), and its
///   sockets an `SO_NETNS_COOKIE` of their own (`syscalls::net_namespaces`);
///   neither reads the namespace the run started in.
///
/// Refused by name there: `CLONE_NEWUSER`, since Detcore's fixed virtual
/// root identity is the guest's real identity only in Hermit's container,
/// where the guest is root by the container's map: outside it the kernel
/// knows the launcher's uid, so a guest-made user namespace's map, written
/// from the uid the guest is shown, is refused where Linux accepts it
/// (measured: `uid_map` `0 0 1` gets `EPERM` under `--no-namespace`), and the
/// record of user namespaces (`scheduler::user_namespaces`) is rooted at the
/// container's; the mount namespace's flags, since the mount model and the
/// mount table it presents start from the container's launch namespace
/// (`Detcore::handle_guest_mount_call` runs only there); and `CLONE_NEWTIME`,
/// refused everywhere (Detcore's virtual clock is one for the run).
pub(crate) const NAMESPACES_MADE_OUTSIDE_HERMIT_CONTAINER: u64 = (libc::CLONE_NEWPID
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWNET) as u64;

/// The namespaces of `namespaces` (namespace-making flags only: an
/// `unshare` mask's [`NAMESPACE_MAKING_FLAGS`], a `clone`'s or `clone3`'s
/// `CLONE_NEW*` bits) that a guest outside hermit-cli's container may not
/// make ([`NAMESPACES_MADE_OUTSIDE_HERMIT_CONTAINER`]): the one decision
/// `unshare`, `clone` and `clone3` share there. Nonzero means the call is
/// refused by name.
pub(crate) fn refused_outside_hermit_container(namespaces: u64) -> u64 {
    namespaces & !NAMESPACES_MADE_OUTSIDE_HERMIT_CONTAINER
}

/// The namespace flags refused by name, with the reason each names.
const REFUSED_NAMESPACE_FLAGS: [(u64, &str); 1] = [(
    CLONE_NEWTIME,
    "unshare(CLONE_NEWTIME): time namespaces are not supported; Detcore's virtual clock is one for the whole run",
)];

/// The flags that unshare no namespace whose `unshare` Linux decides from
/// the caller's thread group, signal-handler table and address space alone
/// and then performs as nothing (`check_unshare_flags`): decided from the
/// schedule's records (`Scheduler::unshare_task_check`), never performed.
const MODELED_TASK_FLAGS: u64 = (libc::CLONE_THREAD | libc::CLONE_SIGHAND | libc::CLONE_VM) as u64;

/// The `unshare` flags that unshare no namespace (module documentation).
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
    /// The mask the backend is asked to perform: the guest's, less
    /// [`VIRTUAL_NAMESPACE_FLAGS`].
    performed: u64,
    /// The call unshares the caller's filesystem information (`CLONE_FS`,
    /// which `CLONE_NEWUSER` and `CLONE_NEWNS` imply, `ksys_unshare`): a
    /// task sharing it with another then has a copy of its own.
    unshares_fs: bool,
    /// The call unshares the caller's descriptor table (`CLONE_FILES`,
    /// `unshare_fd`): a task sharing it with another then has a copy of its
    /// own ([`Detcore::unshare_descriptor_table`]).
    unshares_files: bool,
    /// The caller's children PID namespace already differed from its own
    /// before the call, so Linux refuses `CLONE_NEWPID` (`copy_pid_ns`).
    children_differed: bool,
    /// With `CLONE_NEWUSER`: whether the new namespace's owner, the caller's
    /// effective user ID, may not be its real one
    /// (`UserNamespaces::note_owner_may_differ`), read before the call as
    /// `create_user_ns` reads it.
    owner_may_differ: bool,
}

impl OtherNsPlan {
    /// The mask the `unshare` handler performs as one real `unshare`, in the
    /// calling task: the guest's mask less [`VIRTUAL_NAMESPACE_FLAGS`]. Zero
    /// when nothing is left, when no call is performed and the call's result
    /// is 0.
    pub(crate) fn performed_flags(&self) -> u64 {
        self.performed
    }
}

/// The names of the kinds `flags` asks for, for a log line.
/// The `Threads:` count of the `/proc/<pid>/status` file at `path`, or why
/// it cannot be read.
fn kernel_thread_count(path: &str) -> Result<u64, String> {
    // A host path (`crate::host_fs`): the caller's own process in host procfs.
    let status = crate::host_fs::read_to_string(path).map_err(|error| error.to_string())?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|count| count.trim().parse::<u64>().ok())
        .ok_or_else(|| "it has no Threads: count".to_owned())
}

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
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(nested-containers-unshare-files): Linux's
        // check_unshare_flags, decided from the schedule's records.
        // Linux's `check_unshare_flags` comes before every other check
        // (`ksys_unshare`), the `CAP_SYS_ADMIN` one included. For the flags
        // that unshare no namespace's sharing it is decided from the
        // schedule's own records (`Scheduler::unshare_task_check`), never from
        // the host-timed moment the kernel releases a thread that exited, and
        // those flags are never performed (`MODELED_TASK_FLAGS`).
        if flags & (MODELED_TASK_FLAGS | libc::CLONE_NEWUSER as u64) != 0 {
            use crate::scheduler::other_namespaces::UnshareTaskCheck;
            match crate::tool_global::unshare_task_check(guest, flags).await {
                None | Some(UnshareTaskCheck::Admit) => {}
                Some(UnshareTaskCheck::Einval) => {
                    detlog!(
                        "[dtid {}] unshare({:#x}): the caller's thread group is not empty: EINVAL",
                        dettid,
                        flags
                    );
                    return Err(Errno::EINVAL.into());
                }
                Some(UnshareTaskCheck::Refuse(reason)) => {
                    let reason = format!(
                        "unshare(flags={}): {reason} (named refusal; with --allow-unsupported-syscalls the guest receives EINVAL)",
                        crate::syscalls::namespace_refusal::clone_flag_names(flags)
                    );
                    detlog!("[dtid {}] {}", dettid, reason);
                    return Err(self
                        .refuse_unshare_because(guest, Errno::EINVAL, &reason)
                        .await);
                }
            }
        }
        if flags & libc::CLONE_FILES as u64 != 0
            && let Some(reason) = Self::leader_table_unshare_refusal(guest).await
        {
            let reason = format!(
                "unshare(flags={}): {reason}",
                crate::syscalls::namespace_refusal::clone_flag_names(flags)
            );
            detlog!("[dtid {}] {}", dettid, reason);
            return Err(self
                .refuse_unshare_because(guest, Errno::EPERM, &reason)
                .await);
        }
        for (flag, reason) in REFUSED_NAMESPACE_FLAGS {
            if flags & flag != 0 {
                detlog!(
                    "[dtid {}] unshare({:#x}) refused: {}",
                    dettid,
                    flags,
                    reason
                );
                return Err(self.refuse_unshare_by_name(guest, flags).await);
            }
        }
        // A flag inside `UNSHARE_FLAGS` that names nothing this module or the
        // mount model handles (none at Linux 7.1; a newer kernel's) is refused
        // by name, never performed: the injected unshare carries the guest's
        // whole mask.
        if flags & !(OTHER_NAMESPACE_FLAGS | MOUNT_NAMESPACE_FLAGS | TASK_SHARING_FLAGS) != 0 {
            return Err(self.refuse_unshare_by_name(guest, flags).await);
        }
        let new_user = flags & libc::CLONE_NEWUSER as u64 != 0;
        // Under record and replay a guest-made user namespace is refused by
        // name: measured, the replay's unshare(CLONE_NEWUSER) failed where the
        // recording's succeeded, so the replay departed from the recording
        // at the guest's next step. The other kinds record and replay with
        // bitwise parity.
        if new_user && self.cfg.recordreplay_modes {
            let reason = "unshare(CLONE_NEWUSER) under hermit record and replay: a replay does not reproduce a guest-made user namespace (named refusal; with --allow-unsupported-syscalls the guest receives EPERM)";
            detlog!("[dtid {}] {}", dettid, reason);
            return Err(self
                .refuse_unshare_because(guest, Errno::EPERM, reason)
                .await);
        }
        // A new UTS namespace, which Detcore makes itself, needs
        // CAP_SYS_ADMIN over the caller's user namespace
        // (`unshare_nsproxy_namespaces`), which Detcore checks where no
        // performed bit has the kernel check it: with CLONE_NEWUSER the
        // caller holds every capability in its new user namespace.
        if flags & VIRTUAL_NAMESPACE_FLAGS != 0
            && flags & (KERNEL_CHECKED_NAMESPACE_FLAGS | libc::CLONE_NEWUSER as u64) == 0
        {
            self.require_cap_sys_admin(guest, Sysno::unshare).await?;
        }
        // The kernel makes its own `thread_group_empty` check for a new user
        // namespace, which the schedule's record already passed: let it catch
        // up with every thread exit the schedule granted first.
        if new_user {
            self.await_kernel_thread_group(guest).await?;
        }
        let plan = OtherNsPlan {
            flags: flags & OTHER_NAMESPACE_FLAGS,
            performed: flags & !(VIRTUAL_NAMESPACE_FLAGS | MODELED_TASK_FLAGS),
            unshares_fs: flags & (libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_FS) as u64
                != 0,
            unshares_files: flags & libc::CLONE_FILES as u64 != 0,
            children_differed: guest.thread_state().pid_for_children_unshared,
            owner_may_differ: new_user
                && !self.cfg.recordreplay_modes
                && self.user_namespace_owner_may_differ(guest).await,
        };
        if plan.flags != 0 {
            detlog!(
                "[dtid {}] unshare({:#x}) admitted for namespaces [{}]",
                dettid,
                flags,
                kinds_named(plan.flags)
            );
        }
        // A new cgroup namespace is rooted at the caller's cgroup: the record
        // of namespaces takes it before the unshare (the guest-mount model
        // reads and renders cgroup mounts from it).
        if flags & libc::CLONE_NEWCGROUP as u64 != 0 {
            Box::pin(self.prepare_cgroup_root(guest)).await;
        }
        Ok(plan)
    }

    /// Commit `plan` with `result`, the performed `unshare`'s: on success the
    /// caller's new namespaces are recorded and numbered
    /// (`scheduler::other_namespaces`), and with `CLONE_NEWPID` its next
    /// child becomes that namespace's init. A failure records nothing. A
    /// success Linux would have refused (a second `CLONE_NEWPID`) is a named
    /// divergence, which ends a fail-closed run.
    pub(crate) async fn commit_other_namespaces<G: Guest<Self>>(
        &self,
        guest: &mut G,
        plan: OtherNsPlan,
        result: &Result<i64, Error>,
        declined: Option<&'static str>,
    ) -> Result<(), Error> {
        // Linux has implemented unshare since 2.6.16, so ENOSYS from the
        // performed call means the Linux provider beneath this backend does
        // not implement it: a named refusal, not a Linux answer
        // (docs/ARCHITECTURE.md principle 6), whatever the performed mask
        // asked, a mask of the flags that unshare no namespace included.
        // A provider that declines the call for this task names why
        // (`declined`, its typed refusal's diagnostic).
        if plan.performed != 0 && matches!(result, Err(Error::Errno(Errno::ENOSYS))) {
            let flags = crate::syscalls::namespace_refusal::clone_flag_names(plan.performed);
            let reason = match declined {
                Some(diagnostic) => format!(
                    "unshare(flags={flags}): the Linux provider declines unshare: {diagnostic} (named refusal; with --allow-unsupported-syscalls the guest receives ENOSYS)"
                ),
                None => format!(
                    "unshare(flags={flags}): the Linux provider beneath this backend does not implement it (ENOSYS); named refusal, with --allow-unsupported-syscalls the guest receives ENOSYS"
                ),
            };
            return Err(self
                .refuse_unshare_because(guest, Errno::ENOSYS, &reason)
                .await);
        }
        if result.is_ok() && plan.unshares_fs {
            // `unshare_fs` gave the caller a copy of its filesystem
            // information if another task shared it: the flag that tells
            // whether its root changed is its own from now on, as the
            // record's filesystem group is (`unshare_namespaces`' commit).
            let state = guest.thread_state_mut();
            let changed = state.changed_root.load(std::sync::atomic::Ordering::SeqCst);
            state.changed_root = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(changed));
        }
        // AUTONOMOUS-BOT-IMPLEMENTED
        if result.is_ok() && plan.unshares_files {
            self.unshare_descriptor_table(guest).await;
        }
        if plan.flags == 0 && !plan.unshares_fs {
            return Ok(());
        }
        let dettid = guest.thread_state().dettid;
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
            return Err(self
                .refuse_unshare_because(guest, Errno::EINVAL, reason)
                .await);
        }
        let Some(made) = crate::tool_global::unshare_namespaces(
            guest,
            plan.flags,
            plan.unshares_fs,
            plan.owner_may_differ,
        )
        .await
        else {
            return Ok(());
        };
        let state = guest.thread_state_mut();
        if plan.flags != 0 {
            state.namespaces_differ = true;
        }
        if plan.flags & libc::CLONE_NEWPID as u64 != 0 {
            state.pid_for_children_unshared = true;
        }
        if plan.flags & libc::CLONE_NEWUSER as u64 != 0 {
            state.in_guest_user_namespace = true;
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

    /// Why Detcore refuses an unshare of the calling task's descriptor table
    /// (`unshare(CLONE_FILES)`, `close_range(CLOSE_RANGE_UNSHARE)`), or
    /// `None`. A process's leader whose table another live thread of its
    /// process holds too is refused: each thread's record of its process's
    /// table (`ThreadState::process_files`) would go on naming the table those
    /// threads keep, while Linux's `/proc/<pid>/fd` shows the leader's copy.
    /// The holders guest calls counted leave at every exit and exec Detcore
    /// handles (`Detcore::release_table_at_exit`), but could still name a
    /// thread that ended without one, so a live other thread is asked of the
    /// schedule (`Scheduler::unshare_task_check` with `CLONE_THREAD`), as
    /// `check_unshare_flags` asks it.
    pub(crate) async fn leader_table_unshare_refusal<G: Guest<Self>>(
        guest: &mut G,
    ) -> Option<String> {
        let (dettid, process) = {
            let state = guest.thread_state();
            (state.dettid, state.detpid.unwrap_or(state.dettid))
        };
        if dettid != process {
            return None;
        }
        let threads = guest
            .thread_state()
            .file_metadata
            .lock()
            .unwrap()
            .holding_threads_of(process);
        if threads <= 1 {
            return None;
        }
        match crate::tool_global::unshare_task_check(guest, libc::CLONE_THREAD as u64).await {
            None | Some(crate::scheduler::other_namespaces::UnshareTaskCheck::Admit) => None,
            Some(_) => Some(
                "a process's leader unshares the descriptor table another live thread of its process still holds: Detcore keeps each thread's record of its process's table, which would then name the table those threads keep, not the leader's copy that /proc/<pid>/fd shows (named refusal; with --allow-unsupported-syscalls the guest receives EPERM)".to_owned(),
            ),
        }
    }

    /// Hold the caller's turn until the kernel's thread group of the caller's
    /// process counts the caller alone (`Threads:` of its `/proc/<pid>/status`),
    /// as the schedule's record already does (`Scheduler::unshare_task_check`
    /// admitted the call): under ptrace a thread that exited stays in the
    /// kernel's group until the tracer reaps it, at a host-timed moment, and
    /// the kernel's own `thread_group_empty` check (`CLONE_NEWUSER` implies
    /// `CLONE_THREAD`) would then answer by host timing. No other guest
    /// thread runs meanwhile, so the host decides only how long the turn
    /// lasts. Only where guest task IDs name host tasks the tool can read;
    /// for at most `flock_model::TEARDOWN_BACKSTOP`, then a determinism loss
    /// by name. A count it cannot read is a named refusal of the call
    /// (`EPERM` with `--allow-unsupported-syscalls`), never a guess that the
    /// kernel counts the caller alone.
    async fn await_kernel_thread_group<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Error> {
        let backend = &self.cfg.backend;
        if !crate::procfs_inode::guest_tids_name_host_tasks(backend, None) {
            return Ok(());
        }
        let in_guest = backend.tool_shares_guest_descriptor_table
            || backend.runs_guest_code_between_injections;
        let path = format!("/proc/{}/status", guest.pid().as_raw());
        let started = std::time::Instant::now();
        loop {
            match kernel_thread_count(&path) {
                Ok(count) if count <= 1 => return Ok(()),
                Ok(_) => {}
                Err(why) => {
                    let reason = format!(
                        "unshare(CLONE_NEWUSER): Detcore cannot read the kernel's thread count of the caller's process ({path}: {why}), which it waits on so that the kernel's thread_group_empty check follows the schedule's record and not the host's timing (named refusal; with --allow-unsupported-syscalls the guest receives EPERM)"
                    );
                    detlog!("[dtid {}] {}", guest.thread_state().dettid, reason);
                    return Err(self
                        .refuse_unshare_because(guest, Errno::EPERM, &reason)
                        .await);
                }
            }
            if started.elapsed() >= crate::syscalls::files::flock_model::TEARDOWN_BACKSTOP {
                crate::tool_global::report_determinism_loss(
                    guest,
                    "unshare(CLONE_NEWUSER) was performed while the kernel still counted a thread the schedule had let exit: the kernel's thread_group_empty check may follow the host's timing"
                        .to_owned(),
                )
                .await;
                return Ok(());
            }
            if !in_guest && tokio::runtime::Handle::try_current().is_ok() {
                tokio::time::sleep(crate::syscalls::files::flock_model::TEARDOWN_POLL).await;
            } else {
                std::thread::sleep(crate::syscalls::files::flock_model::TEARDOWN_POLL);
            }
        }
    }

    /// The calling task's descriptor table was just unshared by the kernel
    /// (`unshare(CLONE_FILES)`'s `unshare_fd`, or `close_range` with
    /// `CLOSE_RANGE_UNSHARE`): where another task may share it
    /// (`FileMetadata::may_be_shared`, Linux's `files->count > 1`), the
    /// kernel gave the caller a copy (`dup_fd`), and so does Detcore's
    /// record, as for a `clone` without `CLONE_FILES`: a copy of the table
    /// (`FileMetadata::fork_for`), a new incarnation of it
    /// (`FilesId::for_unshare`), that the caller alone holds, which its
    /// process's table becomes if the caller leads it, while the shared one
    /// counts one holder fewer. The lock ledger then can no longer tell its
    /// process's tables apart (`LockLedger::mark_private_tables`, as for a
    /// thread made without `CLONE_FILES`). A table no other task shares is
    /// kept, as Linux keeps it. Returns whether a copy was made; it is a
    /// detlog INFO event.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-unshare-files): the caller's
    // descriptor table, copied as the kernel's unshare_fd copies it.
    pub(crate) async fn unshare_descriptor_table<G: Guest<Self>>(&self, guest: &mut G) -> bool {
        let dettid = guest.thread_state().dettid;
        let process = guest.thread_state().detpid.unwrap_or(dettid);
        // The holders guest calls counted, not the thread states that hold
        // the table: the backend drops an exited thread's state at no
        // particular point of the schedule (`FileMetadata::holders`).
        let shared = guest
            .thread_state()
            .file_metadata
            .lock()
            .unwrap()
            .may_be_shared();
        if !shared {
            return false;
        }
        let state = guest.thread_state_mut();
        let copy = {
            let mut table = state.file_metadata.lock().unwrap();
            let mut copy = table.fork_for(dettid);
            // A new incarnation: `fork_for` names a new task's first table,
            // which for a leader that unshares its own would be the identity
            // of the table it copies, still held by its other threads.
            copy.files_id = table.files_id.for_unshare(dettid);
            copy.hold_alone(process);
            table.leave(process, false);
            copy
        };
        let files = copy.files_id;
        state.file_metadata = std::sync::Arc::new(std::sync::Mutex::new(copy));
        state.register_file_table();
        if dettid == process {
            state.process_files = Some(files);
        }
        crate::tool_global::mark_private_table(guest).await;
        self.name_table_for_death(guest).await;
        detlog!(
            "[dtid {}] unshared its descriptor table: a copy of its own",
            dettid
        );
        true
    }

    /// Linux's `CAP_SYS_ADMIN` check over the caller's own user namespace, for
    /// an operation Detcore performs itself (`ns_capable(current_user_ns())`
    /// reads the caller's effective set): `EPERM` without it. A set that
    /// cannot be read is refused by name for `sysno`.
    pub(crate) async fn require_cap_sys_admin<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
    ) -> Result<(), Error> {
        const CAP_SYS_ADMIN: u32 = 21;
        match Self::inject_effective_capabilities(guest).await? {
            Some(effective) if effective & (1 << CAP_SYS_ADMIN) != 0 => Ok(()),
            Some(_) => {
                detlog!(
                    "[dtid {}] {}: the caller lacks CAP_SYS_ADMIN: EPERM",
                    guest.thread_state().dettid,
                    sysno
                );
                Err(Errno::EPERM.into())
            }
            None => {
                let reason = format!(
                    "{sysno}: Detcore cannot read the caller's capabilities to make Linux's CAP_SYS_ADMIN check (named refusal; with --allow-unsupported-syscalls the guest receives EPERM)"
                );
                let dettid = guest.thread_state().dettid;
                crate::syscalls::helpers::report_refusal_reason(
                    self.cfg.panic_on_unsupported_syscalls,
                    &format!("[dtid {dettid}] {reason}"),
                );
                self.refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
                    .await
                    .map(|_| ())
            }
        }
    }

    /// Refuse `unshare(flags)` by name, as every namespace operation Detcore
    /// does not model is refused (`syscalls::namespace_refusal`): the run
    /// stops under the default fail-closed policy; with
    /// `--allow-unsupported-syscalls` the guest receives `EPERM`.
    async fn refuse_unshare_by_name<G: Guest<Self>>(&self, guest: &mut G, flags: u64) -> Error {
        let call = Syscall::from_raw(
            Sysno::unshare,
            reverie::syscalls::SyscallArgs::new(flags as usize, 0, 0, 0, 0, 0),
        );
        match self.refuse_namespace_operation(guest, call).await {
            Err(error) => error,
            Ok(_) => Errno::EPERM.into(),
        }
    }

    /// Refuse an `unshare` for `reason`, a named refusal or a performed
    /// call whose outcome Detcore's record says Linux would not have given:
    /// the reason on stderr and in the log, then the unsupported-operation
    /// policy, which ends a fail-closed run and otherwise gives the guest
    /// `fallback` ([`Self::refuse_unserviceable_operation_because`]).
    async fn refuse_unshare_because<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fallback: Errno,
        reason: &str,
    ) -> Error {
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        match self
            .refuse_unserviceable_operation_because(guest, Sysno::unshare, fallback, reason)
            .await
        {
            Err(error) => error,
            Ok(_) => fallback.into(),
        }
    }

    /// `unshare(flags)` for a mask without `CLONE_NEWNS`, whose admitted part
    /// is this module's alone: decided, performed as one real `unshare` of
    /// [`OtherNsPlan::performed_flags`] in the calling task (none when that is
    /// empty), and committed.
    ///
    /// TEMPORARY (nested-containers lane, d2): the mount model's `unshare`
    /// arm calls [`Self::decide_other_namespaces`] and
    /// [`Self::commit_other_namespaces`] around its own performer for every
    /// mask, [`MOUNT_NAMESPACE_FLAGS`] included; until it lands this serves
    /// the masks it does not need.
    pub(crate) async fn handle_unshare_without_mount<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        flags: u64,
    ) -> Result<i64, Error> {
        debug_assert_eq!(flags & MOUNT_NAMESPACE_FLAGS, 0);
        let plan = self.decide_other_namespaces(guest, flags).await?;
        let performed = plan.performed_flags();
        let result = if performed == 0 {
            Ok(0)
        } else if performed == flags {
            guest.inject(call).await.map_err(Error::from)
        } else {
            let call = Syscall::from_raw(
                Sysno::unshare,
                reverie::syscalls::SyscallArgs::new(performed as usize, 0, 0, 0, 0, 0),
            );
            guest.inject(call).await.map_err(Error::from)
        };
        // A provider that carries unshare for other tasks but declines it for
        // this one names why with a typed refusal, taken before another
        // injection replaces it.
        let declined = if matches!(result, Err(Error::Errno(Errno::ENOSYS))) {
            guest
                .take_unsupported_refusal()
                .filter(|refusal| refusal.errno == Errno::ENOSYS)
                .map(|refusal| refusal.diagnostic)
        } else {
            None
        };
        self.commit_other_namespaces(guest, plan, &result, declined)
            .await?;
        result
    }

    /// `sethostname(name, len)` and `setdomainname(name, len)`, performed by
    /// Detcore alone in the caller's UTS namespace's record
    /// (`scheduler::other_namespaces::OtherNamespaces::set_uts_name`), never
    /// by the kernel, with Linux's checks in Linux's order (kernel/sys.c):
    /// `EPERM` without `CAP_SYS_ADMIN` over the user namespace that owns the
    /// namespace (`UtsAuthority`), `EINVAL` for a length outside
    /// 0..=`__NEW_UTS_LEN`, `EFAULT` for a name the guest cannot read. `uname`
    /// answers from the same record. The container's names are untouched for
    /// a guest that never calls these.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-d2): guest-set host and domain names
    // in the caller's UTS namespace, kept by Detcore alone.
    pub(crate) async fn handle_set_uts_name<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        use crate::scheduler::other_namespaces::UtsAuthority;
        let (sysno, args) = call.into_parts();
        let domain = sysno == Sysno::setdomainname;
        let dettid = guest.thread_state().dettid;
        match crate::tool_global::uts_authority(guest, dettid).await {
            Some(UtsAuthority::Granted) => {}
            Some(UtsAuthority::Effective) => self.require_cap_sys_admin(guest, sysno).await?,
            Some(UtsAuthority::Denied) | None => {
                detlog!(
                    "[dtid {}] {}: no CAP_SYS_ADMIN over the user namespace that owns its UTS namespace: EPERM",
                    dettid,
                    sysno
                );
                return Err(Errno::EPERM.into());
            }
        }
        // `len` is an int.
        let len = args.arg1 as i32;
        if !(0..=NEW_UTS_LEN).contains(&len) {
            return Err(Errno::EINVAL.into());
        }
        let mut name = vec![0u8; len as usize];
        if len > 0 {
            let address = Addr::<u8>::from_raw(args.arg0).ok_or(Errno::EFAULT)?;
            guest
                .memory()
                .read_exact(address, &mut name)
                .map_err(|_| Errno::EFAULT)?;
        }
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
        Ok(0)
    }

    /// `setns(fd, nstype)`, through an nsfs file the guest opened by a
    /// namespace link (`/proc/<pid>/ns/<name>`), whose namespace Detcore
    /// recorded at the open (`fd::DetFd::nsfs_target`). Linux's order
    /// (`setns`, kernel/nsproxy.c): `EBADF` for no descriptor; for an nsfs
    /// file, `EINVAL` when `nstype` is neither 0 nor the namespace's kind;
    /// `EINVAL` for a file that is neither an nsfs file nor a pidfd; then
    /// the kind's own checks (`validate_ns`, its `install`), and only then
    /// the change (`commit_nsset`), of the calling task alone.
    ///
    /// - **UTS**, Detcore's alone on every backend
    ///   (`scheduler::other_namespaces`): Detcore makes `utsns_install`'s
    ///   checks itself, `CAP_SYS_ADMIN` over the user namespace that owns
    ///   the target (`ThreadTree::uts_authority_over`) and over the caller's
    ///   own, and moves the caller's record to the target; the kernel's UTS
    ///   namespace is never changed, as for `unshare`.
    /// - **IPC, cgroup, network**, which the kernel holds: the guest's own
    ///   call is performed (the nsfs file is the kernel's file of that
    ///   namespace, so the kernel makes the kind's checks), and only its
    ///   success moves the caller's record. A task that enters a network
    ///   namespace makes its later sockets there (`syscalls::net_namespaces`).
    /// - **PID**, which the kernel holds: the guest's call is performed, and
    ///   only its success moves the namespace the caller's children are made
    ///   in ([`Self::setns_pid_namespace`]).
    /// - **A pidfd**: several namespaces of its process at once
    ///   ([`Self::setns_pidfd`]).
    /// - **The caller's own user namespace**: Linux's `EINVAL`
    ///   (`userns_install`); **its own time namespace**: the guest's call is
    ///   performed ([`Self::setns_time_namespace`]).
    /// - **Refused by name**: another user or time namespace, and an nsfs
    ///   file Detcore did not see opened by a namespace link or made by an
    ///   `NS_GET_PARENT` or `NS_GET_USERNS` ioctl
    ///   (`Detcore::handle_nsfs_related_ioctl`), such as one reached by a
    ///   bind mount of a namespace link or received over `SCM_RIGHTS`.
    ///
    /// Every change is a detlog INFO event.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setns): setns(2) through nsfs files
    // Detcore saw opened, UTS kept by Detcore, IPC, cgroup and network
    // performed and recorded.
    pub(crate) async fn handle_setns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        use crate::scheduler::other_namespaces::NamespaceKind;
        use crate::scheduler::other_namespaces::NsfsTarget;
        use crate::scheduler::other_namespaces::UtsAuthority;
        let (_, args) = call.into_parts();
        let fd = args.arg0 as i32;
        // `flags` is an int.
        let nstype = args.arg1 as i32 as u32 as u64;
        let dettid = guest.thread_state().dettid;
        // `setns` takes its descriptor with `fdget`, which refuses an
        // `O_PATH` file as it refuses no file at all: EBADF, before anything
        // else. The descriptor's own status flags say which it is.
        let status = guest
            .inject(
                reverie::syscalls::Fcntl::new()
                    .with_fd(fd)
                    .with_cmd(reverie::syscalls::FcntlCmd::F_GETFL),
            )
            .await;
        match status {
            Err(Errno::EBADF) => return Err(Errno::EBADF.into()),
            Ok(flags) if flags & libc::O_PATH as i64 != 0 => {
                detlog!(
                    "[dtid {}] setns: fd {} is an O_PATH descriptor: EBADF",
                    dettid,
                    fd
                );
                return Err(Errno::EBADF.into());
            }
            _ => {}
        }
        let target = match guest
            .thread_state()
            .with_detfd(fd, |detfd| detfd.nsfs_target())
        {
            Ok(Some(target)) => target,
            Ok(None) | Err(_) => return self.setns_unrecorded(guest, call, fd).await,
        };
        if nstype != 0 && nstype != target.clone_flag() {
            detlog!(
                "[dtid {}] setns: nstype {:#x} is not the kind of the namespace fd {} names: EINVAL",
                dettid,
                nstype,
                fd
            );
            return Err(Errno::EINVAL.into());
        }
        let (kind, id) = match target {
            NsfsTarget::Recorded(
                kind @ (NamespaceKind::Uts
                | NamespaceKind::Ipc
                | NamespaceKind::Cgroup
                | NamespaceKind::Net),
                id,
            ) => (kind, id),
            NsfsTarget::Recorded(NamespaceKind::User, id) => {
                // Linux refuses reentering the caller's own user namespace
                // (`userns_install`, kernel/user_namespace.c: EINVAL), which
                // container runtimes meet joining a container without a user
                // namespace of its own; a move to another is refused by name.
                let caller = guest.thread_state().dettid;
                if crate::tool_global::process_namespace_links(guest, caller)
                    .await
                    .is_some_and(|own| own.user == id)
                {
                    detlog!(
                        "[dtid {}] setns: fd {} names the caller's own user namespace: EINVAL",
                        dettid,
                        fd
                    );
                    return Err(Errno::EINVAL.into());
                }
                return Err(self
                    .refuse_setns_because(
                        guest,
                        "setns into a user namespace other than the caller's: Detcore does not follow a task's move between user namespaces",
                    )
                    .await);
            }
            NsfsTarget::Recorded(NamespaceKind::Pid, id) => {
                return self.setns_pid_namespace(guest, call, id).await;
            }
            NsfsTarget::Mount => return self.setns_mount_namespace(guest, call, fd).await,
            NsfsTarget::Time => return self.setns_time_namespace(guest, call, fd).await,
        };
        if kind == NamespaceKind::Uts {
            match crate::tool_global::uts_authority_over(guest, dettid, id).await {
                Some(UtsAuthority::Granted) => {}
                Some(UtsAuthority::Effective) => {
                    self.require_cap_sys_admin(guest, Sysno::setns).await?
                }
                Some(UtsAuthority::Denied) | None => {
                    detlog!(
                        "[dtid {}] setns: no CAP_SYS_ADMIN over the user namespace that owns UTS namespace {}: EPERM",
                        dettid,
                        id
                    );
                    return Err(Errno::EPERM.into());
                }
            }
            // And over the caller's own user namespace
            // (`ns_capable(nsset->cred->user_ns, CAP_SYS_ADMIN)`).
            self.require_cap_sys_admin(guest, Sysno::setns).await?;
        } else {
            // The kernel's own checks and change, through the guest's call.
            guest.inject(call).await.map_err(Error::from)?;
        }
        if crate::tool_global::enter_namespace(guest, kind, id).await == Some(true) {
            let state = guest.thread_state_mut();
            state.namespaces_differ = true;
            if kind == NamespaceKind::Net {
                state.net_namespace =
                    crate::scheduler::other_namespaces::TaskNetNamespace::AskRecord;
            }
            detlog!(
                "[dtid {}] setns entered {} namespace {} ({}:[{}])",
                dettid,
                kind.link_name(),
                id,
                kind.link_name(),
                kind.inode(id)
            );
        }
        Ok(0)
    }

    /// `setns` through a descriptor Detcore recorded no namespace for:
    /// Linux's answer where Detcore can give it, from the descriptor's
    /// filesystem (`fstatfs`), else a refusal by name. `EBADF` for no
    /// descriptor; an nsfs file reached another way, a pidfd (pidfs, or an
    /// anonymous inode on a kernel without pidfs) are refused by name; any
    /// other file is `EINVAL`, as Linux answers a file that is neither.
    async fn setns_unrecorded<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        fd: i32,
    ) -> Result<i64, Error> {
        const NSFS_MAGIC: i64 = 0x6e73_6673;
        const PIDFS_MAGIC: i64 = 0x5049_4446;
        const ANON_INODE_FS_MAGIC: i64 = 0x0904_1934;
        match Self::inject_fstatfs_type(guest, fd).await {
            Err(Errno::EBADF) => Err(Errno::EBADF.into()),
            Ok(NSFS_MAGIC) => Err(self
                .refuse_setns_because(
                    guest,
                    "setns through an nsfs file Detcore did not see opened by a namespace link (/proc/<pid>/ns/<name>), so it does not know which namespace it names",
                )
                .await),
            Ok(PIDFS_MAGIC | ANON_INODE_FS_MAGIC)
                if let Ok(Some(process)) = guest
                    .thread_state()
                    .with_detfd(fd, |detfd| detfd.pidfd_target()) =>
            {
                self.setns_pidfd(guest, call, fd, process).await
            }
            Ok(PIDFS_MAGIC | ANON_INODE_FS_MAGIC) => Err(self
                .refuse_setns_because(
                    guest,
                    "setns through a pidfd Detcore did not see made (or another anonymous-inode file): Detcore does not know which process's namespaces it names",
                )
                .await),
            Ok(_) => {
                detlog!(
                    "[dtid {}] setns: fd {} is neither an nsfs file nor a pidfd: EINVAL",
                    guest.thread_state().dettid,
                    fd
                );
                Err(Errno::EINVAL.into())
            }
            Err(_) => self.refuse_namespace_operation(guest, call).await,
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setns-time): setns(2) into the
    // caller's own time namespace, performed.
    /// `setns(fd, CLONE_NEWTIME)` (`timens_install`,
    /// kernel/time/namespace.c). Into the caller's own time namespace, which
    /// changes no clock, the guest's call is performed and the kernel answers
    /// (`EUSERS` for a caller with other threads, `EPERM` without
    /// `CAP_SYS_ADMIN` over the namespace's user namespace and the caller's,
    /// as in Hermit's container, whose time namespace is the host's); a
    /// container runtime joining a container's namespaces one at a time meets
    /// it. Detcore's virtual clock is one for the run, so a move to another
    /// time namespace is refused by name, as is a descriptor whose namespace
    /// the tool cannot compare with the caller's.
    async fn setns_time_namespace<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        fd: i32,
    ) -> Result<i64, Error> {
        let tid = guest.tid().as_raw();
        let own = self.task_link(tid, "ns/time");
        let named = self.task_link(tid, &format!("fd/{fd}"));
        match (own, named) {
            (Some(own), Some(named)) if own == named => {
                detlog!(
                    "[dtid {}] setns: fd {} names the caller's own time namespace: performed",
                    guest.thread_state().dettid,
                    fd
                );
                guest.inject(call).await.map_err(Error::from)
            }
            _ => Err(self
                .refuse_setns_because(
                    guest,
                    "setns into a time namespace other than the caller's own: Detcore's virtual clock is one for the run",
                )
                .await),
        }
    }

    /// The target of the procfs link `link` (`ns/<name>`, `fd/<n>`) of guest
    /// task `task`, read by the tool where it runs apart from the guest and
    /// can name its tasks (`syscalls::namespace::guest_task_objects_procfs`);
    /// `None` elsewhere, or where it cannot be read.
    fn task_link(&self, task: i32, link: &str) -> Option<std::path::PathBuf> {
        if self.cfg.backend.tool_shares_guest_descriptor_table {
            return None;
        }
        let directory = super::namespace::guest_task_objects_procfs(&self.cfg.backend, task)?;
        crate::host_fs::read_link(directory.join(link)).ok()
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setns-pid): setns(2) into a PID
    // namespace, performed, with the namespace for the caller's children
    // recorded.
    /// `setns(fd, CLONE_NEWPID)` into the PID namespace numbered `id`
    /// (`pidns_install`, kernel/pid_namespace.c). The kernel holds the
    /// namespace, so the guest's call is performed and the kernel makes the
    /// checks: `EPERM` without `CAP_SYS_ADMIN` over the namespace's user
    /// namespace and over the caller's, `EINVAL` unless it is the caller's
    /// active namespace or one below it. It changes only the namespace the
    /// caller's children are made in, never the caller's own. Once it
    /// succeeds the record follows
    /// ([`Self::follow_pid_namespace_for_children`]): a process the caller
    /// makes from then on has a pid in that namespace and in each above it,
    /// recorded from its `NSpid` in the caller's clone turn, and a thread or
    /// a new PID namespace from the caller is `EINVAL`, as Linux refuses
    /// both (`copy_process`, `copy_pid_ns`).
    async fn setns_pid_namespace<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        id: u32,
    ) -> Result<i64, Error> {
        let result = guest.inject(call).await.map_err(Error::from)?;
        self.follow_pid_namespace_for_children(guest, id).await?;
        Ok(result)
    }

    /// The caller's `setns` into the PID namespace numbered `id`, through an
    /// nsfs file or a pidfd, succeeded: record that its children go there
    /// (`ThreadTree::enter_pid_namespace_for_children`), and whether that
    /// differs from its own namespace (`ThreadState::pid_for_children_unshared`,
    /// which refuses its thread and its new PID namespace). A record that
    /// disagrees with the kernel stops the run by name.
    async fn follow_pid_namespace_for_children<G: Guest<Self>>(
        &self,
        guest: &mut G,
        id: u32,
    ) -> Result<(), Error> {
        use crate::scheduler::other_namespaces::NamespaceKind;
        let dettid = guest.thread_state().dettid;
        match crate::tool_global::enter_pid_namespace_for_children(guest, id).await {
            Some(Ok(differs)) => {
                let state = guest.thread_state_mut();
                state.pid_for_children_unshared = differs;
                state.namespaces_differ = true;
                detlog!(
                    "[dtid {}] setns made pid namespace {} (pid:[{}]) the one its children are made in{}",
                    dettid,
                    id,
                    NamespaceKind::Pid.inode(id),
                    if differs { "" } else { ", its own" }
                );
                Ok(())
            }
            Some(Err(reason)) => Err(self
                .refuse_setns_because(
                    guest,
                    &format!(
                        "setns into a PID namespace: the kernel's move and Detcore's record disagree: {reason}"
                    ),
                )
                .await),
            None => Ok(()),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setns-pidfd): setns(2) through a
    // pidfd, several namespaces of its process at once.
    /// `setns(pidfd, flags)` for the process `process` (`setns`,
    /// `check_setns_flags`, `validate_nsset` and `commit_nsset`,
    /// kernel/nsproxy.c, Linux 5.8 and later): one call joins several of the
    /// process's namespaces. `EINVAL` for no flags or a bit that names no
    /// namespace kind, first; the kernel checks nothing else of the flags,
    /// since every process has a namespace of every kind. A user or time
    /// namespace is refused by name, as through an nsfs file. Then, in
    /// `validate_nsset`'s order: its mount namespace, which the guest-mount
    /// model must hold (as [`Self::setns_mount_namespace`] requires); its
    /// UTS namespace, by Detcore's own checks, since Detcore keeps UTS
    /// namespaces and the kernel's never changes; and the rest by the
    /// kernel: the guest's call is performed once, without `CLONE_NEWUTS`,
    /// so the kernel joins the mount, IPC, PID (the process's active one, for
    /// the caller's children), cgroup and network namespaces together, with
    /// their own checks. Only its success moves the records, every one. (A
    /// UTS refusal comes before the kernel's mount checks, which Linux makes
    /// first: a caller failing both gets `EPERM` where Linux could answer
    /// the mount check's `EINVAL`.)
    async fn setns_pidfd<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        fd: i32,
        process: crate::types::DetPid,
    ) -> Result<i64, Error> {
        use crate::guest_mounts::MountReply;
        use crate::guest_mounts::MountRpc;
        use crate::scheduler::other_namespaces::NamespaceKind;
        use crate::scheduler::other_namespaces::TaskNetNamespace;
        use crate::scheduler::other_namespaces::UtsAuthority;
        const CLONE_NEWTIME: u64 = 0x80;
        const CLONE_NS_ALL: u64 = (libc::CLONE_NEWNS
            | libc::CLONE_NEWCGROUP
            | libc::CLONE_NEWUTS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWUSER
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNET) as u64
            | CLONE_NEWTIME;
        let (_, args) = call.into_parts();
        // `flags` is an int.
        let flags = args.arg1 as i32 as u32 as u64;
        let dettid = guest.thread_state().dettid;
        if flags == 0 || flags & !CLONE_NS_ALL != 0 {
            detlog!(
                "[dtid {}] setns: pidfd {} with flags {:#x}, which name no namespace kind or another bit: EINVAL",
                dettid,
                fd,
                flags
            );
            return Err(Errno::EINVAL.into());
        }
        let Some(links) = crate::tool_global::process_namespace_links(guest, process).await else {
            return Err(self
                .refuse_setns_because(
                    guest,
                    &format!(
                        "setns through a pidfd: its process {process} is not one Detcore's scheduler knows"
                    ),
                )
                .await);
        };
        if flags & libc::CLONE_NEWUSER as u64 != 0 {
            // The user namespace is validated first, and Linux refuses
            // reentering the caller's own (`userns_install`,
            // kernel/user_namespace.c: EINVAL), which container runtimes
            // meet when they join a container without a user namespace of
            // its own, falling back to one namespace at a time.
            let caller = guest.thread_state().dettid;
            let own = crate::tool_global::process_namespace_links(guest, caller).await;
            if own.is_some_and(|own| own.user == links.user) {
                detlog!(
                    "[dtid {}] setns: pidfd {}'s process is in the caller's own user namespace: EINVAL",
                    dettid,
                    fd
                );
                return Err(Errno::EINVAL.into());
            }
            return Err(self
                .refuse_setns_because(
                    guest,
                    "setns through a pidfd into its process's user namespace, which is not the caller's: Detcore does not follow a task's move between user namespaces",
                )
                .await);
        }
        // Its time namespace, where it is the caller's own, which changes no
        // clock, is the kernel's to answer, as through an nsfs file
        // (`Self::setns_time_namespace`).
        if flags & CLONE_NEWTIME != 0 {
            let caller = guest.tid().as_raw();
            let own = self.task_link(caller, "ns/time");
            if own.is_none() || own != self.task_link(process.as_raw(), "ns/time") {
                return Err(self
                    .refuse_setns_because(
                        guest,
                        "setns through a pidfd into its process's time namespace, which is not the caller's own: Detcore's virtual clock is one for the run",
                    )
                    .await);
            }
        }
        let has = |bit: libc::c_int| flags & bit as u64 != 0;
        let kernel_ns = if has(libc::CLONE_NEWNS) {
            let Some(kernel_ns) = self.mount_ns_id_of_process(process) else {
                return Err(self
                    .refuse_setns_because(
                        guest,
                        "setns through a pidfd into its process's mount namespace: the kernel's ID of that namespace could not be read (NS_GET_MNTNS_ID)",
                    )
                    .await);
            };
            match crate::tool_global::guest_mounts(guest, MountRpc::CanEnterMountNs { kernel_ns })
                .await
            {
                MountReply::Seeded => Some(kernel_ns),
                MountReply::Refuse { reason, .. } => {
                    return Err(self
                        .refuse_setns_because(
                            guest,
                            &format!("setns through a pidfd into a mount namespace: {reason}"),
                        )
                        .await);
                }
                other => {
                    return Err(self
                        .refuse_setns_because(
                            guest,
                            &format!(
                                "setns through a pidfd into a mount namespace: the mount model answered {other:?}"
                            ),
                        )
                        .await);
                }
            }
        } else {
            None
        };
        if has(libc::CLONE_NEWUTS) {
            match crate::tool_global::uts_authority_over(guest, dettid, links.uts).await {
                Some(UtsAuthority::Granted) => {}
                Some(UtsAuthority::Effective) => {
                    self.require_cap_sys_admin(guest, Sysno::setns).await?
                }
                Some(UtsAuthority::Denied) | None => {
                    detlog!(
                        "[dtid {}] setns: no CAP_SYS_ADMIN over the user namespace that owns UTS namespace {}: EPERM",
                        dettid,
                        links.uts
                    );
                    return Err(Errno::EPERM.into());
                }
            }
            self.require_cap_sys_admin(guest, Sysno::setns).await?;
        }
        // The kernel's own checks and changes, of every namespace it holds,
        // in one call.
        let kernel_flags = flags & !(libc::CLONE_NEWUTS as u64);
        let result = if kernel_flags != 0 {
            let call = Syscall::from_raw(
                Sysno::setns,
                reverie::syscalls::SyscallArgs::new(
                    fd as u32 as usize,
                    kernel_flags as usize,
                    0,
                    0,
                    0,
                    0,
                ),
            );
            guest.inject(call).await.map_err(Error::from)?
        } else {
            0
        };
        if let Some(kernel_ns) = kernel_ns {
            match crate::tool_global::guest_mounts(guest, MountRpc::EnteredMountNs { kernel_ns })
                .await
            {
                MountReply::Seeded => {
                    detlog!(
                        "[dtid {}] setns through a pidfd entered a mount namespace",
                        dettid
                    );
                }
                other => {
                    return Err(self
                        .refuse_setns_because(
                            guest,
                            &format!(
                                "setns through a pidfd into a mount namespace: the move succeeded, and the mount model answered {other:?}"
                            ),
                        )
                        .await);
                }
            }
        }
        if has(libc::CLONE_NEWPID) {
            self.follow_pid_namespace_for_children(guest, links.pid)
                .await?;
        }
        for (bit, kind, id) in [
            (libc::CLONE_NEWUTS, NamespaceKind::Uts, links.uts),
            (libc::CLONE_NEWIPC, NamespaceKind::Ipc, links.ipc),
            (libc::CLONE_NEWCGROUP, NamespaceKind::Cgroup, links.cgroup),
            (libc::CLONE_NEWNET, NamespaceKind::Net, links.net),
        ] {
            if has(bit) && crate::tool_global::enter_namespace(guest, kind, id).await == Some(true)
            {
                let state = guest.thread_state_mut();
                state.namespaces_differ = true;
                if kind == NamespaceKind::Net {
                    state.net_namespace = TaskNetNamespace::AskRecord;
                }
                detlog!(
                    "[dtid {}] setns through a pidfd entered {} namespace {} ({}:[{}])",
                    dettid,
                    kind.link_name(),
                    id,
                    kind.link_name(),
                    kind.inode(id)
                );
            }
        }
        Ok(result)
    }

    /// The kernel's ID of the mount namespace of process `process`
    /// (`NS_GET_MNTNS_ID` on its `ns/mnt` link), read by the tool: where the
    /// tool runs apart from the guest and can name its tasks
    /// (`syscalls::namespace::guest_task_objects_procfs`). `None` elsewhere,
    /// or where the link cannot be opened or asked.
    fn mount_ns_id_of_process(&self, process: crate::types::DetPid) -> Option<u64> {
        /// `NS_GET_MNTNS_ID`, `_IOR(NSIO, 0x5, __u64)`.
        const NS_GET_MNTNS_ID: u64 = 0x8008_b705;
        if self.cfg.backend.tool_shares_guest_descriptor_table {
            return None;
        }
        let directory =
            super::namespace::guest_task_objects_procfs(&self.cfg.backend, process.as_raw())?;
        let link = crate::host_fs::open(directory.join("ns/mnt"), libc::O_RDONLY).ok()?;
        let mut id = 0_u64;
        // SAFETY: the descriptor is open, and `id` is writable for the
        // eight bytes the request writes.
        let result = unsafe {
            crate::util::raw_syscall(
                libc::SYS_ioctl,
                [link.raw(), NS_GET_MNTNS_ID, (&raw mut id) as u64, 0, 0, 0],
            )
        };
        (result == 0).then_some(id)
    }

    /// A refusal by name of a `setns` Detcore does not model, for `reason`:
    /// the run stops under the default fail-closed policy, and with
    /// `--allow-unsupported-syscalls` the guest receives `EPERM`.
    /// `setns` into a mount namespace (`mntns_install`, fs/namespace.c).
    /// The guest-mount model follows the move when it holds the namespace
    /// the descriptor names (by the kernel's ID for it, `NS_GET_MNTNS_ID`);
    /// a namespace it does not hold, or a descriptor whose namespace cannot
    /// be read, is refused by name before the call is made. The kernel then
    /// makes its own checks and the move: `EPERM` without `CAP_SYS_ADMIN`
    /// over the namespace's owner and `CAP_SYS_CHROOT` and `CAP_SYS_ADMIN`
    /// in the caller's user namespace; `EINVAL` for an anonymous namespace
    /// or a caller that shares its filesystem context with another task.
    /// Once it succeeds, the model places the caller in that namespace, at
    /// its root, where Linux set the caller's root and working directory.
    async fn setns_mount_namespace<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        fd: i32,
    ) -> Result<i64, Error> {
        use crate::guest_mounts::MountReply;
        use crate::guest_mounts::MountRpc;
        let dettid = guest.thread_state().dettid;
        let Some(kernel_ns) = self.mount_ns_id_of_fd(guest, fd).await else {
            return Err(self
                .refuse_setns_because(
                    guest,
                    "setns into a mount namespace: the kernel's ID of the namespace the descriptor names could not be read (NS_GET_MNTNS_ID)",
                )
                .await);
        };
        match crate::tool_global::guest_mounts(guest, MountRpc::CanEnterMountNs { kernel_ns }).await
        {
            MountReply::Seeded => {}
            MountReply::Refuse { reason, .. } => {
                return Err(self
                    .refuse_setns_because(guest, &format!("setns into a mount namespace: {reason}"))
                    .await);
            }
            other => {
                return Err(self
                    .refuse_setns_because(
                        guest,
                        &format!(
                            "setns into a mount namespace: the mount model answered {other:?}"
                        ),
                    )
                    .await);
            }
        }
        // The kernel's own checks and move, through the guest's call.
        let result = guest.inject(call).await.map_err(Error::from)?;
        match crate::tool_global::guest_mounts(guest, MountRpc::EnteredMountNs { kernel_ns }).await
        {
            MountReply::Seeded => {
                detlog!("[dtid {}] setns entered a mount namespace", dettid);
                Ok(result)
            }
            other => Err(self
                .refuse_setns_because(
                    guest,
                    &format!(
                        "setns into a mount namespace: the move succeeded, and the mount model answered {other:?}"
                    ),
                )
                .await),
        }
    }

    async fn refuse_setns_because<G: Guest<Self>>(&self, guest: &mut G, reason: &str) -> Error {
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        match self
            .refuse_unserviceable_operation_because(guest, Sysno::setns, Errno::EPERM, reason)
            .await
        {
            Err(error) => error,
            Ok(_) => Errno::EPERM.into(),
        }
    }

    /// The host and domain names of the calling task's UTS namespace, as
    /// `uname` shows them: the record's (`OtherNamespaces::uts_names`), the
    /// container's until a guest sets one.
    pub(crate) async fn own_uts_names<G: Guest<Self>>(&self, guest: &mut G) -> (Vec<u8>, Vec<u8>) {
        let dettid = guest.thread_state().dettid;
        crate::tool_global::uts_names(guest, dettid)
            .await
            .unwrap_or_else(|| {
                (
                    crate::scheduler::other_namespaces::initial_hostname().to_vec(),
                    crate::scheduler::other_namespaces::initial_domainname().to_vec(),
                )
            })
    }
}

#[cfg(test)]
mod outside_hermit_container_tests {
    use super::CLONE_NEWTIME;
    use super::NAMESPACE_MAKING_FLAGS;
    use super::NAMESPACES_MADE_OUTSIDE_HERMIT_CONTAINER;
    use super::refused_outside_hermit_container;

    /// Outside Hermit's container a user, mount or time namespace is
    /// refused and the PID, UTS, IPC, cgroup and network kinds are admitted,
    /// the one answer `unshare`, `clone` and `clone3` read; a mask is refused
    /// for the refused kinds it names, and only those.
    #[test]
    fn outside_hermits_container_user_mount_and_time_namespaces_are_refused() {
        const UNSHARE_EMPTY_MNTNS: u64 = 0x0010_0000;
        for (flag, refused) in [
            (libc::CLONE_NEWUSER as u64, true),
            (libc::CLONE_NEWNS as u64, true),
            (UNSHARE_EMPTY_MNTNS, true),
            (CLONE_NEWTIME, true),
            (libc::CLONE_NEWPID as u64, false),
            (libc::CLONE_NEWUTS as u64, false),
            (libc::CLONE_NEWIPC as u64, false),
            (libc::CLONE_NEWCGROUP as u64, false),
            (libc::CLONE_NEWNET as u64, false),
        ] {
            assert_eq!(
                refused_outside_hermit_container(flag),
                if refused { flag } else { 0 },
                "{flag:#x}"
            );
        }
        let user_and_pid = (libc::CLONE_NEWUSER | libc::CLONE_NEWPID) as u64;
        assert_eq!(
            refused_outside_hermit_container(user_and_pid),
            libc::CLONE_NEWUSER as u64
        );
        // Every kind admitted is one an unshare can make.
        assert_eq!(
            NAMESPACES_MADE_OUTSIDE_HERMIT_CONTAINER & !NAMESPACE_MAKING_FLAGS,
            0
        );
    }
}
