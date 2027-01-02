/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Shared types, pure init-answer tables, and descriptor-authentication
//! syscall predicates for the `#4071` foreign-task boundary walk.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use detcore_model::config::ProcLevel;
use reverie::Error;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Errno;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use super::super::procfs_levels::PATH_MAX;
use super::super::procfs_levels::path_operands;
use super::super::rendered_procfs;
use crate::procfs::BoundTask;
use crate::procfs::WalkedIdentity;
use crate::procfs::levels;
use crate::tool_local::WalkVerdict;
use crate::tool_local::WalkedStamp;

/// What one name in Hermit's init's directory gets, where the level has it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InitAnswer {
    /// A name in no level, or one this kind of directory doesn't have: absent,
    /// even through a symbolic link, and deferred to the level check as every
    /// procfs absence is.
    Absent,
    /// The supervisor's own state: EACCES, as Linux answers a reader that
    /// may not trace the task, and everything below a refused directory or
    /// link with it.
    Refused,
    /// A file Detcore renders from its fixed model of the init.
    Modeled,
    /// `io`, which the walk lets through so `stat` works; its read is EACCES
    /// where the model serves it.
    Io,
    /// The container's own answer, or a file Detcore serves from constants.
    /// However a file of any of these three kinds is served, the walk answers
    /// the calls that would change it or probe its permissions, since the
    /// kernel's copies belong to the container root and an alias would
    /// otherwise write them ([`InitAccess`]).
    Served,
}

/// The answer for `name` in the init's process directory, or its thread's
/// (`thread`), at `level`.
///
/// Omitted and unknown names come from the level table, so a name the table
/// drops can't stay reachable here, and the allowlist is explicit in both
/// directions: a name the table gains that nobody has decided is refused
/// rather than served, and the unit test over Linux's own order tables fails
/// until someone decides it.
pub(crate) fn init_answer(name: &[u8], thread: bool, level: ProcLevel) -> InitAnswer {
    if !levels::process_entries(thread, level)
        .iter()
        .any(|(entry, _)| entry.as_bytes() == name)
    {
        return InitAnswer::Absent;
    }
    match name {
        // The environment and address space, the descriptors and the memory,
        // the working directory and the executable. `children` lists the
        // init's real namespace children on a kernel that has it, which
        // aren't the container's to give, and `timerslack_ns` is a writable
        // knob on the supervisor itself.
        b"environ" | b"auxv" | b"maps" | b"smaps" | b"smaps_rollup" | b"sched" | b"mem" | b"fd"
        | b"fdinfo" | b"cwd" | b"exe" | b"timerslack_ns" | b"children" => InitAnswer::Refused,
        b"stat" | b"comm" | b"status" | b"cmdline" => InitAnswer::Modeled,
        b"io" => InitAnswer::Io,
        b"arch_status" | b"cgroup" | b"gid_map" | b"mountinfo" | b"mounts" | b"net" | b"ns"
        | b"root" | b"schedstat" | b"setgroups" | b"statm" | b"task" | b"uid_map" => {
            InitAnswer::Served
        }
        _ => InitAnswer::Refused,
    }
}

/// What kind of object a name is, as far as the walk needs to know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Directory,
    File,
    Link,
}

/// The kind of `name` in a task's process or thread directory at `level`,
/// from the level table's `d_type`; `None` for a name the table doesn't
/// have there.
pub(super) fn task_name_kind(name: &[u8], thread: bool, level: ProcLevel) -> Option<Kind> {
    levels::process_entries(thread, level)
        .iter()
        .find(|(entry, _)| entry.as_bytes() == name)
        .map(|(_, ty)| match *ty {
            libc::DT_DIR => Kind::Directory,
            libc::DT_LNK => Kind::Link,
            _ => Kind::File,
        })
}

/// A decision the walk takes instead of letting the call through.
#[derive(Debug)]
pub(super) enum Refusal {
    Errno(Errno),
    /// Unproved, where a clean errno would lie about why. The fallback is
    /// what a run that allows unsupported operations gets.
    Named {
        fallback: Errno,
        reason: String,
    },
}

pub(super) fn unproven(reason: String) -> Refusal {
    Refusal::Named {
        fallback: Errno::EACCES,
        reason,
    }
}

/// The operands of one call that the walk found absent in procfs, by operand
/// number. A socket call has one address to name here, its batch included,
/// since a batch stops at the first absent address.
///
/// This is what the walk hands the level check that runs after it
/// (`procfs_levels::refuse_procfs_name_outside_level`). The check may issue a
/// call with dashes substituted for an omitted name only where it dashes
/// every operand in the mask, because a substituted call is Linux's to walk
/// whole: an absent operand the check couldn't dash -- an alias through a
/// symbolic link, an absent task -- would otherwise go back to the kernel raw
/// beside a dashed sibling, which is the oracle the dispatch order used to
/// open.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AbsentMask(u8);

impl AbsentMask {
    pub(crate) const EMPTY: AbsentMask = AbsentMask(0);

    pub(crate) fn bits(self) -> u8 {
        self.0
    }

    pub(crate) fn from_bits(bits: u8) -> AbsentMask {
        AbsentMask(bits)
    }

    pub(crate) fn with(self, operand: usize) -> AbsentMask {
        // A call names a handful of operands, so an operand past the
        // mask is a table that outgrew it. Saying so beats a shift
        // that wraps onto another operand's bit.
        let bit = u32::try_from(operand)
            .ok()
            .and_then(|operand| 1_u8.checked_shl(operand))
            .expect("an absent mask holds eight operands; a wider table needs a wider mask");
        AbsentMask(self.0 | bit)
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn contains(self, operand: usize) -> bool {
        u32::try_from(operand)
            .ok()
            .and_then(|operand| 1_u8.checked_shl(operand))
            .is_some_and(|bit| self.0 & bit != 0)
    }

    /// The operand numbers in the mask, in order.
    pub(crate) fn operands(self) -> impl Iterator<Item = usize> {
        (0..8).filter(move |operand| self.contains(*operand))
    }
}

/// A call's number and its six argument registers, as both walks read them.
/// A handler that receives a converted call -- `open` and `creat` arrive as
/// an `Openat` -- carries these from dispatch instead, since the conversion
/// shifts registers and synthesizes flags, and a re-walk of the conversion
/// would decide a call the guest didn't make.
pub(crate) fn syscall_values(call: &Syscall) -> (Sysno, [usize; 6]) {
    let (sysno, args) = call.into_parts();
    (
        sysno,
        [
            args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
        ],
    )
}

/// What the walk decided about one call: the answer, or a call that may go on
/// to the level check with the operands it found absent.
pub(crate) enum ForeignWalk {
    Answered(Result<i64, Error>),
    Passed { absent: AbsentMask },
}

/// Where one operand's lookup ended, without what it reached. The per-call
/// drivers decide from this alone, which is what lets a unit test hold Linux's
/// order for every ending rather than for the ones a guest happens to make.
///
/// A last name is apart from a name on the way in both directions, because
/// that's the distinction a rename turns on: the kernel resolves a rename's
/// directories before it looks at either last name, so a missing or absent
/// last name doesn't stop it and a missing name on the way does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum OperandEnd {
    Reached,
    /// A last name missing in an ordinary directory. The screen can't say
    /// where it met `ENOENT`, so a screened lookup that failed below a
    /// missing name lands here too, and the driver walks more than Linux
    /// would rather than less.
    Missing,
    AbsentFinal,
    /// An absent procfs name with more below it, a trailing slash included,
    /// since [`components`] turns one into a `.` of its own.
    AbsentOnWay,
    /// The walk ended where Linux's would fail too, a bad anchor included.
    Failed,
    /// Linux would fail on the last name itself -- one past `NAME_MAX`, a
    /// regular file or a link loop with a trailing slash -- or a screen error
    /// that can't say where it stopped, as its `ENOENT` counts as a missing
    /// last name. A rename hasn't stopped here: it resolves both directories
    /// and compares mounts before either last name, so passing would let the
    /// kernel answer `EXDEV` for a live supervisor thread in the second
    /// operand and `ENOENT` for a number that names nothing.
    FailedFinal,
    /// A clean refusal on the last name itself, which Linux wouldn't reach
    /// until it had copied a rename's second spelling.
    RefusedFinal,
    /// A refusal on the way, or an unproved state anywhere. An unproved
    /// last name isn't deferred like a clean one: nothing says the kernel
    /// would stop before it, so the named refusal stands.
    RefusedEarly,
}

/// Why a procfs lookup ended at an absent name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AbsentKind {
    /// An entry omitted by `--proc` below an existing task or system directory
    /// (for example `/proc/self/limits` or `/proc/fs/nfsd`). The level check
    /// may substitute dashes for this leaf so Linux supplies the exact errno,
    /// or else returns `ENOENT`.
    OmittedLevel,
    /// A task Detcore's process table does not hold (such as `/proc/<T>` or
    /// `/proc/1/task/<T>`) or an un-dashable missing entry (such as a missing
    /// `fd`/`fdinfo`/`net` entry). The level check must never dash a deeper
    /// child below an absent task, because that would hand Linux the live host
    /// supervisor directory `/proc/<T>`.
    NotDashable,
}

/// One operand's outcome, with the verdict the call's stamps read where the
/// walk decided no refusal. An absent last name is `Missing` in the directory
/// that doesn't hold it and an absent name on the way is `Failed`, so
/// [`WalkVerdict`] needs no absence of its own and its consumers don't change.
pub(super) enum OperandOutcome {
    Reached {
        verdict: WalkVerdict,
        object: Option<WalkedObject>,
    },
    Missing(WalkVerdict),
    Absent {
        verdict: WalkVerdict,
        final_name: bool,
        /// True when the absent name itself was the final non-`.` component
        /// followed only by a trailing slash (Linux's `open_last_lookups`
        /// returns `EISDIR` for `O_CREAT` on such a spelling before resolving
        /// the missing entry).
        trailing_slash_final: bool,
        kind: AbsentKind,
    },
    Failed,
    FailedFinal,
    Refused {
        refusal: Refusal,
        final_name: bool,
    },
}

impl OperandOutcome {
    pub(super) fn end(&self) -> OperandEnd {
        match self {
            OperandOutcome::Reached { .. } => OperandEnd::Reached,
            OperandOutcome::Missing(_) => OperandEnd::Missing,
            OperandOutcome::Absent {
                final_name: true, ..
            } => OperandEnd::AbsentFinal,
            OperandOutcome::Absent { .. } => OperandEnd::AbsentOnWay,
            OperandOutcome::Failed => OperandEnd::Failed,
            OperandOutcome::FailedFinal => OperandEnd::FailedFinal,
            OperandOutcome::Refused {
                final_name: true, ..
            } => OperandEnd::RefusedFinal,
            OperandOutcome::Refused { .. } => OperandEnd::RefusedEarly,
        }
    }

    pub(super) fn absent_kind(&self) -> Option<AbsentKind> {
        match self {
            OperandOutcome::Absent { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// The verdict for the call's stamps, where the walk refused nothing.
    pub(super) fn verdict(&self) -> Option<WalkVerdict> {
        match self {
            OperandOutcome::Reached { verdict, .. }
            | OperandOutcome::Missing(verdict)
            | OperandOutcome::Absent { verdict, .. } => Some(verdict.clone()),
            OperandOutcome::Failed | OperandOutcome::FailedFinal => Some(WalkVerdict::Failed),
            OperandOutcome::Refused { .. } => None,
        }
    }

    /// A refusal the walk met where `more` names were still to come after the
    /// one it was deciding. Only a clean errno on the last name is final; a
    /// named refusal is early wherever it was met ([`OperandEnd`]).
    pub(super) fn refused(refusal: Refusal, more: bool) -> OperandOutcome {
        let final_name = !more && matches!(refusal, Refusal::Errno(_));
        OperandOutcome::Refused {
            refusal,
            final_name,
        }
    }

    /// A lookup Linux would fail, on the last name where `final_name`.
    pub(super) fn failed(final_name: bool) -> OperandOutcome {
        if final_name {
            OperandOutcome::FailedFinal
        } else {
            OperandOutcome::Failed
        }
    }

    /// A procfs name missing below `at`, where `more` names were still to come
    /// after it and `trailing_slash_final` says whether this absent component
    /// was directly followed by a trailing slash (and nothing else, not `./`).
    pub(super) fn absent(
        at: WalkedIdentity,
        more: bool,
        trailing_slash_final: bool,
        kind: AbsentKind,
    ) -> OperandOutcome {
        OperandOutcome::Absent {
            verdict: if more {
                WalkVerdict::Failed
            } else {
                WalkVerdict::Missing(at)
            },
            final_name: !more,
            trailing_slash_final,
            kind,
        }
    }

    pub(super) fn is_trailing_slash_final(&self) -> bool {
        matches!(
            self,
            OperandOutcome::Absent {
                trailing_slash_final: true,
                ..
            }
        )
    }
}

/// The facts a probe gives about one object. Nothing here is the host's to
/// show the guest; under record and replay the mask asks for no times, size
/// or owner, so a recording keeps none of them for the components the walk
/// touched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProbeStat {
    pub(super) mode: u32,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mnt: Option<u64>,
    pub(super) mount_root: bool,
}

impl ProbeStat {
    pub(super) fn kind(&self) -> Kind {
        match self.mode & libc::S_IFMT {
            libc::S_IFDIR => Kind::Directory,
            libc::S_IFLNK => Kind::Link,
            _ => Kind::File,
        }
    }

    /// Whether this object is on the same mount as `other`. Mount identity
    /// settles it where the kernel reported both, and different devices
    /// settle it the other way; a shared device with a mount identity
    /// missing settles nothing, since a bind of part of the same
    /// superblock shares the device (`None`).
    pub(super) fn same_mount(&self, other: &ProbeStat) -> Option<bool> {
        match (self.mnt, other.mnt) {
            (Some(one), Some(two)) => Some(one == two),
            _ if self.dev != other.dev => Some(false),
            _ => None,
        }
    }

    /// Single shared predicate for mount-proof verification (used by both
    /// async `prove_mount_at_launch_path` and sync
    /// `prove_mount_at_launch_path_sync` so they cannot drift): exact launch
    /// mount ID AND `STATX_ATTR_MOUNT_ROOT`.
    pub(super) fn is_launch_mount_root(&self, expected_mount_id: u64) -> bool {
        self.mnt == Some(expected_mount_id) && self.mount_root
    }
}

/// Why a probe didn't answer.
///
/// The two forms aren't interchangeable, which is why this isn't an
/// `Errno`. The walk synthesizes some of its errors itself -- a link
/// target that fills its buffer, a stat the kernel answered without a
/// type -- and giving those an errno invites a caller to read them as
/// Linux's answer to the guest. A review found exactly that: a probe
/// prefix that outgrew `PATH_MAX` came back as `ENAMETOOLONG`, the walk
/// treated it as a failure Linux would also give, and a lookup Linux
/// resolves perfectly well went through undecided.
#[derive(Clone, Debug)]
pub(super) enum ProbeError {
    Kernel(Errno),
    Synthesized(String),
}

impl ProbeError {
    pub(super) fn errno(&self) -> Option<Errno> {
        match self {
            ProbeError::Kernel(errno) => Some(*errno),
            ProbeError::Synthesized(_) => None,
        }
    }
}

/// What a failed probe means, decided in this one match rather than at
/// each call site: `Ok(failed)` where the error proves the guest's own
/// lookup fails, so the walk decides nothing and the kernel's error
/// stands, and the named unproved refusal everywhere else.
///
/// The proving set is an allowlist, because the domain is every error a
/// probe can meet and only these say what Linux would do with the
/// guest's call. A missing name, a name below a regular file, an
/// unsearchable directory, a closed descriptor, a link loop and a name
/// past `NAME_MAX` all end the guest's walk at the same place. Resource
/// errors (`EMFILE`, `ENFILE`, `ENOMEM`) belong to whoever holds the
/// descriptors, `EIO` and `ESTALE` say the filesystem wouldn't answer,
/// `EPERM` and `EINVAL` say the probe itself wasn't the guest's call,
/// and an unknown error says nothing at all. A synthesized error says
/// least of all, since no kernel ever gave it.
pub(super) fn probe_failed<T>(error: ProbeError, what: &str, failed: T) -> Result<T, Refusal> {
    match error {
        ProbeError::Kernel(
            Errno::ENOENT
            | Errno::ENOTDIR
            | Errno::EACCES
            | Errno::EBADF
            | Errno::ELOOP
            | Errno::ENAMETOOLONG,
        ) => Ok(failed),
        error => Err(unproven_probe(error, what)),
    }
}

/// What a failed probe that proves nothing gets, wherever it was met.
pub(super) fn unproven_probe(error: ProbeError, what: &str) -> Refusal {
    match error {
        ProbeError::Kernel(errno) => unproven(format!(
            "{what} failed with {errno}, which doesn't say what the guest's own lookup would do, \
             so Detcore cannot tell whether it reaches Hermit's init \
             (https://github.com/rrnewton/hermit/issues/4071)"
        )),
        ProbeError::Synthesized(reason) => unproven(format!(
            "{what} {reason}, so Detcore cannot tell whether the lookup reaches Hermit's init \
             (https://github.com/rrnewton/hermit/issues/4071)"
        )),
    }
}

/// Whether a probed step from `parent` to `stat` crossed a mount, where
/// `procfs` says the directory it started from is on procfs.
///
/// An unsettled comparison ([`ProbeStat::same_mount`]) on a procfs side is
/// refused by name: the child may be a bind of another part of the same
/// superblock, and naming it below its parent would name the wrong task.
/// The same comparison below an ordinary directory needs no refusal, since
/// a shared device puts the child on that ordinary superblock either way
/// and the walk names ordinary objects by nothing finer. No parent stat at
/// all proves neither, whatever side the step started from.
pub(super) fn crossed_mount(
    parent: Option<ProbeStat>,
    stat: &ProbeStat,
    procfs: bool,
) -> Result<bool, Refusal> {
    let Some(parent) = parent else {
        return Err(unproven(
            "a probed lookup started from a directory with no stat, so Detcore cannot tell \
             whether it crossed a mount (https://github.com/rrnewton/hermit/issues/4071)"
                .to_string(),
        ));
    };
    match stat.same_mount(&parent) {
        Some(same) => Ok(!same),
        None if procfs => Err(unproven(
            "a probe reported no mount identity for an object on procfs or the directory \
             above it, so Detcore cannot tell whether the lookup crossed a bind mount of \
             another part of procfs (https://github.com/rrnewton/hermit/issues/4071)"
                .to_string(),
        )),
        None => Ok(false),
    }
}

/// Whether a `..` from `current` is clamped by the guest's root, where
/// Linux compares mount and dentry together (`follow_dotdot`).
///
/// A different device or inode isn't the root, and the same object on the
/// same mount is. The same object with either mount identity missing
/// settles neither: it's the root or a bind of the same directory, which
/// Linux doesn't clamp. The `statx` fallback reports no mount identity, so
/// probing the real parent then let a guest chrooted into `/proc` escape
/// through a crossing the parent's different device appeared to settle.
/// That case refuses by name instead of guessing either way. A missing
/// stat isn't decided here; [`crossed_mount`] refuses a current directory
/// with none, and the walk's root always carries one.
pub(super) fn root_clamps_dotdot(
    current: Option<ProbeStat>,
    root: Option<ProbeStat>,
) -> Result<bool, Refusal> {
    let (Some(here), Some(there)) = (current, root) else {
        return Ok(false);
    };
    if here.dev != there.dev || here.ino != there.ino {
        return Ok(false);
    }
    match (here.mnt, there.mnt) {
        (Some(one), Some(two)) => Ok(one == two),
        _ => Err(unproven(
            "a probe reported no mount identity for the guest's root or for a directory \
             that is the same object as that root, so Detcore cannot tell the root, where \
             `..` stays, from a bind mount of that directory, where Linux climbs to the \
             bind's parent (https://github.com/rrnewton/hermit/issues/4071)"
                .to_string(),
        )),
    }
}

/// The identity a stamp may name the object `stat` probed by, refused where
/// the stamp was proved for a different device and inode. Callers ask this
/// only where the stamp is what would answer: a live naming that succeeds
/// corrects a stale stamp, and must not be refused for it. A stamp no probe
/// backed carries no identity to check, so it answers as it did.
pub(super) fn checked_stamp<'a>(
    stamp: &'a WalkedStamp,
    stat: &ProbeStat,
    what: &str,
) -> Result<&'a WalkedIdentity, Refusal> {
    if let Some(identity) = stamp.identity
        && identity != (stat.dev, stat.ino)
    {
        return Err(unproven(format!(
            "the stamp for {what} was proved for a different object than the one Detcore \
             probed, so it cannot name this one \
             (https://github.com/rrnewton/hermit/issues/4071)"
        )));
    }
    Ok(&stamp.at)
}

/// The directory a successful `chdir` or `chroot` landed in, probed
/// after the call: its device and inode, and the kernel's own name
/// for the same held directory where the walk's identity didn't
/// already settle it (`Detcore::probe_entered_directory`). The name
/// is `None` where it wasn't asked for, and where nothing could give
/// one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct EnteredDirectory {
    pub(super) identity: (u64, u64),
    pub(super) named: Option<WalkedIdentity>,
}

/// Whether the kernel's name for a directory is the walk's name for
/// it. A container procfs directory is named by its internal path,
/// whichever mount provenance either side proved: the walk keeps its
/// own provenance where the paths agree, since it proved the route
/// the lookup took. An outer procfs directory also has to be on the
/// same superblock, and an ordinary directory is named by nothing
/// finer, as the walk names it. Nothing crosses between the three.
fn same_directory_name(walked: &WalkedIdentity, named: &WalkedIdentity) -> bool {
    match (walked, named) {
        (WalkedIdentity::Ordinary, WalkedIdentity::Ordinary) => true,
        (
            WalkedIdentity::Procfs(walked)
            | WalkedIdentity::BoundProcfs {
                internal: walked, ..
            },
            WalkedIdentity::Procfs(named)
            | WalkedIdentity::BoundProcfs {
                internal: named, ..
            },
        ) => walked == named,
        (
            WalkedIdentity::OuterProcfs {
                dev: walked_dev,
                internal: walked,
            },
            WalkedIdentity::OuterProcfs {
                dev: named_dev,
                internal: named,
            },
        ) => walked_dev == named_dev && walked == named,
        _ => false,
    }
}

/// The stamp a directory the guest has just entered may keep, where
/// the probe made after the call agrees with the walk. Storing the
/// probed device and inode alone would prove only which directory
/// the thread is in, not that the walk's name for it is right: the
/// object behind a placeholder descriptor on ptrace is procfs's
/// root, so a call that landed there while the walk said `/3/fd`
/// would leave an inode that made every later check pass under the
/// wrong name. So the probe has to compare:
///
/// 1. The walk had a device and inode, and the probe gave the same
///    ones: keep the stamp.
/// 2. Otherwise the kernel's own name for the entered directory has
///    to equal the walk's ([`same_directory_name`]): keep it, with
///    the probed device and inode. That covers a logical walk over
///    the model, which probed nothing real, and a procfs directory
///    Linux gave a new inode number once its unused entry was
///    evicted, which the working directory or root now holds in
///    place.
/// 3. Otherwise there's no stamp, a failed probe included. The call
///    itself has already succeeded and Detcore can't undo it, so it
///    isn't refused here; a later lookup asks the kernel again, and
///    one that only the stamp could name refuses by name
///    (`identify_anchor`).
///
/// A replayed identity is the exception: replay's directory isn't
/// the recorded object, so probing it would prove the wrong thing,
/// and the log's identity stands as the walk left it.
pub(super) fn entered_stamp(
    at: WalkedIdentity,
    walked: Option<(u64, u64)>,
    probed: Option<EnteredDirectory>,
    replaying: bool,
) -> Option<WalkedStamp> {
    if replaying {
        return Some(WalkedStamp {
            at,
            identity: walked,
        });
    }
    let probed = probed?;
    (walked == Some(probed.identity)
        || probed
            .named
            .as_ref()
            .is_some_and(|named| same_directory_name(&at, named)))
    .then_some(WalkedStamp {
        at,
        identity: Some(probed.identity),
    })
}

/// The stamp a descriptor may answer from, where it has both a walked
/// identity and the device and inode that identity was proved for. A
/// descriptor's cached stat is missing where metadata virtualization
/// is off (`add_fd_with_stat` takes no `fstat` then), and a directory
/// the walk entered logically or found removed has no stat either. In
/// each case there's no old identity to check a fresh probe against,
/// and probing now would only check the probe against itself, so the
/// stamp is dropped: a live naming still settles the directory, and
/// where nothing can, `identify_anchor` refuses it by name
/// instead of trusting a copy a sharing sibling may have moved.
pub(super) fn descriptor_stamp(
    at: Option<WalkedIdentity>,
    identity: Option<(u64, u64)>,
) -> Option<WalkedStamp> {
    Some(WalkedStamp {
        at: at?,
        identity: Some(identity?),
    })
}

/// The container procfs path a stamp may name the object `stat` probed by,
/// where it has one ([`checked_stamp`]).
pub(super) fn stamp_procfs_path(
    stamp: Option<&WalkedStamp>,
    stat: &ProbeStat,
    what: &str,
) -> Result<Option<PathBuf>, Refusal> {
    match stamp {
        Some(stamp) => Ok(checked_stamp(stamp, stat, what)?
            .procfs_path()
            .map(Path::to_path_buf)),
        None => Ok(None),
    }
}

/// What a failed read of a file's contents means, which isn't the
/// lookup question above and doesn't share its proving set.
///
/// The file an exec reached is already open, so the errors a lookup
/// ends on say nothing here: `EBADF` is what reading an `O_PATH` or
/// write-only descriptor gives, and Linux runs both, while `EACCES`
/// and the rest leave the kernel reading a file Detcore couldn't.
/// `EINVAL` alone proves the kernel declines the image, because it's
/// an offset no `loff_t` holds and the kernel's own read of that
/// offset fails the same way. A short read is the other decline, and
/// the callers tell it apart from an error already. Everything else
/// stops by name, where these two reads used to swallow every error
/// and let the kernel execute the image unwalked.
pub(super) fn contents_failed<T>(error: ProbeError, what: &str, declined: T) -> Result<T, Refusal> {
    match error {
        ProbeError::Kernel(Errno::EINVAL) => Ok(declined),
        error => Err(unproven_probe(error, what)),
    }
}

/// A descriptor the walk opened and still holds, in whichever process
/// opened it.
///
/// Dropping the last handle on it closes it, which is what keeps a long
/// walk from holding a descriptor for every directory it passed
/// through: the walk is linear, so it needs the directory it's in, its
/// anchors, and little else. A recorded close is an event the walk has
/// to make itself, at a moment the recording decides, so a recorded
/// descriptor goes on the walk's pending list when it drops and the
/// next probe closes it first. Drops happen where the program puts
/// them, so that order is the same in both phases.
///
/// The two forms aren't interchangeable, and a bare number with an
/// optional pending list let them be. A descriptor the tool opened is
/// the tool's however the walk is recording, so it holds its
/// [`ToolDescriptor`](crate::r#unsafe::ToolDescriptor) and its drop
/// closes it here; queueing that number for a recorded close would
/// instead close whatever the guest held under the same number. A
/// recorded descriptor is the guest's, where only the walk's own
/// recorded probe can close it, so it never claims tool ownership.
pub(super) enum HeldFd {
    Tool(crate::r#unsafe::ToolDescriptor),
    Recorded {
        fd: RawFd,
        pending: Arc<Mutex<Vec<RawFd>>>,
    },
}

impl HeldFd {
    /// The number probes name this descriptor by, in its own process.
    pub(super) fn number(&self) -> RawFd {
        match self {
            Self::Tool(fd) => fd.as_raw_fd(),
            Self::Recorded { fd, .. } => *fd,
        }
    }
}

impl Drop for HeldFd {
    fn drop(&mut self) {
        if let Self::Recorded { fd, pending } = self {
            pending
                .lock()
                .expect("pending walk descriptors mutex poisoned")
                .push(*fd);
        }
        // A tool descriptor closes itself as its owner drops, below.
    }
}

/// Provenance of a `Handle::Logical` procfs directory on backends without host
/// guest-task handles (KVM) or placeholder directories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum LogicalMount {
    /// Proved canonical `/proc` mounted at guest root (`mountpoint == "/proc"`,
    /// `root == "/"` with `!walker.changed_root`), where `..` from `/` lands
    /// on the guest's root and `..` below `/` stays inside `/proc`.
    StandardProc,
    /// Proved container procfs bind mount observed directly in
    /// `container_mount_table` with `!walker.changed_root`: `..` strictly below
    /// `mount_root` stays inside the mount, while `..` at `mount_root` opens
    /// `mountpoint.parent()`, verifies `statx(parent, basename).mnt == Some(mount_id)`
    /// (failing closed if an ancestor was renamed), and re-identifies the
    /// parent via `identify_anchor`.
    BoundMount(crate::procfs::BoundProcfsMount),
    /// Hidden/unlisted bind mount, post-chroot descriptor, or unproved
    /// mountpoint: stepping `..` cannot prove where the parent lands without a
    /// real kernel handle, so `walk_dotdot` fails closed (`unproven`).
    UnprovedParent,
}

/// Result of stepping `..` from a `Handle::Logical` procfs directory.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum LogicalDotdot {
    /// Climb out of canonical `/proc` (or a root mountpoint) to the guest's
    /// root directory.
    WalkRoot,
    /// Climb one level inside the same logical procfs mount.
    Parent(PathBuf),
    /// Climb out of a proven bind mount at its `mount_root` into the parent
    /// directory of its `mountpoint`, verifying that `parent / child_name`
    /// still carries `expected_mount_id` before trusting the parent.
    ClimbToPath {
        parent: PathBuf,
        child_name: Vec<u8>,
        expected_mount_id: u64,
    },
}

/// Identity, type, and flag metadata captured when
/// `authenticate_pending_descriptors` discovers an unmodeled descriptor during
/// record so replay restores the same `FdType` (`Rng`/`Pty`/`Inotify`/etc.),
/// `(st_dev, st_ino, st_mode, st_rdev, st_size)`, and `fd_flags`/`status_flags`
/// without collapsing onto `/dev/null` (unused `stat` fields such as
/// nlink/uid/gid/times default from `/dev/null`).
#[derive(Clone, Copy)]
pub(super) struct DiscoveredMeta {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mode: u32,
    pub(super) rdev: u64,
    pub(super) size: i64,
    pub(super) is_inotify: bool,
    pub(super) fd_flags: i32,
    pub(super) status_flags: i32,
}

/// How the walk probes below a directory it has reached.
///
/// A real handle is a descriptor for that directory itself, opened `O_PATH`
/// and not following the last name, so it names the object the probe
/// classified rather than whatever a spelling of it reaches now. Each name is
/// then one `openat` below that descriptor, and no prefix grows however many
/// links the lookup splices in. A logical handle has nothing to probe: procfs
/// on a backend whose guest threads aren't host tasks, and a placeholder
/// directory, whose object isn't the directory it stands for.
#[derive(Clone)]
pub(super) enum Handle {
    Real {
        dirfd: RawFd,
        /// Keeps a descriptor the walk opened alive while any handle
        /// names it; `None` for the guest's own descriptor and for
        /// `AT_FDCWD`.
        _owned: Option<Arc<HeldFd>>,
    },
    /// Descriptor-free path handle used ONLY by an in-guest tool when the
    /// guest has filled `RLIMIT_NOFILE` (`EMFILE`), so walking ordinary or
    /// procfs paths allocates zero descriptors. Carries `_owned` from any
    /// walk-owned `Handle::Real` base descriptor so dropping the parent never
    /// closes `base` out from under subsequent `statx`/`readlinkat` calls.
    /// `follow` is `true` for an already-followed anchor or magic-link target
    /// (`flags = 0`) and `false` for a stepped component (`AT_SYMLINK_NOFOLLOW`).
    Path {
        base: RawFd,
        _owned: Option<Arc<HeldFd>>,
        prefix: Vec<u8>,
        follow: bool,
    },
    /// Ordinary working directory whose path `getcwd` cannot render (removed
    /// or longer than `PATH_MAX`) on a backend where the tool cannot name
    /// guest descriptors (KVM): `..` climbs via `read_climbed_directory`.
    UnrenderedCwd,
    /// Ordinary subdirectory reached below `UnrenderedCwd` or
    /// `RemovedOrdinary`, carrying both its `base` dirfd (`AT_FDCWD` or the
    /// removed descriptor) and relative path `rel` so child probes, symlink
    /// reads, `.` and `..` stay anchored to the exact same base object.
    UnrenderedSubdir {
        base: RawFd,
        rel: Vec<u8>,
    },
    /// Ordinary directory descriptor removed after open on a backend where
    /// the tool cannot name guest descriptors (KVM): `.` stays ordinary,
    /// children are `Missing`, and `..` climbs through the executor.
    RemovedOrdinary {
        fd: RawFd,
    },
    Logical(LogicalMount),
}

impl Handle {
    pub(super) fn logical(&self) -> bool {
        matches!(self, Handle::Logical(_))
    }

    pub(super) fn logical_mount(&self) -> LogicalMount {
        match self {
            Handle::Logical(mount) => mount.clone(),
            _ => LogicalMount::UnprovedParent,
        }
    }

    /// Derive a descriptor-free `Handle::Path` child from `parent` under
    /// in-guest `EMFILE`, cloning any walk-owned `Arc<HeldFd>` so dropping
    /// `parent` never closes `base` out from under subsequent `statx`/
    /// `readlinkat` calls.
    pub(super) fn step_path_handle(
        parent: &Handle,
        suffix: Vec<u8>,
        follow: bool,
    ) -> Option<Handle> {
        match parent {
            Handle::Real { dirfd, _owned } => Some(Handle::Path {
                base: *dirfd,
                _owned: _owned.clone(),
                prefix: suffix,
                follow,
            }),
            Handle::Path { base, _owned, .. } => Some(Handle::Path {
                base: *base,
                _owned: _owned.clone(),
                prefix: suffix,
                follow,
            }),
            _ => None,
        }
    }

    pub(super) fn fd(&self) -> Option<RawFd> {
        match self {
            Handle::Real { dirfd, .. } => Some(*dirfd),
            Handle::Path { .. }
            | Handle::UnrenderedCwd
            | Handle::UnrenderedSubdir { .. }
            | Handle::RemovedOrdinary { .. }
            | Handle::Logical(_) => None,
        }
    }

    /// A descriptor the walk doesn't own: the guest's own, or `AT_FDCWD`.
    pub(super) fn borrowed(dirfd: RawFd) -> Handle {
        Handle::Real {
            dirfd,
            _owned: None,
        }
    }
}

/// Join one component `name` onto a `Handle::Path` prefix, enforcing
/// `PATH_MAX` so a descriptor-free fallback walk never passes an overlong
/// spelling.
pub(super) fn join_path_prefix(prefix: &[u8], name: &[u8]) -> Result<Vec<u8>, ProbeError> {
    let mut joined = Vec::with_capacity(prefix.len() + 1 + name.len());
    joined.extend_from_slice(prefix);
    if !joined.ends_with(b"/") {
        joined.push(b'/');
    }
    joined.extend_from_slice(name);
    if joined.len() >= PATH_MAX {
        return Err(ProbeError::Synthesized(
            "prefix exceeded PATH_MAX while descriptor table was full".to_string(),
        ));
    }
    Ok(joined)
}

/// How the walk can read the contents of a file it reached, where it
/// can: the interpreter chain has to read that file, and re-resolving
/// the spelling the guest passed wouldn't name it in the tool's view.
#[derive(Clone)]
pub(super) enum Source {
    /// A name below a directory descriptor, which is how the walk
    /// reached almost everything. The parent and the name, rather than
    /// only a descriptor on the file, because reopening an `O_PATH`
    /// descriptor for reading means going through a procfs descriptor
    /// link that a chrooted guest may not have.
    Below(Handle, Vec<u8>),
    /// A descriptor of the guest's own, named by an empty pathname or
    /// by a magic link the model answered.
    Descriptor(RawFd),
    /// A path in the tool's view, where the tool holds no guest
    /// descriptor at all (KVM) and Detcore's own state knows one.
    Path(PathBuf),
}

/// A file the walk reached: where it is, what the probe said where one
/// ran, and how to read it where the walk can.
///
/// `stat` stays optional here on purpose. A modeled procfs file has no
/// honest device, inode or mount, and inventing ones would poison the swap
/// and mount checks that read real stats; a stamped descriptor, the
/// caller's own image and a descriptor link the model answered can also
/// arrive without one, because nothing had to probe them to place them. The
/// interpreter chain is where that absence used to do damage, since every
/// `is_some_and` guard there turned itself off and a symlink, a FIFO or a
/// script with no execute bit reached the open. So the chain doesn't take
/// this type at all past its gate ([`ExecObject`]).
#[derive(Clone)]
pub(super) struct WalkedObject {
    pub(super) at: WalkedIdentity,
    pub(super) stat: Option<ProbeStat>,
    pub(super) source: Option<Source>,
}

/// A file Linux reaches a format handler for, as far as the walk can prove
/// before it opens anything: a regular file with an execute bit somewhere,
/// its real stat, and the means to read it.
///
/// Nothing here is optional, which is the whole point. The chain's guards
/// can't skip, the swap check after the open always has an identity to
/// compare, and reopening a descriptor can't be asked to prove a file
/// against a stat nobody took. `Detcore::prove_exec_object` is the only
/// way to make one.
pub(super) struct ExecObject {
    pub(super) stat: ProbeStat,
    pub(super) source: Source,
}

/// Whether a stat alone says Linux doesn't reach a format handler: the file
/// isn't regular, or it has no execute bit at all.
///
/// The container root doesn't help with either one, and the kernel answers
/// both before it looks an interpreter up, so walking the chain first gave
/// a mode-0644 script its interpreter's `ENOENT` and opened a FIFO whose
/// writer then woke. An execute bit the guest can't use isn't decided here,
/// since only a probe with the guest's credentials knows it
/// (`Detcore::walked_executable`), and a `noexec` mount is the same
/// question.
pub(super) fn exec_stat_declines(stat: ProbeStat) -> bool {
    stat.mode & libc::S_IFMT != libc::S_IFREG || stat.mode & 0o111 == 0
}

/// Whether a descriptor's own records prove it isn't on procfs: the
/// backend's link fact names an anonymous object, or its cached stat
/// isn't procfs-shaped.
///
/// Both halves need their guard, because each one used to accept the
/// absence of its own evidence. An empty link fact doesn't start with `/`
/// either, and it names nothing at all rather than a pipe or a socket.
/// `may_be_procfs` wants an anonymous device with 1024-byte blocks, while
/// the KVM executor's synthetic procfs reports 4096-byte blocks on its own
/// device, so a synthetic procfs file read as proved ordinary there.
/// Descriptor authentication leans on this now, which is what turns a false
/// proof into a route.
pub(super) fn descriptor_facts_prove_ordinary(
    link: Option<&[u8]>,
    stat: Option<(u64, i64)>,
) -> bool {
    if link.is_some_and(|text| !text.is_empty() && !text.starts_with(b"/")) {
        return true;
    }
    stat.is_some_and(|(device, block_size)| {
        device != crate::procfs_inode::KVM_SYNTHETIC_PROC_DEVICE
            && !crate::procfs_inode::may_be_procfs(device, block_size)
    })
}

/// The verdict for an object the walk reached, carrying the device and
/// inode its probe reported where one ran ([`WalkVerdict::Reached`]).
pub(super) fn reached_verdict(at: WalkedIdentity, stat: Option<ProbeStat>) -> WalkVerdict {
    WalkVerdict::Reached {
        at,
        identity: stat.map(|stat| (stat.dev, stat.ino)),
    }
}

impl WalkedObject {
    pub(super) fn bare(at: WalkedIdentity) -> WalkedObject {
        WalkedObject {
            at,
            stat: None,
            source: None,
        }
    }
}

/// A directory the walk has reached: where it is, how to probe below it, and
/// what the probe that reached it said, where one ran. A real handle always
/// carries that stat, since every route to one probed the directory it
/// opened; only a logical directory, which the model answered, has none.
/// The mount comparisons lean on that, and one asked about a directory
/// with no stat refuses rather than answering ([`crossed_mount`]).
#[derive(Clone)]
pub(super) struct Dir {
    pub(super) at: WalkedIdentity,
    pub(super) handle: Handle,
    pub(super) stat: Option<ProbeStat>,
}

impl Dir {
    pub(super) fn internal(&self) -> Option<&Path> {
        self.at.procfs_path()
    }
}

/// A procfs link, by what following it means.
#[derive(Clone, Copy, Debug)]
pub(super) enum ProcLink {
    /// `self`, or `thread-self`.
    Selector { thread: bool },
    /// `self` or `thread-self` on a pre-existing outer host `proc` superblock:
    /// splices the calling guest's own outer PID/TID components from the outer
    /// mount root rather than reading the supervisor's `self`.
    OuterSelector {
        outer_tgid: i32,
        outer_tid: Option<i32>,
    },
    /// The root's `net` or `mounts`, which lead into the caller's directory.
    Own(&'static [u8]),
    /// A task's `cwd`, `root` or `exe`.
    Magic {
        task: BoundTask,
        name: &'static [u8],
    },
    /// A task's `fd/<n>`.
    Descriptor { task: BoundTask, fd: i32 },
    /// A task's `ns/<name>`, which leads to nsfs and nowhere below it.
    Namespace,
}

/// Which probe implementation a walk runs.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Mode {
    /// The tool probes its own view.
    Run,
    /// Every probe goes through the recording.
    Record,
}

/// One transient page for a whole recorded walk, mapped before the first
/// probe and unmapped after the last whatever the paths turn out to be:
/// replay compares the raw argument registers of every forwarded call, so
/// the page's size and the moment it's mapped can't depend on a path.
pub(super) struct ProbePage(pub(super) usize);

pub(super) const WALK_PAGE: usize = 16384;
pub(super) const WALK_PATH: usize = 0;
pub(super) const WALK_LINK: usize = 4096;
pub(super) const WALK_STATX: usize = 8192;
pub(super) const WALK_HOW: usize = 8448;
pub(super) const WALK_SOCK: usize = 8480;
pub(super) const WALK_STATFS: usize = 8512;
/// Contents an exec probe reads: a page, which is also the largest a
/// `PT_INTERP` name can be.
pub(super) const WALK_DATA: usize = 12288;
pub(super) const WALK_DATA_LEN: usize = 4096;

impl ProbePage {
    pub(super) fn at(&self, offset: usize) -> usize {
        self.0 + offset
    }

    pub(super) fn addr(&self, offset: usize) -> AddrMut<'static, u8> {
        AddrMut::from_raw(self.at(offset)).expect("inside the walk page")
    }
}

/// A failure of the recording machinery, or of the page a recorded walk
/// needs: continuing would consume a different event than the other run did,
/// so the run stops, as it does for a classifying `fstat`.
pub(super) fn tool_failure(what: &str) -> Error {
    Error::Tool(anyhow::anyhow!(
        "cannot walk a path under record and replay: {what}; continuing would consume a \
         different event than the other run did"
    ))
}

/// The state one call's walk carries across its operands.
///
/// The caches are per walk on purpose. A cache shared across threads would
/// make one thread's recorded probe count depend on another's history, and a
/// task answer held for the whole walk is also one scheduler round trip per
/// task boundary rather than one per name.
pub(super) struct Walker {
    pub(super) mode: Mode,
    /// Whether the tool runs outside the guest, so its root and working
    /// directory aren't the guest's.
    pub(super) outside: bool,
    /// Whether guest threads are host tasks the tool can name through procfs.
    pub(super) can_name: bool,
    /// Whether the kernel numbers the container's tasks with numbers of its
    /// own that the walk has to map back (a registered physical tid).
    pub(super) kernel_numbers: bool,
    pub(super) changed_root: bool,
    pub(super) page: Option<ProbePage>,
    /// Recorded descriptors whose last handle has dropped, closed by
    /// the next probe (see [`HeldFd`]).
    pub(super) pending: Arc<Mutex<Vec<RawFd>>>,
    /// Whether the screen may run, proved once per walk from the
    /// guest's root itself rather than from a shadow of it
    /// ([`Detcore::screen_honest`]).
    pub(super) screen_honest: Option<bool>,
    /// The caller's pid and tid in the container's numbers, which is what
    /// procfs's own selectors name in a nested namespace too, since the
    /// mount belongs to the container's.
    pub(super) caller: (i32, i32),
    /// The same, in the kernel's numbers, asked for only where a selector
    /// needs spelling for a real probe.
    pub(super) caller_kernel: Option<(i32, i32)>,
    pub(super) root: Option<Dir>,
    pub(super) cwd: Option<Dir>,
    pub(super) tasks: BTreeMap<(i32, Option<i32>), TaskFacts>,
    pub(super) init: Option<bool>,
    pub(super) numbers: BTreeMap<i32, Option<i32>>,
    /// Cached `st_dev` of container PID 1's pre-namespace `outer_proc_root`
    /// handle (populated lazily once per walk if a foreign procfs superblock
    /// is encountered). Only a launch-table `proc` superblock whose `st_dev`
    /// equals this proved device may be classified as `OuterProcfs`; any other
    /// foreign `proc` superblock (e.g. an ancestor host `/proc` bind-mounted
    /// inside a nested container) fails closed as `UnprovedForeign`.
    pub(super) proved_outer_dev: Option<Option<u64>>,
}

/// What the process table said of one task, held whole for the rest of a
/// walk. Existence alone isn't enough: a zombie leader's `cwd`, `root`,
/// `exe` and descriptors are `ENOENT` on Linux even where the caller shared
/// everything with it, because the leader's filesystem and descriptor
/// pointers are gone, and only `without_mm` says so.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TaskFacts {
    pub(super) exists: bool,
    pub(super) without_mm: bool,
    /// How many guest tasks have held each number, which is what separates
    /// a guest task that's gone from a number no guest ever held where a
    /// pinned descriptor names either.
    pub(super) process_incarnation: u32,
    pub(super) thread_incarnation: Option<u32>,
}

/// Which thread a procfs name describes, beside the caller.
///
/// `/proc/<tgid>/{root,cwd,fd}` belong to the thread group leader, while
/// `/proc/<tgid>/task/<tid>/...` and a thread named at the top level belong
/// to that thread, and a `CLONE_THREAD` thread need share neither the
/// leader's filesystem information nor its descriptor table. A test on the
/// process number therefore proxies per-thread kernel objects by the group,
/// which is how a thread without `CLONE_FS` walked its own root, found
/// nothing refused there, and let Linux resolve the leader's `/proc/1`
/// instead. The thread the name describes is `thread.unwrap_or(process)` in
/// all three spellings, so that's what gets compared.
///
/// Keeping the leader apart from every other thread matters for
/// compatibility rather than safety. Detcore holds exact local proof of
/// whether the caller shares the leader's objects
/// ([`relation_shares_fs`], [`relation_shares_files`]), and `self` resolves
/// to the leader, so an exact-thread test alone would break ordinary
/// pthreads opening `/proc/self/cwd/...` wherever a landing can't be named.
/// No such proof exists for a sibling, whose clone-time sharing the caller's
/// state doesn't describe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TaskRelation {
    Caller,
    Leader,
    Other,
}

/// The relation of `task` to a caller whose process and thread numbers are
/// `caller`. The caller wins where it leads its group, since its two numbers
/// are then one.
pub(super) fn task_relation(caller: (i32, i32), task: BoundTask) -> TaskRelation {
    let tid = task.thread.unwrap_or(task.process);
    if tid == caller.1 {
        TaskRelation::Caller
    } else if tid == caller.0 {
        TaskRelation::Leader
    } else {
        TaskRelation::Other
    }
}

/// Whether the caller's root and working directory are the named task's:
/// its own, or its leader's where it wasn't created apart from the leader's
/// filesystem information. Clone-time sharing can't split later, because
/// `unshare` refuses every flag that asks for anything, which is what makes
/// the local flag sound.
pub(super) fn relation_shares_fs(relation: TaskRelation, fs_apart_from_leader: bool) -> bool {
    match relation {
        TaskRelation::Caller => true,
        TaskRelation::Leader => !fs_apart_from_leader,
        TaskRelation::Other => false,
    }
}

/// Whether the caller's descriptor table is the named task's, as
/// [`relation_shares_fs`] decides the directories. The table's identity is
/// exact where the filesystem flag is a shadow, so a leader's table is the
/// caller's only where the caller still holds the process's.
pub(super) fn relation_shares_files(relation: TaskRelation, holds_process_files: bool) -> bool {
    match relation {
        TaskRelation::Caller => true,
        TaskRelation::Leader => holds_process_files,
        TaskRelation::Other => false,
    }
}

/// What a call asks of a file of Hermit's init, where it asks anything the
/// walk has to answer. A boolean can't say it, because Detcore's canonical
/// answers differ by call and an alias has to get whatever the canonical name
/// gets, which isn't one errno.
///
/// The guest doesn't own these files and no capability of its namespace
/// reaches them ([`Detcore::rendered_file_access`]),
/// and `io` is readable by its owner alone. So a write, a truncation and the
/// current time want write permission the guest hasn't got, an explicit time
/// and a `chmod` want the owner, and no file here has an execute bit. That's
/// `path_request_answer` in `rendered_procfs`, restated for the files the walk
/// reaches however the guest spelled them, the served ones included: the walk
/// used to check only the modeled files, so the supervisor's `statm` opened
/// for writing through a symbolic link and `comm` took new timestamps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InitAccess {
    /// Nothing the walk answers: a read or a stat, and every call on a second
    /// operand. An extended-attribute change is here too, unclaimed rather
    /// than decided, since no guest case pins what an alias of one gets.
    None,
    /// A write open or a truncation.
    Write,
    /// An `access` probe for this mode, whose arguments Linux has already
    /// checked.
    Access(i32),
    /// Setting the times to now, by a NULL `times` or two `UTIME_NOW`.
    CurrentTime,
    /// Any other time, one `UTIME_NOW` beside one `UTIME_OMIT` included,
    /// which needs the owner as an explicit time does.
    ExplicitTime,
    /// A nanosecond count out of range, which Linux reports only where the
    /// lookup reached the file.
    InvalidTime,
    Chmod,
}

impl InitAccess {
    /// What this call gets on a file the init answers `answer` for, where the
    /// walk answers it at all. A file with more names below it never arrives
    /// here, since Linux's walk fails it first, and neither do the init's
    /// directories: Linux refuses a `chmod` of a procfs directory itself, and
    /// no guest case yet pins their times.
    pub(super) fn refusal(self, answer: Option<InitAnswer>) -> Option<Errno> {
        let Some(InitAnswer::Modeled | InitAnswer::Io | InitAnswer::Served) = answer else {
            return None;
        };
        match self {
            InitAccess::None => None,
            InitAccess::Write | InitAccess::CurrentTime => Some(Errno::EACCES),
            InitAccess::ExplicitTime | InitAccess::Chmod => Some(Errno::EPERM),
            InitAccess::InvalidTime => Some(Errno::EINVAL),
            InitAccess::Access(mode) => {
                let refused = mode & libc::X_OK != 0
                    || mode & libc::W_OK != 0
                    || (mode & libc::R_OK != 0 && answer == Some(InitAnswer::Io));
                refused.then_some(Errno::EACCES)
            }
        }
    }
}

/// What a call does with the last name of one operand.
#[derive(Clone, Copy)]
pub(super) struct Operand {
    pub(super) follow_final: bool,
    /// True for `rename`/`renameat`/`renameat2`, whose Linux `filename_parentat`
    /// resolves only the parent directory before moving to the second operand
    /// and strips trailing slashes on the final name without following a final
    /// symlink (while keeping an explicit `/.` as its own component so the name
    /// before `/.` is part of the parent lookup).
    pub(super) parent_only: bool,
    pub(super) access: InitAccess,
    /// Whether the caller needs the object itself and not only the
    /// verdict, which an exec does and an ordinary path call doesn't:
    /// a screened lookup then pays one more probe for its mode.
    pub(super) object: bool,
    /// Whether this operand creates a descriptor, so an allowed procfs
    /// object the model answered bare pays one stat probe where something
    /// real exists. The backstop needs that identity to prove an
    /// unnameable descriptor is the object the walk decided; no other
    /// call hands the guest a descriptor to compare, and a screened
    /// lookup is ordinary by construction, so neither pays.
    pub(super) identity: bool,
}

/// The names of a spelling, every `.` and `..` included. Split on the bytes,
/// since `Path::components` drops a `.` that isn't first and that changes how
/// a lookup ends (`stat/.` is ENOTDIR, `cwd/.` follows the link).
///
/// A trailing slash becomes a `.` of its own, because it does the same
/// work in Linux's full-path walk: the name before it has more below it, so a
/// regular file there is ENOTDIR and a link is followed, whatever the
/// call does with a last link. Spliced link text goes through here too, so a
/// link to `/proc/1/environ/` ends the same way.
pub(super) fn components(spelling: &[u8]) -> VecDeque<Vec<u8>> {
    let mut names = components_without_trailing_slash(spelling);
    if spelling.len() > 1 && spelling.ends_with(b"/") {
        names.push_back(b".".to_vec());
    }
    names
}

/// The names of a spelling for Linux's `filename_parentat` (`rename` family):
/// trailing slashes are stripped without appending a synthetic `.`, while any
/// explicit `/.` stays in the queue so the component before `/.` is walked as
/// part of the parent directory.
pub(super) fn components_without_trailing_slash(spelling: &[u8]) -> VecDeque<Vec<u8>> {
    spelling
        .split(|byte| *byte == b'/')
        .filter(|name| !name.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// A process or thread number as procfs spells it: decimal, with no
/// leading zero, since Linux names nothing `03` (`name_to_int`) and no
/// task is numbered 0. Descriptor numbers aren't this helper's alone,
/// because stdin is `fd/0`: the descriptor sites add that zero back
/// explicitly, so `decimal(b"0")` answering `None` doesn't drop it.
pub(super) fn decimal(name: &[u8]) -> Option<i32> {
    if name.first() == Some(&b'0') || name.is_empty() || !name.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(name).ok()?.parse().ok()
}

/// An internal procfs path from its names: `/` for none.
pub(super) fn internal_path(names: &[&[u8]]) -> PathBuf {
    let mut path = PathBuf::from("/");
    for name in names {
        path.push(OsStr::from_bytes(name));
    }
    path
}

/// The names of an internal procfs path.
pub(super) fn internal_names(path: &Path) -> Vec<Vec<u8>> {
    path.as_os_str()
        .as_bytes()
        .split(|byte| *byte == b'/')
        .filter(|name| !name.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// `path` with its last name taken off, and `/` for the root itself.
pub(super) fn internal_parent(path: &Path) -> PathBuf {
    path.parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
}

/// `struct open_how`, as the screen passes it.
pub(super) fn open_how(nofollow: bool) -> [u8; 24] {
    let mut how = [0u8; 24];
    let flags = libc::O_PATH | libc::O_CLOEXEC | if nofollow { libc::O_NOFOLLOW } else { 0 };
    how[..8].copy_from_slice(&(flags as u64).to_ne_bytes());
    how[16..].copy_from_slice(&libc::RESOLVE_NO_XDEV.to_ne_bytes());
    how
}

/// Whether a screen's answer proves the lookup crossed no mount. Success and
/// the errors a walk meets before any crossing do; `EMFILE`, `ENFILE`,
/// `ENOSYS`, `ENOMEM`, `ELOOP` and `EXDEV` itself prove nothing, so those
/// walks go component by component instead of being decided by a probe that
/// couldn't run.
pub(super) fn screen_proves_ordinary(answer: &Result<u64, Errno>) -> bool {
    matches!(
        answer,
        Ok(_) | Err(Errno::ENOENT | Errno::ENOTDIR | Errno::EACCES | Errno::ENAMETOOLONG)
    )
}

/// Whether Detcore must intercept `sysno` (including under
/// `--passthru-opt`) and run descriptor authentication before dispatch,
/// which is a call that may name a file descriptor in a register,
/// relative path operand, or memory buffer (`descriptors_named_by`) and
/// that dispatch doesn't refuse first. The wiring layer's census will
/// partition every pinned syscall against this.
///
/// A call Detcore refuses in every configuration isn't here, however many
/// descriptors its arguments carry. Dispatch answers `landlock_add_rule`
/// and the `io_uring` three with a fixed `ENOSYS` before it looks at an
/// argument, and the kernel never sees them, so there's no lookup to
/// authenticate for. Authenticating first would also change that answer:
/// a foreign `parent_fd` below a Landlock rule, or a registered file in
/// an `io_uring_register` array, could turn the `ENOSYS` a kernel
/// without the feature gives into a named refusal of the whole run. The
/// tables below still record where those descriptors sit, since they're
/// the record a lifted refusal has to teach the collector from rather
/// than rediscover; the census partitions refused calls first, so it
/// can't see these entries itself. These calls stop in
/// Detcore regardless, since a refused call is determinized and the
/// passthru subscription takes that whole class.
pub(crate) fn may_require_descriptor_authentication(sysno: Sysno) -> bool {
    !crate::syscall_classification::is_unconditionally_refused_syscall(sysno)
        && (rendered_procfs::names_a_descriptor(sysno)
            || !extra_descriptor_positions(sysno).is_empty()
            || path_operands(sysno).is_some()
            || carries_memory_descriptors(sysno))
}

/// Plain descriptor argument positions NOT already listed in
/// `rendered_procfs::descriptor_arguments` or `path_operands`, so
/// `descriptors_named_by` covers every descriptor-taking syscall (checked
/// exhaustively by
/// `syscall_classification::tests::every_pinned_syscall_is_classified_for_descriptor_authentication`).
pub(super) fn extra_descriptor_positions(sysno: Sysno) -> &'static [usize] {
    match sysno {
        Sysno::close
        | Sysno::bind
        | Sysno::connect
        | Sysno::listen
        | Sysno::accept
        | Sysno::accept4
        | Sysno::getsockname
        | Sysno::getpeername
        | Sysno::sendto
        | Sysno::recvfrom
        | Sysno::setsockopt
        | Sysno::getsockopt
        | Sysno::shutdown
        | Sysno::sendmsg
        | Sysno::recvmsg
        | Sysno::sendmmsg
        | Sysno::recvmmsg
        | Sysno::epoll_ctl
        | Sysno::epoll_pwait
        | Sysno::epoll_pwait2
        | Sysno::inotify_add_watch
        | Sysno::inotify_rm_watch
        | Sysno::timerfd_settime
        | Sysno::timerfd_gettime
        | Sysno::signalfd4
        | Sysno::mq_timedsend
        | Sysno::mq_timedreceive
        | Sysno::mq_notify
        | Sysno::mq_getsetattr
        | Sysno::setns
        | Sysno::finit_module
        | Sysno::quotactl_fd
        | Sysno::pidfd_send_signal
        | Sysno::pidfd_getfd
        | Sysno::process_mrelease
        | Sysno::process_madvise
        | Sysno::landlock_add_rule
        | Sysno::landlock_restrict_self
        | Sysno::open_by_handle_at
        | Sysno::vmsplice
        | Sysno::io_uring_enter
        | Sysno::io_uring_register
        | Sysno::fsconfig
        | Sysno::fsmount
        | Sysno::fspick
        | Sysno::mount_setattr
        | Sysno::open_tree
        | Sysno::cachestat
        | Sysno::openat2
        | Sysno::name_to_handle_at
        | Sysno::fchmodat2 => &[0],
        #[cfg(target_arch = "x86_64")]
        Sysno::epoll_wait | Sysno::signalfd => &[0],
        Sysno::fanotify_mark => &[0, 3],
        Sysno::move_mount => &[0, 2],
        Sysno::perf_event_open => &[3],
        _ => &[],
    }
}

/// Whether `sysno` carries descriptors inside guest memory buffers (extracted
/// by [`collect_memory_carried_descriptors`]). `landlock_add_rule` carries
/// `parent_fd` in its `landlock_path_beneath_attr`, and `io_uring_register`
/// carries a whole file array for its register and update opcodes,
/// `io_uring_setup` carries `wq_fd` under `IORING_SETUP_ATTACH_WQ`, and
/// `bpf` carries many in `union bpf_attr`. All are refused in every
/// configuration today, so the collector never reaches them
/// ([`may_require_descriptor_authentication`] says why), and they're
/// listed because this table is the record a lifted refusal teaches the
/// collector from. `io_uring_enter` isn't here: a guest can inherit a
/// ring, but its descriptors sit in shared ring submission entries
/// rather than an argument buffer, the ring descriptor itself is already
/// recorded at `&[0]`, and dispatch refuses the call anyway.
fn carries_memory_descriptors(sysno: Sysno) -> bool {
    match sysno {
        Sysno::ppoll
        | Sysno::pselect6
        | Sysno::sendmsg
        | Sysno::sendmmsg
        | Sysno::io_submit
        | Sysno::close_range
        | Sysno::waitid
        | Sysno::prctl
        | Sysno::clone3
        | Sysno::kcmp
        | Sysno::landlock_add_rule
        | Sysno::io_uring_setup
        | Sysno::io_uring_register
        | Sysno::bpf => true,
        #[cfg(target_arch = "x86_64")]
        Sysno::poll | Sysno::select => true,
        _ => false,
    }
}

/// The caller's pid and tid in the kernel's numbers, from the scheduler's
/// answer for the two of them. A number it doesn't know stays unknown: the
/// guest's own number is no substitute, since it may name a different host
/// task in a selector probe.
pub(super) fn caller_kernel_numbers(numbers: &[Option<i32>]) -> Option<(i32, i32)> {
    Some(((*numbers.first()?)?, (*numbers.get(1)?)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorded descriptor's drop queues the guest's number for the
    /// next probe, in drop order. A tool descriptor carries no pending
    /// list at all, so its drop can't queue a tool number for a recorded
    /// close in the guest.
    #[test]
    fn only_a_recorded_descriptor_queues_its_close() {
        let pending = Arc::new(Mutex::new(Vec::new()));
        let recorded = HeldFd::Recorded {
            fd: 41,
            pending: Arc::clone(&pending),
        };
        assert_eq!(recorded.number(), 41);
        drop(recorded);
        drop(HeldFd::Recorded {
            fd: 42,
            pending: Arc::clone(&pending),
        });
        assert_eq!(
            *pending.lock().expect("pending list"),
            vec![41, 42],
            "recorded closes keep drop order"
        );

        let tool =
            HeldFd::Tool(crate::r#unsafe::open_path_cloexec(c"/").expect("the root opens O_PATH"));
        assert!(tool.number() >= 0);
        drop(tool);
        assert_eq!(
            *pending.lock().expect("pending list"),
            vec![41, 42],
            "a tool descriptor adds no recorded close"
        );
    }

    /// Task numbers start at 1 and Linux spells none of them with a
    /// leading zero. Descriptor 0 is the descriptor sites' explicit
    /// case, not this helper's.
    #[test]
    fn procfs_numbers_are_decimal_without_a_leading_zero() {
        assert_eq!(decimal(b"1"), Some(1));
        assert_eq!(decimal(b"4026531836"), None, "past an i32");
        for name in [b"0".as_slice(), b"03", b"", b"1a", b" 1", b"-1"] {
            assert_eq!(decimal(name), None, "{name:?}");
        }
    }
    /// Landlock, io_uring and bpf carry descriptors in guest memory, and
    /// this table records them, while the predicate doesn't ask for
    /// authentication of calls dispatch answers with a fixed `ENOSYS`
    /// before looking at an argument. The predicate alone doesn't yet
    /// stop the wiring from naming a refused call's own descriptors
    /// while it settles earlier debt; that gate and a case that plants
    /// debt ahead of a refused call belong to the layer that turns
    /// authentication on. A call that really reaches the kernel still
    /// requires it, strict-only refusals the compatibility opt-out
    /// forwards included.
    #[test]
    fn a_refused_calls_memory_descriptors_are_recorded_but_not_asked_for() {
        for sysno in [
            Sysno::landlock_add_rule,
            Sysno::io_uring_setup,
            Sysno::io_uring_register,
            Sysno::bpf,
        ] {
            assert!(carries_memory_descriptors(sysno), "{sysno}");
            assert!(
                crate::syscall_classification::is_unconditionally_refused_syscall(sysno),
                "{sysno}"
            );
            assert!(!may_require_descriptor_authentication(sysno), "{sysno}");
        }
        for sysno in [Sysno::landlock_add_rule, Sysno::io_uring_register] {
            assert!(carries_memory_descriptors(sysno), "{sysno}");
            assert_eq!(extra_descriptor_positions(sysno), &[0], "{sysno}");
            assert!(
                crate::syscall_classification::is_unconditionally_refused_syscall(sysno),
                "{sysno}"
            );
            assert!(!may_require_descriptor_authentication(sysno), "{sysno}");
        }
        for sysno in [
            Sysno::landlock_create_ruleset,
            Sysno::landlock_restrict_self,
            Sysno::io_uring_enter,
        ] {
            assert!(!may_require_descriptor_authentication(sysno), "{sysno}");
        }
        assert!(!carries_memory_descriptors(Sysno::io_uring_enter));
        // `io_submit` is the same shape as the two above: its control
        // blocks name descriptors, and the async-IPC refusal answers it
        // before anyone reads one.
        assert!(carries_memory_descriptors(Sysno::io_submit));
        assert!(!may_require_descriptor_authentication(Sysno::io_submit));
        for sysno in [
            Sysno::ppoll,
            Sysno::sendmsg,
            Sysno::clone3,
            Sysno::splice,
            Sysno::tee,
            Sysno::vmsplice,
        ] {
            assert!(may_require_descriptor_authentication(sysno), "{sysno}");
        }
    }

    /// An operand past the mask doesn't wrap onto another operand's bit.
    #[test]
    fn an_absent_mask_holds_only_its_eight_operands() {
        let mask = AbsentMask::EMPTY.with(0).with(7);
        assert!(mask.contains(0) && mask.contains(7));
        assert!(!mask.contains(8) && !mask.contains(usize::MAX));
        assert_eq!(mask.operands().collect::<Vec<_>>(), vec![0, 7]);
    }

    #[test]
    #[should_panic(expected = "a wider table needs a wider mask")]
    fn an_absent_mask_refuses_a_ninth_operand() {
        let _ = AbsentMask::EMPTY.with(8);
    }
}
