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
//! by the lead as b36b6dd8). Message queues (`msgget`, `msgsnd`, `msgrcv`,
//! `msgctl`), semaphores (`semget`, `semop`, `semtimedop`, `semctl`) and
//! shared memory (`shmget`, `shmat`, `shmdt`, `shmctl`); and POSIX message
//! queues (`mq_open`, `mq_unlink`, `mq_timedsend`, `mq_timedreceive`,
//! `mq_notify`, `mq_getsetattr`), which live in the same IPC namespace.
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
//! Semaphores, besides:
//!
//! - **A waiting `semop` or `semtimedop`** is made as attempts with a zero
//!   timeout (`EAGAIN` where it would wait, nothing changed), in the caller's
//!   turns, the operations' own flags kept (`SEM_UNDO` among them), and a
//!   `semtimedop`'s timeout runs on virtual time. A signal ends it with
//!   `-EINTR`, never restarted (`do_semtimedop`, ipc/sem.c; signal(7)).
//! - **Wake order.** Which of several waiters an increase lets go is the
//!   schedule's: the one whose attempt runs first. Linux promises no order
//!   among waiters (semop(2)); its queue, which would decide there, never
//!   holds a sleeper here.
//! - **`SEM_UNDO` at exit.** The kernel applies a process's adjustments in
//!   its exit (`exit_sem`). Every attempt, and every `semctl`, first holds
//!   the caller's turn until the host has torn down every process whose exit
//!   the schedule granted ([`await_undo_of_granted_exits`]), so it finds the
//!   adjustments of exactly the exits granted before it: the grant is the
//!   committed point of their effect.
//! - **`GETNCNT` and `GETZCNT`** count the waiters Detcore holds
//!   ([`SysvIpcRecord::sem_waiters`]), where the kernel, holding no sleeper,
//!   would count none: a waiter counts on the semaphore of the first of its
//!   operations that would block against the values now
//!   ([`blocking_operation`]), as Linux counts its sleepers (`count_semcnt`).
//! - **Refused by name:** a waiting operation whose operations mix
//!   `IPC_NOWAIT` and waiting ones, since which of them blocks first decides
//!   between `EAGAIN` and a wait, and an attempt's `EAGAIN` cannot tell.
//!
//! Shared memory, besides:
//!
//! - **Attachments** are the kernel's: `shmat` places a segment as an `mmap`
//!   is placed, in the address space the schedule made, and the guests'
//!   writes to it happen in their turns.
//! - **Times.** Detcore keeps each segment's `shm_atime` (a `shmat`, and a
//!   fork, which attaches the parent's segments again: `shm_open`),
//!   `shm_dtime` (a `shmdt`, and the `exit_group` of a process that holds
//!   it: `shm_close`) and `shm_ctime` (creation, `IPC_SET`), in virtual time,
//!   and writes them over the kernel's in `IPC_STAT`, `SHM_STAT` and
//!   `SHM_STAT_ANY`. It knows what each process holds by the address
//!   `shmat` gave ([`SysvIpcRecord::attachments`]).
//! - **`shm_nattch`** is the kernel's, read after the host's teardown of the
//!   granted exits, as for semaphores, so that the detaches of those exits
//!   are counted (and a removed segment destroyed at its last).
//! - **Refused by name:** `SHM_HUGETLB`, and `shmctl` `SHM_LOCK` and
//!   `SHM_UNLOCK`, which the host's pools and accounting decide.
//!
//! POSIX message queues, besides:
//!
//! - **A waiting send or receive** is made as attempts with an absolute
//!   timeout long past, which time out at once with `ETIMEDOUT` where the
//!   call would wait (`wq_sleep`), in the caller's turns; the call's own
//!   timeout, an absolute `CLOCK_REALTIME`, runs on the guest's virtual
//!   clock. A descriptor's `O_NONBLOCK` stays the guest's own, so the
//!   kernel's `EAGAIN` answers a nonblocking one. A signal ends the wait
//!   with `-ERESTARTSYS` (ipc/mqueue.c:745 at v6.12), which `SA_RESTART`
//!   restarts, as signal(7) lists these calls.
//! - **`SIGEV_SIGNAL`**: the kernel sends the notification in the
//!   `mq_timedsend` that makes a registered queue non-empty (`__do_notify`),
//!   which runs in the sender's turn, so the signal is pending for its
//!   receiver from that turn on, with the sender's pid as the receiver's PID
//!   namespace numbers it.
//! - **Refused by name:** `SIGEV_THREAD`, which the C library serves with a
//!   netlink socket and a helper thread Detcore does not model.
//!
//! A waiter whose object is removed while it waits fails with `EIDRM`, as
//! Linux's waiters do (`freeque`, `freeary`); its attempts find the id gone
//! (`EINVAL`), which a call that has waited reports as `EIDRM`.
//!
//! Not modelled: `/proc/sysvipc/*` (outside every `--proc` level, so absent);
//! the per-namespace limits a guest can change through `/proc/sys/kernel/msg*`
//! and `sem`, which keep their kernel defaults. Linux applies a waiter's
//! operation within the call that makes it possible (`update_queue`), so no
//! third task sees the value between; here the waiter's attempt applies it at
//! its next turn, and a task that runs before it can read the value between.
//! A segment's `shm_dtime` at a detach by `exec`, by a death from a signal,
//! or by an `munmap` of the attachment: Detcore sees none of these as a
//! detach, so the time stays that of the detach before.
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
use reverie::syscalls::AddrMut;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::Sysno;
use reverie::syscalls::Timespec;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::syscalls::helpers::NonblockableSyscall;
use crate::syscalls::helpers::TimeoutableSyscall;
use crate::types::DetPid;
use crate::types::DetTid;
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
/// `semctl` commands (include/uapi/linux/sem.h).
const GETVAL: i32 = 12;
const GETNCNT: i32 = 14;
const GETZCNT: i32 = 15;
const SETVAL: i32 = 16;
const SETALL: i32 = 17;
const SEM_STAT: i32 = 18;
const SEM_STAT_ANY: i32 = 20;
/// `shmget`'s huge-page flag, and `shmctl` commands (include/uapi/linux/shm.h).
const SHM_HUGETLB: i32 = 0o4000;
const SHM_LOCK: i32 = 11;
const SHM_UNLOCK: i32 = 12;
const SHM_STAT: i32 = 13;
const SHM_STAT_ANY: i32 = 15;
/// The most operations one `semop` takes (`SEMOPM`, the fresh namespace's
/// `sc_semopm`), and the largest semaphore value (`SEMVMX`).
const SEMOPM: usize = 500;
const SEMVMX: i32 = 32767;
/// How long a semaphore operation's attempt waits for the host teardown of
/// granted exits before it calls the wait a livelock.
const UNDO_LIVELOCK: std::time::Duration = std::time::Duration::from_secs(120);

/// Which System V object family an id belongs to: each has its own id table
/// in an IPC namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IpcKind {
    Msg,
    Sem,
    Shm,
}

/// The virtual times Linux keeps for one object, in whole seconds since the
/// epoch, 0 for an operation that has not happened yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ObjectTimes {
    /// `msg_stime`: the last successful `msgsnd`; a set's `sem_otime`, its
    /// last successful `semop`; a segment's `shm_atime`, its last `shmat`.
    pub(crate) sent: i64,
    /// `msg_rtime`: the last successful `msgrcv`; a segment's `shm_dtime`,
    /// its last `shmdt`.
    pub(crate) received: i64,
    /// `msg_ctime` or `sem_ctime`: the object's creation, or the last
    /// `IPC_SET` (and for a set, `SETVAL` and `SETALL`).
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
    /// The tasks waiting in a semaphore operation, in Detcore's turns, with
    /// what each waits to do: `GETNCNT` and `GETZCNT` count them, where the
    /// kernel, in which no task ever sleeps, would count none.
    sem_waiters: Mutex<BTreeMap<DetTid, SemWaiter>>,
    /// Each process's shared memory attachments, by the address `shmat`
    /// gave, with the segment's IPC namespace and id: a `shmdt`, which names
    /// only the address, sets that segment's `shm_dtime`. A fork child holds
    /// its parent's (`SysvIpcRecord::fork_attachments`).
    attachments: Mutex<BTreeMap<(DetPid, usize), (u32, i32)>>,
}

/// A task's semaphore operation that waits ([`SysvIpcRecord::sem_waiters`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SemWaiter {
    /// The caller's IPC namespace (Detcore's number).
    pub(crate) namespace: u32,
    /// The set.
    pub(crate) semid: i32,
    /// Its operations, as the call gave them: semaphore, operation, flags.
    pub(crate) ops: Vec<(u16, i16, i16)>,
}

/// The operation of `ops` that blocks them against the values `value` gives,
/// as Linux finds it (`perform_atomic_semop`, ipc/sem.c): the operations
/// apply in order to a copy, and the first that would make a value negative,
/// or that waits for zero on a value that is not, blocks; `None` where none
/// blocks (or one would overflow, which fails with `ERANGE` instead).
pub(crate) fn blocking_operation(
    ops: &[(u16, i16, i16)],
    mut value: impl FnMut(u16) -> i32,
) -> Option<(u16, i16)> {
    let mut values: BTreeMap<u16, i32> = BTreeMap::new();
    for &(num, op, _) in ops {
        let current = *values.entry(num).or_insert_with(|| value(num));
        if op == 0 {
            if current != 0 {
                return Some((num, op));
            }
            continue;
        }
        let next = current + i32::from(op);
        if next < 0 {
            return Some((num, op));
        }
        if next > SEMVMX {
            return None;
        }
        values.insert(num, next);
    }
    None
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

    fn waiters(&self) -> std::sync::MutexGuard<'_, BTreeMap<DetTid, SemWaiter>> {
        self.sem_waiters
            .lock()
            .expect("System V semaphore waiters poisoned")
    }

    fn attached(&self) -> std::sync::MutexGuard<'_, BTreeMap<(DetPid, usize), (u32, i32)>> {
        self.attachments
            .lock()
            .expect("System V shared memory attachments poisoned")
    }

    /// Process `process` attached segment `shmid` of `namespace` at `address`.
    pub(crate) fn attach(&self, process: DetPid, address: usize, namespace: u32, shmid: i32) {
        self.attached()
            .insert((process, address), (namespace, shmid));
    }

    /// Process `process` detached what it had at `address`: which segment.
    pub(crate) fn detach(&self, process: DetPid, address: usize) -> Option<(u32, i32)> {
        self.attached().remove(&(process, address))
    }

    /// The segments process `process` has attached, each once.
    pub(crate) fn segments_of(&self, process: DetPid) -> Vec<(u32, i32)> {
        let mut segments: Vec<(u32, i32)> = self
            .attached()
            .range((process, 0)..=(process, usize::MAX))
            .map(|(_, segment)| *segment)
            .collect();
        segments.sort_unstable();
        segments.dedup();
        segments
    }

    /// Process `process` let every attachment go (its exit).
    pub(crate) fn drop_attachments(&self, process: DetPid) {
        self.attached().retain(|(holder, _), _| *holder != process);
    }

    /// A fork child holds its parent's attachments (`dup_mmap`).
    pub(crate) fn fork_attachments(&self, parent: DetPid, child: DetPid) {
        let mut attached = self.attached();
        let inherited: Vec<_> = attached
            .range((parent, 0)..=(parent, usize::MAX))
            .map(|((_, address), segment)| (*address, *segment))
            .collect();
        for (address, segment) in inherited {
            attached.insert((child, address), segment);
        }
    }

    /// Task `tid` waits in a semaphore operation.
    pub(crate) fn wait_begins(&self, tid: DetTid, waiter: SemWaiter) {
        self.waiters().insert(tid, waiter);
    }

    /// Task `tid`'s semaphore operation no longer waits.
    pub(crate) fn wait_ends(&self, tid: DetTid) {
        self.waiters().remove(&tid);
    }

    /// The operations of the tasks waiting on set `semid` of `namespace`,
    /// among those `live` holds.
    pub(crate) fn waiting_on(
        &self,
        namespace: u32,
        semid: i32,
        live: impl Fn(DetTid) -> bool,
    ) -> Vec<Vec<(u16, i16, i16)>> {
        self.waiters()
            .iter()
            .filter(|(tid, waiter)| {
                waiter.namespace == namespace && waiter.semid == semid && live(**tid)
            })
            .map(|(_, waiter)| waiter.ops.clone())
            .collect()
    }
}

/// The operations of a `semtimedop`: `None` where the kernel would refuse
/// the call before any wait (no operations, more than `SEMOPM`, an array it
/// cannot read).
fn read_operations<T, G>(guest: &G, call: syscalls::Semtimedop) -> Option<Vec<(u16, i16, i16)>>
where
    T: RecordOrReplay,
    G: Guest<Detcore<T>>,
{
    let count = usize::try_from(call.nsops()).ok()?;
    if count == 0 || count > SEMOPM {
        return None;
    }
    let address = call.tsops()?;
    let mut ops = vec![
        libc::sembuf {
            sem_num: 0,
            sem_op: 0,
            sem_flg: 0,
        };
        count
    ];
    guest.memory().read_values(address.into(), &mut ops).ok()?;
    Some(
        ops.iter()
            .map(|op| (op.sem_num, op.sem_op, op.sem_flg))
            .collect(),
    )
}

/// The end of a wait for an object that existed when it began, as the first
/// attempt proved: `EINVAL`, the id naming no object any more, is the
/// object's removal while the call waited, which Linux reports to its
/// waiters as `EIDRM` (`freeque` and `expunge_all`, ipc/msg.c; `freeary`,
/// ipc/sem.c). An id that names no object when the call begins fails at the
/// first attempt with `EINVAL`, which stays as it is.
fn removed_while_waiting(result: Result<i64, Error>) -> Result<i64, Error> {
    match result {
        Err(Error::Errno(Errno::EINVAL)) => Err(Errno::EIDRM.into()),
        other => other,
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

#[async_trait]
impl NonblockableSyscall for syscalls::Semtimedop {
    /// The same operations with a zero timeout: those that would wait time
    /// out at once with `EAGAIN`, having changed nothing (`do_semtimedop`),
    /// and the call keeps every operation's own flags, `SEM_UNDO` among them.
    async fn into_nonblocking<T: RecordOrReplay, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let mut stack = guest.stack().await;
        let zero = stack.push(Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        });
        let guard = stack.commit().expect("stack.commit to succeed");
        (self.with_timeout(Some(zero)), Some(guard))
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN)
    }

    /// `-EINTR` (`do_semtimedop`, ipc/sem.c): never restarted, as signal(7)
    /// lists `semop` and `semtimedop`.
    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }
}

impl TimeoutableSyscall for syscalls::Semtimedop {
    /// `semtimedop` whose timeout expires fails with `EAGAIN`.
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::EAGAIN)
    }
}

/// Before a semaphore operation's attempt, or a read of a set: hold the
/// caller's turn until the host has torn down every process whose exit the
/// schedule granted, so that the `SEM_UNDO` adjustments the kernel applies
/// in those exits (`exit_sem`, ipc/sem.c) are in the values the attempt
/// finds, and those of no later exit are: the exit's grant is the committed
/// point at which its adjustments take effect, in every run. Called by the
/// retry loop before each probe of a `semtimedop`
/// (`retry_blocking_wait_under_mask`).
pub(crate) async fn await_undo_of_granted_exits<T, G>(guest: &mut G)
where
    T: RecordOrReplay,
    G: Guest<Detcore<T>>,
{
    if let Err(reason) =
        crate::syscalls::files::await_granted_exit_teardowns_within(guest, UNDO_LIVELOCK).await
    {
        crate::tool_global::report_determinism_loss(
            guest,
            format!(
                "a semaphore operation was tried before the host had torn down every process                  whose exit the schedule granted, so the SEM_UNDO adjustments it finds may follow                  the host's timing: {reason}"
            ),
        )
        .await;
    }
}

/// The address of a zero `struct timespec` on the guest's stack scratch: the
/// absolute timeout, long past, of a POSIX message queue call's attempt.
async fn expired_timeout<'stack, T, G>(
    guest: &mut G,
) -> (
    reverie::syscalls::Addr<'stack, Timespec>,
    <G::Stack as Stack>::StackGuard,
)
where
    T: RecordOrReplay,
    G: Guest<Detcore<T>>,
{
    let mut stack = guest.stack().await;
    let zero = stack.push(Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    });
    let guard = stack.commit().expect("stack.commit to succeed");
    (zero, guard)
}

#[async_trait]
impl NonblockableSyscall for syscalls::MqTimedreceive {
    /// The same receive with an absolute timeout long past: on an empty
    /// queue, on a descriptor the guest left blocking, it times out at once
    /// with `ETIMEDOUT` (`wq_sleep`, ipc/mqueue.c), having taken nothing.
    async fn into_nonblocking<T: RecordOrReplay, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let (expired, guard) = expired_timeout(guest).await;
        (self.with_timeout(Some(expired)), Some(guard))
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::ETIMEDOUT)
    }
    // A signal ends the wait with -ERESTARTSYS (ipc/mqueue.c:745 at v6.12):
    // the default, restarted under SA_RESTART, as signal(7) lists
    // mq_timedreceive.
}

impl TimeoutableSyscall for syscalls::MqTimedreceive {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::ETIMEDOUT)
    }
}

#[async_trait]
impl NonblockableSyscall for syscalls::MqTimedsend {
    /// As for `mq_timedreceive`: on a full queue it times out at once.
    async fn into_nonblocking<T: RecordOrReplay, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let (expired, guard) = expired_timeout(guest).await;
        (self.with_timeout(Some(expired)), Some(guard))
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::ETIMEDOUT)
    }
}

impl TimeoutableSyscall for syscalls::MqTimedsend {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::ETIMEDOUT)
    }
}

/// The absolute deadline a POSIX message queue call's timeout names, on the
/// guest's virtual `CLOCK_REALTIME`: `Ok(None)` for no timeout, `Err(())`
/// where the kernel would refuse the timeout itself (a timespec it cannot
/// read, or out of range: `EFAULT`, `EINVAL`, before any wait).
fn absolute_deadline<T, G>(
    guest: &G,
    timeout: Option<reverie::syscalls::Addr<'_, Timespec>>,
) -> Result<Option<LogicalTime>, ()>
where
    T: RecordOrReplay,
    G: Guest<Detcore<T>>,
{
    let Some(address) = timeout else {
        return Ok(None);
    };
    match guest.memory().read_value(address) {
        Ok(Timespec { tv_sec, tv_nsec })
            if tv_sec >= 0 && (0..1_000_000_000).contains(&tv_nsec) =>
        {
            Ok(Some(
                LogicalTime::from_secs(tv_sec as u64) + LogicalTime::from_nanos(tv_nsec as u64),
            ))
        }
        _ => Err(()),
    }
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Why this run cannot serve System V IPC, if it cannot.
    pub(crate) fn sysv_ipc_refusal(&self) -> Option<&'static str> {
        if !crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend) {
            Some(
                "the backend's guest tasks are no host tasks, so no host kernel holds their IPC \
                 objects (KVM)",
            )
        } else if !self.cfg.in_hermit_container {
            Some(
                "the guest runs in its launcher's IPC namespace (--no-namespace), whose IPC \
                 objects the host shares",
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
        // On stderr where the run ends (`--log=off` does not hide it), and in
        // the log where it goes on with ENOSYS.
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {sysno}: {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::ENOSYS, reason)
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
        let family = if sysno.name().starts_with("mq_") {
            "POSIX message queues are"
        } else {
            "System V IPC is"
        };
        let reason = format!("{family} not served here: {}", self.sysv_ipc_refusal()?);
        Some(self.refuse_sysv_ipc(guest, sysno, &reason).await)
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
            // A first attempt, in this turn: a call that does not wait (room,
            // or an error of its own, such as an id no queue has) is answered
            // by it; one that waits for room goes on in Detcore's turns.
            let first = self
                .record_or_replay(guest, call.with_msgflg(call.msgflg() | IPC_NOWAIT))
                .await;
            if first != Err(Errno::EAGAIN) {
                first.map_err(Error::from)
            } else {
                let rsrc = Self::sysv_ipc_wait_resources(guest, "msgsnd");
                removed_while_waiting(
                    crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
                        guest, call, rsrc, None,
                    )
                    .await,
                )
            }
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
            // As for `msgsnd`: a first attempt in this turn.
            let first = self
                .record_or_replay(guest, call.with_msgflg(call.msgflg() | IPC_NOWAIT))
                .await;
            if first != Err(Errno::ENOMSG) {
                first.map_err(Error::from)
            } else {
                let rsrc = Self::sysv_ipc_wait_resources(guest, "msgrcv");
                removed_while_waiting(
                    crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
                        guest, call, rsrc, None,
                    )
                    .await,
                )
            }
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

    /// `semget(2)`: the kernel's, in the container's IPC namespace.
    pub async fn handle_semget<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Semget,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::semget).await {
            return answer;
        }
        let id = self.record_or_replay(guest, call).await?;
        if let Some((namespace, now)) = self.sysv_ipc_now(guest).await {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note_got(namespace, IpcKind::Sem, id as i32, now);
        }
        Ok(id)
    }

    /// `semop(2)`: `semtimedop` with no timeout.
    pub async fn handle_semop<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Semop,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::semop).await {
            return answer;
        }
        let timed = syscalls::Semtimedop::new()
            .with_semid(call.semid())
            .with_tsops(call.tsops())
            .with_nsops(u32::try_from(call.nsops()).unwrap_or(u32::MAX))
            .with_timeout(None);
        self.semaphore_operation(guest, Sysno::semop, call.into(), timed, None)
            .await
    }

    /// `semtimedop(2)`: its timeout runs on virtual time.
    pub async fn handle_semtimedop<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Semtimedop,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::semtimedop).await {
            return answer;
        }
        let deadline = match call.timeout() {
            None => None,
            Some(address) => match guest.memory().read_value(address) {
                Ok(Timespec { tv_sec, tv_nsec })
                    if tv_sec >= 0 && (0..1_000_000_000).contains(&tv_nsec) =>
                {
                    let wait = std::time::Duration::new(tv_sec as u64, tv_nsec as u32);
                    Some(crate::tool_global::thread_observe_time(guest).await + wait)
                }
                // A timeout the kernel cannot read, or refuses: its own answer
                // (EFAULT, EINVAL), which it gives before waiting.
                _ => {
                    return self
                        .record_or_replay(guest, call)
                        .await
                        .map_err(Error::from);
                }
            },
        };
        self.semaphore_operation(guest, Sysno::semtimedop, call.into(), call, deadline)
            .await
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-sysv-ipc): a semaphore operation that
    // would wait is made as zero-timeout attempts in Detcore's turns, each after
    // the granted exits' SEM_UNDO adjustments; GETNCNT and GETZCNT count the
    // waiters Detcore holds (a scheduling and determinization change).
    /// A `semop` or `semtimedop` (`original`, the guest's own call), made as
    /// `call` with the guest's timeout, `deadline` on virtual time:
    /// - with `IPC_NOWAIT` on every operation, once, as the kernel never waits;
    /// - with it on none, as a first attempt in this turn and then, while the
    ///   operations would wait, as attempts in Detcore's turns, each with a
    ///   zero timeout and after the granted exits' `SEM_UNDO` adjustments,
    ///   the task counted as a waiter for `GETNCNT` and `GETZCNT` meanwhile;
    /// - with it on some, refused by name: which operation blocks first
    ///   decides between `EAGAIN` and waiting, and every attempt's `EAGAIN`
    ///   looks the same.
    async fn semaphore_operation<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        original: Syscall,
        call: syscalls::Semtimedop,
        deadline: Option<LogicalTime>,
    ) -> Result<i64, Error> {
        let ops = read_operations(guest, call);
        let Some(ops) = ops else {
            // No operations, too many, or an array the kernel cannot read:
            // its own answer (EINVAL, E2BIG, EFAULT), before any wait.
            return self
                .record_or_replay(guest, original)
                .await
                .map_err(Error::from);
        };
        await_undo_of_granted_exits(guest).await;
        let nowait = ops
            .iter()
            .filter(|(_, _, flags)| i32::from(*flags) & IPC_NOWAIT != 0)
            .count();
        let result = if nowait == ops.len() {
            self.record_or_replay(guest, original)
                .await
                .map_err(Error::from)
        } else if nowait > 0 {
            let reason = "a semaphore operation whose operations mix IPC_NOWAIT and waiting \
                          ones is not served: Detcore cannot tell from an attempt which of them \
                          would block first";
            return self.refuse_sysv_ipc(guest, sysno, reason).await;
        } else {
            let (attempt, guard) = call.into_nonblocking(guest).await;
            let first = self.record_or_replay(guest, attempt).await;
            drop(guard);
            if first != Err(Errno::EAGAIN) {
                first.map_err(Error::from)
            } else {
                let dettid = guest.thread_state().dettid;
                let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
                if let Some((namespace, _)) = self.sysv_ipc_now(guest).await {
                    record.wait_begins(
                        dettid,
                        SemWaiter {
                            namespace,
                            semid: call.semid(),
                            ops: ops.clone(),
                        },
                    );
                }
                let rsrc = Self::sysv_ipc_wait_resources(guest, "semop");
                let waited = crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
                    guest, call, rsrc, deadline,
                )
                .await;
                record.wait_ends(dettid);
                removed_while_waiting(waited)
            }
        };
        if result.is_ok()
            && let Some((namespace, now)) = self.sysv_ipc_now(guest).await
        {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note(namespace, IpcKind::Sem, call.semid(), ObjectTime::Sent, now);
        }
        result
    }

    /// `semctl(2)`: the kernel's, after the granted exits' `SEM_UNDO`
    /// adjustments, with Detcore's virtual times written over the kernel's
    /// in a status answer, and `GETNCNT` and `GETZCNT` counting the waiters
    /// Detcore holds, as Linux counts its sleepers: a task whose operation's
    /// first blocking operation, against the values now, is on that
    /// semaphore and takes from it (`GETNCNT`) or waits for zero (`GETZCNT`)
    /// (`count_semcnt`, ipc/sem.c).
    pub async fn handle_semctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Semctl,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::semctl).await {
            return answer;
        }
        await_undo_of_granted_exits(guest).await;
        let value = self.record_or_replay(guest, call).await?;
        let Some((namespace, now)) = self.sysv_ipc_now(guest).await else {
            return Ok(value);
        };
        let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
        let semid = call.semid();
        match call.cmd() & !IPC_64 {
            IPC_RMID => record.forget(namespace, IpcKind::Sem, semid),
            IPC_SET | SETVAL | SETALL => {
                record.note(namespace, IpcKind::Sem, semid, ObjectTime::Changed, now)
            }
            cmd @ (IPC_STAT | SEM_STAT | SEM_STAT_ANY) => {
                let id = if cmd == IPC_STAT { semid } else { value as i32 };
                let times = record
                    .times(namespace, IpcKind::Sem, id)
                    .unwrap_or_default();
                if let Some(buf) = AddrMut::<libc::semid_ds>::from_raw(call.arg() as usize) {
                    let mut status: libc::semid_ds = guest.memory().read_value(buf)?;
                    status.sem_otime = times.sent;
                    status.sem_ctime = times.changed;
                    guest.memory().write_value(buf, &status)?;
                }
            }
            cmd @ (GETNCNT | GETZCNT) => {
                let live = {
                    let tasks = guest
                        .thread_state()
                        .live_tasks
                        .lock()
                        .expect("live tasks mutex poisoned");
                    let waiting: Vec<_> =
                        record.waiting_on(namespace, semid, |tid| tasks.process_of(tid).is_some());
                    waiting
                };
                let mut values: BTreeMap<u16, i32> = BTreeMap::new();
                for ops in &live {
                    for (num, _, _) in ops {
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            values.entry(*num)
                        {
                            let read = syscalls::Semctl::new()
                                .with_semid(semid)
                                .with_semnum(i32::from(*num))
                                .with_cmd(GETVAL);
                            entry.insert(self.record_or_replay(guest, read).await? as i32);
                        }
                    }
                }
                let wants_zero = cmd == GETZCNT;
                let semnum = call.semnum();
                let counted = live
                    .iter()
                    .filter(|ops| {
                        blocking_operation(ops, |num| values.get(&num).copied().unwrap_or(0))
                            .is_some_and(|(num, op)| {
                                i32::from(num) == semnum && (op == 0) == wants_zero
                            })
                    })
                    .count();
                return Ok(counted as i64);
            }
            // GETPID, GETVAL, GETALL, IPC_INFO, SEM_INFO: the kernel's, read
            // after the granted exits' adjustments.
            _ => {}
        }
        Ok(value)
    }

    /// `shmget(2)`: the kernel's, in the container's IPC namespace, but for
    /// a huge-page segment, refused by name: whether one can be made, and how
    /// large it is, are the host's pool and accounting.
    pub async fn handle_shmget<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Shmget,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::shmget).await {
            return answer;
        }
        if call.shmflg() & SHM_HUGETLB != 0 {
            let reason = "a huge-page segment (SHM_HUGETLB) is not served: whether one can be \
                          made is the host's huge-page pool and accounting";
            return self.refuse_sysv_ipc(guest, Sysno::shmget, reason).await;
        }
        let id = self.record_or_replay(guest, call).await?;
        if let Some((namespace, now)) = self.sysv_ipc_now(guest).await {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            record.note_got(namespace, IpcKind::Shm, id as i32, now);
        }
        Ok(id)
    }

    /// `shmat(2)`: the kernel's, which places the segment as it places an
    /// `mmap` (deterministically, in the address space the schedule made);
    /// Detcore notes the attachment for `shm_atime` and a later `shmdt`.
    pub async fn handle_shmat<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Shmat,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::shmat).await {
            return answer;
        }
        let address = self.record_or_replay(guest, call).await?;
        if let Some((namespace, now)) = self.sysv_ipc_now(guest).await {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            let process = self.own_detpid(guest);
            record.attach(process, address as usize, namespace, call.shmid());
            record.note(namespace, IpcKind::Shm, call.shmid(), ObjectTime::Sent, now);
        }
        Ok(address)
    }

    /// `shmdt(2)`: the kernel's; the segment Detcore noted at the address
    /// gets its `shm_dtime`.
    pub async fn handle_shmdt<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Shmdt,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::shmdt).await {
            return answer;
        }
        let value = self.record_or_replay(guest, call).await?;
        if let Some((_, now)) = self.sysv_ipc_now(guest).await {
            let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
            let process = self.own_detpid(guest);
            let address = call.shmaddr().map_or(0, |address| address.as_raw());
            if let Some((namespace, shmid)) = record.detach(process, address) {
                record.note(namespace, IpcKind::Shm, shmid, ObjectTime::Received, now);
            }
        }
        Ok(value)
    }

    /// After a fork that copied the caller's address space: Linux counts
    /// each of its segments attached again (`shm_open` from `dup_mmap`:
    /// `shm_atime`, `shm_nattch`), at the fork's time.
    pub(crate) async fn sysv_shm_forked<G: Guest<Self>>(&self, guest: &mut G) {
        let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
        let segments = record.segments_of(self.own_detpid(guest));
        if segments.is_empty() {
            return;
        }
        if let Some((_, now)) = self.sysv_ipc_now(guest).await {
            for (namespace, shmid) in segments {
                record.note(namespace, IpcKind::Shm, shmid, ObjectTime::Sent, now);
            }
        }
    }

    /// At the caller's `exit_group`: Linux detaches each of its segments in
    /// the exit (`shm_close` from `exit_mm`: `shm_dtime`), at the exit's
    /// time, the grant's.
    pub(crate) async fn sysv_shm_process_exits<G: Guest<Self>>(&self, guest: &mut G) {
        let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
        let process = self.own_detpid(guest);
        let segments = record.segments_of(process);
        if segments.is_empty() {
            return;
        }
        if let Some((_, now)) = self.sysv_ipc_now(guest).await {
            for (namespace, shmid) in segments {
                record.note(namespace, IpcKind::Shm, shmid, ObjectTime::Received, now);
            }
        }
        record.drop_attachments(process);
    }

    /// `shmctl(2)`: the kernel's, after the host's teardown of the granted
    /// exits, whose detaches change `shm_nattch` (and destroy a removed
    /// segment at the last), with Detcore's virtual times written over the
    /// kernel's in a status answer; `SHM_LOCK` and `SHM_UNLOCK` refused by
    /// name, as the host's locked-memory accounting decides them.
    pub async fn handle_shmctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Shmctl,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::shmctl).await {
            return answer;
        }
        let cmd = call.cmd() & !IPC_64;
        if cmd == SHM_LOCK || cmd == SHM_UNLOCK {
            let reason = "SHM_LOCK and SHM_UNLOCK are not served: whether a segment may be \
                          locked in memory is the host's locked-memory accounting \
                          (RLIMIT_MEMLOCK, CAP_IPC_LOCK)";
            return self.refuse_sysv_ipc(guest, Sysno::shmctl, reason).await;
        }
        await_undo_of_granted_exits(guest).await;
        let value = self.record_or_replay(guest, call).await?;
        let Some((namespace, now)) = self.sysv_ipc_now(guest).await else {
            return Ok(value);
        };
        let record = std::sync::Arc::clone(&guest.thread_state().sysv_ipc);
        let shmid = call.shmid();
        match cmd {
            IPC_RMID => record.forget(namespace, IpcKind::Shm, shmid),
            IPC_SET => record.note(namespace, IpcKind::Shm, shmid, ObjectTime::Changed, now),
            IPC_STAT | SHM_STAT | SHM_STAT_ANY => {
                let id = if cmd == IPC_STAT { shmid } else { value as i32 };
                let times = record
                    .times(namespace, IpcKind::Shm, id)
                    .unwrap_or_default();
                if let Some(buf) = call.buf() {
                    let mut status: libc::shmid_ds = guest.memory().read_value(buf)?;
                    status.shm_atime = times.sent;
                    status.shm_dtime = times.received;
                    status.shm_ctime = times.changed;
                    guest.memory().write_value(buf, &status)?;
                }
            }
            // IPC_INFO, SHM_INFO: the kernel's.
            _ => {}
        }
        Ok(value)
    }

    /// `mq_open(2)`: the kernel's, in the container's IPC namespace, whose
    /// queues only guests reach; the descriptor is a file of the mqueue
    /// filesystem, as an `open` of `/dev/mqueue/NAME` gives.
    pub async fn handle_mq_open<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqOpen,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_open).await {
            return answer;
        }
        let fd = self.record_or_replay(guest, call).await?;
        self.add_fd(
            guest,
            fd as i32,
            nix::fcntl::OFlag::from_bits_truncate(call.oflag()),
            crate::fd::FdType::Regular,
        )
        .await?;
        Ok(fd)
    }

    /// `mq_unlink(2)`: the kernel's.
    pub async fn handle_mq_unlink<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqUnlink,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_unlink).await {
            return answer;
        }
        Ok(self.record_or_replay(guest, call).await?)
    }

    /// `mq_getsetattr(2)`: the kernel's. The descriptor's `O_NONBLOCK` is the
    /// guest's own, as Detcore makes its attempts with an expired timeout
    /// instead of a nonblocking descriptor.
    pub async fn handle_mq_getsetattr<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqGetsetattr,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_getsetattr).await {
            return answer;
        }
        Ok(self.record_or_replay(guest, call).await?)
    }

    /// `mq_notify(2)`: the kernel's, but `SIGEV_THREAD`, refused by name: its
    /// notification arrives on a netlink socket a helper thread of the C
    /// library waits on, which Detcore does not model. A `SIGEV_SIGNAL`
    /// notification is sent by the kernel in the `mq_timedsend` that makes the
    /// queue non-empty, which runs in its caller's turn (`__do_notify`,
    /// ipc/mqueue.c), so it is pending for its receiver from that turn on.
    pub async fn handle_mq_notify<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqNotify,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_notify).await {
            return answer;
        }
        if let Some(address) = call.sevp()
            && let Ok(event) = guest.memory().read_value(address)
            && event.sigev_notify == libc::SIGEV_THREAD
        {
            let reason = "a SIGEV_THREAD notification is not served: the C library's helper \
                          thread waits for it on a netlink socket, which Detcore does not model";
            return self.refuse_sysv_ipc(guest, Sysno::mq_notify, reason).await;
        }
        Ok(self.record_or_replay(guest, call).await?)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-sysv-ipc): a POSIX message queue call
    // that would wait is made as attempts with an expired timeout in Detcore's
    // turns, its own timeout on virtual time (a scheduling change).
    /// `mq_timedsend(2)` and `mq_send(3)`: on a full queue, a blocking
    /// descriptor waits in Detcore's turns, each attempt with an absolute
    /// timeout long past, until the queue has room or the call's own
    /// timeout passes on virtual time (`ETIMEDOUT`). A signal ends it with
    /// `-ERESTARTSYS`, restarted under `SA_RESTART`.
    pub async fn handle_mq_timedsend<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqTimedsend,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_timedsend).await {
            return answer;
        }
        let Ok(deadline) = absolute_deadline(guest, call.timeout()) else {
            return Ok(self.record_or_replay(guest, call).await?);
        };
        let (attempt, guard) = call.into_nonblocking(guest).await;
        let first = self.record_or_replay(guest, attempt).await;
        drop(guard);
        if first != Err(Errno::ETIMEDOUT) {
            return Ok(first?);
        }
        let rsrc = Self::sysv_ipc_wait_resources(guest, "mq_timedsend");
        crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
            guest, call, rsrc, deadline,
        )
        .await
    }

    /// `mq_timedreceive(2)` and `mq_receive(3)`: as `mq_timedsend`, on an
    /// empty queue.
    pub async fn handle_mq_timedreceive<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::MqTimedreceive,
    ) -> Result<i64, Error> {
        if let Some(answer) = self.sysv_ipc_unserved(guest, Sysno::mq_timedreceive).await {
            return answer;
        }
        let Ok(deadline) = absolute_deadline(guest, call.timeout()) else {
            return Ok(self.record_or_replay(guest, call).await?);
        };
        let (attempt, guard) = call.into_nonblocking(guest).await;
        let first = self.record_or_replay(guest, attempt).await;
        drop(guard);
        if first != Err(Errno::ETIMEDOUT) {
            return Ok(first?);
        }
        let rsrc = Self::sysv_ipc_wait_resources(guest, "mq_timedreceive");
        crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout(
            guest, call, rsrc, deadline,
        )
        .await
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
    fn the_blocking_operation_is_the_first_linux_would_sleep_on() {
        let values = |num: u16| [0, 3, 1][usize::from(num)];
        // Taking from an empty semaphore blocks.
        assert_eq!(blocking_operation(&[(0, -1, 0)], values), Some((0, -1)));
        // Operations apply in order: taking 2 then 2 more from 3 blocks on the
        // second.
        assert_eq!(
            blocking_operation(&[(1, -2, 0), (1, -2, 0)], values),
            Some((1, -2))
        );
        // Waiting for zero on a value that is not.
        assert_eq!(blocking_operation(&[(2, 0, 0)], values), Some((2, 0)));
        // An earlier operation can make a later one possible.
        assert_eq!(blocking_operation(&[(2, -1, 0), (2, 0, 0)], values), None);
        assert_eq!(blocking_operation(&[(0, 1, 0), (0, -1, 0)], values), None);
        // An overflow is ERANGE, not a wait.
        assert_eq!(blocking_operation(&[(1, 32767, 0)], values), None);
    }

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
