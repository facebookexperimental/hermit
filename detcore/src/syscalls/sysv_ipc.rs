/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! System V IPC, served by the kernel in the IPC namespace Hermit's container
//! makes for every run, and made deterministic by Detcore (design note
//! `ai_docs/plans/2026-12-08-deterministic-sysv-ipc.md` in dev-hermit, approved
//! by the lead as b36b6dd8). This phase covers message queues (`msgget`,
//! `msgsnd`, `msgrcv`, `msgctl`).
//!
//! The container's IPC namespace is empty at the start of every run
//! (`GUEST_NAMESPACES`, hermit-cli/src/bin/hermit/container.rs), and only
//! guests reach it. So:
//!
//! - **Ids and keys** are the kernel's. A fresh namespace numbers its objects
//!   from the order of the calls in it alone (`ipc_idr_alloc`, ipc/util.c:
//!   `idr_alloc_cyclic` and a sequence that starts at 0 in a new namespace),
//!   and that order is the deterministic schedule's. Keys are `IPC_PRIVATE` or
//!   the guest's own: `ftok` reads `st_ino` and `st_dev`, which Detcore's
//!   virtual metadata makes deterministic.
//! - **A blocking call waits in Detcore's turns.** A `msgsnd` or `msgrcv`
//!   without `IPC_NOWAIT` is made as attempts with `IPC_NOWAIT`, each in the
//!   caller's turn, until one does not report that it would wait (`EAGAIN`
//!   for a send, `ENOMSG` for a receive), on the path that hands a signal's
//!   ending of the wait to Linux's restart rule for the call
//!   (`retry_nonblocking_syscall_with_timeout`, with no deadline; the plain
//!   retry loop ends a wait only as `ERESTARTSYS`, which `SA_RESTART`
//!   restarts). The wait is a guest-state wait: only a
//!   guest's `msgsnd`, `msgrcv` or `msgctl` on the queue can end it, and
//!   none can run outside the schedule. When several tasks wait on one queue,
//!   the task the schedule runs first takes what becomes available. Linux
//!   wakes waiters in its own queue order, but a woken receiver only retries,
//!   and makes no promise of who wins against a task that is running
//!   (`pipelined_send`, `do_msgrcv` in ipc/msg.c at v6.12), so every outcome
//!   Detcore's order chooses is one Linux allows.
//! - **A signal ends the wait as Linux ends it.** `msgsnd` and `msgrcv` return
//!   `-ERESTARTNOHAND` when a signal is pending (ipc/msg.c:930 and :1241 at
//!   v6.12), so a handler makes them fail with `EINTR` whatever its
//!   `SA_RESTART` says, as signal(7) lists them among the calls never
//!   restarted after a handler, and a signal with no handler (a stop and
//!   continue) restarts them.
//! - **Times are virtual.** The kernel stamps `msg_stime`, `msg_rtime` and
//!   `msg_ctime` with the host's `CLOCK_REALTIME`. Detcore keeps its own
//!   record of when each queue was made, last sent to, last received from
//!   and last changed by `IPC_SET` ([`SysvIpcRecord`]), in virtual time at the
//!   operation's turn, and writes those seconds over the kernel's in every
//!   `IPC_STAT`, `MSG_STAT` and `MSG_STAT_ANY` answer. Pids (`msg_lspid`,
//!   `msg_lrpid`) are the kernel's, in the caller's PID namespace, which
//!   number tasks as Detcore does.
//!
//! Under record and replay every call keeps the `ENOSYS` it had before
//! (recordings made so far carry no event for one; serving them there is a
//! `RECORD_VERSION` step not taken here).
//!
//! Refused by name: every call where the guest's tasks are not host tasks in
//! that container (KVM), where the guest runs in its launcher's IPC namespace
//! (`--no-namespace`, or a library caller without hermit-cli's container,
//! whose objects the host shares), where Detcore runs in
//! each guest process (its record of times would not be one record), and
//! where threads are not sequentialized (no turns to wait in).
//!
//! Not modelled: `/proc/sysvipc/msg` (outside every `--proc` level, so it is
//! absent); the per-namespace limits a guest can change through
//! `/proc/sys/kernel/msg*`, which keep their kernel defaults.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-sysv-ipc): kernel-backed System V IPC in
// the container's own IPC namespace, determinized by Detcore (waits in turns,
// virtual times): a new determinization strategy for a syscall family.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::Stack;
use reverie::syscalls;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::syscalls::helpers::NonblockableSyscall;
use crate::syscalls::helpers::TimeoutableSyscall;
use crate::types::LogicalTime;

/// `IPC_NOWAIT` (include/uapi/linux/ipc.h).
const IPC_NOWAIT: i32 = 0o4000;
/// `MSG_COPY` (include/uapi/linux/msg.h), which needs `IPC_NOWAIT`.
const MSG_COPY: i32 = 0o40000;
/// `IPC_64`, the bit the 64-bit interfaces OR into a control command.
const IPC_64: i32 = 0x0100;
const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
const IPC_STAT: i32 = 2;
const MSG_STAT: i32 = 11;
const MSG_STAT_ANY: i32 = 13;

/// Which System V object family an id belongs to: each has its own id table
/// in an IPC namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IpcKind {
    Msg,
}

/// The virtual times Linux keeps for one object, in whole seconds since the
/// epoch, 0 for an operation that has not happened yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ObjectTimes {
    /// `msg_stime`: the last successful `msgsnd`.
    pub(crate) sent: i64,
    /// `msg_rtime`: the last successful `msgrcv`.
    pub(crate) received: i64,
    /// `msg_ctime`: the queue's creation, or the last `IPC_SET`.
    pub(crate) changed: i64,
}

/// Which time an operation sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObjectTime {
    Sent,
    Received,
    Changed,
}

/// Detcore's record of the virtual times of the run's System V objects, by
/// IPC namespace (Detcore's number for it, `NamespaceLinks::ipc`), family and
/// id: shared by every task of the run, changed only in a guest operation's
/// turn. Never serialized: a thread state read back knows none.
#[derive(Debug, Default)]
pub(crate) struct SysvIpcRecord {
    objects: Mutex<BTreeMap<(u32, IpcKind, i32), ObjectTimes>>,
}

impl SysvIpcRecord {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(u32, IpcKind, i32), ObjectTimes>> {
        self.objects.lock().expect("System V IPC record poisoned")
    }

    /// An id a `msgget` returned: a queue the record does not hold is one
    /// that call made, whose `ctime` is `now`. No queue of the namespace is
    /// made otherwise, as only guests reach it, through this call.
    pub(crate) fn note_got(&self, namespace: u32, kind: IpcKind, id: i32, now: i64) {
        self.lock()
            .entry((namespace, kind, id))
            .or_insert(ObjectTimes {
                changed: now,
                ..ObjectTimes::default()
            });
    }

    /// A successful operation on an object at `now`.
    pub(crate) fn note(&self, namespace: u32, kind: IpcKind, id: i32, time: ObjectTime, now: i64) {
        let mut objects = self.lock();
        let times = objects.entry((namespace, kind, id)).or_default();
        match time {
            ObjectTime::Sent => times.sent = now,
            ObjectTime::Received => times.received = now,
            ObjectTime::Changed => times.changed = now,
        }
    }

    /// An object `IPC_RMID` removed.
    pub(crate) fn forget(&self, namespace: u32, kind: IpcKind, id: i32) {
        self.lock().remove(&(namespace, kind, id));
    }

    /// The times of an object, if the record holds it.
    pub(crate) fn times(&self, namespace: u32, kind: IpcKind, id: i32) -> Option<ObjectTimes> {
        self.lock().get(&(namespace, kind, id)).copied()
    }
}

#[async_trait]
impl NonblockableSyscall for syscalls::Msgsnd {
    async fn into_nonblocking<T: RecordOrReplay, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        (self.with_msgflg(self.msgflg() | IPC_NOWAIT), None)
    }

    /// A send that would wait for room reports `EAGAIN` under `IPC_NOWAIT`
    /// (`do_msgsnd`, ipc/msg.c).
    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN)
    }

    /// `-ERESTARTNOHAND` (ipc/msg.c:930 at v6.12): a handler makes it `EINTR`.
    fn signal_interrupt_errno(&self) -> Errno {
        Errno::ERESTARTNOHAND
    }
}

#[async_trait]
impl NonblockableSyscall for syscalls::Msgrcv {
    async fn into_nonblocking<T: RecordOrReplay, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        (self.with_msgflg(self.msgflg() | IPC_NOWAIT), None)
    }

    /// A receive that would wait for a message reports `ENOMSG` under
    /// `IPC_NOWAIT` (`do_msgrcv`, ipc/msg.c).
    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::ENOMSG)
    }

    /// `-ERESTARTNOHAND` (ipc/msg.c:1241 at v6.12): a handler makes it `EINTR`.
    fn signal_interrupt_errno(&self) -> Errno {
        Errno::ERESTARTNOHAND
    }
}

/// The waits take no deadline: these impls let a wait run on the path that
/// hands a signal's ending of it to Linux's restart rule for the call
/// (`retry_nonblocking_syscall_with_timeout`, `kernel_restart_errno`: the
/// `-ERESTARTNOHAND` above), which the plain retry loop gives only to calls
/// that restart under `SA_RESTART` (`ERESTARTSYS`). The value is never read.
impl TimeoutableSyscall for syscalls::Msgsnd {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::EAGAIN)
    }
}

impl TimeoutableSyscall for syscalls::Msgrcv {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::ENOMSG)
    }
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Why this run cannot serve System V IPC, if it cannot.
    pub(crate) fn sysv_ipc_refusal(&self) -> Option<&'static str> {
        if !crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend) {
            Some(
                "the backend's guest tasks are no host tasks, so no host kernel holds their \
                 System V IPC objects (KVM)",
            )
        } else if !self.cfg.in_hermit_container {
            Some(
                "the guest runs in its launcher's IPC namespace (--no-namespace), whose System V \
                 IPC objects the host shares",
            )
        } else if self.cfg.backend.tool_shares_guest_descriptor_table {
            Some(
                "Detcore runs in each guest process here, so its record of each object's times \
                 would not be one record",
            )
        } else if !self.cfg.sequentialize_threads {
            Some("threads are not sequentialized, so a wait could not be made in Detcore's turns")
        } else {
            None
        }
    }

    /// A System V IPC call this run cannot serve, refused by name with its
    /// reason on stderr; `ENOSYS`, a kernel without `CONFIG_SYSVIPC`'s answer,
    /// where unsupported operations are allowed.
    async fn refuse_sysv_ipc<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        reason: &str,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let reason = format!("System V IPC is not served here: {reason}");
        // On stderr where the run ends (`--log=off` does not hide it), and in
        // the log where it goes on with ENOSYS.
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {sysno}: {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::ENOSYS, &reason)
            .await
    }

    /// The answer to a System V IPC call this run does not serve: under
    /// record and replay, `ENOSYS`, as before these calls were served, since
    /// recordings made so far carry no event for them (they were refused
    /// before they reached the kernel), and serving them there changes what
    /// a recording holds, a `RECORD_VERSION` step not taken here; elsewhere
    /// the named refusal of [`Self::sysv_ipc_refusal`], if it applies.
    async fn sysv_ipc_unserved<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
    ) -> Option<Result<i64, Error>> {
        if self.cfg.recordreplay_modes {
            return Some(Err(Errno::ENOSYS.into()));
        }
        let reason = self.sysv_ipc_refusal()?;
        Some(self.refuse_sysv_ipc(guest, sysno, reason).await)
    }

    /// Detcore's number for the caller's IPC namespace and the virtual time
    /// now, in whole seconds since the epoch; `None` for a thread the
    /// scheduler no longer holds.
    async fn sysv_ipc_now<G: Guest<Self>>(&self, guest: &mut G) -> Option<(u32, i64)> {
        let dettid = guest.thread_state().dettid;
        let namespace = crate::tool_global::namespace_links(guest, dettid)
            .await?
            .ipc;
        let now: LogicalTime = crate::tool_global::thread_observe_time(guest).await;
        Some((namespace, now.as_secs() as i64))
    }

    /// The resources a System V wait polls with: a guest-state wait, which
    /// only a guest's operation on the object can end.
    fn sysv_ipc_wait_resources<G: Guest<Self>>(guest: &G, name: &'static str) -> Resources {
        let mut rsrc = Resources::new(guest.thread_state().dettid);
        rsrc.insert(ResourceID::InternalIOPolling, Permission::W);
        rsrc.fyi(name);
        rsrc.polls_guest_state_only = true;
        rsrc
    }

    /// `msgget(2)`: the kernel's, in the container's IPC namespace.
    pub async fn handle_msgget<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Msgget,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::msgget).await {
            return answer;
        }
        let id = self.record_or_replay(guest, call).await?;
        if let Some((namespace, now)) = self.sysv_ipc_now(guest).await {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note_got(namespace, IpcKind::Msg, id as i32, now);
        }
        Ok(id)
    }

    /// `msgsnd(2)`: a blocking send waits in Detcore's turns.
    pub async fn handle_msgsnd<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Msgsnd,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::msgsnd).await {
            return answer;
        }
        let result = if call.msgflg() & IPC_NOWAIT != 0 {
            self.record_or_replay(guest, call)
                .await
                .map_err(Error::from)
        } else {
            let rsrc = Self::sysv_ipc_wait_resources(guest, "msgsnd");
            crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
                guest, call, rsrc, None,
            )
            .await
        };
        if result.is_ok()
            && let Some((namespace, now)) = self.sysv_ipc_now(guest).await
        {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note(namespace, IpcKind::Msg, call.msqid(), ObjectTime::Sent, now);
        }
        result
    }

    /// `msgrcv(2)`: a blocking receive waits in Detcore's turns. `MSG_COPY`
    /// without `IPC_NOWAIT` is the kernel's `EINVAL`, so it is passed as it is.
    pub async fn handle_msgrcv<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Msgrcv,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::msgrcv).await {
            return answer;
        }
        let result = if call.msgflg() & (IPC_NOWAIT | MSG_COPY) != 0 {
            self.record_or_replay(guest, call)
                .await
                .map_err(Error::from)
        } else {
            let rsrc = Self::sysv_ipc_wait_resources(guest, "msgrcv");
            crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
                guest, call, rsrc, None,
            )
            .await
        };
        // A copy (`MSG_COPY`) dequeues nothing and sets no time.
        if result.is_ok()
            && call.msgflg() & MSG_COPY == 0
            && let Some((namespace, now)) = self.sysv_ipc_now(guest).await
        {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note(
                namespace,
                IpcKind::Msg,
                call.msqid(),
                ObjectTime::Received,
                now,
            );
        }
        result
    }

    /// `msgctl(2)`: the kernel's, with Detcore's virtual times written over
    /// the kernel's in a status answer, and its record kept up to date.
    pub async fn handle_msgctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Msgctl,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::msgctl).await {
            return answer;
        }
        let value = self.record_or_replay(guest, call).await?;
        let Some((namespace, now)) = self.sysv_ipc_now(guest).await else {
            return Ok(value);
        };
        let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
        match call.cmd() & !IPC_64 {
            IPC_RMID => record.forget(namespace, IpcKind::Msg, call.msqid()),
            IPC_SET => record.note(
                namespace,
                IpcKind::Msg,
                call.msqid(),
                ObjectTime::Changed,
                now,
            ),
            cmd @ (IPC_STAT | MSG_STAT | MSG_STAT_ANY) => {
                // `MSG_STAT` and `MSG_STAT_ANY` take an index and return the
                // queue's id.
                let id = if cmd == IPC_STAT {
                    call.msqid()
                } else {
                    value as i32
                };
                let times = record
                    .times(namespace, IpcKind::Msg, id)
                    .unwrap_or_default();
                if let Some(buf) = call.buf() {
                    let mut status: libc::msqid_ds = guest.memory().read_value(buf)?;
                    status.msg_stime = times.sent;
                    status.msg_rtime = times.received;
                    status.msg_ctime = times.changed;
                    guest.memory().write_value(buf, &status)?;
                }
            }
            _ => {}
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_keeps_each_queues_times_by_namespace_and_id() {
        let record = SysvIpcRecord::default();
        record.note_got(1, IpcKind::Msg, 0, 100);
        // A second msgget of the same queue changes nothing.
        record.note_got(1, IpcKind::Msg, 0, 150);
        record.note(1, IpcKind::Msg, 0, ObjectTime::Sent, 200);
        record.note(1, IpcKind::Msg, 0, ObjectTime::Received, 300);
        assert_eq!(
            record.times(1, IpcKind::Msg, 0),
            Some(ObjectTimes {
                sent: 200,
                received: 300,
                changed: 100,
            })
        );
        // The same id in another namespace is another queue.
        assert_eq!(record.times(2, IpcKind::Msg, 0), None);
        record.note(1, IpcKind::Msg, 0, ObjectTime::Changed, 400);
        assert_eq!(record.times(1, IpcKind::Msg, 0).unwrap().changed, 400);
        record.forget(1, IpcKind::Msg, 0);
        assert_eq!(record.times(1, IpcKind::Msg, 0), None);
        // An id the kernel reuses after IPC_RMID is a new queue.
        record.note_got(1, IpcKind::Msg, 0, 500);
        assert_eq!(
            record.times(1, IpcKind::Msg, 0),
            Some(ObjectTimes {
                changed: 500,
                ..ObjectTimes::default()
            })
        );
    }
}
