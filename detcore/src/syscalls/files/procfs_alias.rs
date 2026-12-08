/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A procfs the guest mounts or binds somewhere other than its `/proc`
//! (`mount -t proc proc DIR`, `mount --bind /proc DIR`) shows the same
//! kernel objects as `/proc`, but Detcore presents `/proc` by its spellings:
//! the files it renders or sanitizes, and the links it answers (a task's
//! descriptor and namespace links), are recognized through `/proc` and its
//! aliases (`/proc/self`, `/dev/fd`, a descriptor of a `/proc` directory). A
//! file or link reached through such another mount would pass from the
//! kernel as the host has it: a task's status and counters, the uptime, the
//! host's pipe and namespace inode numbers. Until Detcore presents every
//! procfs mount as it presents `/proc`, such a read is refused by name,
//! decided by the object and the mount it was reached through
//! (`procfs_inode::procfs_alias`), not by its spelling, so a procfs mounted
//! for a container and then made its `/proc` by `chroot` or `pivot_root` reads
//! as `/proc`.
//!
//! What the other mount still answers, as `/proc` would: directory listings
//! and metadata (`getdents`, `stat`), which Detcore decides by the object, and
//! the files and links it would not change through `/proc` either, read
//! from the kernel as they are there. The kinds Detcore classifies by the
//! object (`ProcfsFile::may_be_named_by_provenance`, such as the UTS names)
//! are served as through `/proc`.

use std::os::fd::RawFd;
use std::path::Component;
use std::path::Path;

use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Errno;
use reverie::syscalls::PathPtr;
use reverie::syscalls::Sysno;

use super::StatTarget;
use crate::procfs_inode;
use crate::procfs_inode::ProcfsAlias;
use crate::record_or_replay::RecordOrReplay;
use crate::stat::DetStat;
use crate::tool_local::Detcore;

/// The errno a run that allows unsupported operations gives a refused read
/// through another procfs mount: Linux's answer to a reader procfs denies
/// (`hidepid`, `ptrace_may_access`).
const REFUSED_ERRNO: Errno = Errno::EACCES;

/// [`REFUSED_ERRNO`] as the refusals name it.
const REFUSED_ERRNO_NAME: &str = "EACCES";

/// Whether `within`, a path within procfs, is a link inside a task's
/// directory (`/<pid>/fd/<n>`, `/<pid>/ns/<name>`, `/<pid>/exe`,
/// `/<pid>/task/<tid>/...`), whose target Detcore answers for `/proc`
/// spellings. The links at procfs's root (`self`, `thread-self`, `mounts`,
/// `net`) name a task number or a fixed path, the same through every procfs
/// mount of the reader's PID namespace.
pub(super) fn is_task_link(within: &Path) -> bool {
    let mut parts = within.components().filter_map(|component| match component {
        Component::Normal(part) => Some(part),
        _ => None,
    });
    let Some(task) = parts.next().and_then(|part| part.to_str()) else {
        return false;
    };
    !task.is_empty() && task.bytes().all(|byte| byte.is_ascii_digit()) && parts.next().is_some()
}

/// Whether `spelled`, an absolute `/proc` spelling, walks on through a task's
/// `root` or `cwd` link, or one of its descriptor or `map_files` links
/// (`/proc/<task>/root/...`, `/proc/self/fd/<n>/...`, also below
/// `task/<tid>`), into a tree where another procfs mount can be: such a
/// spelling names no link of `/proc` itself, so the object decides it.
pub(super) fn walks_through_a_task_link(spelled: &Path) -> bool {
    let parts: Vec<&str> = spelled
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let is_task = |part: &str| {
        matches!(part, "self" | "thread-self")
            || (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    let mut rest = match parts.as_slice() {
        ["proc", task, rest @ ..] if is_task(task) => rest,
        _ => return false,
    };
    if let ["task", thread, deeper @ ..] = rest
        && is_task(thread)
    {
        rest = deeper;
    }
    matches!(
        rest,
        ["root" | "cwd", _, ..] | ["fd" | "map_files", _, _, ..]
    )
}

/// The reason a `kind` (`file` or `link`) reached at `spelled` through the
/// procfs mount `alias` is refused.
fn refusal_reason(sysno: Sysno, spelled: &Path, kind: &str, alias: &ProcfsAlias) -> String {
    format!(
        "{sysno}(\"{}\"): Hermit does not present a procfs {kind} reached outside /proc yet: \
         it is {} of the procfs mounted at {}, which Detcore would pass from the kernel \
         as the host has it (named refusal; with --allow-unsupported-syscalls the guest \
         receives {REFUSED_ERRNO_NAME})",
        spelled.display(),
        alias.within.display(),
        alias.mount_point.display(),
    )
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Whether Detcore can tell, for the calling thread, which procfs mount
    /// an object was reached through: as for naming procfs entries
    /// (`Detcore::name_procfs_entry`), not under record and replay, which
    /// reproduces the recording instead, only where guest thread IDs name
    /// host tasks and the tool reads the guest's descriptor links, and only
    /// with sequentialized threads, so that nothing changes what a descriptor
    /// or path leads to between the steps.
    fn tells_procfs_mounts<G: Guest<Self>>(&self, guest: &G) -> bool {
        !self.cfg.recordreplay_modes
            && guest.config().sequentialize_threads
            && procfs_inode::guest_tids_name_host_tasks(
                &self.cfg.backend,
                guest.thread_state().physical_tid,
            )
            && procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend)
    }

    /// The procfs mount other than the thread's `/proc` that the object of
    /// `target`, inode `stat.inode` on `stat.dev`, was reached through, if it
    /// was (`procfs_inode::procfs_alias`), or the reason Detcore cannot tell.
    async fn procfs_alias_of<G: Guest<Self>>(
        guest: &mut G,
        stat: &DetStat,
        target: StatTarget<'_>,
    ) -> Result<Option<ProcfsAlias>, String> {
        let tid = guest.tid().as_raw();
        let (device, inode) = (stat.dev, stat.inode);
        procfs_inode::preserving_errno(Self::with_object_link(guest, target, |link| {
            procfs_inode::procfs_alias(tid, link, device, inode)
        }))
        .await
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-alias): a procfs file
    // reached through another procfs mount is refused by name.
    /// The refusal of the open that made descriptor `fd`, spelled `spelled`,
    /// of a procfs file Detcore would render or sanitize as `named` (its path
    /// within procfs under `/proc`) but which neither its spelling nor its
    /// link classified: if it was reached through a procfs mount other than
    /// the thread's `/proc`, or Detcore cannot tell which mount it was
    /// reached through, the reason it is refused. `None` for a file of the
    /// thread's own `/proc`, which keeps the kernel's bytes as before.
    pub(super) async fn procfs_alias_open_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
        stat: &DetStat,
        spelled: &Path,
        named: &Path,
    ) -> Option<String> {
        if !self.tells_procfs_mounts(guest) {
            return None;
        }
        match Self::procfs_alias_of(guest, stat, StatTarget::Descriptor(fd)).await {
            Ok(None) => None,
            Ok(Some(alias)) => Some(refusal_reason(Sysno::openat, spelled, "file", &alias)),
            Err(why) => Some(format!(
                "openat(\"{}\"): Hermit does not present a procfs file it cannot place in a \
                 procfs mount yet: it is {} within procfs, and {why} (named refusal; with \
                 --allow-unsupported-syscalls the guest receives {REFUSED_ERRNO_NAME})",
                spelled.display(),
                named.display(),
            )),
        }
    }

    /// Report `reason` and refuse the call `sysno` by the unsupported
    /// operation policy: a fail-closed run stops; one that allows unsupported
    /// operations gets [`REFUSED_ERRNO`].
    pub(super) async fn refuse_procfs_alias<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        reason: &str,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {reason}"),
        );
        match self
            .refuse_unserviceable_operation_because(guest, sysno, REFUSED_ERRNO, reason)
            .await
        {
            Ok(_) => Err(REFUSED_ERRNO.into()),
            Err(error) => Err(error),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-alias): a task's link read
    // through another procfs mount is refused by name.
    /// Refuse a `readlink` (`sysno`) of `path` from `dirfd` that reads a link
    /// inside a task's directory ([`is_task_link`]: its descriptor,
    /// namespace and executable links, whose targets Detcore answers for
    /// `/proc` spellings) through a procfs mount other than the thread's
    /// `/proc`, before the kernel reads it. `None`, and nothing is asked of
    /// the kernel, for a `/proc` spelling that names a link of `/proc` itself
    /// ([`walks_through_a_task_link`] is false), which Detcore's handlers
    /// answer; `None` too for any other path that is not such a link, which
    /// the call then reads as before. The link is identified by one injected
    /// `lstat` and, for a procfs link, an `O_PATH` open of it.
    pub(crate) async fn refuse_procfs_alias_link<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        dirfd: RawFd,
        path_ptr: Option<PathPtr<'_>>,
        path: &Path,
    ) -> Option<Result<i64, Error>> {
        let path_ptr = path_ptr?;
        if path.as_os_str().is_empty() || !self.tells_procfs_mounts(guest) {
            return None;
        }
        let spelled = Self::observed_path(guest, dirfd, path)
            .ok()
            .filter(|observed| observed.is_absolute())
            .unwrap_or_else(|| path.to_path_buf());
        if spelled.starts_with("/proc") && !walks_through_a_task_link(&spelled) {
            return None;
        }
        let stat = Self::inject_lstatat(guest, dirfd, path_ptr, [Some(path_ptr), None])
            .await
            .ok()
            .map(DetStat::from)?;
        if stat.mode & libc::S_IFMT != libc::S_IFLNK
            || !procfs_inode::may_be_procfs(stat.dev, stat.blksize)
        {
            return None;
        }
        let target = StatTarget::Path {
            dirfd,
            path: Some(path_ptr),
            follow: false,
        };
        let reason = match Self::procfs_alias_of(guest, &stat, target).await {
            Ok(Some(alias)) if is_task_link(&alias.within) => {
                refusal_reason(sysno, &spelled, "link", &alias)
            }
            Ok(_) => return None,
            Err(why) => format!(
                "{sysno}(\"{}\"): Hermit does not present a procfs link it cannot place in a \
                 procfs mount yet: {why} (named refusal; with --allow-unsupported-syscalls the \
                 guest receives {REFUSED_ERRNO_NAME})",
                spelled.display(),
            ),
        };
        Some(self.refuse_procfs_alias(guest, sysno, &reason).await)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::is_task_link;
    use super::walks_through_a_task_link;

    /// A task directory's links are the ones Detcore answers for `/proc`
    /// spellings; the links at procfs's root and the root itself are not.
    #[test]
    fn task_links_are_the_links_inside_a_task_directory() {
        for within in [
            "/11/fd/1",
            "/11/ns/pid",
            "/11/exe",
            "/11/cwd",
            "/11/task/12/fd/0",
            "11/root",
        ] {
            assert!(is_task_link(Path::new(within)), "{within}");
        }
        for within in [
            "/self",
            "/thread-self",
            "/mounts",
            "/net",
            "/11",
            "/",
            "",
            "/sys/x/y",
        ] {
            assert!(!is_task_link(Path::new(within)), "{within}");
        }
    }

    /// A `/proc` spelling that walks on through a task's root, working
    /// directory, descriptor or `map_files` link leaves `/proc`; one that
    /// ends at such a link, or names a file of `/proc`, does not.
    #[test]
    fn a_proc_spelling_through_a_task_link_leaves_proc() {
        for spelled in [
            "/proc/1/root/tmp/np/self/fd/1",
            "/proc/self/cwd/self/fd/1",
            "/proc/thread-self/root/x",
            "/proc/self/fd/3/self/ns/pid",
            "/proc/12/task/13/root/tmp/np/self/exe",
            "/proc/self/map_files/400000-401000/x",
        ] {
            assert!(walks_through_a_task_link(Path::new(spelled)), "{spelled}");
        }
        for spelled in [
            "/proc/self/fd/1",
            "/proc/self/root",
            "/proc/1/cwd",
            "/proc/self/ns/pid",
            "/proc/12/task/13/fd/4",
            "/proc/self",
            "/proc/sys/kernel/hostname",
            "/proc/self/map_files/400000-401000",
            "/tmp/np/self/fd/1",
        ] {
            assert!(!walks_through_a_task_link(Path::new(spelled)), "{spelled}");
        }
    }
}
