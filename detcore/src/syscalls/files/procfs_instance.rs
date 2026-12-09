/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A procfs instance that a guest task in a nested PID namespace mounted
//! (crun's container procfs, `unshare --pid --fork --mount-proc`), served as
//! the run's `/proc` is served, numbered in that instance's namespace.
//!
//! Linux gives each `mount -t proc` a superblock of its own, with the PID
//! namespace its mounter is active in (fs/proc/root.c `proc_fill_super`
//! keeps `task_active_pid_ns(current)`), and every pid the instance shows is
//! a pid in that namespace, whoever reads it:
//! - `self` and `thread-self` are the reader's numbers there, and name
//!   nothing (ENOENT) for a reader the namespace does not show
//!   (fs/proc/self.c `proc_self_get_link`, fs/proc/thread_self.c
//!   `proc_thread_self_get_link`);
//! - a `<pid>` name, and a `task/<tid>` name below it, are looked up there
//!   (fs/proc/base.c `proc_pid_lookup`, `proc_task_lookup`, through
//!   `name_to_int`, fs/proc/util.c);
//! - the root lists that namespace's tasks only (`proc_pid_readdir`,
//!   `next_tgid`);
//! - a task's `status` and `stat` show its numbers, its parent's and its
//!   group's there (fs/proc/array.c `task_state` and `do_task_stat`:
//!   `task_tgid_nr_ns`, `task_pid_nr_ns`, `task_ppid_nr_ns`,
//!   `task_pgrp_nr_ns`, `task_session_nr_ns` with the superblock's
//!   namespace, 0 for one outside it; `NStgid` and `NSpid` list the pids
//!   from that namespace inward).
//!
//! Detcore keeps those numbers (`PidNamespaces::procfs_instance_view`, which
//! the mount model records when such an instance is mounted). Where the
//! guest's procfs is not the kernel's (KVM, whose provider exposes no procfs
//! object), a name below the instance is decided as the same name below the
//! run's `/proc`, each task named by its DetTid ([`InstanceSpelling::run`]),
//! and served by what serves the run's `/proc`; what that answers with
//! numbers gets the instance's: the selector links
//! (`Detcore::answer_instance_link`), the root's listing
//! (`Detcore::instance_root_snapshot`), and a task's `status` and `stat`
//! (`Detcore::localized_task_stat`). Any other name below one of the
//! instance's tasks is refused by name, as is a listing where some task's
//! numbers could not be recorded. Where the guest's procfs is the kernel's
//! (ptrace), the kernel's instance numbers its own tasks, and Detcore names
//! a file read through it by the same run spelling (`procfs_alias`).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;

use crate::procfs::task_stat::TaskStat;
use crate::record_or_replay::RecordOrReplay;
use crate::scheduler::pid_namespaces::ProcfsInstanceView;
use crate::tool_local::Detcore;
use crate::types::DetTid;

/// A path below the root of a mount of a recorded procfs instance, found by
/// the instance's mounts in the guest's mount namespace
/// (`procfs_inode::below_procfs_instance`), with the numbers the instance
/// shows.
pub(crate) struct InstanceSpelling {
    /// The instance's raw device, which keys its namespace.
    pub(crate) device: u64,
    /// How the instance numbers its tasks.
    pub(crate) view: ProcfsInstanceView,
    /// The path within procfs, with the instance's numbers (`/self/status`,
    /// `/1/comm`, `/`).
    pub(crate) within: PathBuf,
    /// The reader's pid and tid in the instance's namespace, where it is
    /// visible there.
    pub(crate) reader: Option<(i32, i32)>,
}

impl InstanceSpelling {
    /// The `/proc` spelling of the path, with the instance's numbers: what a
    /// reader whose `/proc` the instance is spells it as.
    pub(crate) fn local(&self) -> PathBuf {
        Path::new("/proc").join(self.within.strip_prefix("/").unwrap_or(&self.within))
    }

    /// The same name below the run's `/proc`, each task the instance names
    /// spelled by its DetTid, the number the run's procfs shows it by
    /// ([`run_within`]). `ENOENT` where the instance names no such task, or
    /// names `self` or `thread-self` for a reader it does not show.
    pub(crate) fn run(&self) -> Result<PathBuf, Errno> {
        run_within(&self.view, &self.within, self.reader.is_some())
    }

    /// Whether the path names one of the instance's tasks, or a name below
    /// one (`/self`, `/1/status`, `/thread-self/fd`), rather than the root
    /// or a system-wide name.
    pub(crate) fn names_task(&self) -> bool {
        normal_components(&self.within)
            .first()
            .is_some_and(|first| is_task_selector(first) || procfs_pid(first).is_some())
    }

    /// Whether the path is the instance's root itself.
    pub(crate) fn is_root(&self) -> bool {
        normal_components(&self.within).is_empty()
    }
}

/// The normal components of `path`.
fn normal_components(path: &Path) -> Vec<&OsStr> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect()
}

/// Whether `name` is `self` or `thread-self`.
fn is_task_selector(name: &OsStr) -> bool {
    matches!(name.as_bytes(), b"self" | b"thread-self")
}

/// Whether `within`, a path within a procfs instance, names a task by `self`
/// or `thread-self`, which every procfs resolves to its reader.
pub(crate) fn selects_the_reader(within: &Path) -> bool {
    normal_components(within)
        .first()
        .is_some_and(|first| is_task_selector(first))
}

/// The pid `name` is as procfs reads a task's name (`name_to_int`,
/// fs/proc/util.c): decimal digits, without a leading zero unless it is `0`
/// itself, below `u32::MAX`. A number no namespace hands out (0, or one past
/// `i32::MAX`) names no task, but is still a pid name.
fn procfs_pid(name: &OsStr) -> Option<u32> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || (bytes.len() > 1 && bytes[0] == b'0')
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(bytes)
        .ok()?
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != u32::MAX)
}

/// The task the view shows as the pid name `pid`, as its DetTid's name.
fn task_name(view: &ProcfsInstanceView, pid: u32) -> Result<String, Errno> {
    let pid = i32::try_from(pid).map_err(|_| Errno::ENOENT)?;
    if pid <= 0 {
        return Err(Errno::ENOENT);
    }
    view.resolve(pid)
        .map(|task| task.as_raw().to_string())
        .ok_or(Errno::ENOENT)
}

/// `within`, a path within a procfs instance whose numbers are `view`'s,
/// spelled below the run's `/proc` with each task the instance names by its
/// DetTid: its first name, a pid name (`proc_pid_lookup`), and a `task/<tid>`
/// name below a task (`proc_task_lookup`). `self` and `thread-self` are kept,
/// which the run's `/proc` resolves to the same reader, where the instance
/// shows the reader (`reader_visible`); `ENOENT` where it does not, and where
/// the instance shows no task of that pid. Every other name is kept: the
/// system-wide names are the same in every instance.
pub(crate) fn run_within(
    view: &ProcfsInstanceView,
    within: &Path,
    reader_visible: bool,
) -> Result<PathBuf, Errno> {
    let parts = normal_components(within);
    let mut run = PathBuf::from("/proc");
    let Some((first, rest)) = parts.split_first() else {
        return Ok(run);
    };
    let task = if is_task_selector(first) {
        if !reader_visible {
            return Err(Errno::ENOENT);
        }
        run.push(first);
        first.as_bytes() == b"self"
    } else if let Some(pid) = procfs_pid(first) {
        run.push(task_name(view, pid)?);
        true
    } else {
        run.push(first);
        false
    };
    let mut rest = rest;
    if task
        && let [tasks, thread, deeper @ ..] = rest
        && tasks.as_bytes() == b"task"
        && let Some(tid) = procfs_pid(thread)
    {
        run.push(tasks);
        run.push(task_name(view, tid)?);
        rest = deeper;
    }
    for part in rest {
        run.push(part);
    }
    Ok(run)
}

/// `stat`, a task's `stat` facts numbered as the run's procfs numbers them
/// (its task `described`, its process `process`), with every number the
/// instance whose numbers are `view`'s shows instead: the task's, its
/// process's, its parent's, its group's and its session's pids in the
/// instance's namespace, 0 for one the namespace does not show
/// (`task_ppid_nr_ns`, `task_pgrp_nr_ns`, `task_session_nr_ns`). `Err` names
/// why it cannot be shown so: a task the namespace does not show, which no
/// name below the instance reaches.
pub(crate) fn localized_task_stat(
    view: &ProcfsInstanceView,
    described: DetTid,
    process: DetTid,
    mut stat: TaskStat,
) -> Result<TaskStat, String> {
    let local = |number: i32| {
        if number <= 0 {
            0
        } else {
            view.localize(DetTid::from_raw(number)).unwrap_or(0)
        }
    };
    stat.pid = view.localize(described).ok_or_else(|| {
        format!("task {described} is not in the PID namespace of the procfs instance it was read through")
    })?;
    stat.facts.process = stat
        .facts
        .process
        .map(|_| view.localize(process).unwrap_or(0));
    stat.ppid = stat.facts.parent.map_or(0, local);
    stat.facts.process_group = local(stat.facts.process_group);
    stat.facts.session = local(stat.facts.session);
    Ok(stat)
}

impl<T: RecordOrReplay> Detcore<T> {
    /// The guest's absolute path `path` in the tool's view of the guest's
    /// mount namespace: below the guest's root there
    /// (`Detcore::guest_root_in_view`). `None` where Detcore cannot tell the
    /// root.
    fn instance_path_in_tool_view<G: Guest<Self>>(
        &self,
        guest: &G,
        path: &Path,
    ) -> Option<PathBuf> {
        match self.guest_root_in_view(guest)? {
            None => Some(path.to_path_buf()),
            Some(root) => Some(root.join(path.strip_prefix("/").ok()?)),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a name below a
    // recorded procfs instance, decided with that instance's numbers.
    /// The name below a recorded procfs instance that the guest's absolute
    /// path `path` (decided through the caller's descriptor links,
    /// `Detcore::decided_path`) reaches, if it reaches one: where Detcore
    /// decides such names ([`Self::decides_instance_names`]), the path is at
    /// or below the root of a mount of an instance this tool process
    /// recorded (`procfs_inode::below_procfs_instance`, by the instance's
    /// mounts in the guest's mount namespace, which the tool shares), and the
    /// registry holds the instance (`tool_global::procfs_instance_view`).
    pub(crate) async fn instance_spelling<G: Guest<Self>>(
        &self,
        guest: &mut G,
        path: &Path,
    ) -> Option<InstanceSpelling> {
        if !Self::decides_instance_names(guest) || !path.is_absolute() {
            return None;
        }
        let tool = self.instance_path_in_tool_view(guest, path)?;
        let (device, within) = crate::procfs_inode::below_procfs_instance(&tool)?;
        let view = crate::tool_global::procfs_instance_view(guest, device).await?;
        let state = guest.thread_state();
        let reader = match (
            state.detpid.and_then(|process| view.localize(process)),
            view.localize(state.dettid),
        ) {
            (Some(pid), Some(tid)) => Some((pid, tid)),
            _ => None,
        };
        Some(InstanceSpelling {
            device,
            view,
            within,
            reader,
        })
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a file the kernel
    // opened through a procfs instance, named by its run spelling.
    /// How Detcore classifies a file the kernel opened through a procfs
    /// instance of a nested PID namespace (where the guest's procfs is the
    /// kernel's, ptrace), on raw device `device`, named `within` within it
    /// (`Detcore::procfs_entry`): as it classifies the same file the kernel
    /// opens below the run's `/proc` ([`run_within`]: its task named by its
    /// DetTid; `ProcfsFile::of_kernel_open`), where that kind reads as its
    /// kernel bytes sanitized (`ProcfsFile::sanitized_through_an_instance`).
    /// The kernel's instance numbers its tasks in its namespace itself, so
    /// those bytes already show the instance's numbers. `None` for an object
    /// on no instance the registry holds, a task the namespace does not show,
    /// and any other kind, which stays refused by name (`procfs_alias`).
    pub(crate) async fn instance_kernel_open<G: Guest<Self>>(
        &self,
        guest: &mut G,
        device: u64,
        within: &Path,
        cpus: u32,
    ) -> Option<crate::procfs::ProcfsFile> {
        if !crate::procfs_inode::noted_procfs_instance(device) {
            return None;
        }
        let view = crate::tool_global::procfs_instance_view(guest, device).await?;
        // The kernel names the object by its pid, never by a selector.
        let run = run_within(&view, within, false).ok()?;
        crate::procfs::ProcfsFile::of_kernel_open(&run, cpus)
            .filter(crate::procfs::ProcfsFile::sanitized_through_an_instance)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-instance): a call that names
    // a recorded procfs instance's root, system-wide names or the reader's
    // own task is served as the run's /proc serves them.
    /// Enter the instance-call gate (`procfs_inode::InstanceCall`) for `call`
    /// where Detcore decides the names below recorded procfs instances
    /// ([`Self::decides_instance_names`]) and a path operand of `call` is at or
    /// below one's mount (`procfs_inode::below_procfs_instance`) and names no
    /// task by its pid there: the instance's root, a system-wide name, or a
    /// name below `self` or `thread-self`, which every procfs spells alike and
    /// resolves to the same objects (the system-wide ones) or to the reader.
    /// Detcore then serves the call as the run's `/proc` serves those names
    /// (a `pivot_root` that made the instance the guest's `/proc` included).
    /// A name below one of the instance's tasks by its pid is left to the
    /// handlers that spell it with the task's DetTid (`handle_openat`,
    /// [`Self::answer_instance_link`]); elsewhere it reaches the backend,
    /// which refuses it by name.
    pub(crate) fn enter_instance_call_for<G: Guest<Self>>(
        &self,
        guest: &G,
        call: &reverie::syscalls::Syscall,
    ) {
        use reverie::syscalls::ReadAddr;
        use reverie::syscalls::SyscallInfo;
        if !crate::procfs_inode::procfs_instances_noted() || !Self::decides_instance_names(guest) {
            return;
        }
        let (sysno, args) = call.into_parts();
        let Some(super::procfs_levels::Lookups::Paths(operands)) =
            super::procfs_levels::looked_up(sysno)
        else {
            return;
        };
        let values = [
            args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
        ];
        let serves = operands.iter().any(|(dirfd, path)| {
            let Some(spelling) =
                reverie::syscalls::PathPtr::from_ptr(values[*path] as *const libc::c_char)
                    .and_then(|address| address.read(&guest.memory()).ok())
            else {
                return false;
            };
            if spelling.as_os_str().is_empty() {
                return false;
            }
            let dirfd = dirfd.map_or(libc::AT_FDCWD, |position| values[position] as i32);
            let Some(observed) = Self::observed_path(guest, dirfd, &spelling)
                .ok()
                .filter(|observed| observed.is_absolute())
            else {
                return false;
            };
            let Some(tool) = self.instance_path_in_tool_view(guest, &observed) else {
                return false;
            };
            crate::procfs_inode::below_procfs_instance(&tool).is_some_and(|(_, within)| {
                normal_components(&within)
                    .first()
                    .is_none_or(|first| is_task_selector(first) || procfs_pid(first).is_none())
            })
        });
        if serves {
            Self::enter_instance_call(guest);
        }
    }

    /// Mark the calling thread's current call as one that serves a name below
    /// a recorded procfs instance as the run's `/proc` serves it
    /// (`procfs_inode::InstanceCall`, `Detcore::proc_is_run_procfs`).
    pub(crate) fn enter_instance_call<G: Guest<Self>>(guest: &G) {
        guest.thread_state().procfs_instance_call.enter();
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-instance): the links below
    // a recorded procfs instance, answered with its numbers.
    /// Answer a `readlink` of `path` from `dirfd` where it names a link below
    /// a recorded procfs instance ([`Self::instance_spelling`]),
    /// as the run's `/proc` answers the same link for a reader with the
    /// reader's numbers in the instance's namespace
    /// (`syscalls::namespace::decided_procfs_link` of the instance's own
    /// spelling): `self` is the reader's pid there and `thread-self` its
    /// `<pid>/task/<tid>`, ENOENT for a reader the namespace does not show
    /// (`proc_self_get_link`); `mounts` and `net` name `self/mounts` and
    /// `self/net`; the reader's own task directories are no links (EINVAL).
    /// Any other link below one of the instance's tasks is refused by name.
    /// `None` for a path below no instance, and for the instance's root and
    /// its system-wide names, which the run's answers decide
    /// (`Detcore::answer_system_directory_link`, the provider's EINVAL).
    pub(crate) async fn answer_instance_link<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        dirfd: i32,
        path: &Path,
        buffer: Option<AddrMut<'_, libc::c_char>>,
        buffer_len: usize,
    ) -> Option<Result<i64, Error>> {
        if !Self::decides_instance_names(guest) || path.as_os_str().is_empty() {
            return None;
        }
        // The absolute spelling, below a placeholder's directory for a name
        // relative to one, and through the caller's descriptor links to
        // placeholders, as Linux's walk resolves them.
        Self::prepare_guest_cwd(guest, dirfd, path).await;
        let spelled = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match Self::spelling_below_placeholder(guest, dirfd, path) {
                Some(spelled) => spelled,
                None => Self::observed_path(guest, dirfd, path)
                    .ok()
                    .filter(|observed| observed.is_absolute())?,
            }
        };
        let decided = Self::decided_path(guest, &spelled).map_or(spelled, |(decided, _)| decided);
        let decided = decided.as_path();
        let spelling = self.instance_spelling(guest, decided).await?;
        if !spelling.names_task() {
            return None;
        }
        let local = spelling.local();
        let Some((pid, tid)) = spelling.reader else {
            // `self` and `thread-self` name nothing for a reader the
            // namespace does not show; a pid name it shows is decided below.
            if normal_components(&spelling.within)
                .first()
                .is_some_and(|first| is_task_selector(first))
            {
                return Some(Err(Errno::ENOENT.into()));
            }
            return Some(
                self.refuse_instance_name(guest, sysno, decided, "a link")
                    .await,
            );
        };
        // The caller's own descriptor link by `self` or `thread-self`
        // (`self/fd/N`) names the same descriptor through every procfs: it is
        // answered as the run's `/proc` answers it, for this call.
        if selects_the_reader(&spelling.within)
            && crate::syscalls::namespace::own_descriptor_link(&local, Some((pid, tid))).is_some()
        {
            Self::enter_instance_call(guest);
            return None;
        }
        let decided_link =
            crate::syscalls::namespace::decided_procfs_link(local.as_os_str().as_bytes(), pid, tid);
        let size = match crate::syscalls::namespace::readlink_size(buffer_len) {
            Ok(size) => size,
            Err(errno) => return Some(Err(errno.into())),
        };
        match decided_link {
            Some(crate::syscalls::namespace::DecidedLink::Target(target)) => {
                let copied = target.len().min(size);
                let Some(address) = buffer else {
                    return Some(Err(Errno::EFAULT.into()));
                };
                Some(
                    guest
                        .memory()
                        .write_exact(address.cast::<u8>(), &target[..copied])
                        .map(|()| copied as i64)
                        .map_err(|_| Errno::EFAULT.into()),
                )
            }
            Some(crate::syscalls::namespace::DecidedLink::Followed(errno)) => {
                Some(Err(errno.into()))
            }
            _ => Some(
                self.refuse_instance_name(guest, sysno, decided, "a link")
                    .await,
            ),
        }
    }

    /// The named refusal of `sysno` of `what` (a link, a directory, a file)
    /// at `path`, below one of the tasks of a recorded procfs instance, which
    /// Detcore does not serve with the instance's numbers (ARCHITECTURE.md
    /// rule 6): a fail-closed run stops; one that allows unsupported
    /// operations gets EACCES, procfs's answer to a reader it denies.
    pub(crate) async fn refuse_instance_name<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        path: &Path,
        what: &str,
    ) -> Result<i64, Error> {
        let reason = format!(
            "{sysno}(\"{}\"): {what} below a task directory of a procfs instance a task in a \
             nested PID namespace mounted, which shows that namespace's numbers: Detcore serves \
             the instance's root, its listing, its system-wide names, the selector links and a \
             task's status, stat and the other files it renders, and not this yet",
            path.display()
        );
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {}] {reason}", guest.thread_state().dettid),
        );
        match self
            .refuse_unserviceable_operation_because(guest, sysno, Errno::EACCES, &reason)
            .await
        {
            Ok(_) => Err(Errno::EACCES.into()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: i32) -> DetTid {
        DetTid::from_raw(n)
    }

    /// The namespace of init 6 (container pid 6), with 7 as its 2.
    fn view() -> ProcfsInstanceView {
        ProcfsInstanceView {
            namespace: Some(t(6)),
            members: vec![(t(6), vec![1]), (t(7), vec![2])],
            untranslatable: false,
        }
    }

    fn run(within: &str, visible: bool) -> Result<String, Errno> {
        run_within(&view(), Path::new(within), visible).map(|path| path.display().to_string())
    }

    /// A name below the instance is the same name below the run's `/proc`,
    /// each task it names spelled by its DetTid: a pid name and a `task/<tid>`
    /// name below a task; `self` and `thread-self` are kept for a reader the
    /// instance shows; a system-wide name is kept.
    #[test]
    fn an_instance_name_is_the_run_name_of_its_task() {
        assert_eq!(run("/", true), Ok("/proc".into()));
        assert_eq!(run("/1/status", true), Ok("/proc/6/status".into()));
        assert_eq!(run("/2", false), Ok("/proc/7".into()));
        assert_eq!(
            run("/1/task/2/stat", true),
            Ok("/proc/6/task/7/stat".into())
        );
        assert_eq!(run("/self/task/2", true), Ok("/proc/self/task/7".into()));
        assert_eq!(run("/self/status", true), Ok("/proc/self/status".into()));
        assert_eq!(run("/thread-self", true), Ok("/proc/thread-self".into()));
        assert_eq!(
            run("/sys/kernel/hostname", false),
            Ok("/proc/sys/kernel/hostname".into())
        );
        // A number below `task` names a thread only below a task.
        assert_eq!(run("/sys/task/2", true), Ok("/proc/sys/task/2".into()));
        // A file name below a task is no task.
        assert_eq!(run("/1/fd/2", true), Ok("/proc/6/fd/2".into()));
    }

    /// A pid the instance's namespace has no task of, a name with a leading
    /// zero (which procfs reads as no pid), and a selector for a reader the
    /// namespace does not show name nothing: ENOENT.
    #[test]
    fn an_instance_name_of_no_task_is_enoent() {
        assert_eq!(run("/3", true), Err(Errno::ENOENT));
        assert_eq!(run("/0", true), Err(Errno::ENOENT));
        assert_eq!(run("/1/task/9", true), Err(Errno::ENOENT));
        assert_eq!(run("/self", false), Err(Errno::ENOENT));
        assert_eq!(run("/thread-self/status", false), Err(Errno::ENOENT));
        // `01` is no pid name, so a system-wide name the level decides.
        assert_eq!(run("/01", true), Ok("/proc/01".into()));
    }

    /// A task's `stat` facts read through the instance show the task's, its
    /// process's, its parent's, its group's and its session's numbers in the
    /// instance's namespace, 0 for one outside it.
    #[test]
    fn a_task_stat_read_through_an_instance_shows_its_numbers() {
        use crate::procfs::task_stat::TaskComm;
        use crate::procfs::task_stat::TaskCpuTimes;
        use crate::procfs::task_stat::TaskStatFacts;
        let stat = TaskStat {
            pid: 7,
            comm: TaskComm::new(b"sh"),
            facts: TaskStatFacts {
                process: Some(7),
                parent: Some(6),
                process_group: 6,
                session: 3,
                ..TaskStatFacts::default()
            },
            reader_is_task: false,
            ppid: 6,
            rsslim: crate::procfs::task_stat::RLIM_INFINITY,
            processor: 0,
            cpu: TaskCpuTimes::default(),
            permitted: true,
        };
        let local = localized_task_stat(&view(), t(7), t(7), stat).unwrap();
        assert_eq!(
            (
                local.pid,
                local.facts.process,
                local.ppid,
                local.facts.process_group,
                local.facts.session
            ),
            (2, Some(2), 1, 1, 0)
        );
        let init = TaskStat {
            pid: 6,
            facts: TaskStatFacts {
                process: Some(6),
                parent: Some(5),
                ..stat.facts
            },
            ..stat
        };
        let local = localized_task_stat(&view(), t(6), t(6), init).unwrap();
        assert_eq!((local.pid, local.ppid), (1, 0));
        assert!(localized_task_stat(&view(), t(5), t(5), init).is_err());
    }
}
