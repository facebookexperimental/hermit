/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `kcmp(pid1, pid2, KCMP_FILE, fd1, fd2)`: whether two descriptors, each in
//! a task's table, are one open file description, and if not, an order
//! between the two descriptions (kernel/kcmp.c at v7.1).
//!
//! Linux answers 0 for one description, and otherwise 1 or 2 by an order of
//! the two `struct file` pointers, each obfuscated with a cookie drawn at boot
//! (`kptr_obfuscate`, `kcmp_ptr`). The order is consistent within a boot and
//! arbitrary across boots, so its bits are host state. Detcore splits the
//! answer:
//!
//! - **Errors and equality are the kernel's.** The guest's own call runs in
//!   its turn: the kernel resolves the pids in the caller's PID namespace,
//!   checks ptrace read access, and fails with `ESRCH`, `EBADF` or `EPERM` as
//!   Linux does; when it answers 0 the two descriptors are one description.
//!   Each of these depends only on guest state the schedule fixed.
//! - **The order is Detcore's.** For two descriptions, Detcore answers 1 or 2
//!   by the order of their identities in its own descriptor model
//!   (`OpenFileId`, or the alias group of the container's standard streams,
//!   which are one description under several identities): deterministic,
//!   consistent across calls, and an order Linux could have drawn.
//!
//! Refused by name, where Detcore cannot give the order: a caller in a nested
//! PID namespace (the pids are that namespace's, not Detcore's), a task whose
//! table Detcore does not hold (`LiveTasks::table_of`), a descriptor its model
//! does not hold, and two descriptors its model holds as one description
//! while the kernel holds two. Every other `kcmp` type keeps the fixed
//! `EPERM` of the privileged-observation refusal set
//! (`syscall_classification::is_privileged_observation_refused_syscall`), as
//! does every call on a backend whose guest tasks are no host tasks (KVM) or
//! whose Detcore runs in each guest process, and every call under record and
//! replay, whose recordings so far carry no event for one (serving it there
//! changes what a recording holds: a `RECORD_VERSION` step, not taken here).
//!
//! Not modelled: a description Detcore recorded twice under two identities,
//! which a receipt that joined no sender's description can make
//! (`Detcore::record_received_descriptors`): its order against a third
//! description can then depend on which of its descriptors a call names.

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::fd::DetFd;
use crate::record_or_replay::RecordOrReplay;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::RawFd;

/// `KCMP_FILE` (include/uapi/linux/kcmp.h).
pub(crate) const KCMP_FILE: i32 = 0;

/// The identity by which Detcore orders a description: the alias group of a
/// standard stream that is one description with another, its own identity
/// otherwise.
fn order_identity(detfd: &DetFd) -> detcore_model::fd::OpenFileId {
    detfd
        .stdio_alias_group()
        .unwrap_or_else(|| detfd.open_file_id())
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Whether this run answers `kcmp(KCMP_FILE)` (this module's
    /// documentation): guest tasks are host tasks whose descriptor tables
    /// the one tool holds, outside record and replay, whose recordings
    /// carry no event for a `kcmp`, which was refused before it reached the
    /// kernel, and no change to `pidfd_getfd`'s receipt.
    pub(crate) fn serves_kcmp_file(&self) -> bool {
        crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend)
            && !self.cfg.backend.tool_shares_guest_descriptor_table
            && !self.cfg.recordreplay_modes
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-kcmp-file): the kernel decides kcmp's
    // errors and equality, and Detcore's descriptor model decides the order of
    // two descriptions (a new determinization of a kernel-object order).
    /// `kcmp(pid1, pid2, KCMP_FILE, fd1, fd2)`, made in the caller's turn
    /// and answered as this module's documentation says.
    pub(crate) async fn handle_kcmp_file<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Kcmp,
    ) -> Result<i64, Error> {
        match self.record_or_replay(guest, call).await {
            Err(errno) => Err(errno.into()),
            Ok(0) => Ok(0),
            Ok(_) => match self.kcmp_file_order(guest, call) {
                Ok(order) => Ok(order),
                Err(reason) => {
                    let dettid = guest.thread_state().dettid;
                    let reason = format!(
                        "kcmp(pid1 {}, pid2 {}, KCMP_FILE, fd {}, fd {}): the two are separate \
                         descriptions, and {reason}, so Detcore cannot order them",
                        call.pid1(),
                        call.pid2(),
                        call.idx1(),
                        call.idx2()
                    );
                    crate::syscalls::helpers::report_refusal_reason(
                        self.cfg.panic_on_unsupported_syscalls,
                        &format!("[dtid {dettid}] kcmp: {reason}"),
                    );
                    self.refuse_unserviceable_operation_because(
                        guest,
                        Sysno::kcmp,
                        Errno::EPERM,
                        &reason,
                    )
                    .await
                }
            },
        }
    }

    /// The order of the descriptions behind two descriptors the kernel found
    /// separate: 1 where the first's identity is the lower, 2 otherwise
    /// (`kcmp_ptr`'s encoding); why Detcore cannot tell, where it cannot.
    fn kcmp_file_order<G: Guest<Self>>(
        &self,
        guest: &G,
        call: syscalls::Kcmp,
    ) -> Result<i64, String> {
        if guest.thread_state().nested_pid_namespace {
            return Err(
                "the caller's PID namespace is nested, whose pids are not Detcore's".into(),
            );
        }
        let first = descriptor_identity(guest, call.pid1(), call.idx1())?;
        let second = descriptor_identity(guest, call.pid2(), call.idx2())?;
        match first.cmp(&second) {
            std::cmp::Ordering::Less => Ok(1),
            std::cmp::Ordering::Greater => Ok(2),
            std::cmp::Ordering::Equal => Err(
                "Detcore's descriptor model holds them as one description where Linux holds two"
                    .into(),
            ),
        }
    }

    /// Descriptor `targetfd` of task `target`'s table, another task's, as an
    /// alias Detcore can install as descriptor `newfd` of the caller's table
    /// with `FD_CLOEXEC` (`pidfd_getfd`): the same description, as Linux's
    /// copy of the target's `struct file` is. `None` where Detcore does not
    /// hold that table or that descriptor.
    pub(crate) fn alias_of_another_tables_descriptor<G: Guest<Self>>(
        &self,
        guest: &G,
        target: DetPid,
        targetfd: RawFd,
        newfd: RawFd,
    ) -> Option<DetFd> {
        if !self.serves_kcmp_file() || guest.thread_state().nested_pid_namespace {
            return None;
        }
        let table = guest
            .thread_state()
            .live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .table_of(DetTid::from_raw(target.as_raw()))?;
        let handle = table
            .lock()
            .expect("file metadata mutex poisoned")
            .modeled_descriptor(targetfd)?
            .open_file_handle();
        handle.descriptor(newfd, true)
    }
}

/// The ordering identity of descriptor `fd` in the table of task `pid`, a
/// pid of the container's PID namespace, which numbers tasks as Detcore
/// does; why Detcore cannot give it, where it cannot.
fn descriptor_identity<G, T>(
    guest: &G,
    pid: libc::pid_t,
    fd: u64,
) -> Result<detcore_model::fd::OpenFileId, String>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let fd = RawFd::try_from(fd).map_err(|_| format!("descriptor {fd} is out of range"))?;
    let table = guest
        .thread_state()
        .live_tasks
        .lock()
        .expect("live tasks mutex poisoned")
        .table_of(DetTid::from_raw(pid))
        .ok_or_else(|| format!("Detcore holds no descriptor table for task {pid}"))?;
    let descriptor = table
        .lock()
        .expect("file metadata mutex poisoned")
        .modeled_descriptor(fd)
        .ok_or_else(|| format!("descriptor {fd} of task {pid} is not in Detcore's model"))?;
    Ok(order_identity(&descriptor))
}
