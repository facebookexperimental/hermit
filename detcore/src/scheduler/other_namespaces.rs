/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The UTS, IPC, cgroup and network namespaces each guest task lives in, the
//! PID namespace `unshare(CLONE_NEWPID)` made for a task's children, and the
//! identity Detcore shows for every namespace it records.
//!
//! Linux keeps a task's namespaces in its `nsproxy`, per task, not per
//! process: a new task shares its creator's unless its `clone` asks for a new
//! one of a kind (`copy_namespaces`), and `unshare` replaces the calling
//! task's own (`unshare_nsproxy_namespaces`). The kernel beneath the backend
//! holds the real namespaces (the guest's own call performs each change);
//! this record keeps which task is in which, in Detcore's own numbering, so
//! that what the guest sees of them is Detcore's and deterministic.
//!
//! **Identities.** Every namespace the record knows has a number: 0 for the
//! container's own (the run's initial namespace of that kind), and for each
//! namespace a guest makes, the next number of one run-wide sequence, in
//! creation order, never reused. A namespace link shows it as Linux shows a
//! namespace's inode (`ns_get_name`, fs/nsfs.c), as the numbers a kernel that
//! had made no other namespace would hand out (`proc_alloc_inum` counts from
//! `PROC_DYNAMIC_FIRST`, 0xF0000000): the container's network and mount
//! namespaces show its first two, the user, UTS, IPC and PID namespaces
//! Hermit's container makes the next four, in the order its setup makes them
//! ([`NamespaceKind::initial_inode`]), and a guest-made one gets
//! [`NAMESPACE_INODE_BASE`] plus its number. A namespace the container shares
//! with the initial ones (cgroup, and time, `syscalls::namespace`) keeps the
//! initial one's fixed `PROC_*_INIT_INO`. No host inode number reaches the
//! guest.
//!
//! **PID namespaces.** A nested PID namespace is named by its init's DetPid,
//! as in [`super::pid_namespaces`]. `unshare(CLONE_NEWPID)` does not move its
//! caller: it makes a namespace for the caller's children, whose first child
//! is its init, pid 1 there (`copy_pid_ns`, `alloc_pid`, kernel/pid.c), and
//! whose later children join it. Until that first child exists the namespace
//! has no init (Linux gives its `pid_for_children` link no target,
//! `pidns_for_children_get`), so the record holds it as unborn and binds it
//! to its init in the creator's clone turn ([`OtherNamespaces::children_of`],
//! [`OtherNamespaces::bind_init`]).
//!
//! **Host names.** A UTS namespace starts with its creator's host and domain
//! names (`clone_uts_ns`); `sethostname` and `setdomainname` change the
//! caller's. The record keeps each namespace's names and owner
//! ([`UtsNamespace`]); the container's names are the ones its setup gives it
//! ([`initial_hostname`]). The UTS namespace is Detcore's alone: no guest
//! call changes the kernel's (`syscalls::unshare_namespaces`).
//!
//! **Network namespaces.** Each task lives in one network namespace (Linux's
//! `nsproxy->net_ns`, per task), and each socket in the one its creator lived
//! in when it was made, for its whole life (`sock_net`). The record keeps the
//! task side; the socket side travels with the socket's open file description
//! as a [`NetNamespace`] (`fd::DetFd::net_namespace`). Besides its number, a
//! network namespace has the cookie `SO_NETNS_COOKIE` reports: Linux numbers
//! network namespaces alone, from one counter, in creation order
//! (`preinit_net`, net/core/net_namespace.c), and the container's shows 1, so
//! the n-th network namespace a guest makes shows `1 + n`.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Serialize;

use crate::types::DetPid;
use crate::types::DetTid;

/// The inode number a guest-made namespace numbered `n` shows is this plus
/// `n` (module documentation): 4026531845 is the container's PID
/// namespace's, the last of the numbers the container's own namespaces show
/// ([`NamespaceKind::initial_inode`]).
pub const NAMESPACE_INODE_BASE: u64 = 4_026_531_845;

/// A namespace kind this record tracks, in the order Linux makes them in one
/// call: the user namespace first (`unshare_userns`, `copy_creds`), then
/// `create_new_namespaces`' order for the rest (uts, ipc, pid, cgroup, net).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub enum NamespaceKind {
    /// `CLONE_NEWUSER`.
    User,
    /// `CLONE_NEWUTS`.
    Uts,
    /// `CLONE_NEWIPC`.
    Ipc,
    /// `CLONE_NEWPID`.
    Pid,
    /// `CLONE_NEWCGROUP`.
    Cgroup,
    /// `CLONE_NEWNET`.
    Net,
}

impl NamespaceKind {
    /// The kinds a `CLONE_NEW*` mask asks for, in creation order.
    pub fn of_flags(flags: u64) -> Vec<NamespaceKind> {
        [
            (libc::CLONE_NEWUSER, NamespaceKind::User),
            (libc::CLONE_NEWUTS, NamespaceKind::Uts),
            (libc::CLONE_NEWIPC, NamespaceKind::Ipc),
            (libc::CLONE_NEWPID, NamespaceKind::Pid),
            (libc::CLONE_NEWCGROUP, NamespaceKind::Cgroup),
            (libc::CLONE_NEWNET, NamespaceKind::Net),
        ]
        .into_iter()
        .filter(|(flag, _)| flags & *flag as u64 != 0)
        .map(|(_, kind)| kind)
        .collect()
    }

    /// The name Linux gives the kind's links (`proc_ns_operations::name`).
    pub fn link_name(self) -> &'static str {
        match self {
            NamespaceKind::User => "user",
            NamespaceKind::Uts => "uts",
            NamespaceKind::Ipc => "ipc",
            NamespaceKind::Pid => "pid",
            NamespaceKind::Cgroup => "cgroup",
            NamespaceKind::Net => "net",
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-nsnumbers): the container's
    // namespaces show dynamic numbers.
    /// The inode number the container's own namespace of this kind shows. A
    /// namespace Hermit's container makes (its user, UTS, IPC and PID ones,
    /// `GUEST_NAMESPACES` and the setup's user and UTS namespaces in
    /// hermit-cli) shows a number from Linux's dynamic range: the one a
    /// kernel that had made only the initial namespaces would hand it as the
    /// container's setup makes them, the user namespace first
    /// (`unshare_userns`), then UTS, IPC and PID (`create_new_namespaces`),
    /// after the network and mount namespaces' 4026531840 and 4026531841.
    /// Never a fixed `PROC_*_INIT_INO` (include/linux/proc_ns.h): Linux shows
    /// those only in the initial namespaces, and a program that compares one
    /// takes the guest for a task of them (crun 1.29.1 stats
    /// `/proc/self/ns/user` and compares `st_ino` with `PROC_USER_INIT_INO`,
    /// 0xEFFFFFFD, to decide whether it may make device nodes). The cgroup
    /// namespace, which the container does not make, keeps the initial one's
    /// fixed number, and the network namespace the first dynamic number
    /// Detcore always showed for it.
    pub fn initial_inode(self) -> u64 {
        match self {
            NamespaceKind::User => 4_026_531_842,
            NamespaceKind::Uts => 4_026_531_843,
            NamespaceKind::Ipc => 4_026_531_844,
            NamespaceKind::Pid => 4_026_531_845,
            NamespaceKind::Cgroup => 4_026_531_835,
            NamespaceKind::Net => 4_026_531_840,
        }
    }

    /// The inode number of this kind's namespace numbered `id` (module
    /// documentation).
    pub fn inode(self, id: u32) -> u64 {
        if id == 0 {
            self.initial_inode()
        } else {
            NAMESPACE_INODE_BASE + u64::from(id)
        }
    }

    /// The `CLONE_NEW*` flag of this kind, the `nstype` `setns` names it by
    /// (`proc_ns_operations::type`).
    pub fn clone_flag(self) -> u64 {
        (match self {
            NamespaceKind::User => libc::CLONE_NEWUSER,
            NamespaceKind::Uts => libc::CLONE_NEWUTS,
            NamespaceKind::Ipc => libc::CLONE_NEWIPC,
            NamespaceKind::Pid => libc::CLONE_NEWPID,
            NamespaceKind::Cgroup => libc::CLONE_NEWCGROUP,
            NamespaceKind::Net => libc::CLONE_NEWNET,
        }) as u64
    }
}

/// The schedule's answer to Linux's `check_unshare_flags` for the flags of
/// an `unshare` that unshare no namespace's sharing
/// (`Scheduler::unshare_task_check`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnshareTaskCheck {
    /// Nothing in the record makes Linux refuse the mask.
    Admit,
    /// Linux answers `EINVAL`: the caller's thread group is not empty.
    Einval,
    /// The record cannot decide; a refusal by name, for this reason.
    Refuse(String),
}

/// The namespace an nsfs file names, which a guest opened by one of its
/// task's namespace links (`/proc/<pid>/ns/<name>`, `ns_get_path`): read
/// from the record as that link showed it at the open, and kept with the
/// file's open file description (`fd::DetFd::nsfs_target`) for `setns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NsfsTarget {
    /// A namespace of a kind the record numbers (`pid_for_children` names
    /// a PID namespace, as Linux's file does), by its number.
    Recorded(NamespaceKind, u32),
    /// A mount namespace (`ns/mnt`), which the mount model keeps.
    Mount,
    /// A time namespace (`ns/time`, `ns/time_for_children`).
    Time,
}

impl NsfsTarget {
    /// The `CLONE_NEW*` flag of the namespace's kind (`CLONE_NEWNS` for a
    /// mount namespace, `CLONE_NEWTIME` for a time namespace).
    pub fn clone_flag(self) -> u64 {
        match self {
            NsfsTarget::Recorded(kind, _) => kind.clone_flag(),
            NsfsTarget::Mount => libc::CLONE_NEWNS as u64,
            NsfsTarget::Time => libc::CLONE_NEWTIME as u64,
        }
    }

    /// The target of the link `name` of a task whose links are `links`
    /// (`NamespaceLinks::target`'s names, and `mnt`, `time` and
    /// `time_for_children`), or `None` for a name that is no namespace link,
    /// or a `pid_for_children` link with no target.
    pub fn of_link(links: &NamespaceLinks, name: &str) -> Option<NsfsTarget> {
        let recorded = |kind, id| Some(NsfsTarget::Recorded(kind, id));
        match name {
            "user" => recorded(NamespaceKind::User, links.user),
            "uts" => recorded(NamespaceKind::Uts, links.uts),
            "ipc" => recorded(NamespaceKind::Ipc, links.ipc),
            "pid" => recorded(NamespaceKind::Pid, links.pid),
            "pid_for_children" => links
                .pid_for_children
                .map(|id| NsfsTarget::Recorded(NamespaceKind::Pid, id)),
            "cgroup" => recorded(NamespaceKind::Cgroup, links.cgroup),
            "net" => recorded(NamespaceKind::Net, links.net),
            "mnt" => Some(NsfsTarget::Mount),
            "time" | "time_for_children" => Some(NsfsTarget::Time),
            _ => None,
        }
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(nested-containers-nslinks): NS_GET_PARENT and
// NS_GET_USERNS answered from the record.
/// The namespace an `NS_GET_*` ioctl asks of an nsfs file (`ns_ioctl`,
/// fs/nsfs.c).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NsfsRelation {
    /// `NS_GET_USERNS`: the user namespace that owns it (`ns_get_owner`
    /// with the kind's `owner`; a user namespace's is its parent,
    /// `userns_owner`).
    Owner,
    /// `NS_GET_PARENT`: its parent (`ns->ops->get_parent`), which only a
    /// PID namespace (`pidns_get_parent`) and a user namespace
    /// (`ns_get_owner`) have.
    Parent,
}

/// The record's answer to an `NS_GET_*` ioctl on an nsfs file whose
/// namespace it numbers (`ThreadTree::nsfs_related`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NsfsRelated {
    /// The namespace asked for, which the caller may see: the descriptor the
    /// call makes (`open_related_ns`) names it.
    Namespace(NsfsTarget),
    /// Linux's error: `EINVAL` for a kind with no parent, `EPERM` for a
    /// namespace outside the caller's (above its own user or PID namespace,
    /// or in another branch).
    Errno(i32),
    /// The record does not know the namespace asked for, for this reason.
    Unknown(String),
}

/// The namespace `unshare(CLONE_NEWPID)` made for a task's children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildrenPidNamespace {
    /// Its number.
    pub id: u32,
    /// Its init, once the task's first child after the unshare exists.
    pub init: Option<DetPid>,
}

/// A network namespace guests made, as a socket or a task names it: its
/// number in the record and the cookie `SO_NETNS_COOKIE` reports (module
/// documentation). The container's own is named by its absence (`None`
/// wherever an `Option<NetNamespace>` is kept), which shows cookie
/// [`RUN_NETNS_COOKIE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetNamespace {
    /// Its number.
    pub id: u32,
    /// Its cookie.
    pub cookie: u64,
}

/// The cookie the container's network namespace shows: Linux's first
/// network namespace's (`preinit_net` counts from 1).
pub const RUN_NETNS_COOKIE: u64 = 1;

/// What a task's own state knows of its network namespace, so that a task in
/// the container's asks nothing of the record (`ThreadState::net_namespace`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskNetNamespace {
    /// The container's, where every task lives until a guest makes a network
    /// namespace and enters it.
    #[default]
    Container,
    /// This one, which a guest made.
    Guest(NetNamespace),
    /// Not known here (a task made with `CLONE_NEWNET`, or by one that did
    /// not know its own): the record knows (`tool_global::own_net_namespace`).
    AskRecord,
}

impl TaskNetNamespace {
    /// The view a task made by a task with this view and clone `flags`
    /// starts with: its creator's, unless the clone makes it a network
    /// namespace of its own, whose number the creator's turn hands out.
    pub fn for_child(self, flags: u64) -> Self {
        if flags & libc::CLONE_NEWNET as u64 != 0 {
            TaskNetNamespace::AskRecord
        } else {
            self
        }
    }
}

/// The namespaces of one task that this record keeps. Every field is 0 (the
/// container's) or `None` for a task that has made or entered none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNamespaces {
    /// Its UTS namespace.
    pub uts: u32,
    /// Its IPC namespace.
    pub ipc: u32,
    /// Its cgroup namespace.
    pub cgroup: u32,
    /// Its network namespace.
    pub net: u32,
    /// The PID namespace for its children, where an `unshare(CLONE_NEWPID)`
    /// made it differ from the task's own.
    pub pid_for_children: Option<ChildrenPidNamespace>,
}

/// Where a new process's PID namespace comes from, for its creator's clone
/// turn ([`OtherNamespaces::children_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildPidNamespace {
    /// The creator's own namespace, or a new one of the clone's own
    /// (`CLONE_NEWPID`): as before any unshare.
    Creators,
    /// The namespace the creator's `unshare(CLONE_NEWPID)` made, still
    /// without an init: the new process is its init.
    InitOf(u32),
    /// An existing namespace, whose init is this: the one the creator's
    /// unshare made, or one its `setns(CLONE_NEWPID)` entered, at any depth
    /// below the creator's own (`OtherNamespaces::set_pid_for_children`).
    Joins(DetPid),
}

/// A UTS namespace the record keeps: its host and domain names, where a
/// guest set them (in it, or in the namespace it was copied from when it was
/// made, `clone_uts_ns`), and the user namespace that owns it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UtsNamespace {
    /// Set by `sethostname`, if it was; otherwise the container's.
    pub hostname: Option<Vec<u8>>,
    /// Set by `setdomainname`, if it was; otherwise the container's.
    pub domainname: Option<Vec<u8>>,
    /// The chain of the user namespace that owns it, as the record of user
    /// namespaces names them, outermost first; empty for the container's
    /// (`UserNamespaces::chain_of`).
    pub owner: Vec<u64>,
}

/// The container's host name, which every UTS namespace has until a guest
/// sets one (`hermit-cli`'s container setup sets it; without a UTS
/// namespace, Detcore's `uname` shows it).
pub fn initial_hostname() -> &'static [u8] {
    crate::consts::DEFAULT_HOSTNAME.as_bytes()
}

/// The container's domain name: the host name's last dotted component, as
/// the container's setup gives it.
pub fn initial_domainname() -> &'static [u8] {
    crate::consts::DEFAULT_HOSTNAME
        .rsplit('.')
        .next()
        .unwrap_or("")
        .as_bytes()
}

/// Whether a task holds `CAP_SYS_ADMIN` over the user namespace that owns its
/// UTS namespace, as Linux's `ns_capable` decides for `sethostname` and
/// `setdomainname` (`cap_capable`, security/commoncap.c).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UtsAuthority {
    /// The task lives in the owning user namespace (or the owner of a child
    /// user namespace on the way was not made by the task's effective user
    /// ID): it holds the capability exactly when its effective set has it.
    Effective,
    /// The owning user namespace is below the task's, and the one just below
    /// the task's on the way there was made by a task with the effective user
    /// ID every guest task has: its owner holds every capability in it.
    Granted,
    /// The owning user namespace is above the task's, or in another branch:
    /// no capability over it.
    Denied,
}

impl UtsAuthority {
    /// The decision for a task whose user namespace has the chain `task`,
    /// over a namespace owned by the one with the chain `owner`;
    /// `owner_may_differ` says whether a namespace's creator may not have had
    /// every guest task's effective user ID.
    pub fn decide(task: &[u64], owner: &[u64], owner_may_differ: impl Fn(u64) -> bool) -> Self {
        if owner == task {
            UtsAuthority::Effective
        } else if owner.len() > task.len() && owner.starts_with(task) {
            if owner_may_differ(owner[task.len()]) {
                UtsAuthority::Effective
            } else {
                UtsAuthority::Granted
            }
        } else {
            UtsAuthority::Denied
        }
    }
}

/// The identity each namespace link of one task shows: the numbers
/// [`NamespaceKind::inode`] renders. `pid_for_children` is `None` while the
/// task's children namespace has no init, when Linux's link has no target
/// (`ENOENT`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceLinks {
    /// `ns/user`.
    pub user: u32,
    /// `ns/uts`.
    pub uts: u32,
    /// `ns/ipc`.
    pub ipc: u32,
    /// `ns/pid`.
    pub pid: u32,
    /// `ns/pid_for_children`.
    pub pid_for_children: Option<u32>,
    /// `ns/cgroup`.
    pub cgroup: u32,
    /// `ns/net`.
    pub net: u32,
}

impl NamespaceLinks {
    /// The target of the link `name` (`ns/<name>`), for the kinds this record
    /// keeps: `Some(None)` for a link with no target, `None` for any other
    /// name.
    pub fn target(&self, name: &str) -> Option<Option<Vec<u8>>> {
        let (kind, id) = match name {
            "user" => (NamespaceKind::User, Some(self.user)),
            "uts" => (NamespaceKind::Uts, Some(self.uts)),
            "ipc" => (NamespaceKind::Ipc, Some(self.ipc)),
            "pid" => (NamespaceKind::Pid, Some(self.pid)),
            "pid_for_children" => (NamespaceKind::Pid, self.pid_for_children),
            "cgroup" => (NamespaceKind::Cgroup, Some(self.cgroup)),
            "net" => (NamespaceKind::Net, Some(self.net)),
            _ => return None,
        };
        Some(id.map(|id| format!("{}:[{}]", kind.link_name(), kind.inode(id)).into_bytes()))
    }

    /// Whether every link is the container's: what Detcore always showed.
    pub fn all_initial(&self) -> bool {
        *self
            == NamespaceLinks {
                pid_for_children: Some(0),
                ..Default::default()
            }
    }
}

/// The record (module documentation).
#[derive(Debug, Default, Clone)]
pub struct OtherNamespaces {
    /// How many namespaces guests have made: the last number handed out.
    created: u32,
    /// Each task that has made or entered a namespace this record keeps. A
    /// task with no entry has the container's of every kind.
    tasks: BTreeMap<DetTid, TaskNamespaces>,
    /// The number of each nested PID namespace, by its init.
    pid_namespaces: BTreeMap<DetPid, u32>,
    /// The number of each guest-made user namespace, by the number
    /// [`super::user_namespaces::UserNamespaces`] gives it.
    user_namespaces: BTreeMap<u64, u32>,
    /// Each UTS namespace guests made, and the container's (0) once a guest
    /// sets a name there, by its number.
    uts: BTreeMap<u32, UtsNamespace>,
    /// The cookie of each network namespace guests made, by its number
    /// (module documentation).
    net_cookies: BTreeMap<u32, u64>,
    /// The root of each cgroup namespace guests made, by its number, where
    /// Detcore learned it: the cgroup the namespace is rooted at, as a path
    /// from the container's cgroup namespace root (empty for that root). A
    /// cgroup namespace is rooted at the cgroup its creator was in when it
    /// made it (`copy_cgroup_ns`), which [`Self::prepare_cgroup_root`] takes
    /// before the unshare or clone. Linux names a cgroup mount's root, and
    /// a task's cgroup, from the reader's namespace root
    /// (`cgroup_show_path`), so the guest-mount model needs it to read and to
    /// render cgroup mounts.
    cgroup_roots: BTreeMap<u32, Vec<u8>>,
    /// Each task about to make a cgroup namespace, with that namespace's
    /// root ([`Self::prepare_cgroup_root`]); the unshare or clone that makes
    /// it takes it.
    pending_cgroup_roots: BTreeMap<DetTid, Vec<u8>>,
    /// The owner of each namespace guests made, of a kind other than user,
    /// by its number: the chain of the user namespace the call that made it
    /// ran in, after a new user namespace of the same call
    /// (`create_new_namespaces` makes the others with the new credentials;
    /// [`Self::own`]).
    owners: BTreeMap<u32, Vec<u64>>,
}

/// `base` (a cgroup path from the container's cgroup namespace root, empty
/// for that root) joined with `path` (absolute within `base`'s namespace,
/// as `/proc/self/cgroup` names it).
fn join_cgroup(base: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    let rest = path.strip_suffix(b"/").unwrap_or(path);
    if !rest.is_empty() && rest != b"/" {
        if !rest.starts_with(b"/") {
            out.push(b'/');
        }
        out.extend_from_slice(rest);
    }
    out
}

/// Whether cgroup path `path` (from the container's cgroup namespace root)
/// climbs above that root: a `..` past its start, as `/proc/self/cgroup`
/// names a cgroup outside the reader's namespace (a task moved there from
/// outside the container). Detcore holds no names above the container's
/// root, so it cannot say how a namespace rooted there names a cgroup mount.
fn climbs_above_container_root(path: &[u8]) -> bool {
    let mut depth: usize = 0;
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return true,
            },
            _ => depth += 1,
        }
    }
    false
}

impl OtherNamespaces {
    fn next_id(&mut self) -> u32 {
        self.created += 1;
        self.created
    }

    /// The namespaces of `task`.
    pub fn of(&self, task: DetTid) -> TaskNamespaces {
        self.tasks.get(&task).copied().unwrap_or_default()
    }

    fn set(&mut self, task: DetTid, namespaces: TaskNamespaces) {
        if namespaces == TaskNamespaces::default() {
            self.tasks.remove(&task);
        } else {
            self.tasks.insert(task, namespaces);
        }
    }

    /// A new task `child`, made by `creator` (`None` for the run's first
    /// task) with clone `flags`, starts in its creator's UTS, IPC, cgroup and
    /// network namespaces, or in new ones for the `CLONE_NEW*` flags its
    /// clone has (`copy_namespaces`). A new process's children namespace is its own,
    /// whatever its creator's; a thread's stays its creator's (a clone that
    /// would make them differ is EINVAL). Every namespace the clone makes is
    /// numbered here, in Linux's creation order: a new PID namespace's init
    /// is `child` itself, and a new user namespace is bound to the record of
    /// user namespaces by [`Self::bind_user_namespace`]. Returns the kinds
    /// made, with their numbers.
    pub fn inherit(
        &mut self,
        child: DetTid,
        creator: Option<DetTid>,
        flags: u64,
    ) -> Vec<(NamespaceKind, u32)> {
        let mut namespaces = creator.map(|creator| self.of(creator)).unwrap_or_default();
        let process = flags & libc::CLONE_THREAD as u64 == 0;
        if process {
            namespaces.pid_for_children = None;
        }
        let mut made = Vec::new();
        for kind in NamespaceKind::of_flags(flags) {
            // Linux refuses a thread in a new PID or user namespace (EINVAL).
            if !process && matches!(kind, NamespaceKind::Pid | NamespaceKind::User) {
                continue;
            }
            let id = self.next_id();
            match kind {
                NamespaceKind::Uts => {
                    self.copy_uts(namespaces.uts, id);
                    namespaces.uts = id;
                }
                NamespaceKind::Ipc => namespaces.ipc = id,
                NamespaceKind::Cgroup => {
                    namespaces.cgroup = id;
                    if let Some(root) = creator.and_then(|c| self.pending_cgroup_roots.remove(&c)) {
                        self.cgroup_roots.insert(id, root);
                    }
                }
                NamespaceKind::Net => namespaces.net = self.new_net_namespace(id),
                NamespaceKind::Pid => {
                    self.pid_namespaces.insert(child, id);
                }
                NamespaceKind::User => {}
            }
            made.push((kind, id));
        }
        self.set(child, namespaces);
        made
    }

    /// The UTS namespace `id` is new, made from `from`: it starts with
    /// `from`'s names (`clone_uts_ns`); [`Self::own_uts`] sets its owner.
    fn copy_uts(&mut self, from: u32, id: u32) {
        let from = self.uts.get(&from).cloned().unwrap_or_default();
        self.uts.insert(
            id,
            UtsNamespace {
                owner: Vec::new(),
                ..from
            },
        );
    }

    /// The UTS namespace `id`, which a clone or unshare just made, is owned
    /// by the user namespace whose chain is `owner`: the creator's after any
    /// new user namespace of the same call (`create_new_namespaces` makes the
    /// others with the new credentials).
    pub fn own_uts(&mut self, id: u32, owner: Vec<u64>) {
        self.uts.entry(id).or_default().owner = owner;
    }

    /// The namespace numbered `id`, of `kind`, which a clone or unshare just
    /// made, is owned by the user namespace whose chain is `owner`, as
    /// [`Self::own_uts`] says for a UTS namespace. A user namespace's owner
    /// is its parent, which the record of user namespaces keeps.
    pub fn own(&mut self, kind: NamespaceKind, id: u32, owner: Vec<u64>) {
        match kind {
            NamespaceKind::User => {}
            NamespaceKind::Uts => {
                self.own_uts(id, owner.clone());
                self.owners.insert(id, owner);
            }
            NamespaceKind::Ipc
            | NamespaceKind::Pid
            | NamespaceKind::Cgroup
            | NamespaceKind::Net => {
                self.owners.insert(id, owner);
            }
        }
    }

    /// The chain of the user namespace that owns the namespace `target`
    /// names, of a kind other than user (Linux's `ns->ops->owner`): `None`
    /// where the initial user namespace owns it, outside the container, as
    /// it owns the cgroup and time namespaces the container shares with the
    /// host. The container's own UTS, IPC, PID, network and mount namespaces
    /// are its user namespace's, which Hermit's setup makes first (a
    /// `--network=host` run shares the host's network namespace instead,
    /// whose owner the kernel's own answer then gives). `initial_mount` says
    /// whether a mount namespace is the container's. `Err` names an owner
    /// the record does not keep: a mount namespace a guest made, which the
    /// guest-mount model keeps without one.
    pub fn owner_of(
        &self,
        target: NsfsTarget,
        initial_mount: bool,
    ) -> Result<Option<Vec<u64>>, String> {
        match target {
            NsfsTarget::Recorded(NamespaceKind::User, _) => {
                Err("a user namespace's owner is its parent".to_owned())
            }
            NsfsTarget::Recorded(NamespaceKind::Cgroup, 0) | NsfsTarget::Time => Ok(None),
            NsfsTarget::Recorded(_, 0) => Ok(Some(Vec::new())),
            NsfsTarget::Recorded(kind, id) => {
                self.owners.get(&id).cloned().map(Some).ok_or_else(|| {
                    format!(
                        "the owner of {} namespace {}, which Detcore did not record",
                        kind.link_name(),
                        id
                    )
                })
            }
            NsfsTarget::Mount if initial_mount => Ok(Some(Vec::new())),
            NsfsTarget::Mount => Err(
                "the owner of a mount namespace a guest made, which the guest-mount model does \
                 not record"
                    .to_owned(),
            ),
        }
    }

    /// `task`'s `unshare` succeeded with `flags`: it now lives in a new
    /// namespace of each kind those ask for (user, UTS, IPC, cgroup, network), and with
    /// `CLONE_NEWPID` its children go to a new PID namespace, one level below
    /// its own, that has no init yet. Returns the kinds made, with their
    /// numbers, in creation order; a new user namespace is bound to the record
    /// of user namespaces by [`Self::bind_user_namespace`].
    pub fn unshare(&mut self, task: DetTid, flags: u64) -> Vec<(NamespaceKind, u32)> {
        let mut namespaces = self.of(task);
        let mut made = Vec::new();
        for kind in NamespaceKind::of_flags(flags) {
            let id = self.next_id();
            match kind {
                NamespaceKind::Uts => {
                    self.copy_uts(namespaces.uts, id);
                    namespaces.uts = id;
                }
                NamespaceKind::Ipc => namespaces.ipc = id,
                NamespaceKind::Cgroup => {
                    namespaces.cgroup = id;
                    if let Some(root) = self.pending_cgroup_roots.remove(&task) {
                        self.cgroup_roots.insert(id, root);
                    }
                }
                NamespaceKind::Net => namespaces.net = self.new_net_namespace(id),
                NamespaceKind::Pid => {
                    namespaces.pid_for_children = Some(ChildrenPidNamespace { id, init: None })
                }
                NamespaceKind::User => {}
            }
            made.push((kind, id));
        }
        self.set(task, namespaces);
        made
    }

    /// `task` is about to make a cgroup namespace (an unshare or clone with
    /// CLONE_NEWCGROUP) from the cgroup it is in, `path` as its
    /// `/proc/self/cgroup` names it (from `task`'s own namespace root): the
    /// namespace the call makes is rooted there. Left unknown where `task`'s
    /// own namespace root is, and where that cgroup lies above the
    /// container's namespace root ([`climbs_above_container_root`]): a cgroup
    /// mount read in a namespace of unknown root stops the run by name.
    pub fn prepare_cgroup_root(&mut self, task: DetTid, path: &[u8]) {
        let root = self
            .cgroup_root_of(task)
            .map(|base| join_cgroup(&base, path))
            .filter(|root| !climbs_above_container_root(root));
        match root {
            Some(root) => {
                self.pending_cgroup_roots.insert(task, root);
            }
            None => {
                self.pending_cgroup_roots.remove(&task);
            }
        }
    }

    /// The root of the cgroup namespace numbered `id`, as a path from the
    /// container's (empty for the container's own, 0), or `None` where
    /// Detcore did not learn it.
    pub fn cgroup_root(&self, id: u32) -> Option<Vec<u8>> {
        if id == 0 {
            Some(Vec::new())
        } else {
            self.cgroup_roots.get(&id).cloned()
        }
    }

    /// The root of the cgroup namespace `task` lives in
    /// ([`Self::cgroup_root`]).
    pub fn cgroup_root_of(&self, task: DetTid) -> Option<Vec<u8>> {
        self.cgroup_root(self.of(task).cgroup)
    }

    /// The root of the cgroup namespace `task` is about to make
    /// ([`Self::prepare_cgroup_root`]), if it prepared one.
    pub fn pending_cgroup_root(&self, task: DetTid) -> Option<Vec<u8>> {
        self.pending_cgroup_roots.get(&task).cloned()
    }

    /// Number `id`, just handed out, names a new network namespace: give it
    /// the next cookie (module documentation). Returns `id`.
    fn new_net_namespace(&mut self, id: u32) -> u32 {
        let cookie = RUN_NETNS_COOKIE + 1 + self.net_cookies.len() as u64;
        self.net_cookies.insert(id, cookie);
        id
    }

    /// The network namespace numbered `id`, or `None` for the container's
    /// (0, or a number this record never gave a network namespace).
    pub fn net_namespace(&self, id: u32) -> Option<NetNamespace> {
        self.net_cookies
            .get(&id)
            .map(|&cookie| NetNamespace { id, cookie })
    }

    /// The network namespace `task` lives in, `None` for the container's.
    pub fn net_namespace_of(&self, task: DetTid) -> Option<NetNamespace> {
        self.net_namespace(self.of(task).net)
    }

    /// Where a new process made by `creator` gets its PID namespace, before
    /// its own clone flags are looked at ([`ChildPidNamespace`]).
    pub fn children_of(&self, creator: DetTid) -> ChildPidNamespace {
        match self.of(creator).pid_for_children {
            None => ChildPidNamespace::Creators,
            Some(ChildrenPidNamespace { id, init: None }) => ChildPidNamespace::InitOf(id),
            Some(ChildrenPidNamespace {
                init: Some(init), ..
            }) => ChildPidNamespace::Joins(init),
        }
    }

    /// `init`, made by `creator`, is the init of the children namespace
    /// numbered `id` that `creator`'s unshare made.
    pub fn bind_init(&mut self, creator: DetTid, id: u32, init: DetPid) {
        let mut namespaces = self.of(creator);
        if let Some(children) = &mut namespaces.pid_for_children
            && children.id == id
        {
            children.init = Some(init);
        }
        self.set(creator, namespaces);
        self.pid_namespaces.insert(init, id);
    }

    /// The user namespace the record of user namespaces names `named` is
    /// the one this record numbered `id` ([`Self::inherit`],
    /// [`Self::unshare`]).
    pub fn bind_user_namespace(&mut self, named: u64, id: u32) {
        self.user_namespaces.insert(named, id);
    }

    /// The PID namespace numbered `id`: `Some(None)` for the container's (0),
    /// `Some(Some(init))` for one this record numbered with that init, and
    /// `None` for a number it never gave a PID namespace.
    pub fn pid_namespace_init(&self, id: u32) -> Option<Option<DetPid>> {
        if id == 0 {
            return Some(None);
        }
        self.pid_namespaces
            .iter()
            .find(|(_, numbered)| **numbered == id)
            .map(|(init, _)| Some(*init))
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setns-pid): a setns into a PID
    // namespace moves only the namespace the caller's children are made in.
    /// `task`'s `setns(CLONE_NEWPID)` succeeded (`pidns_install`,
    /// kernel/pid_namespace.c): the processes it makes from now on go to the
    /// existing namespace numbered `id`, whose init is `init`, or, with
    /// `None`, to its own namespace again. Its own namespace is unchanged.
    pub fn set_pid_for_children(&mut self, task: DetTid, target: Option<(u32, DetPid)>) {
        let mut namespaces = self.of(task);
        namespaces.pid_for_children = target.map(|(id, init)| ChildrenPidNamespace {
            id,
            init: Some(init),
        });
        self.set(task, namespaces);
    }

    /// The number of the PID namespace whose init is `init`, or 0 for the
    /// container's (`None`). An init this record never numbered reads as 0.
    pub fn pid_namespace_id(&self, init: Option<DetPid>) -> u32 {
        init.and_then(|init| self.pid_namespaces.get(&init).copied())
            .unwrap_or(0)
    }

    /// The number of the user namespace the record of user namespaces names
    /// `named`, or 0 for the container's (`None`).
    pub fn user_namespace_id(&self, named: Option<u64>) -> u32 {
        named
            .and_then(|named| self.user_namespaces.get(&named).copied())
            .unwrap_or(0)
    }

    /// The name the record of user namespaces gives the user namespace this
    /// record numbered `id` (a guest-made one), if it does.
    pub fn user_namespace_named(&self, id: u32) -> Option<u64> {
        self.user_namespaces
            .iter()
            .find(|(_, numbered)| **numbered == id)
            .map(|(named, _)| *named)
    }

    /// The links of `task`, whose PID namespace has the init `pid_init`
    /// (`None`: the container's) and whose user namespace the record of user
    /// namespaces names `user` (`None`: the container's).
    pub fn links(
        &self,
        task: DetTid,
        pid_init: Option<DetPid>,
        user: Option<u64>,
    ) -> NamespaceLinks {
        let namespaces = self.of(task);
        let pid = self.pid_namespace_id(pid_init);
        NamespaceLinks {
            user: self.user_namespace_id(user),
            uts: namespaces.uts,
            ipc: namespaces.ipc,
            pid,
            pid_for_children: match namespaces.pid_for_children {
                None => Some(pid),
                Some(ChildrenPidNamespace { init: None, .. }) => None,
                Some(ChildrenPidNamespace { id, .. }) => Some(id),
            },
            cgroup: namespaces.cgroup,
            net: namespaces.net,
        }
    }

    /// A successful exec by the non-leader thread `former` gave it its
    /// process's number `current` (Linux's `de_thread`): its namespaces go
    /// with it, as the task keeps its `nsproxy`, and the old leader's are
    /// gone with the old leader.
    pub fn transfer(&mut self, former: DetTid, current: DetTid) {
        let namespaces = self.of(former);
        self.tasks.remove(&former);
        self.set(current, namespaces);
    }

    /// `task` set its UTS namespace's host name (`domain` false) or domain
    /// name to `name`. Returns the namespace's number.
    pub fn set_uts_name(&mut self, task: DetTid, domain: bool, name: Vec<u8>) -> u32 {
        let id = self.of(task).uts;
        let names = self.uts.entry(id).or_default();
        if domain {
            names.domainname = Some(name);
        } else {
            names.hostname = Some(name);
        }
        id
    }

    /// The host and domain names `task`'s UTS namespace has: the ones guests
    /// set there, or the container's.
    pub fn uts_names(&self, task: DetTid) -> (Vec<u8>, Vec<u8>) {
        let namespace = self.uts.get(&self.of(task).uts);
        (
            namespace
                .and_then(|uts| uts.hostname.clone())
                .unwrap_or_else(|| initial_hostname().to_vec()),
            namespace
                .and_then(|uts| uts.domainname.clone())
                .unwrap_or_else(|| initial_domainname().to_vec()),
        )
    }

    /// The chain of the user namespace that owns `task`'s UTS namespace
    /// (empty: the container's).
    pub fn uts_owner(&self, task: DetTid) -> Vec<u64> {
        self.uts_owner_of(self.of(task).uts)
    }

    /// The chain of the user namespace that owns the UTS namespace numbered
    /// `id` (empty: the container's).
    pub fn uts_owner_of(&self, id: u32) -> Vec<u64> {
        self.uts
            .get(&id)
            .map(|uts| uts.owner.clone())
            .unwrap_or_default()
    }

    /// `task`'s `setns` entered the existing namespace numbered `id` of
    /// `kind`, a UTS, IPC, cgroup or network namespace: it lives there from
    /// now on (the kind's `install`, then `commit_nsset`, which replaces only
    /// the calling task's `nsproxy`). Returns whether the record changed: a
    /// user or PID namespace is never entered here.
    pub fn enter(&mut self, task: DetTid, kind: NamespaceKind, id: u32) -> bool {
        let mut namespaces = self.of(task);
        match kind {
            NamespaceKind::Uts => namespaces.uts = id,
            NamespaceKind::Ipc => namespaces.ipc = id,
            NamespaceKind::Cgroup => namespaces.cgroup = id,
            NamespaceKind::Net => namespaces.net = id,
            NamespaceKind::User | NamespaceKind::Pid => return false,
        }
        self.set(task, namespaces);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: i32) -> DetTid {
        DetTid::from_raw(n)
    }

    const FORK: u64 = libc::SIGCHLD as u64;
    const THREAD: u64 = (libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD) as u64;

    /// A cgroup namespace is rooted at the cgroup its creator was in
    /// (`copy_cgroup_ns`): the root a task prepared before its unshare or
    /// clone, from its own namespace's root, is the new namespace's, nested
    /// namespaces compose, children inherit, and a namespace made without a
    /// prepared root is unknown.
    #[test]
    fn a_cgroup_namespace_is_rooted_at_its_creators_cgroup() {
        let mut record = OtherNamespaces::default();
        let cgroup = libc::CLONE_NEWCGROUP as u64;
        record.inherit(t(3), None, 0);
        assert_eq!(record.cgroup_root_of(t(3)), Some(Vec::new()));
        // unshare from /sub of the container's namespace.
        record.prepare_cgroup_root(t(3), b"/sub");
        record.unshare(t(3), cgroup);
        assert_eq!(record.cgroup_root_of(t(3)), Some(b"/sub".to_vec()));
        assert_eq!(record.pending_cgroup_root(t(3)), None);
        // A child inherits; a clone that makes one from /x of /sub nests it.
        record.inherit(t(4), Some(t(3)), FORK);
        assert_eq!(record.cgroup_root_of(t(4)), Some(b"/sub".to_vec()));
        record.prepare_cgroup_root(t(4), b"/x");
        record.inherit(t(5), Some(t(4)), FORK | cgroup);
        assert_eq!(record.cgroup_root_of(t(5)), Some(b"/sub/x".to_vec()));
        // At its own root: the same cgroup.
        record.prepare_cgroup_root(t(5), b"/");
        record.unshare(t(5), cgroup);
        assert_eq!(record.cgroup_root_of(t(5)), Some(b"/sub/x".to_vec()));
        // Made without a prepared root: unknown, and so is what it makes.
        record.unshare(t(4), cgroup);
        assert_eq!(record.cgroup_root_of(t(4)), None);
        record.prepare_cgroup_root(t(4), b"/y");
        assert_eq!(record.pending_cgroup_root(t(4)), None);
    }

    #[test]
    fn a_cgroup_root_above_the_containers_is_left_unknown() {
        let mut record = OtherNamespaces::default();
        let cgroup = libc::CLONE_NEWCGROUP as u64;
        record.inherit(t(3), None, 0);
        // A task moved above the container's namespace root (from outside
        // the container) names its cgroup with a leading /..: Detcore holds
        // no names there, so the namespace it makes has no known root.
        record.prepare_cgroup_root(t(3), b"/../x");
        assert_eq!(record.pending_cgroup_root(t(3)), None);
        record.unshare(t(3), cgroup);
        assert_eq!(record.cgroup_root_of(t(3)), None);
        // Climbing within the names Detcore holds is placed.
        record.inherit(t(4), None, 0);
        record.prepare_cgroup_root(t(4), b"/a");
        record.unshare(t(4), cgroup);
        record.prepare_cgroup_root(t(4), b"/../b");
        assert_eq!(record.pending_cgroup_root(t(4)), Some(b"/a/../b".to_vec()));
        record.prepare_cgroup_root(t(4), b"/../../b");
        assert_eq!(record.pending_cgroup_root(t(4)), None);
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-nsnumbers): the container's
    // namespaces show dynamic numbers.
    /// The user, UTS, IPC and PID namespaces Hermit's container makes show
    /// numbers from Linux's dynamic range (`PROC_DYNAMIC_FIRST`, 0xF0000000),
    /// never a fixed `PROC_*_INIT_INO`, which Linux shows only in the initial
    /// namespaces and crun compares with; the cgroup namespace, which the
    /// container shares with the initial one, keeps its fixed number; and no
    /// guest-made namespace's number is one of the container's.
    #[test]
    fn the_containers_own_namespaces_show_dynamic_numbers() {
        const PROC_DYNAMIC_FIRST: u64 = 0xF000_0000;
        let made = [
            NamespaceKind::User,
            NamespaceKind::Uts,
            NamespaceKind::Ipc,
            NamespaceKind::Pid,
            NamespaceKind::Net,
        ];
        for kind in made {
            assert!(kind.inode(0) >= PROC_DYNAMIC_FIRST, "{kind:?}");
        }
        assert_eq!(NamespaceKind::Cgroup.inode(0), 0xEFFF_FFFB);
        let mut numbers: Vec<u64> = made.iter().map(|kind| kind.inode(0)).collect();
        numbers.push(4_026_531_841);
        numbers.sort();
        numbers.dedup();
        assert_eq!(numbers.len(), made.len() + 1, "one number per namespace");
        for kind in made {
            assert!(numbers.iter().all(|container| kind.inode(1) > *container));
        }
    }

    #[test]
    fn a_task_that_makes_no_namespace_shows_the_containers() {
        let mut record = OtherNamespaces::default();
        assert!(record.inherit(t(3), None, 0).is_empty());
        assert!(record.inherit(t(4), Some(t(3)), FORK).is_empty());
        assert!(record.links(t(4), None, None).all_initial());
        assert_eq!(
            record.links(t(4), None, None).target("uts"),
            Some(Some(b"uts:[4026531843]".to_vec()))
        );
        assert_eq!(
            record.links(t(4), None, None).target("pid_for_children"),
            Some(Some(b"pid:[4026531845]".to_vec()))
        );
        assert_eq!(record.links(t(4), None, None).target("mnt"), None);
        assert_eq!(record.children_of(t(4)), ChildPidNamespace::Creators);
    }

    #[test]
    fn unshared_namespaces_are_numbered_in_creation_order_and_inherited() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        let flags = (libc::CLONE_NEWCGROUP | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC) as u64;
        assert_eq!(
            record.unshare(t(3), flags),
            vec![
                (NamespaceKind::Uts, 1),
                (NamespaceKind::Ipc, 2),
                (NamespaceKind::Cgroup, 3)
            ]
        );
        let links = record.links(t(3), None, None);
        assert_eq!(
            links.target("uts"),
            Some(Some(b"uts:[4026531846]".to_vec()))
        );
        assert_eq!(
            links.target("ipc"),
            Some(Some(b"ipc:[4026531847]".to_vec()))
        );
        assert_eq!(
            links.target("cgroup"),
            Some(Some(b"cgroup:[4026531848]".to_vec()))
        );
        // A fork and a thread share them; a clone with CLONE_NEWUTS makes
        // the next one.
        record.inherit(t(4), Some(t(3)), FORK);
        record.inherit(t(5), Some(t(3)), THREAD);
        assert_eq!(record.of(t(4)), record.of(t(3)));
        assert_eq!(record.of(t(5)), record.of(t(3)));
        assert_eq!(
            record.inherit(t(6), Some(t(3)), FORK | libc::CLONE_NEWUTS as u64),
            vec![(NamespaceKind::Uts, 4)]
        );
        assert_eq!(record.of(t(6)).ipc, 2);
        // The creator of a task that reuses a number decides its namespaces.
        assert!(record.inherit(t(4), None, FORK).is_empty());
        assert_eq!(record.of(t(4)), TaskNamespaces::default());
    }

    /// A setns into a PID namespace moves where the caller's children go,
    /// to that namespace's init, and back to its own with `None`; the
    /// number of each namespace leads back to its init.
    #[test]
    fn a_setns_into_a_pid_namespace_sends_the_callers_children_there() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        assert_eq!(
            record.inherit(t(4), Some(t(3)), libc::CLONE_NEWPID as u64 | FORK),
            vec![(NamespaceKind::Pid, 1)]
        );
        record.bind_init(t(3), 1, t(4));
        record.set_pid_for_children(t(3), None);
        assert_eq!(record.pid_namespace_init(1), Some(Some(t(4))));
        assert_eq!(record.pid_namespace_init(0), Some(None));
        assert_eq!(record.pid_namespace_init(7), None);
        record.set_pid_for_children(t(3), Some((1, t(4))));
        assert_eq!(record.children_of(t(3)), ChildPidNamespace::Joins(t(4)));
        assert_eq!(record.links(t(3), None, None).pid, 0);
        assert_eq!(record.links(t(3), None, None).pid_for_children, Some(1));
        record.set_pid_for_children(t(3), None);
        assert_eq!(record.children_of(t(3)), ChildPidNamespace::Creators);
        assert_eq!(record.links(t(3), None, None).pid_for_children, Some(0));
    }

    #[test]
    fn an_unshared_pid_namespace_gets_its_first_child_as_init() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        assert_eq!(
            record.unshare(t(3), libc::CLONE_NEWPID as u64),
            vec![(NamespaceKind::Pid, 1)]
        );
        // No init yet: the link has no target, and the caller stays put.
        let links = record.links(t(3), None, None);
        assert_eq!(links.pid, 0);
        assert_eq!(links.target("pid_for_children"), Some(None));
        assert_eq!(record.children_of(t(3)), ChildPidNamespace::InitOf(1));
        record.bind_init(t(3), 1, t(4));
        record.inherit(t(4), Some(t(3)), FORK);
        assert_eq!(record.children_of(t(3)), ChildPidNamespace::Joins(t(4)));
        assert_eq!(
            record.links(t(3), None, None).target("pid_for_children"),
            Some(Some(b"pid:[4026531846]".to_vec()))
        );
        // The init's own children namespace is its own.
        assert_eq!(record.children_of(t(4)), ChildPidNamespace::Creators);
        let init_links = record.links(t(4), Some(t(4)), None);
        assert_eq!(init_links.pid, 1);
        assert_eq!(init_links.pid_for_children, Some(1));
        // A namespace a clone makes is numbered next, its init the child.
        assert_eq!(
            record.inherit(t(9), Some(t(4)), FORK | libc::CLONE_NEWPID as u64),
            vec![(NamespaceKind::Pid, 2)]
        );
        assert_eq!(record.pid_namespace_id(Some(t(9))), 2);
        assert_eq!(record.pid_namespace_id(None), 0);
    }

    #[test]
    fn an_exec_by_a_thread_moves_its_namespaces_to_the_leaders_number() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        record.inherit(t(4), Some(t(3)), THREAD);
        record.unshare(t(4), (libc::CLONE_NEWUTS | libc::CLONE_NEWPID) as u64);
        record.transfer(t(4), t(3));
        assert_eq!(record.of(t(3)).uts, 1);
        assert_eq!(record.children_of(t(3)), ChildPidNamespace::InitOf(2));
        assert_eq!(record.of(t(4)), TaskNamespaces::default());
    }

    #[test]
    fn uts_authority_follows_the_user_namespace_walk() {
        use UtsAuthority::*;
        let none = |_| false;
        assert_eq!(UtsAuthority::decide(&[], &[], none), Effective);
        assert_eq!(UtsAuthority::decide(&[1], &[1], none), Effective);
        // Owned by a namespace below the task's, made by a guest task.
        assert_eq!(UtsAuthority::decide(&[], &[1], none), Granted);
        assert_eq!(UtsAuthority::decide(&[], &[1, 2], none), Granted);
        assert_eq!(UtsAuthority::decide(&[], &[1], |ns| ns == 1), Effective);
        // Above the task's, or in another branch.
        assert_eq!(UtsAuthority::decide(&[1], &[], none), Denied);
        assert_eq!(UtsAuthority::decide(&[1], &[2], none), Denied);
    }

    #[test]
    fn network_namespaces_are_numbered_with_the_rest_and_have_cookies_of_their_own() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        assert_eq!(record.net_namespace_of(t(3)), None);
        assert_eq!(
            record.links(t(3), None, None).target("net"),
            Some(Some(b"net:[4026531840]".to_vec()))
        );
        // A UTS namespace takes number 1; the first network namespace takes
        // 2 and the second network cookie (the container's is 1).
        record.unshare(t(3), libc::CLONE_NEWUTS as u64);
        assert_eq!(
            record.unshare(t(3), libc::CLONE_NEWNET as u64),
            vec![(NamespaceKind::Net, 2)]
        );
        assert_eq!(
            record.net_namespace_of(t(3)),
            Some(NetNamespace { id: 2, cookie: 2 })
        );
        assert_eq!(
            record.links(t(3), None, None).target("net"),
            Some(Some(b"net:[4026531847]".to_vec()))
        );
        // A fork and a thread share it; a clone with CLONE_NEWNET, even a
        // thread's, makes the next one, numbered after a UTS namespace the
        // same clone makes (create_new_namespaces' order).
        record.inherit(t(4), Some(t(3)), FORK);
        record.inherit(t(5), Some(t(3)), THREAD);
        assert_eq!(record.net_namespace_of(t(4)).map(|ns| ns.id), Some(2));
        assert_eq!(record.net_namespace_of(t(5)).map(|ns| ns.id), Some(2));
        assert_eq!(
            record.inherit(
                t(6),
                Some(t(3)),
                FORK | (libc::CLONE_NEWNET | libc::CLONE_NEWUTS) as u64
            ),
            vec![(NamespaceKind::Uts, 3), (NamespaceKind::Net, 4)]
        );
        assert_eq!(
            record.net_namespace_of(t(6)),
            Some(NetNamespace { id: 4, cookie: 3 })
        );
        assert_eq!(
            record.inherit(t(7), Some(t(6)), THREAD | libc::CLONE_NEWNET as u64),
            vec![(NamespaceKind::Net, 5)]
        );
        assert_eq!(record.net_namespace_of(t(7)).map(|ns| ns.cookie), Some(4));
        // The thread's move leaves its creator where it was.
        assert_eq!(record.net_namespace_of(t(6)).map(|ns| ns.id), Some(4));
        // Numbers the record never gave a network namespace name none.
        assert_eq!(record.net_namespace(0), None);
        assert_eq!(record.net_namespace(1), None);
    }

    #[test]
    fn a_task_knows_its_childrens_network_namespace_unless_their_clone_makes_one() {
        let guest = TaskNetNamespace::Guest(NetNamespace { id: 2, cookie: 2 });
        assert_eq!(
            TaskNetNamespace::Container.for_child(FORK),
            TaskNetNamespace::Container
        );
        assert_eq!(guest.for_child(THREAD), guest);
        assert_eq!(
            TaskNetNamespace::Container.for_child(FORK | libc::CLONE_NEWNET as u64),
            TaskNetNamespace::AskRecord
        );
        assert_eq!(
            TaskNetNamespace::AskRecord.for_child(FORK),
            TaskNetNamespace::AskRecord
        );
    }

    #[test]
    fn host_names_are_kept_by_uts_namespace() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        record.inherit(t(4), Some(t(3)), FORK);
        record.unshare(t(4), libc::CLONE_NEWUTS as u64);
        assert_eq!(record.set_uts_name(t(4), false, b"nested".to_vec()), 1);
        assert_eq!(record.uts_names(t(4)).0, b"nested");
        assert_eq!(
            record.uts_names(t(3)),
            (b"hermetic-container.local".to_vec(), b"local".to_vec())
        );
        record.inherit(t(5), Some(t(4)), FORK);
        assert_eq!(record.uts_names(t(5)).0, b"nested");
        assert_eq!(record.set_uts_name(t(3), true, b"outer".to_vec()), 0);
        assert_eq!(record.uts_names(t(5)).1, b"local");
        // A namespace made from one whose names were set starts with them,
        // and a later change in either is its own.
        assert_eq!(
            record.inherit(t(6), Some(t(4)), FORK | libc::CLONE_NEWUTS as u64),
            vec![(NamespaceKind::Uts, 2)]
        );
        record.own_uts(2, vec![7]);
        assert_eq!(record.uts_names(t(6)).0, b"nested");
        assert_eq!(record.uts_owner(t(6)), vec![7]);
        record.set_uts_name(t(6), false, b"inner".to_vec());
        assert_eq!(record.uts_names(t(4)).0, b"nested");
        assert_eq!(record.uts_names(t(6)).0, b"inner");
        assert!(record.uts_owner(t(4)).is_empty());
    }

    /// rr's `unshare` test, `test_setns`: a child unshares its UTS
    /// namespace, then enters its parent's again through the descriptor its
    /// parent opened, and sees that namespace's names; the namespace it left
    /// keeps its own.
    #[test]
    fn setns_enters_a_recorded_namespace_and_sees_its_names() {
        let mut record = OtherNamespaces::default();
        record.inherit(t(3), None, 0);
        let first = record.unshare(t(3), libc::CLONE_NEWUTS as u64);
        assert_eq!(first, vec![(NamespaceKind::Uts, 1)]);
        record.own_uts(1, vec![7]);
        record.set_uts_name(t(3), false, b"parent".to_vec());
        // The parent opens /proc/self/ns/uts: the file names namespace 1.
        let opened = NsfsTarget::of_link(&record.links(t(3), None, None), "uts");
        assert_eq!(opened, Some(NsfsTarget::Recorded(NamespaceKind::Uts, 1)));
        record.inherit(t(4), Some(t(3)), FORK);
        assert_eq!(
            record.unshare(t(4), libc::CLONE_NEWUTS as u64),
            vec![(NamespaceKind::Uts, 2)]
        );
        record.own_uts(2, vec![7]);
        record.set_uts_name(t(4), false, b"child".to_vec());
        assert_eq!(record.uts_owner_of(1), vec![7]);
        assert!(record.enter(t(4), NamespaceKind::Uts, 1));
        assert_eq!(record.of(t(4)).uts, 1);
        assert_eq!(record.uts_names(t(4)).0, b"parent");
        assert_eq!(record.links(t(4), None, None).uts, 1);
        // Namespace 2 keeps its name, though no task lives in it.
        assert_eq!(
            record.uts.get(&2).and_then(|uts| uts.hostname.clone()),
            Some(b"child".to_vec())
        );
        // Back to the container's: the task's entry goes once every kind is.
        assert!(record.enter(t(4), NamespaceKind::Uts, 0));
        assert_eq!(record.of(t(4)), TaskNamespaces::default());
        // User and PID namespaces are not entered here.
        assert!(!record.enter(t(4), NamespaceKind::Pid, 1));
        assert!(!record.enter(t(4), NamespaceKind::User, 1));
    }

    #[test]
    fn an_nsfs_file_names_what_its_link_shows() {
        let links = NamespaceLinks {
            user: 4,
            uts: 1,
            ipc: 2,
            pid: 0,
            pid_for_children: None,
            cgroup: 3,
            net: 5,
        };
        let of = |name| NsfsTarget::of_link(&links, name);
        assert_eq!(of("uts"), Some(NsfsTarget::Recorded(NamespaceKind::Uts, 1)));
        assert_eq!(of("ipc"), Some(NsfsTarget::Recorded(NamespaceKind::Ipc, 2)));
        assert_eq!(
            of("cgroup"),
            Some(NsfsTarget::Recorded(NamespaceKind::Cgroup, 3))
        );
        assert_eq!(of("net"), Some(NsfsTarget::Recorded(NamespaceKind::Net, 5)));
        assert_eq!(
            of("user"),
            Some(NsfsTarget::Recorded(NamespaceKind::User, 4))
        );
        assert_eq!(of("pid"), Some(NsfsTarget::Recorded(NamespaceKind::Pid, 0)));
        assert_eq!(of("pid_for_children"), None);
        assert_eq!(of("mnt"), Some(NsfsTarget::Mount));
        assert_eq!(of("time_for_children"), Some(NsfsTarget::Time));
        assert_eq!(of("bogus"), None);
        assert_eq!(of("uts").unwrap().clone_flag(), libc::CLONE_NEWUTS as u64);
        assert_eq!(NsfsTarget::Mount.clone_flag(), libc::CLONE_NEWNS as u64);
    }
}
