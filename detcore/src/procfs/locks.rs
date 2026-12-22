/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Which rows of the kernel's `/proc/locks` belong to the guest.
//!
//! Detcore renders `/proc/locks` from the kernel's file, read through the
//! guest's own descriptor. In the guest's PID namespace Linux hides every
//! POSIX, flock and lease row whose owner the namespace cannot see
//! (`locks_show` drops a row whose `locks_translate_pid` is 0), but it cannot
//! hide an open file description (OFD) lock: such a lock has no owning task,
//! and Linux prints it as owner `-1` from every namespace. Any process on the
//! host that holds an OFD lock, on any file, therefore added rows to the
//! guest's snapshot, at moments the host decided.
//!
//! The guest's own OFD and flock locks belong to its open file descriptions,
//! not to its tasks, and the kernel lists exactly the locks held through one
//! description in that description's `/proc/<pid>/fdinfo/<fd>` `lock:` lines,
//! spelled as `/proc/locks` spells them. After every `F_OFD_SETLK`,
//! `F_OFD_SETLKW`, `flock` and `pidfd_getfd` call, and for a descriptor
//! received over `SCM_RIGHTS` that Detcore models, Detcore reads that
//! descriptor's fdinfo through the recorder ([`held_locks_in_fdinfo`]). Its
//! global state keeps a [`LockLedger`]: which locks each such description
//! holds and which guest descriptor tables reference it, with a slot count
//! per table, kept as Linux keeps the references (close, replacement, fork,
//! `CLONE_FILES`, a successful exec, exit). A description's locks are the
//! guest's while some table it knows references it. If the fdinfo cannot be
//! opened or read (a full descriptor table, no `/proc` in a chroot, a seccomp
//! filter), the description's locks are unknown rather than taken to be none:
//! the call itself goes on as Linux runs it, and a `/proc/locks` read made
//! while a guest table still references that description stops the run by
//! name ([`LockLedger::unknown`]), since its rows could not be told from a
//! host's. A run that never reads `/proc/locks` is not stopped.
//!
//! Before the snapshot's identities are numbered, Detcore keeps only the
//! groups of rows the guest owns ([`guest_lock_rows`]). A group is a granted
//! lock and the waiters queued behind it, which share one sequence number. A
//! group stays when its granted row stays:
//! - an OFD row whose class, mode, access, object and range are, field for
//!   field, a lock a guest description some guest table references holds, at
//!   most one row per distinct such lock. An OFD row has no owning task (owner
//!   `-1` from every namespace), so this field match is the only way to tell
//!   the guest's from a host's;
//! - a row owned by a positive pid that names a process of the guest, as the
//!   container's `/proc` lists it (a live process, or a zombie until it is
//!   reaped), translated from the kernel's numbering where a backend's differs
//!   (`Scheduler::procfs_ids`). This is the ONLY rule that keeps a POSIX or a
//!   flock row: Linux prints a flock row with the pid of the process that took
//!   it, so a flock row is kept when that pid is a guest process's. This is
//!   guest-pid membership, not proof of identity: a pid says who holds that
//!   number now, not who took the lock (see the host-row cases below). A
//!   field match against a description's recorded flock is not
//!   used: that record can go stale where Detcore does not see the unlock (a
//!   copied DBT `vfork` child runs `LOCK_UN` natively), and a stale record
//!   would admit a host process's identical flock where the guest's procfs is
//!   not namespace-private (`--no-namespace`). This also hides another
//!   process's POSIX and flock rows there.
//!
//! Where the guest's procfs is not the kernel's (KVM, whose provider kept a
//! backend-local `/proc/locks` until package K slice K8), there is no kernel
//! file to filter: Detcore renders the rows from this ledger itself
//! ([`LockLedger::rendered_rows`]), which learns each description's locks
//! from the backend's `descriptor_status` fact instead of an fdinfo
//! (`Detcore::refresh_description_locks`), and the rows go through the same
//! sanitizer. KVM's provider holds a guest record lock as an OFD lock of its
//! description (<https://github.com/rrnewton/reverie/issues/1223>), which
//! would be shown as `OFDLCK` with owner -1 for as long as the description is
//! referenced, shared by every process that holds it, where Linux shows a
//! `POSIX` lock with its taker's pid until the taker closes any descriptor of
//! the file or exits: a snapshot that would show an OFD lock on a file on
//! which the guest took a record lock is refused by name
//! ([`LockLedger::record_lock_held_as_ofd`]). fdinfo lists no waiters, so no
//! waiter row is shown: a named difference (package K decision 7.5). A copy
//! in flight whose release Detcore cannot place in the guest's schedule
//! stays counted, and its locks listed, after the host has released them (a
//! receiving socket that went with a table Detcore did not let go:
//! `crate::syscalls::scm_rights`'s residuals; the terminal receipt of a
//! death by a fatal signal lets go of the dying threads' tables, and refuses
//! every later snapshot by name where it cannot decide which). Each
//! description's locks are their own rows, as Linux lists each lock object,
//! so two descriptions holding identical shared locks show two rows there,
//! unlike the kernel snapshot's filter below; only a description that may be
//! a second identity of another shares a row with an identical lock
//! ([`LockLedger::rendered_rows`]): one recorded on reception as a
//! description of its own, which Detcore could not join to the description
//! its sender's table modeled (a received descriptor that joined it is that
//! description, not a second identity). The container's standard streams,
//! which Detcore's model gives an identity each though the launcher may have
//! passed one description on several, are taken as one description exactly
//! where the launcher's `kcmp(KCMP_FILE)` of the descriptors it handed the
//! guest said they are one (`Config::standard_stream_aliases`, which Detcore
//! applies when it sets them up; [`LockLedger::alias_groups`]): their locks
//! are one row, and a call through
//! any of them gives every identity of the group, in every table, the locks
//! the call left. A lock's owner is
//! the guest process a call was proved to take it in (the description's
//! locks just before the call against those after it,
//! `syscalls::files::locks_taken`), so a lock held already when Detcore
//! first read the description is never the caller's.
//!
//! Within a group that stays, a waiter row stays only when a guest process
//! owns it. A group whose granted row goes, goes whole, as Linux drops a whole
//! group whose granted row's owner it cannot see.
//!
//! What still differs from Linux, named rather than hidden. Three cases can
//! show a host row (the first, and the two pid-identity cases right after
//! it); every other case hides a row of the guest's own, and none shows a
//! host row:
//! - a host OFD lock whose row is, field for field, an OFD lock a guest
//!   description holds now (in practice a shared read lock on the same range
//!   of the same file, or a file in another btrfs subvolume, whose rows print
//!   the one superblock device, with the same inode number, range and access)
//!   takes the place of the guest's row, at most once per distinct such lock:
//!   the row shown is the same either way;
//! - a host flock whose taker has exited, its description kept by another
//!   host process, prints the taker's freed pid under `--no-namespace`; when
//!   that number is later given to a guest process, the row is kept as the
//!   guest's. When the timing of that reuse is the host's, so is the row;
//! - on DBT, when a guest process is killed from outside and reaped
//!   automatically before Detcore retires its pid, a host process can take
//!   that number while it is still in Detcore's list of guest processes, and
//!   that host process's POSIX or flock rows are kept until it is retired;
//! - two guest descriptions holding identical shared read OFD locks (same
//!   file, range and access) show one row, where Linux shows two;
//! - the guest's own OFD waiter rows (`->` with owner -1) are not shown:
//!   fdinfo lists no waiters, so Detcore cannot tell them from a host's;
//! - an OFD lock the guest's descriptions held before Detcore read it is not
//!   shown until a call through a modelled descriptor of it: a description
//!   inherited already locked at the start; one received over `SCM_RIGHTS`
//!   where Detcore keeps no model of the receiver's descriptor (not recorded
//!   under record and replay, or without sequentialized threads on ptrace
//!   and KVM), once the sender's tables let go of it; one received through
//!   `recvmmsg`; one an
//!   in-guest backend's exec rebuilds under a new identity;
//! - a flock whose taker is not a guest process, while a guest description
//!   holds it: a taker that has exited (its descriptor was inherited), or one
//!   outside the guest from the start (a launcher that took the flock and
//!   handed the guest that description). Linux keeps the original taker's
//!   pid in the row, even after the guest itself takes the same mode on the
//!   description (a same-mode flock changes nothing), so the row names no
//!   guest process and is hidden, whatever call the guest makes. Inside a
//!   PID namespace Linux hides such a row itself (the taker is outside the
//!   namespace, or reaped), so the visible difference is only under
//!   `--no-namespace`; a zombie taker, which the guest's `/proc` still lists,
//!   stays shown;
//! - fork before lock, for OFD locks: a table that referenced a description
//!   before Detcore first read its locks (the parent of a child that then
//!   locks it) is not followed, so once the tables Detcore did see let go of
//!   it (the child exits), its lock is hidden though Linux keeps it. A flock
//!   taken that way is shown while its taker lives, by its pid; after the
//!   taker is reaped, Linux hides it too under a PID namespace;
//! - a process whose descriptor table the ledger cannot follow contributes no
//!   lock while it lives, nor does a process forked from it: one sharing its
//!   table with another process (`CLONE_FILES` without `CLONE_THREAD`, whose
//!   slots in-guest backends also count in separate per-process copies), and
//!   one with a thread that has a private table (`CLONE_THREAD` without
//!   `CLONE_FILES`), whose calls the ledger cannot tell from the leader's;
//! - once a lock or unlock goes through a descriptor whose description the
//!   ledger may know under another identity (one Detcore keeps no model of,
//!   such as a descriptor received over `SCM_RIGHTS` and not recorded, or one
//!   recorded on reception as a second model of the sender's description; one
//!   that joined the description its sender's table modeled is no second
//!   model), no
//!   lock on that inode number,
//!   on any device, is shown again; if that descriptor's fdinfo cannot be
//!   read, no OFD or flock lock is shown again;
//! - a lease set by a process that was then reaped, under `--no-namespace`,
//!   is not shown; leases are kept by their owner's pid only;
//! - the guest's own `F_GETLK`, `F_OFD_GETLK` and conflicting lock calls still
//!   see host locks on files it shares with the host: this filter changes only
//!   what `/proc/locks` shows.
//!
//! Remaining ways a host row can still appear, until `/proc/locks` is decided
//! from the kernel's state at the snapshot: a description an in-guest
//! backend's exec rebuilds under a new identity, whose lock changes through
//! the new identity leave the old one's entry stale in a table forked before
//! the exec; and an OFD lock change the guest makes without Detcore seeing the
//! call at all. DBT refuses the one known case, a copied `vfork` child's
//! `F_OFD_SETLK`/`F_OFD_SETLKW`, at the call, and also refuses the `vfork`
//! up front while the parent's own descriptions may hold an OFD lock. A
//! flock change Detcore does not see (a copied child's native `LOCK_UN` or
//! `LOCK_NB`) can leave a description's recorded flock stale, but that record
//! admits no row: flock rows are kept by their taker's pid.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::OpenFileId;

/// One row of `/proc/locks`, split into fields:
///     `SEQ: [->] CLASS MODE RW PID MAJOR:MINOR:INODE START END`
#[derive(Clone)]
pub(super) struct LockLine {
    pub(super) sequence: String,
    pub(super) waiter: bool,
    pub(super) fields: Vec<String>,
    pub(super) owner_index: usize,
    pub(super) object_index: usize,
}

/// `line` as a `/proc/locks` row, or `None` when it is not one. The owner is
/// a signed integer and the object has three `:`-separated parts.
pub(super) fn parse_line(line: &str) -> Option<LockLine> {
    let fields = line
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let waiter = fields.get(1).is_some_and(|field| field == "->");
    let details = usize::from(waiter) + 1;
    let owner_index = details + 3;
    let object_index = details + 4;
    let sequence = fields
        .first()
        .and_then(|field| field.strip_suffix(':'))
        .filter(|field| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit()))?
        .to_owned();
    if fields.len() != details + 7
        || fields[owner_index].parse::<i64>().is_err()
        || fields[object_index].split(':').count() != 3
    {
        return None;
    }
    Some(LockLine {
        sequence,
        waiter,
        fields,
        owner_index,
        object_index,
    })
}

/// One granted lock as `/proc/locks` and fdinfo spell it, its owner aside:
/// class (`OFDLCK`, `FLOCK`, `POSIX`, ...), mode (`ADVISORY`), access
/// (`READ`, `WRITE`), object (`MAJOR:MINOR:INODE`, hexadecimal device numbers
/// and a decimal inode, `%02x:%02x:%lu`) and range.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HeldLock {
    /// The lock's class.
    pub class: String,
    /// The lock's mode.
    pub mode: String,
    /// The lock's access.
    pub access: String,
    /// The locked object, as the kernel prints it.
    pub object: String,
    /// The range's first byte.
    pub start: String,
    /// The range's last byte, or `EOF`.
    pub end: String,
}

impl HeldLock {
    fn from_line(row: &LockLine) -> Self {
        let first = usize::from(row.waiter) + 1;
        let field = |index: usize| row.fields[index].clone();
        Self {
            class: field(first),
            mode: field(first + 1),
            access: field(first + 2),
            object: field(row.object_index),
            start: field(row.object_index + 1),
            end: field(row.object_index + 2),
        }
    }

    /// Whether Linux ties this lock to an open file description rather than
    /// to a task: an OFD lock or a flock.
    fn belongs_to_a_description(&self) -> bool {
        self.class == "OFDLCK" || self.is_flock()
    }

    /// Whether this is a flock, which Linux prints with its taker's pid.
    fn is_flock(&self) -> bool {
        self.class == "FLOCK"
    }

    /// Whether a row of this lock is kept by matching it, field for field,
    /// against a lock a guest description holds: an OFD lock only, whose row
    /// has no owner to decide by. A flock row is kept only by its taker's pid
    /// (see the module comment).
    fn kept_by_field_match(&self) -> bool {
        self.belongs_to_a_description() && !self.is_flock()
    }
}

/// The fields of one `/proc/locks` row that decide whether the guest owns it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRowFacts {
    /// The group's sequence number, which a granted lock and its waiters share.
    pub sequence: String,
    /// Whether this is a waiter (`->`) row.
    pub waiter: bool,
    /// The owner field: a pid, `-1` for an OFD lock, `0` for a task the
    /// reader's PID namespace cannot see, or a remote lock's own value.
    pub owner: i64,
    /// The lock, its owner aside.
    pub lock: HeldLock,
}

/// The facts of every row of `contents`, in row order, or `None` when any row
/// is not a `/proc/locks` row (the sanitizer then refuses the whole snapshot).
pub(crate) fn lock_rows(contents: &[u8]) -> Option<Vec<LockRowFacts>> {
    let text = std::str::from_utf8(contents).ok()?;
    text.lines()
        .map(|line| {
            let row = parse_line(line)?;
            Some(LockRowFacts {
                owner: row.fields[row.owner_index].parse().ok()?,
                lock: HeldLock::from_line(&row),
                sequence: row.sequence,
                waiter: row.waiter,
            })
        })
        .collect()
}

/// The OFD and flock locks a description holds, from its
/// `/proc/<pid>/fdinfo/<fd>` text: its `lock:` lines, which the kernel spells
/// as `/proc/locks` rows. Lines of other classes (a POSIX lock this process
/// took on the same file) and lines that do not parse are left out.
pub(crate) fn held_locks_in_fdinfo(contents: &[u8]) -> Vec<HeldLock> {
    let text = String::from_utf8_lossy(contents);
    text.lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .filter_map(|row| parse_line(row.trim()))
        .filter(|row| !row.waiter)
        .map(|row| HeldLock::from_line(&row))
        .filter(HeldLock::belongs_to_a_description)
        .collect()
}

/// `locks` as a refusal names them: each lock's class, mode, access and
/// range, without its object (`MAJOR:MINOR:INODE`), which holds the host's
/// device and inode numbers.
fn without_identity(locks: &[HeldLock]) -> String {
    let locks = locks
        .iter()
        .map(|lock| {
            format!(
                "{} {} {} {}-{}",
                lock.class, lock.mode, lock.access, lock.start, lock.end
            )
        })
        .collect::<Vec<_>>();
    format!("[{}]", locks.join(", "))
}

/// Every `lock:` line of a descriptor's `/proc/<pid>/fdinfo/<fd>` text, of
/// any class, in the kernel's order, split as a `/proc/locks` row (fdinfo
/// spells each as `locks_show` does, without waiters: `show_fd_locks` in
/// fs/locks.c); `None` when any `lock:` line is not one, which a caller
/// refuses. A file with no `lock:` line has none.
pub(crate) fn fdinfo_lock_rows(contents: &[u8]) -> Option<Vec<LockRowFacts>> {
    let text = std::str::from_utf8(contents).ok()?;
    text.lines()
        .filter_map(|line| line.strip_prefix("lock:\t"))
        .map(|row| lock_rows(row.as_bytes())?.pop())
        .collect()
}

/// Which of `rows` the guest owns (see the module comment). `held` is every
/// lock a guest description some guest table references holds; each distinct
/// lock admits at most one row, so a lock listed by two descriptions the
/// ledger cannot tell are one (an in-guest backend's receiver registers a
/// description it received under an identity of its own) admits no host row
/// beside the guest's. `guest_process` answers for a positive owner.
pub(crate) fn guest_lock_rows(
    rows: &[LockRowFacts],
    mut guest_process: impl FnMut(i64) -> bool,
    held: &[HeldLock],
) -> Vec<bool> {
    let mut unclaimed: BTreeMap<&HeldLock, usize> = BTreeMap::new();
    for lock in held {
        unclaimed.insert(lock, 1);
    }
    // A granted row a guest process owns is the guest's whatever it matches,
    // and it claims its match first, so that a row another owner holds with
    // the same fields cannot claim it too. Only an OFD lock is kept by field
    // match, and an OFD row has no owner, so in practice this claims nothing;
    // it keeps the rule whole should another field-matched class appear.
    let owned = rows
        .iter()
        .map(|row| !row.waiter && row.owner > 0 && guest_process(row.owner))
        .collect::<Vec<_>>();
    for (row, owned) in rows.iter().zip(&owned) {
        if *owned
            && row.lock.kept_by_field_match()
            && let Some(count) = unclaimed.get_mut(&row.lock)
        {
            *count = count.saturating_sub(1);
        }
    }
    let mut kept_groups = BTreeSet::new();
    let mut keep = vec![false; rows.len()];
    for (index, row) in rows.iter().enumerate() {
        if row.waiter {
            continue;
        }
        keep[index] = owned[index]
            || (row.lock.kept_by_field_match()
                && unclaimed.get_mut(&row.lock).is_some_and(|count| {
                    let available = *count > 0;
                    *count = count.saturating_sub(1);
                    available
                }));
        if keep[index] {
            kept_groups.insert(row.sequence.as_str());
        }
    }
    for (index, row) in rows.iter().enumerate() {
        if row.waiter {
            keep[index] = kept_groups.contains(row.sequence.as_str())
                && row.owner > 0
                && guest_process(row.owner);
        }
    }
    keep
}

/// A descriptor table, as the ledger names it: a token it hands out, not the
/// kernel's `files_struct` or Detcore's local `FilesId`, so that nothing in
/// the ledger depends on a guest process computing a table's identity the
/// same way the global state does.
type Table = u64;

/// Which guest descriptor tables reference each open file description whose
/// OFD or flock locks Detcore has read, and which locks it holds
/// (`GlobalState::lock_ledger`).
///
/// A description's locks count for `/proc/locks` only while some table
/// references it. Every change comes from the guest's own turns:
/// - a call through a descriptor that reads its fdinfo
///   ([`LockLedger::note_locks`]) records the description's locks and how many
///   slots of the caller's table name it;
/// - a close, `dup2`/`dup3` over a slot or `close_range` of a description
///   Detcore has read the locks of reports how many slots of that table still
///   name it ([`LockLedger::release`]);
/// - a fork copies the parent's table, and `CLONE_FILES` shares it
///   ([`LockLedger::fork`]);
/// - a successful exec leaves the process's table ([`LockLedger::exec`]) for
///   a new one, which holds the descriptions the exec names as survivors
///   next ([`LockLedger::exec_kept`]) and, until then, every description of
///   the old table that holds a `flock` on a placeholder directory, so that
///   no such lock a survivor holds is let go on the way; a failed exec
///   changes nothing;
/// - a table any of whose processes has exited, reaped or not, counts no
///   longer for `/proc/locks`, and goes once every process that holds it has
///   exited ([`LockLedger::prune`]);
/// - a copy of a description in flight over `SCM_RIGHTS` holds it as a table
///   does, as Linux's in-flight reference holds the `struct file` and its
///   locks, from the send that queued it until the receipt, which hands it
///   to the receiver's table, or the release of its message
///   ([`LockLedger::placeholder_copies`]).
///
/// A description whose fdinfo could not be read is followed the same way,
/// with its locks unknown ([`LockLedger::note_unknown`]) until a later read
/// succeeds or no table references it.
///
/// Where it cannot follow a reference exactly, the ledger forgets it, which
/// hides the guest's own row; it never keeps one it has not seen, which would
/// show a host's. One exception, named: a copy in flight whose release
/// Detcore cannot place in the guest's schedule (a receiving socket that went
/// with a table Detcore did not let go, `crate::syscalls::scm_rights`'s
/// residuals) stays counted for the rest of the run, so where `/proc/locks`
/// is rendered from the ledger (KVM) its locks stay listed after the host has
/// released them.
#[derive(Debug, Default)]
pub(crate) struct LockLedger {
    next_table: Table,
    process_table: BTreeMap<DetPid, Table>,
    owners: BTreeMap<Table, BTreeSet<DetPid>>,
    references: BTreeMap<OpenFileId, BTreeMap<Table, u32>>,
    locks: BTreeMap<OpenFileId, DescriptionLocks>,
    /// What the ledger knew of the descriptions of a process's table when it
    /// completed an exec ([`LockLedger::exec`]), for those its new table names
    /// as survivors ([`LockLedger::exec_kept`]).
    after_exec: BTreeMap<DetPid, BTreeMap<OpenFileId, KeptDescription>>,
    /// Processes whose new table, after an exec ([`LockLedger::exec`]),
    /// still references the descriptions of the old one that hold a `flock`
    /// on a placeholder directory, until the exec names its survivors
    /// ([`LockLedger::exec_kept`]), which releases the others then.
    exec_pending: BTreeSet<DetPid>,
    /// Processes whose descriptor table the ledger cannot follow
    /// ([`LockLedger::mark_opaque`]): a description any of their tables
    /// references contributes no lock.
    opaque: BTreeSet<DetPid>,
    /// Inode numbers, as `/proc/locks` prints them, on which no lock counts
    /// ([`LockLedger::alias_inode`]).
    aliased_inodes: BTreeSet<String>,
    /// No lock counts at all ([`LockLedger::alias_inode`] without an inode).
    aliased_everything: bool,
    /// Why no `/proc/locks` snapshot can be decided for the rest of the run
    /// ([`LockLedger::refuse`]): set once, never cleared.
    refused: Option<String>,
    /// Tables one of whose processes has exited while another still holds
    /// them (`CLONE_FILES` without `CLONE_THREAD`): they count no longer for
    /// `/proc/locks` ([`LockLedger::held`], [`LockLedger::unknown`]), which
    /// can only hide a row the survivors hold, and their references still
    /// hold the descriptions' `flock` locks on placeholder directories, as
    /// the survivors' table holds them on Linux, until they exit too
    /// ([`LockLedger::prune`]).
    departed: BTreeSet<Table>,
    /// The `flock` locks held on the `/proc` directories Detcore serves on
    /// placeholder descriptors ([`LockLedger::placeholder_flock`]), by
    /// directory, each held by an open file description some table
    /// references, followed as the ledger follows every description's
    /// references: a description no table references any more holds none,
    /// as Linux's last `fput` of it releases its locks (`locks_remove_file`).
    placeholder_flocks:
        BTreeMap<crate::procfs::fd_directory::PlaceholderLockKey, BTreeMap<OpenFileId, FlockMode>>,
    /// Processes whose descriptor tables the ledger cannot tell apart, for
    /// their whole life: one of their threads got a table of its own
    /// (`CLONE_THREAD` without `CLONE_FILES`, [`LockLedger::mark_private_tables`]),
    /// whose calls the ledger counts against the process's one table, or they
    /// were forked from such a process, whose copied table may be either's.
    /// Their placeholder `flock` requests are refused by name, their releases
    /// of a description's last reference are not taken (a slot of another of
    /// their tables may still hold it), and a lock that conflicts with one a
    /// description their tables reference holds is refused by name rather
    /// than answered ([`PlaceholderFlockOutcome::Unfollowable`]).
    tainted: BTreeSet<DetPid>,
    /// Copies in flight: sent over `SCM_RIGHTS` and not received or released
    /// yet, by description ([`LockLedger::placeholder_copies`]). Linux keeps
    /// a description, and its locks, while a message that holds it is
    /// queued, so a copy holds the description's locks as a table reference
    /// does: they count for `/proc/locks` after the sender closes its last
    /// descriptor of the description, or exits, until the receipt hands the
    /// copy to the receiver's table or its message is released. The ledger
    /// lets no placeholder description hold a placeholder `flock` while a
    /// copy of it is in flight (a send of a locked one, and a lock of one in
    /// flight, are refused by name).
    in_flight: BTreeMap<OpenFileId, u32>,
    /// The write hint of each placeholder directory's inode whose hint a
    /// guest set (`F_SET_RW_HINT`, [`LockLedger::placeholder_write_hint`]).
    placeholder_write_hints: BTreeMap<crate::procfs::fd_directory::PlaceholderLockKey, u64>,
    /// The guest process that took each lock a description holds, where
    /// Detcore saw the call that took it ([`LockLedger::note_locks_taken`]):
    /// the process Linux names on a non-OFD lock's line (`fl_pid`), which a
    /// lock line Detcore renders shows ([`LockLedger::owners`]). A lock that
    /// was already held when Detcore first read it (an inherited or received
    /// description) has none. Kept while the description holds the lock.
    takers: BTreeMap<OpenFileId, BTreeMap<HeldLock, DetPid>>,
    /// Descriptions that may be a second identity of one the ledger knows
    /// under another, whose locks they then list again
    /// ([`LockLedger::rendered_rows`]), where the ledger takes the backend's
    /// fact: one recorded on reception (`SCM_RIGHTS` or `pidfd_getfd`) as a
    /// description of its own, which may be the sender's (one that joined the
    /// description its sender's table modeled is that description, and no
    /// second identity) ([`LockLedger::note_second_identity_locks`], and
    /// [`LedgerIdentity::Received`]). Kept while some table references the
    /// description, and across an exec that keeps it
    /// ([`LockLedger::exec_kept`]).
    second_identities: BTreeSet<OpenFileId>,
    /// The container's standard streams that are one open file description
    /// with others, by identity, with their group's key
    /// ([`LedgerIdentity::StandardStreams`]): the launcher may pass one
    /// description on several (`<>file >&0`, `>log 2>&1`), each of which
    /// Detcore models with an identity of its own, and the launcher's
    /// `kcmp(KCMP_FILE)` of the descriptors it handed the guest said which
    /// (`Config::standard_stream_aliases`). A call through any of them changes the
    /// one description's locks, so every identity of the group a table
    /// references holds the locks the last call read, in whichever table it
    /// is ([`LockLedger::reconcile_aliases`]), and the group's locks are one
    /// row each ([`LockLedger::rendered_rows`]). Kept while some table
    /// references the identity, and across an exec that keeps it.
    alias_groups: BTreeMap<OpenFileId, OpenFileId>,
    /// The lease each open file description holds by the guest's own
    /// `F_SETLEASE` through a descriptor of it, as the access a `lock:` line
    /// spells (`READ` or `WRITE`), from the call's kind and its recorded
    /// result ([`LockLedger::note_lease`]); a description with no entry holds
    /// none the guest took. Linux ties a lease to the open file description
    /// as it ties an OFD lock or a flock (`lease_init` sets `flc_owner` to
    /// the `struct file`, fs/locks.c), and fdinfo lists it only for that
    /// description (`__show_fd_locks`). A fdinfo whose lease lines differ
    /// from this record (a lease the guest did not take, inherited or a host
    /// holder's; one the kernel removed after a break, on its own clock) is
    /// refused by name ([`LockLedger::fdinfo_owners`]). Kept with the
    /// description's locks: forgotten with its last reference, shared by its
    /// alias group and kept across an exec that keeps it.
    leases: BTreeMap<OpenFileId, GuestLease>,
    /// The files, as a lock line spells its object (`MAJOR:MINOR:INODE`), on
    /// which a guest's record-lock request (`F_SETLK`, `F_SETLKW`) succeeded
    /// while the backend held the lock it took as an OFD lock of the open
    /// file description, where the ledger takes the backend's fact
    /// ([`LockLedger::note_record_locks_held_as_ofd`]): KVM's provider holds
    /// every record lock so (<https://github.com/rrnewton/reverie/issues/1223>).
    /// Linux shows such a lock as `POSIX` with its taker's pid, and releases
    /// it at the taker's close of any descriptor of the file or at its exit;
    /// the backend's lock shows as `OFDLCK` with owner -1 and stays while the
    /// description is referenced, through a fork or a copy in flight. A row
    /// rendered as `POSIX` would not be faithful either: a conflicting lock
    /// gets what the host's OFD lock decides. So no OFD lock on such a file is
    /// shown for the rest of the run: a `/proc/locks` snapshot or a fdinfo
    /// read that would show one is refused by name
    /// ([`LockLedger::record_lock_held_as_ofd`]), as is one that would show an
    /// OFD lock the guest took itself on that file (named).
    record_locks_held_as_ofd: BTreeSet<String>,
    /// Such a request succeeded through a descriptor whose locks the backend's
    /// fact could not report after it: the file is unknown, so every OFD lock
    /// may be such a lock ([`LockLedger::record_lock_held_as_ofd`]).
    record_lock_held_as_ofd_anywhere: bool,
    /// Detcore's model of the `flock` locks on files the kernel serves
    /// ([`LockLedger::flock`]), by inode, as Linux keeps one list per inode
    /// (`flock_lock_inode`).
    flock_inodes: BTreeMap<FlockInodeKey, FlockInode>,
    /// The inode each description the model follows locks on.
    flock_inode_of: BTreeMap<OpenFileId, FlockInodeKey>,
    /// The processes that map each followed description, which keeps its locks
    /// as Linux's mapping keeps the `struct file` (`vm_file`): reported at the
    /// first flock and at each mmap of a followed description, copied at fork,
    /// dropped at exec and exit.
    flock_mappers: BTreeMap<OpenFileId, BTreeSet<DetPid>>,
    /// The processes whose exit is being pruned ([`LockLedger::prune`]): a lock
    /// their exit releases may still be held on the host until their teardown.
    flock_exiting: Vec<DetPid>,
    /// Whether the backend's descriptors are host descriptions on which the
    /// kernel can decide an inode the model cannot ([`FlockRequest::host_fallback`]).
    flock_host_fallback: bool,
    /// The processes whose host teardown the backend has reported complete
    /// ([`LockLedger::flock_torn_down`]): the kernel has released their
    /// descriptions, and so their flock locks.
    flock_torn_down: BTreeSet<DetPid>,
}

/// The inode a `flock` lock is kept on, by the device and inode numbers the
/// description's `fstat` reports, which name one inode while it lives.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize
)]
pub struct FlockInodeKey {
    /// `st_dev`.
    pub dev: u64,
    /// `st_ino`.
    pub ino: u64,
}

/// A `flock` call on a file the kernel serves, which Detcore decides from its
/// model of open file descriptions ([`LockLedger::flock`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlockRequest {
    /// The inode the lock is kept on.
    pub inode: FlockInodeKey,
    /// The inode as `/proc/locks` prints it (`MAJ:MIN:INO`, the superblock's
    /// device), for the rows the model renders.
    pub object: String,
    /// The descriptor's open file description, which owns the lock.
    pub open_file: OpenFileId,
    /// How many slots of the caller's table name the description.
    pub slots: u32,
    /// The lock asked for, or `None` for `LOCK_UN`.
    pub mode: Option<FlockMode>,
    /// `LOCK_NB`.
    pub nonblocking: bool,
    /// Whether the caller's process maps the description (its local flag).
    pub mapped: bool,
    /// Whether the backend's descriptors are host descriptions with the
    /// guest's own lifetime, on which the kernel can decide an inode whose
    /// release the model cannot place (every backend but KVM).
    pub host_fallback: bool,
}

/// What [`LockLedger::flock`] decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlockOutcome {
    /// Granted, or already held in that mode. `lagging`: the processes whose
    /// exit released a lock on the inode and whose host teardown the backend
    /// has not reported, which the mirror of a grant may have to wait for
    /// (empty where the lock was held already).
    Granted {
        /// See above.
        lagging: Vec<DetPid>,
    },
    /// `LOCK_UN`: released, or nothing was held.
    Released,
    /// Another description holds a conflicting lock and the caller asked not
    /// to wait: `EWOULDBLOCK`. A lock of another mode the description held is
    /// gone (`dropped`), as Linux's conversion deletes it before it looks for
    /// a conflict.
    WouldBlock {
        /// Whether the description's lock of the other mode was deleted.
        dropped: bool,
    },
    /// Another description holds a conflicting lock: the caller waits
    /// ([`LockLedger::flock_poll`]), after the same deletion.
    Queued {
        /// Whether the description's lock of the other mode was deleted.
        dropped: bool,
    },
    /// The kernel decides this inode for the rest of the run: the caller takes
    /// the host path.
    HostDecided,
    /// Refused by name, for the reason given.
    Refused(String),
}

/// What [`LockLedger::flock_poll`] found for a waiter, in its own turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlockPoll {
    /// The waiter's retry took its lock, or found its description holding
    /// that mode already (see [`FlockOutcome::Granted`]).
    Granted {
        /// See [`FlockOutcome::Granted`].
        lagging: Vec<DetPid>,
    },
    /// Still waiting: blocked, or retried and blocked again. A retry that
    /// found the description holding the other mode deleted that lock first,
    /// as a conversion does (`dropped`, while a table, a copy in flight or a
    /// mapping keeps the description, and so the host's lock). A retry that
    /// blocked again may have woken other requests (`woke`): those blocked
    /// under its request (`__locks_insert_block`), or under the lock it
    /// deleted, whose own retries may now succeed.
    Waiting {
        /// Whether the description's lock of the other mode was deleted
        /// while the host keeps the description.
        dropped: bool,
        /// Whether the retry woke a request: progress for the scheduler,
        /// although the caller's call goes on waiting
        /// (`Resources::previous_attempt_made_progress`).
        woke: bool,
    },
    /// The inode became host-decided while the caller waited: it leaves the
    /// queue and takes the host path.
    HostDecided,
    /// Refused by name, for the reason given; the caller left the queue.
    Refused(String),
}

/// One inode's `flock` locks in the model.
#[derive(Debug, Clone)]
struct FlockInode {
    /// As [`FlockRequest::object`].
    object: String,
    /// The granted locks, in grant order, as Linux appends each to the inode's
    /// list (`locks_insert_lock_ctx`).
    granted: Vec<FlockGrant>,
    /// The requests of the calls waiting on this inode, in the order they
    /// first blocked. Each is blocked under a granted lock or another request
    /// (its blocker), or has been woken off its blocker's list and retries in
    /// its own turn ([`FlockWaiter::blocker`]).
    waiters: Vec<FlockWaiter>,
    /// The kernel decides this inode for the rest of the run.
    host_decided: bool,
    /// Every later call on this inode is refused, for this reason.
    refused: Option<String>,
    /// The processes whose exit released a lock here, with that lock's mode
    /// (exclusive where they released both), whose host teardown the backend
    /// has not reported ([`LockLedger::flock_torn_down`]) and that no grant
    /// has waited for yet ([`LockLedger::flock_take_lagging`]): a grant whose
    /// lock conflicts with theirs may have to wait for it.
    lagging: BTreeMap<DetPid, FlockMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlockGrant {
    open_file: OpenFileId,
    mode: FlockMode,
    /// The process whose call took the lock (Linux's `flc_pid`).
    taker: DetPid,
    /// The requests blocked under this lock, in the order they were inserted
    /// (`flc_blocked_requests`).
    blocked: Vec<DetTid>,
}

/// The request of a waiting call (the `struct file_lock` its
/// `flock_lock_inode_wait` passes to each attempt).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FlockWaiter {
    thread: DetTid,
    process: DetPid,
    open_file: OpenFileId,
    mode: FlockMode,
    /// What the request is blocked under (`flc_blocker`): `None` once a
    /// wake-up took it off its blocker's list, until its call retries.
    blocker: Option<FlockBlocker>,
    /// The requests blocked under this one, in the order they were inserted.
    blocked: Vec<DetTid>,
}

/// What a waiting request is blocked under (`flc_blocker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlockBlocker {
    /// A granted lock, by the description that holds it.
    Lock(OpenFileId),
    /// Another waiting request, by its thread.
    Request(DetTid),
}

/// What one attempt of `flock_lock_inode` did ([`LockLedger::flock_attempt`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlockAttempt {
    /// Granted now.
    Granted,
    /// The description holds the mode asked for already.
    AlreadyHeld,
    /// `LOCK_UN`: released, or nothing was held.
    Unlocked,
    /// A conflict, and the caller asked not to wait (`EWOULDBLOCK`).
    WouldBlock,
    /// A conflict: the request is blocked under it (`FILE_LOCK_DEFERRED`).
    Blocked,
}

impl FlockMode {
    /// Whether a lock of this mode and one of `other`, held through two
    /// descriptions, conflict (`locks_conflict`: an exclusive lock conflicts
    /// with any).
    fn conflicts_with(self, other: FlockMode) -> bool {
        self == FlockMode::Exclusive || other == FlockMode::Exclusive
    }
}

/// Why the model refuses a call on an inode whose locks a mapping may keep
/// where Detcore cannot place their release.
pub(crate) const FLOCK_MAPPED_RELEASE_REFUSAL: &str = "the last descriptor of an open file \
     description that held a flock lock closed while a mapping of it may remain: Linux keeps \
     the lock until the last mapping goes, which Detcore cannot place on this backend";

/// Why a call that waited is refused when its retry changed the lock of the
/// description it took (a grant, or the release of the other mode), which
/// another reference keeps, and no descriptor of the caller's table names
/// that description any longer: refused where the caller mirrors the change
/// (`Detcore::flock_mirror_waited`), and, for a grant that a mapping alone
/// would keep, in the waiter's poll ([`LockLedger::flock_poll`]).
pub(crate) const WAITER_DESCRIPTOR_GONE_REFUSAL: &str = "the waiting call's descriptor was \
     closed or replaced while it waited, and another reference (another process's table, a \
     mapping, a copy in flight) keeps the open file description the call took, whose lock the \
     call's retry changed: the caller's process has no descriptor of it to change the lock on \
     the host through";

/// Why the model refuses a call on an inode a description of which a
/// process with a private descriptor table references, where no host lock
/// can decide it (`LockLedger::flock_uncertain`).
const FLOCK_PRIVATE_TABLE_REFUSAL: &str = "a process that holds, waits for or asks for a flock \
     lock on this file has a thread with a descriptor table of its own, so Detcore cannot follow \
     the references of its open file descriptions to place a lock's release, and on this backend \
     no host lock can decide the file";

/// Why the model refuses a call on an inode one of whose lock-holding
/// descriptions it can no longer follow, where no host lock can decide it.
const FLOCK_UNFOLLOWABLE_REFUSAL: &str = "an open file description that holds or waits for a \
     flock lock on this file was passed over SCM_RIGHTS, a reference Detcore does not follow to \
     its end, so it cannot place the lock's release, and on this backend no host lock can decide \
     the file";

/// One row of the `/proc/locks` Detcore renders (`LockLedger::rendered_rows`
/// and `LockLedger::flock_rows`): a lock, the owner its row shows, and its
/// depth: 0 for a granted lock, and for a waiter (`->`) its depth in the tree
/// of requests blocked on that lock, which Linux prints after it, under its
/// number (`locks_show`).
pub type RenderedLockRow = (HeldLock, i64, u32);

/// What a description is besides its own identity in Detcore's model, where
/// the ledger takes the backend's fact (package K slice K8-h): whether
/// another identity may name its open file description, and, where Detcore
/// knows, which.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LedgerIdentity {
    /// Detcore knows of no other identity of its open file description.
    Own,
    /// Recorded on reception (`SCM_RIGHTS`) as a description of its own,
    /// which Detcore could not join to the description its sender's table
    /// modeled: it may be a second identity of one the ledger knows
    /// ([`LockLedger::second_identities`]).
    Received,
    /// One of the container's standard streams that is one open file
    /// description with others, as the launcher's `kcmp(KCMP_FILE)` of the
    /// descriptors it handed the guest answered ([`LockLedger::alias_groups`]).
    StandardStreams {
        /// The group's key: the identity of its lowest stream.
        group: OpenFileId,
        /// The group's identities the caller's table names, each with how
        /// many of its slots name it, the caller's own among them.
        members: Vec<(OpenFileId, u32)>,
    },
}

/// What the ledger knew of a description of a process's table when the
/// process completed an exec ([`LockLedger::exec`]), which a survivor keeps
/// ([`LockLedger::exec_kept`]): its locks, the process that took each (Linux
/// keeps a lock's `fl_pid`, the taker's tgid, which an exec does not change),
/// whether it may be a second identity of another
/// ([`LockLedger::second_identities`]), and its alias group
/// ([`LockLedger::alias_groups`]).
#[derive(Debug, Clone)]
struct KeptDescription {
    locks: DescriptionLocks,
    takers: BTreeMap<HeldLock, DetPid>,
    second_identity: bool,
    alias_group: Option<OpenFileId>,
    lease: Option<GuestLease>,
}

/// The lease the guest's own `F_SETLEASE` left an open file description
/// holding ([`LockLedger::note_lease`]): its access, as a `lock:` line spells
/// it (`READ` or `WRITE`), and the process that took it, which Linux records
/// as the lease's owner when it creates the lease (`lease_init` sets
/// `flc_pid` to `current->tgid`) and keeps when a later call through the same
/// description changes its type in place (`lease_modify`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct GuestLease {
    access: String,
    taker: DetPid,
}

/// A change to the copies in flight over `SCM_RIGHTS`
/// ([`LockLedger::placeholder_copies`]): of placeholder descriptions, and of
/// descriptions whose locks the ledger follows (`DetFd::is_lock_tracked`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceholderCopies {
    /// A send of these descriptions is about to be made, or was made and
    /// queued (one per copy).
    Sending(Vec<OpenFileId>),
    /// That send failed, or its queued copies were released unreceived:
    /// they are not in flight.
    Unsent(Vec<OpenFileId>),
    /// A receive delivered a copy of this description.
    Received(OpenFileId),
}

/// The mode of a `flock` lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlockMode {
    /// `LOCK_SH`.
    Shared,
    /// `LOCK_EX`.
    Exclusive,
}

/// A `flock` through a placeholder descriptor
/// ([`LockLedger::placeholder_flock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceholderFlock {
    /// The directory the descriptor stands for.
    pub key: crate::procfs::fd_directory::PlaceholderLockKey,
    /// The descriptor's open file description, which owns the lock.
    pub open_file: OpenFileId,
    /// How many slots of the caller's table name the description.
    pub slots: u32,
    /// The lock asked for, or `None` for `LOCK_UN`.
    pub mode: Option<FlockMode>,
    /// `LOCK_NB`.
    pub nonblocking: bool,
}

/// What [`LockLedger::placeholder_flock`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceholderFlockOutcome {
    /// Granted, released, or already held in that mode.
    Done,
    /// Another description holds a conflicting lock and the caller asked not
    /// to wait: `EWOULDBLOCK`. A lock of another mode the description held
    /// is gone, as Linux's conversion deletes it before it looks for a
    /// conflict (`flock_lock_inode`).
    WouldBlock,
    /// Another description holds a conflicting lock and the caller asked to
    /// wait, which Detcore does not model: refused, with the description's
    /// earlier lock kept, as `Detcore::handle_flock` refuses a contended
    /// blocking `flock`.
    Contended,
    /// The caller's process holds descriptor tables the ledger cannot tell
    /// apart, or the lock conflicts with one held by a description such a
    /// process's tables reference ([`LockLedger::tainted`]), whose last
    /// reference the ledger could not place: refused by name.
    Unfollowable,
    /// A copy of the description is in flight over `SCM_RIGHTS`
    /// ([`LockLedger::in_flight`]): refused by name.
    InFlight,
}

/// The locks a description holds, as its fdinfo last showed them, or why
/// that fdinfo could not be read.
type DescriptionLocks = Result<Vec<HeldLock>, String>;

impl LockLedger {
    /// The table `process` uses, made for it if it has none yet.
    fn table_of(&mut self, process: DetPid) -> Table {
        if let Some(table) = self.process_table.get(&process) {
            return *table;
        }
        let table = self.next_table;
        self.next_table += 1;
        self.process_table.insert(process, table);
        self.owners.entry(table).or_default().insert(process);
        table
    }

    /// Everything the ledger knows of `open_file`, which no table references
    /// and no copy in flight holds any longer: its locks, their takers, and
    /// whether it is a second identity or a standard stream of an alias group.
    fn forget(&mut self, open_file: OpenFileId) {
        self.locks.remove(&open_file);
        self.takers.remove(&open_file);
        self.second_identities.remove(&open_file);
        self.alias_groups.remove(&open_file);
        self.leases.remove(&open_file);
    }

    fn set_references(&mut self, open_file: OpenFileId, table: Table, slots: u32) {
        let references = self.references.entry(open_file).or_default();
        if slots == 0 {
            references.remove(&table);
        } else {
            references.insert(table, slots);
        }
        if references.is_empty() {
            self.references.remove(&open_file);
            // A copy in flight still holds the description's locks.
            if !self.in_flight.contains_key(&open_file) {
                self.forget(open_file);
                self.flock_last_reference(open_file);
            }
            // Linux releases a description's `flock` locks with its last
            // reference (`locks_remove_file`, from `__fput`).
            self.placeholder_flocks.retain(|_, holders| {
                holders.remove(&open_file);
                !holders.is_empty()
            });
        }
    }

    /// A `flock` through a descriptor of `process`'s table that Detcore
    /// serves as a `/proc` directory on a placeholder
    /// (`procfs::fd_directory::PlaceholderDirectory`). Every placeholder
    /// descriptor is on the one inode of the placeholder directory, where
    /// Linux gives procfs's root and each task's descriptor directory an
    /// inode of its own, so the locks are kept here, by directory, as Linux's
    /// `flock_lock_inode` keeps them on each inode: a description holds at
    /// most one lock per directory; asking again for the mode it holds
    /// changes nothing; another mode deletes the one it holds first; a lock
    /// conflicts with another description's exclusive lock, and an exclusive
    /// one with any. The description is followed as every description whose
    /// locks the ledger knows (it holds no `/proc/locks` row), so its locks go
    /// with its last reference, and survive an exec its descriptor survives.
    pub(crate) fn placeholder_flock(
        &mut self,
        process: DetPid,
        request: PlaceholderFlock,
    ) -> PlaceholderFlockOutcome {
        if request.mode.is_some() && self.tainted.contains(&process) {
            return PlaceholderFlockOutcome::Unfollowable;
        }
        if request.mode.is_some() && self.in_flight.contains_key(&request.open_file) {
            return PlaceholderFlockOutcome::InFlight;
        }
        self.note(process, request.open_file, Ok(Vec::new()), request.slots);
        let held = self
            .placeholder_flocks
            .get(&request.key)
            .and_then(|holders| holders.get(&request.open_file))
            .copied();
        let outcome = match request.mode {
            None => {
                if let Some(holders) = self.placeholder_flocks.get_mut(&request.key) {
                    holders.remove(&request.open_file);
                }
                PlaceholderFlockOutcome::Done
            }
            Some(mode) if held == Some(mode) => PlaceholderFlockOutcome::Done,
            Some(mode) => {
                let conflicting = self
                    .placeholder_flocks
                    .get(&request.key)
                    .into_iter()
                    .flatten()
                    .filter(|(open_file, other)| {
                        **open_file != request.open_file
                            && (mode == FlockMode::Exclusive || **other == FlockMode::Exclusive)
                    })
                    .map(|(open_file, _)| *open_file)
                    .collect::<Vec<_>>();
                if conflicting
                    .iter()
                    .any(|open_file| self.referenced_by_tainted(*open_file))
                {
                    // Whether that description still holds its lock is
                    // unknown: its last reference may have gone with a table
                    // the ledger cannot follow. Nothing changes.
                    return PlaceholderFlockOutcome::Unfollowable;
                }
                let holders = self.placeholder_flocks.entry(request.key).or_default();
                holders.remove(&request.open_file);
                if conflicting.is_empty() {
                    holders.insert(request.open_file, mode);
                    PlaceholderFlockOutcome::Done
                } else if request.nonblocking {
                    PlaceholderFlockOutcome::WouldBlock
                } else {
                    if let Some(held) = held {
                        holders.insert(request.open_file, held);
                    }
                    PlaceholderFlockOutcome::Contended
                }
            }
        };
        self.placeholder_flocks
            .retain(|_, holders| !holders.is_empty());
        outcome
    }

    /// Whether a table of a process the ledger cannot follow
    /// ([`Self::tainted`]) references `open_file`.
    fn referenced_by_tainted(&self, open_file: OpenFileId) -> bool {
        self.references.get(&open_file).is_some_and(|tables| {
            tables.keys().any(|table| {
                self.owners
                    .get(table)
                    .is_some_and(|owners| owners.iter().any(|owner| self.tainted.contains(owner)))
            })
        })
    }

    /// A change to the copies in flight over `SCM_RIGHTS` ([`Self::in_flight`]):
    /// a send counts its copies, unless a description it sends holds a
    /// placeholder `flock`, which it names (`Err`) for the sender to refuse
    /// by name; a failed send, or the release of a queued copy, uncounts
    /// them, and a receive its copy, after the receiver's table took its
    /// reference ([`Self::note_locks`]). A placeholder copy that is never
    /// received stays counted, so that its description takes no placeholder
    /// lock for the rest of the run (refused by name). The last copy of a
    /// description no table references takes its locks with it.
    pub(crate) fn placeholder_copies(
        &mut self,
        change: PlaceholderCopies,
    ) -> Result<(), OpenFileId> {
        match change {
            PlaceholderCopies::Sending(open_files) => {
                if let Some(locked) = open_files
                    .iter()
                    .find(|open_file| self.holds_placeholder_flock(**open_file))
                {
                    return Err(*locked);
                }
                for open_file in open_files {
                    *self.in_flight.entry(open_file).or_default() += 1;
                }
            }
            PlaceholderCopies::Unsent(open_files) => {
                for open_file in open_files {
                    self.uncount_copy(open_file);
                }
            }
            PlaceholderCopies::Received(open_file) => self.uncount_copy(open_file),
        }
        Ok(())
    }

    /// Whether any copy is in flight ([`Self::in_flight`]).
    pub(crate) fn counts_copies_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Whether a thread of `process` has a descriptor table of its own
    /// ([`Self::mark_private_tables`]), so that its tables cannot be told
    /// apart.
    pub(crate) fn has_private_tables(&self, process: DetPid) -> bool {
        self.tainted.contains(&process)
    }

    fn uncount_copy(&mut self, open_file: OpenFileId) {
        if let Some(count) = self.in_flight.get_mut(&open_file) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.in_flight.remove(&open_file);
                if !self.references.contains_key(&open_file) {
                    self.forget(open_file);
                    self.flock_last_reference(open_file);
                }
            }
        }
    }

    /// Whether `open_file`'s locks count: a table references it that has not
    /// departed, or a copy of it is in flight, and no table that references
    /// it is one of `opaque_tables` (`Self::held`; `None` there for
    /// `Self::unknown`, which no opaque table excludes).
    fn counts(&self, open_file: &OpenFileId, opaque_tables: Option<&BTreeSet<Table>>) -> bool {
        let tables = self
            .references
            .get(open_file)
            .map(|references| {
                references
                    .keys()
                    .filter(|table| !self.departed.contains(table))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (!tables.is_empty() || self.in_flight.contains_key(open_file))
            && opaque_tables.is_none_or(|opaque| tables.iter().all(|table| !opaque.contains(table)))
    }

    /// Set the write hint of the inode of the placeholder directory `key` to
    /// `hint`, or read it with `None`; the hint after the request. Linux keeps
    /// a write hint on the inode (`inode->i_write_hint`, `fcntl_rw_hint`),
    /// shared by every open of the directory, 0 (`RWH_WRITE_LIFE_NOT_SET`) on
    /// a new one; Detcore keeps it for the directory's task incarnation (its
    /// key), where Linux keeps it while the inode is cached (named
    /// approximation).
    pub(crate) fn placeholder_write_hint(
        &mut self,
        key: crate::procfs::fd_directory::PlaceholderLockKey,
        hint: Option<u64>,
    ) -> u64 {
        if let Some(hint) = hint {
            self.placeholder_write_hints.insert(key, hint);
        }
        self.placeholder_write_hints.get(&key).copied().unwrap_or(0)
    }

    /// `open_file` holds `locks` (perhaps none), as its fdinfo showed them
    /// after a call through a descriptor of `process`'s table, `slots` of
    /// which name it.
    pub(crate) fn note_locks(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        locks: Vec<HeldLock>,
        slots: u32,
    ) {
        self.note(process, open_file, Ok(locks), slots);
    }

    /// As [`Self::note_locks`], for a description whose fdinfo could not be
    /// read, for `reason`: which locks it holds is unknown.
    pub(crate) fn note_unknown(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        reason: String,
        slots: u32,
    ) {
        self.note(process, open_file, Err(reason), slots);
    }

    fn note(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        locks: DescriptionLocks,
        slots: u32,
    ) {
        let table = self.table_of(process);
        self.set_references(open_file, table, slots);
        if self.references.contains_key(&open_file) {
            // A lock the description no longer holds has no taker; one it
            // still holds keeps its own.
            if let Some(takers) = self.takers.get_mut(&open_file) {
                match &locks {
                    Ok(held) => takers.retain(|lock, _| held.contains(lock)),
                    Err(_) => takers.clear(),
                }
            }
            self.locks.insert(open_file, locks);
            self.reconcile_aliases(open_file);
        }
    }

    /// Give every identity of `open_file`'s alias group that a table still
    /// references, or that a queued `SCM_RIGHTS` copy holds
    /// ([`Self::alias_groups`], [`Self::in_flight`]), the locks and takers
    /// `open_file` holds now: they are one open file description, whose locks
    /// a call through any of them changed, in whichever process's table or
    /// queued message each is. A member only a queued copy holds still counts
    /// (`Self::counts`), so one left behind would keep showing the locks the
    /// description held before the call.
    fn reconcile_aliases(&mut self, open_file: OpenFileId) {
        let Some(group) = self.alias_groups.get(&open_file).copied() else {
            return;
        };
        let Some(locks) = self.locks.get(&open_file).cloned() else {
            return;
        };
        let takers = self.takers.get(&open_file).cloned();
        let lease = self.leases.get(&open_file).cloned();
        let others = self
            .alias_groups
            .iter()
            .filter(|(member, key)| {
                **key == group
                    && **member != open_file
                    && (self.references.contains_key(*member)
                        || self.in_flight.contains_key(*member))
            })
            .map(|(member, _)| *member)
            .collect::<Vec<_>>();
        for member in others {
            self.locks.insert(member, locks.clone());
            match &takers {
                Some(takers) => {
                    self.takers.insert(member, takers.clone());
                }
                None => {
                    self.takers.remove(&member);
                }
            }
            match &lease {
                Some(lease) => {
                    self.leases.insert(member, lease.clone());
                }
                None => {
                    self.leases.remove(&member);
                }
            }
        }
    }

    /// The guest's own `F_SETLEASE` through a descriptor of `open_file` in
    /// `process`'s table, which `slots` of its slots name, succeeded: the
    /// description now holds a lease of `lease`'s access (`READ` for
    /// `F_RDLCK`, `WRITE` for `F_WRLCK`), or none (`F_UNLCK`). The call's
    /// kind and its recorded result decide it, so a replay records the same
    /// lease without reading the host; no fdinfo is read, so the recording
    /// is unchanged. The description's other locks are left as they were,
    /// and a description whose locks the ledger never read holds no OFD lock
    /// or flock it knows of (an empty record), so that what else the ledger
    /// keeps of a description (its references, an exec's survivors, its alias
    /// group) keeps the lease too. Linux changes an existing lease of the
    /// same description in place (`lease_modify`), keeping its owner, so
    /// there is at most one, and its taker is the process whose call created
    /// it: `process` for a new lease, the earlier taker for a type change.
    /// After an unlock, the next lease is new, and its taker is its caller.
    pub(crate) fn note_lease(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        lease: Option<String>,
        slots: u32,
    ) {
        let table = self.table_of(process);
        self.set_references(open_file, table, slots);
        if !self.references.contains_key(&open_file) {
            return;
        }
        self.locks
            .entry(open_file)
            .or_insert_with(|| Ok(Vec::new()));
        match lease {
            Some(access) => {
                let taker = self
                    .leases
                    .get(&open_file)
                    .map_or(process, |held| held.taker);
                self.leases.insert(open_file, GuestLease { access, taker });
            }
            None => {
                self.leases.remove(&open_file);
            }
        }
        self.reconcile_aliases(open_file);
    }

    /// As [`Self::note_locks`], after a call of `process`'s that can take a
    /// lock through the description (`F_SETLK`, `F_OFD_SETLK`, `flock`,
    /// `F_SETLEASE`): `taken`, the locks the call proved it took (the caller
    /// compares the description's locks just before the call with `locks`
    /// after it, `syscalls::files::locks_taken`), were taken by `process`,
    /// as Linux records the caller in a new lock (`flc_pid`,
    /// `current->tgid`). Every other lock keeps its taker, or has none: one
    /// the description held already when Detcore first read it (inherited, or
    /// received) is never the caller's, whatever the call. A lease that the
    /// call changed in place (a lease of another type through the same
    /// description) keeps the taker of the lease it replaces, as Linux
    /// changes the type of the existing lease (`lease_modify`).
    /// `identity`: whether the description may be a second identity of
    /// another (one recorded on reception as a description of its own), or is
    /// one of a group of the container's standard streams that are one
    /// description, each of which the caller's table names then holds the
    /// same locks through its own slots ([`LedgerIdentity`]).
    ///
    /// A named residual, unreachable where the ledger takes the fact today
    /// (KVM's provider holds a record lock as an OFD lock, whose owner is
    /// -1): a POSIX unlock that trims or splits a record lock leaves pieces
    /// whose taker Linux keeps (the lock trimmed in place, or a
    /// `locks_copy_lock` of it for a split, in `posix_lock_inode`), while
    /// the unlock takes nothing, so the ledger knows no taker for them and
    /// their lines show 0.
    pub(crate) fn note_locks_taken(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        locks: Vec<HeldLock>,
        taken: Vec<HeldLock>,
        slots: u32,
        identity: LedgerIdentity,
    ) {
        let lease_taker = self.takers.get(&open_file).and_then(|takers| {
            takers
                .iter()
                .find(|(lock, _)| lock.class == "LEASE")
                .map(|(_, taker)| *taker)
        });
        let leases = locks
            .iter()
            .filter(|lock| lock.class == "LEASE")
            .cloned()
            .collect::<Vec<_>>();
        self.note(process, open_file, Ok(locks.clone()), slots);
        match &identity {
            LedgerIdentity::Own => {}
            LedgerIdentity::Received => {
                if self.references.contains_key(&open_file) {
                    self.second_identities.insert(open_file);
                }
            }
            LedgerIdentity::StandardStreams { group, members } => {
                if self.references.contains_key(&open_file) {
                    self.alias_groups.insert(open_file, *group);
                }
                for (member, member_slots) in members {
                    if *member == open_file {
                        continue;
                    }
                    self.note(process, *member, Ok(locks.clone()), *member_slots);
                    if self.references.contains_key(member) {
                        self.alias_groups.insert(*member, *group);
                    }
                }
            }
        }
        if self.references.contains_key(&open_file) {
            let takers = self.takers.entry(open_file).or_default();
            for lock in taken {
                takers.insert(lock, process);
            }
            if let Some(taker) = lease_taker {
                for lease in leases {
                    takers.entry(lease).or_insert(taker);
                }
            }
            self.reconcile_aliases(open_file);
        }
    }

    /// As [`Self::note_locks`], where the ledger takes the backend's fact,
    /// for a description of `process`'s table that may be a second identity
    /// of one the ledger knows already ([`Self::second_identities`]), read
    /// after a call of its own that took no lock: one recorded on reception
    /// (`SCM_RIGHTS` or `pidfd_getfd`) as a description of its own, which
    /// Detcore could not join to the description its sender's table modeled.
    pub(crate) fn note_second_identity_locks(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        locks: Vec<HeldLock>,
        slots: u32,
    ) {
        self.note(process, open_file, Ok(locks), slots);
        if self.references.contains_key(&open_file) {
            self.second_identities.insert(open_file);
        }
    }

    /// The owner each of `locks`, held through `open_file`, shows on its
    /// fdinfo line (`lock_get_status`): -1 for an OFD lock
    /// (`locks_translate_pid`); for any other, the process that took it
    /// ([`Self::note_locks_taken`]) while `listed` says the reader's PID
    /// namespace still has it (a live process, or a zombie not yet reaped),
    /// else 0, as Linux shows a pid the namespace cannot see (a taker outside
    /// the guest, or gone).
    pub(crate) fn owners(
        &self,
        open_file: OpenFileId,
        locks: &[HeldLock],
        listed: &dyn Fn(DetPid) -> bool,
    ) -> Vec<i64> {
        let takers = self.takers.get(&open_file);
        locks
            .iter()
            .map(|lock| {
                if lock.class == "OFDLCK" {
                    return -1;
                }
                match takers.and_then(|takers| takers.get(lock)) {
                    Some(taker) if listed(*taker) => i64::from(taker.as_raw()),
                    _ => 0,
                }
            })
            .collect()
    }

    /// `remaining` slots of `process`'s table name `open_file` after a close
    /// or replacement there. A table the ledger has no record of has no
    /// reference to drop.
    pub(crate) fn release(&mut self, process: DetPid, open_file: OpenFileId, remaining: u32) {
        // A process whose tables the ledger cannot tell apart may hold the
        // description in another of its tables: its last-reference releases
        // are not taken, and the description stays referenced until the
        // process exits ([`Self::tainted`]; a conflict with a lock it holds is
        // then refused by name, never answered from a reference that may be
        // gone).
        if remaining == 0 && self.tainted.contains(&process) {
            return;
        }
        if let Some(table) = self.process_table.get(&process).copied() {
            self.set_references(open_file, table, remaining);
        }
    }

    /// Whether `open_file` holds a lock in the flock model.
    fn holds_model_flock(&self, open_file: OpenFileId) -> bool {
        self.flock_inode_of.get(&open_file).is_some_and(|key| {
            self.flock_inodes.get(key).is_some_and(|inode| {
                inode
                    .granted
                    .iter()
                    .any(|grant| grant.open_file == open_file)
            })
        })
    }

    /// Whether `open_file` holds a `flock` on a placeholder directory.
    fn holds_placeholder_flock(&self, open_file: OpenFileId) -> bool {
        self.placeholder_flocks
            .values()
            .any(|holders| holders.contains_key(&open_file))
    }

    /// A new process `child` starts with a copy of `parent`'s table, or,
    /// with `shares_table` (`CLONE_FILES`), with that table itself. Whatever an
    /// earlier process with the same number left is not the child's.
    ///
    /// A table two processes share is one the ledger cannot follow (in-guest
    /// backends count its slots in separate per-process copies), so both
    /// become opaque, as does a child of an opaque process, whose copy may
    /// hold the wrong slots ([`Self::mark_opaque`]).
    pub(crate) fn fork(&mut self, parent: DetPid, child: DetPid, shares_table: bool) {
        self.forget_process(child);
        self.after_exec.remove(&child);
        self.exec_pending.remove(&child);
        self.opaque.remove(&child);
        self.tainted.remove(&child);
        // A teardown reported under this number was an earlier process's.
        self.flock_torn_down.remove(&child);
        if self.tainted.contains(&parent) {
            self.tainted.insert(child);
        }
        if shares_table {
            self.opaque.insert(parent);
        }
        if shares_table || self.opaque.contains(&parent) {
            self.opaque.insert(child);
        }
        for mappers in self.flock_mappers.values_mut() {
            if mappers.contains(&parent) {
                mappers.insert(child);
            }
        }
        let Some(table) = self.process_table.get(&parent).copied() else {
            return;
        };
        if shares_table {
            self.owners.entry(table).or_default().insert(child);
            self.process_table.insert(child, table);
            return;
        }
        let copy = self.table_of(child);
        for references in self.references.values_mut() {
            if let Some(slots) = references.get(&table).copied() {
                references.insert(copy, slots);
            }
        }
    }

    /// `process` completed an exec: it leaves its table (Linux unshares it
    /// and closes its close-on-exec slots) for a new one, through which only
    /// the descriptions [`Self::exec_kept`] names next stay referenced. A
    /// description of the old table that holds a `flock` on a placeholder
    /// directory is referenced through the new one until then, with its slot
    /// count, so that a survivor's lock is never let go between the two and
    /// another process cannot take a conflicting one (on KVM, without
    /// sequentialized threads, two exclusive locks); `exec_kept` releases the
    /// ones the exec closed. Any other description's locks, their takers and
    /// whether it may be a second identity of another are kept aside for
    /// `exec_kept`: a backend that rediscovers its descriptor table after an
    /// exec (the in-guest backends, where no placeholder is served) names no
    /// survivor, and the exec then leaves none of them referenced.
    ///
    /// The exec killed the process's other threads first (`de_thread`, before
    /// the exec unshares the table and closes its close-on-exec slots), so a
    /// flock call any of them waited in ended with them: each request leaves
    /// the model, as a killed waiter's `locks_delete_block` takes it out of
    /// its blocker's list and wakes the requests blocked under it, and the
    /// call's own reference on its description goes.
    pub(crate) fn exec(&mut self, process: DetPid) {
        self.flock_drop_waiters(|waiter| waiter.process == process);
        for mappers in self.flock_mappers.values_mut() {
            mappers.remove(&process);
        }
        let mut kept = BTreeMap::new();
        let mut held = Vec::new();
        if let Some(table) = self.process_table.get(&process).copied() {
            for (open_file, references) in &self.references {
                let Some(slots) = references.get(&table) else {
                    continue;
                };
                if self.holds_placeholder_flock(*open_file) || self.holds_model_flock(*open_file) {
                    held.push((*open_file, *slots));
                } else if let Some(locks) = self.locks.get(open_file) {
                    kept.insert(
                        *open_file,
                        KeptDescription {
                            locks: locks.clone(),
                            takers: self.takers.get(open_file).cloned().unwrap_or_default(),
                            second_identity: self.second_identities.contains(open_file),
                            alias_group: self.alias_groups.get(open_file).copied(),
                            lease: self.leases.get(open_file).cloned(),
                        },
                    );
                }
            }
        }
        let table = self.next_table;
        self.next_table += 1;
        for (open_file, slots) in &held {
            if let Some(references) = self.references.get_mut(open_file) {
                references.insert(table, *slots);
            }
        }
        self.forget_process(process);
        self.process_table.insert(process, table);
        self.owners.entry(table).or_default().insert(process);
        self.after_exec.insert(process, kept);
        if held.is_empty() {
            self.exec_pending.remove(&process);
        } else {
            self.exec_pending.insert(process);
        }
    }

    /// The descriptions whose locks Detcore follows that `process`'s table
    /// names after the exec [`Self::exec`] recorded, with their slot counts:
    /// each is referenced through the new table with its locks, their takers,
    /// whether it may be a second identity of another and its alias group, and
    /// a description that held a placeholder `flock` and is not among them,
    /// one the exec closed, is released.
    pub(crate) fn exec_kept(&mut self, process: DetPid, surviving: &[(OpenFileId, u32)]) {
        let kept = self.after_exec.remove(&process).unwrap_or_default();
        let table = self.table_of(process);
        if self.exec_pending.remove(&process) {
            let closed = self
                .references
                .iter()
                .filter(|(open_file, references)| {
                    references.contains_key(&table)
                        && !surviving
                            .iter()
                            .any(|(survivor, slots)| survivor == *open_file && *slots > 0)
                })
                .map(|(open_file, _)| *open_file)
                .collect::<Vec<_>>();
            for open_file in closed {
                self.set_references(open_file, table, 0);
            }
        }
        for (open_file, slots) in surviving {
            let before = kept.get(open_file);
            let Some(locks) = self
                .locks
                .get(open_file)
                .or_else(|| before.map(|before| &before.locks))
                .cloned()
            else {
                continue;
            };
            self.set_references(*open_file, table, *slots);
            if self.references.contains_key(open_file) {
                self.locks.insert(*open_file, locks);
                // What else the ledger knew of the description stays with it
                // where leaving the old table dropped it: the process that
                // took each lock it holds (Linux keeps a lock's `fl_pid`,
                // which the exec does not change), whether it may be a second
                // identity of another, and its alias group, whose identities
                // then still share a row and its changes
                // ([`Self::rendered_rows`], [`Self::reconcile_aliases`]).
                if let Some(before) = before {
                    if before.second_identity {
                        self.second_identities.insert(*open_file);
                    }
                    if let Some(group) = before.alias_group {
                        self.alias_groups.insert(*open_file, group);
                    }
                    if !before.takers.is_empty() && !self.takers.contains_key(open_file) {
                        self.takers.insert(*open_file, before.takers.clone());
                    }
                    // The description's lease, which the exec does not change.
                    if let Some(lease) = &before.lease
                        && !self.leases.contains_key(open_file)
                    {
                        self.leases.insert(*open_file, lease.clone());
                    }
                }
            }
        }
    }

    /// Drop every table one of whose processes is no longer `alive` (has
    /// exited, reaped or not; a process blocked in a call is alive). A
    /// table processes share (`CLONE_FILES`) goes when the first of them
    /// exits, which can only hide a row the survivors still hold.
    pub(crate) fn prune(&mut self, mut alive: impl FnMut(DetPid) -> bool) {
        // A process that exited maps nothing and waits for nothing; a lock its
        // exit releases may be held on the host until its teardown completes.
        let mut exiting = BTreeSet::new();
        for process in self
            .process_table
            .keys()
            .chain(self.flock_mappers.values().flatten())
            .chain(
                self.flock_inodes
                    .values()
                    .flat_map(|inode| inode.waiters.iter().map(|waiter| &waiter.process)),
            )
        {
            if !alive(*process) {
                exiting.insert(*process);
            }
        }
        self.flock_exiting = exiting.iter().copied().collect();
        for mappers in self.flock_mappers.values_mut() {
            mappers.retain(|process| !exiting.contains(process));
        }
        // A waiting call ended with its process: its request leaves the model
        // now, and its own reference once the tables below are gone, so that
        // the description's last reference is placed with them.
        let left = self.flock_remove_waiters(|waiter| exiting.contains(&waiter.process));
        self.opaque.retain(|process| alive(*process));
        self.tainted.retain(|process| alive(*process));
        self.after_exec.retain(|process, _| alive(*process));
        self.exec_pending.retain(|process| alive(*process));
        let mut gone = Vec::new();
        for (table, owners) in &self.owners {
            let living = owners.iter().filter(|process| alive(**process)).count();
            if living == 0 {
                gone.push(*table);
            } else if living < owners.len() {
                self.departed.insert(*table);
            }
        }
        for table in gone {
            self.drop_table(table);
        }
        // A process that exited holds its table no longer; a later process
        // with its number starts with a table of its own.
        let exited = self
            .process_table
            .keys()
            .copied()
            .filter(|process| !alive(*process))
            .collect::<Vec<_>>();
        for process in exited {
            self.forget_process(process);
        }
        for open_file in left {
            self.flock_waiter_left(open_file);
        }
        self.flock_exiting.clear();
    }

    fn forget_process(&mut self, process: DetPid) {
        let Some(table) = self.process_table.remove(&process) else {
            return;
        };
        let empty = self.owners.get_mut(&table).is_none_or(|owners| {
            owners.remove(&process);
            owners.is_empty()
        });
        if empty {
            self.drop_table(table);
        }
    }

    fn drop_table(&mut self, table: Table) {
        self.departed.remove(&table);
        if let Some(owners) = self.owners.remove(&table) {
            for process in owners {
                if self.process_table.get(&process) == Some(&table) {
                    self.process_table.remove(&process);
                }
            }
        }
        let open_files = self.references.keys().copied().collect::<Vec<_>>();
        for open_file in open_files {
            self.set_references(open_file, table, 0);
        }
    }

    /// `process`'s descriptor table cannot be followed (one of its threads
    /// has a private table, `CLONE_THREAD` without `CLONE_FILES`, whose calls
    /// the ledger counts as the leader's): while it lives, a description any
    /// of its tables references contributes no lock, which can hide the
    /// guest's row but never admits a host's.
    pub(crate) fn mark_opaque(&mut self, process: DetPid) {
        self.opaque.insert(process);
    }

    /// `process` has a thread with a descriptor table of its own
    /// (`CLONE_THREAD` without `CLONE_FILES`): its tables cannot be told
    /// apart for the rest of its life, for `/proc/locks`
    /// ([`Self::mark_opaque`]) and for the placeholder `flock` locks its
    /// descriptions hold ([`Self::tainted`]).
    pub(crate) fn mark_private_tables(&mut self, process: DetPid) {
        self.mark_opaque(process);
        self.tainted.insert(process);
        self.flock_tables_became_uncertain(process);
    }

    /// A lock or unlock went through a descriptor whose description the
    /// ledger may know under another identity, on the file with inode number
    /// `inode` (from that descriptor's fdinfo), so another identity's entry
    /// may be stale: from now on no lock on that inode number counts, on any
    /// device. Without an inode (its fdinfo could not be read), no lock
    /// counts at all.
    pub(crate) fn alias_inode(&mut self, inode: Option<String>) {
        match inode {
            Some(inode) => {
                self.aliased_inodes.insert(inode);
            }
            None => self.aliased_everything = true,
        }
    }

    /// Every lock a description some table references holds, repeats
    /// included. A description whose locks are unknown contributes none, nor
    /// does one an opaque process's table references, nor a lock on an
    /// aliased inode.
    pub(crate) fn held(&self) -> Vec<HeldLock> {
        self.held_by_description()
            .into_iter()
            .map(|(_, lock)| lock)
            .collect()
    }

    /// The `/proc/locks` rows Detcore renders from the ledger where the
    /// guest's procfs is not the kernel's (package K slice K8-h): one row per
    /// lock of each description [`Self::held`] counts, with the owner its row
    /// shows ([`Self::owners`]), as Linux lists each lock object
    /// (`locks_show`): two descriptions with identical locks (two opens of
    /// one file holding the same shared lock) are two rows, and one
    /// description, however many descriptors and processes share it, is one.
    /// The identities of an alias group of the container's standard streams
    /// ([`Self::alias_groups`]) are one description, whose locks are one row
    /// each. A description that may be a second identity of one the ledger
    /// knows already ([`Self::second_identities`]: one recorded on reception
    /// as a description of its own) lists that one's locks again, so its lock
    /// is one row with an identical lock of another description, which is a
    /// named residual where they are in fact two. A row whose owner the
    /// reader's PID namespace cannot see (0) is left out, as `locks_show`
    /// leaves it out (fs/locks.c in v7.1.3).
    pub(crate) fn rendered_rows(&self, listed: &dyn Fn(DetPid) -> bool) -> Vec<(HeldLock, i64)> {
        // One identity of each alias group speaks for it: every identity of
        // the group holds the same locks (`reconcile_aliases`).
        let mut speakers: BTreeMap<OpenFileId, OpenFileId> = BTreeMap::new();
        let held = self
            .held_by_description()
            .into_iter()
            .filter(|(open_file, _)| match self.alias_groups.get(open_file) {
                Some(group) => *speakers.entry(*group).or_insert(*open_file) == *open_file,
                None => true,
            })
            .collect::<Vec<_>>();
        let (second, own): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|(open_file, _)| self.second_identities.contains(open_file));
        let mut rows: Vec<(HeldLock, i64)> = Vec::new();
        for (open_file, lock) in own {
            let owner = self.owners(open_file, std::slice::from_ref(&lock), listed)[0];
            if owner != 0 {
                rows.push((lock, owner));
            }
        }
        for (open_file, lock) in second {
            let owner = self.owners(open_file, std::slice::from_ref(&lock), listed)[0];
            if owner != 0 && !rows.iter().any(|(row, by)| *row == lock && *by == owner) {
                rows.push((lock, owner));
            }
        }
        rows
    }

    /// [`Self::held`], with the description holding each lock.
    fn held_by_description(&self) -> Vec<(OpenFileId, HeldLock)> {
        if self.aliased_everything {
            return Vec::new();
        }
        let opaque_tables = self
            .owners
            .iter()
            .filter(|(_, owners)| owners.iter().any(|process| self.opaque.contains(process)))
            .map(|(table, _)| *table)
            .collect::<BTreeSet<_>>();
        self.locks
            .iter()
            .filter(|(open_file, _)| self.counts(open_file, Some(&opaque_tables)))
            .filter_map(|(open_file, locks)| Some((*open_file, locks.as_ref().ok()?)))
            .flat_map(|(open_file, locks)| locks.iter().map(move |lock| (open_file, lock.clone())))
            .filter(|(_, lock)| {
                let inode = lock.object.rsplit(':').next().unwrap_or_default();
                !self.aliased_inodes.contains(inode)
            })
            .collect()
    }

    /// A lock or unlock went through a descriptor whose description the
    /// ledger may know under another identity, and its fdinfo could not be
    /// read for `reason` (ambient or resource state): which identities it
    /// changed is unknown, so every later `/proc/locks` snapshot is refused,
    /// by the first such reason. Hiding every lock instead would make the
    /// guest's rows depend on a transient host state.
    pub(crate) fn refuse(&mut self, reason: String) {
        self.refused.get_or_insert(reason);
    }

    /// A guest's record-lock request (`F_SETLK`, `F_SETLKW`) succeeded, where
    /// the ledger takes the backend's fact, through a description that holds,
    /// after it, no `POSIX` lock and OFD locks on the files `objects` names
    /// (`Some`), or whose locks the fact could not report (`None`): the
    /// backend holds the record lock as an OFD lock
    /// ([`Self::record_locks_held_as_ofd`]).
    pub(crate) fn note_record_locks_held_as_ofd(&mut self, objects: Option<Vec<String>>) {
        match objects {
            Some(objects) => self.record_locks_held_as_ofd.extend(objects),
            None => self.record_lock_held_as_ofd_anywhere = true,
        }
    }

    /// Why `locks`, which a `/proc/locks` snapshot or a descriptor's fdinfo
    /// would show, cannot be shown: one of them is an OFD lock on a file on
    /// which the backend held a guest's record lock as an OFD lock
    /// ([`Self::record_locks_held_as_ofd`]). `None` when none is.
    pub(crate) fn record_lock_held_as_ofd<'a>(
        &self,
        locks: impl IntoIterator<Item = &'a HeldLock>,
    ) -> Option<String> {
        locks
            .into_iter()
            .any(|lock| {
                lock.class == "OFDLCK"
                    && (self.record_lock_held_as_ofd_anywhere
                        || self.record_locks_held_as_ofd.contains(&lock.object))
            })
            .then(|| {
                "a record lock the guest took with F_SETLK or F_SETLKW is held by the backend \
                 as an OFD lock of its open file description \
                 (https://github.com/rrnewton/reverie/issues/1223): it would show as OFDLCK \
                 with owner -1 for as long as that description is referenced, where Linux \
                 shows POSIX with the taker's pid until the taker closes any descriptor of the \
                 file or exits"
                    .to_owned()
            })
    }

    /// Why a `/proc/locks` snapshot taken now cannot be decided: the run's
    /// refusal ([`Self::refuse`]), or else the reason the locks of a
    /// description some table references are unknown, for the first such
    /// description, whose rows a snapshot cannot tell from a host's. `None`
    /// when every referenced description's locks are known.
    pub(crate) fn unknown(&self) -> Option<&str> {
        if let Some(reason) = &self.refused {
            return Some(reason);
        }
        self.locks
            .iter()
            .filter(|(open_file, _)| self.counts(open_file, None))
            .find_map(|(_, locks)| locks.as_ref().err())
            .map(String::as_str)
    }

    /// Why the ledger's record of `open_file`, whose fdinfo `lock:` lines
    /// name inode number `inode` (as a lock line spells it), may be stale,
    /// so that it cannot vouch for those lines; `None` where it may vouch.
    /// Read only.
    fn description_record_stale(&self, open_file: OpenFileId, inode: &str) -> Option<String> {
        if let Some(reason) = &self.refused {
            return Some(reason.clone());
        }
        if self.aliased_everything || self.aliased_inodes.contains(inode) {
            return Some(
                "a lock or unlock went through a descriptor of this file that Detcore may \
                        know under another identity, so its record of this open file \
                        description's locks may be stale"
                    .to_owned(),
            );
        }
        let opaque = self.references.get(&open_file).is_some_and(|references| {
            references.keys().any(|table| {
                self.owners.get(table).is_some_and(|owners| {
                    owners.iter().any(|process| self.opaque.contains(process))
                })
            })
        });
        opaque.then(|| {
            "a process whose descriptor table Detcore cannot follow references \
                        this open file description, so its record of the description's locks \
                        may be stale"
                .to_owned()
        })
    }

    /// [`Self::description_record_stale`] where no inode number names the
    /// file: any inode marked aliased may be its own.
    fn description_record_stale_for_any_file(&self, open_file: OpenFileId) -> Option<String> {
        let inode = self
            .aliased_inodes
            .first()
            .map(String::as_str)
            .unwrap_or_default();
        self.description_record_stale(open_file, inode)
    }

    /// The OFD and flock locks Detcore last read `open_file` holding, for the
    /// `lock:` lines of a fdinfo the kernel printed of a descriptor of it,
    /// whose lines name inode number `inode` (as a lock line spells it); or
    /// why the ledger cannot vouch for that fdinfo's OFD and flock lines: its
    /// record of the description may be stale
    /// ([`Self::description_record_stale`]), or it has none. Read only.
    fn description_locks(
        &self,
        open_file: OpenFileId,
        inode: &str,
    ) -> Result<Vec<HeldLock>, String> {
        if let Some(reason) = self.description_record_stale(open_file, inode) {
            return Err(reason);
        }
        match self.locks.get(&open_file) {
            None => Err(
                "Detcore never read the locks of this open file description (one \
                         inherited or received holding them, with no lock call through it \
                         since)"
                    .to_owned(),
            ),
            Some(Err(reason)) => Err(reason.clone()),
            Some(Ok(locks)) => Ok(locks
                .iter()
                .filter(|lock| lock.belongs_to_a_description())
                .cloned()
                .collect()),
        }
    }

    /// The owner each of `rows`, the `lock:` lines of a fdinfo the kernel
    /// printed of a descriptor of `open_file` (`fdinfo_lock_rows`), shows,
    /// as Linux would print it to the guest (`lock_get_status` in fs/locks.c,
    /// whose `locks_translate_pid` gives -1 for an OFD lock and 0 for a taker
    /// the reader's PID namespace cannot see); or why Detcore cannot serve
    /// those lines. `listed` says whether the container's `/proc` lists a
    /// guest process; `guest_process` names the listed guest process a
    /// kernel owner number is, in the guest's numbering, if any. `file_inode`
    /// is the inode number the fdinfo's own `ino:` line names, for a fdinfo
    /// whose lines name no file.
    ///
    /// The kernel lists exactly the locks held through this description
    /// (`__show_fd_locks` keeps a lock whose `flc_file` is it), and of those
    /// only the ones the shown table or the description owns (it skips a lock
    /// whose `flc_owner` is neither the shown task's `files_struct` nor the
    /// file): every OFD lock, flock and lease, whose owner is the file, and
    /// the POSIX locks the shown table took, whose owner is that table. The
    /// lines come in an order the guest's own calls decide, so they keep it.
    /// Each OFD and flock
    /// line must be, field for field, a lock this ledger last read the
    /// description holding, and every such lock must be listed (multisets
    /// equal): a difference means a change Detcore did not see (another
    /// holder of a description it shares with the host, or an identity the
    /// ledger cannot follow), whose timing it cannot vouch for, and the read
    /// is refused by name rather than shown or hidden. A lease is the
    /// description's too (`lease_init` sets `flc_owner` to the `struct
    /// file`), and the ledger keeps the one the guest's own `F_SETLEASE`
    /// took ([`Self::note_lease`]): the description's active lease line, or
    /// its absence, must be that lease, else the read is refused by name (a
    /// lease the guest did not take, inherited or a host holder's; one the
    /// kernel removed after a break on its own clock; one a host holder of
    /// the description changed). This holds for a fdinfo with no lock line
    /// at all, which the caller asks about too, and so does the comparison of
    /// OFD and flock locks, against an empty set: the ledger's record of a
    /// description it read must not be stale or unknown, and must hold none.
    /// A fdinfo another table shows is never asked about: the caller refuses
    /// it by name, whatever it lists. A lease taken through a descriptor the
    /// guest received, which
    /// Detcore may model as a second identity of the sender's description, is
    /// kept for that identity alone, and no inode is marked aliased for it: a
    /// residual, where the lock path marks one
    /// (`Detcore::refresh_description_locks`), since reading the fdinfo for
    /// its inode would change what a recording holds. The sender's identity
    /// then refuses its fdinfo while the lease is listed ("did not take
    /// through it"), and once a break on the host's clock removes the lease,
    /// a read through it that holds no other lock shows no lock line. An OFD
    /// line's owner is -1; a
    /// flock's is its taker, from the flock model where it decides the file,
    /// else the kernel's number; a POSIX lock's and an active lease's are the
    /// kernel's number. A kernel number is shown as the guest process it
    /// names, or 0 where it names none (a taker outside the guest, or gone).
    /// A lease being broken (`BREAKING`) ends at a moment the host's clock
    /// decides (`lease_break_time`), and is refused by name, as is any other
    /// lease state (the breaker's own `BREAKER` entry is not on the leased
    /// description, so it never appears in its fdinfo) and every class Detcore
    /// does not serve (`DELEG`, `ACCESS`, `UNKNOWN`). Read only.
    pub(crate) fn fdinfo_owners(
        &self,
        open_file: OpenFileId,
        rows: &[LockRowFacts],
        listed: &dyn Fn(DetPid) -> bool,
        guest_process: &dyn Fn(i64) -> Option<DetPid>,
        file_inode: Option<&str>,
    ) -> Result<Vec<i64>, String> {
        if rows.iter().any(|row| row.waiter) {
            return Err(
                "a fdinfo lock line names a waiter, which Linux never lists there".to_owned(),
            );
        }
        if let Some(row) = rows
            .iter()
            .find(|row| row.lock.class == "LEASE" && row.lock.mode != "ACTIVE")
        {
            return Err(format!(
                "a lease in state {}, whose break ends at a moment the host's clock decides \
                 (lease_break_time)",
                row.lock.mode
            ));
        }
        let kernel_owner =
            |owner: i64| guest_process(owner).map_or(0, |process| i64::from(process.as_raw()));
        self.vouch_for_lease(open_file, rows, listed, &kernel_owner)?;
        let described = rows
            .iter()
            .map(|row| &row.lock)
            .filter(|lock| lock.belongs_to_a_description())
            .collect::<Vec<_>>();
        if let Some(first) = described.first() {
            let inode = first.object.rsplit(':').next().unwrap_or_default();
            let mut held = self.description_locks(open_file, inode)?;
            let mut shown = described.iter().copied().cloned().collect::<Vec<_>>();
            held.sort_unstable();
            shown.sort_unstable();
            if held != shown {
                return Err(format!(
                    "the kernel lists the OFD and flock locks {} held through this open file \
                     description, where Detcore last read it holding {}: a change Detcore did \
                     not see, whose timing it cannot vouch for",
                    without_identity(&shown),
                    without_identity(&held),
                ));
            }
            if let Some(reason) = self.record_lock_held_as_ofd(described.iter().copied()) {
                return Err(reason);
            }
        } else if self.locks.contains_key(&open_file) {
            // No OFD or flock line at all, the last one gone too (no lock
            // line, or only POSIX lines and a lease): the ledger, which read
            // this description, must vouch for the empty set as for any
            // other. Its record must not be stale, for the file the fdinfo's
            // own `ino:` line names (`file_inode`; with none, for any file
            // whose record may be), nor unknown, and every lock it last read
            // the description holding must be gone as well, else an unlock
            // Detcore did not see (another holder's, on the host's clock)
            // would read as clean. A description the ledger never read has
            // no record to compare: the guest took no OFD or flock lock
            // through it that Detcore saw.
            let stale = match file_inode {
                Some(inode) => self.description_record_stale(open_file, inode),
                None => self.description_record_stale_for_any_file(open_file),
            };
            if let Some(reason) = stale {
                return Err(reason);
            }
            let held = self.description_locks(open_file, file_inode.unwrap_or_default())?;
            if !held.is_empty() {
                return Err(format!(
                    "the kernel lists no OFD or flock lock held through this open file \
                     description, where Detcore last read it holding {}: a change Detcore did \
                     not see, whose timing it cannot vouch for",
                    without_identity(&held),
                ));
            }
        }
        rows.iter()
            .map(
                |row| match (row.lock.class.as_str(), row.lock.mode.as_str()) {
                    ("OFDLCK", _) => Ok(-1),
                    ("FLOCK", _) => self.fdinfo_flock_owner(open_file, row, listed, &kernel_owner),
                    ("POSIX", _) | ("LEASE", "ACTIVE") => Ok(kernel_owner(row.owner)),
                    ("LEASE", mode) => Err(format!(
                        "a lease in state {mode}, whose break ends at a moment the host's clock \
                     decides (lease_break_time)"
                    )),
                    (class, _) => Err(format!("a {class} lock line, which Detcore does not serve")),
                },
            )
            .collect()
    }

    /// Whether the active lease lines among `rows`, a fdinfo's `lock:` lines
    /// of a descriptor of `open_file` (none at all included), are exactly the
    /// lease the guest's own `F_SETLEASE` left the description holding
    /// ([`Self::leases`]): none where it holds none, else one line of its
    /// access whose owner is its taker. Linux keeps at most one lease per
    /// description, and prints its owner (`flc_pid`), which a host holder's
    /// unlock and new lease of the same access would change. The owner a
    /// line shows (`kernel_owner`, the guest process its number names, or 0)
    /// must be the taker, which the container's `/proc` must still list
    /// (`listed`): a taker that is gone, whose number the kernel may or may
    /// not still print, cannot be vouched for. A difference, or a record that
    /// may be stale ([`Self::description_record_stale`]), is refused by name.
    /// Read only.
    fn vouch_for_lease(
        &self,
        open_file: OpenFileId,
        rows: &[LockRowFacts],
        listed: &dyn Fn(DetPid) -> bool,
        kernel_owner: &dyn Fn(i64) -> i64,
    ) -> Result<(), String> {
        let shown = rows
            .iter()
            .filter(|row| row.lock.class == "LEASE")
            .collect::<Vec<_>>();
        let held = self.leases.get(&open_file);
        if shown.is_empty() && held.is_none() {
            return Ok(());
        }
        if let Some(first) = shown.first() {
            let inode = first.lock.object.rsplit(':').next().unwrap_or_default();
            if let Some(reason) = self.description_record_stale(open_file, inode) {
                return Err(reason);
            }
        }
        if let ([row], Some(lease)) = (shown.as_slice(), held)
            && row.lock.access == lease.access
        {
            if !listed(lease.taker) {
                return Err(
                    "the guest process that took this open file description's lease is gone, \
                     so Detcore cannot vouch for the owner the kernel prints for it"
                        .to_owned(),
                );
            }
            if kernel_owner(row.owner) != i64::from(lease.taker.as_raw()) {
                return Err(
                    "the kernel lists this open file description's lease with another owner \
                     than the guest process that took it (a host holder unlocked it and took \
                     a new one): a change Detcore did not see, whose timing it cannot vouch for"
                        .to_owned(),
                );
            }
            return Ok(());
        }
        let held = held.map(|lease| &lease.access);
        match (shown.as_slice(), held) {
            (_, None) => Err(
                "the kernel lists a lease held through this open file description that the \
                 guest did not take through it (inherited, or a host holder's): a lease \
                 Detcore did not see taken, whose timing it cannot vouch for"
                    .to_owned(),
            ),
            ([], Some(access)) => Err(format!(
                "the guest's {access} lease on this open file description is gone from its \
                 fdinfo, which the kernel removes after a lease break at a moment its own \
                 clock decides (lease_break_time), or a host holder removed: a change Detcore \
                 did not see"
            )),
            (shown, Some(access)) => Err(format!(
                "the kernel lists the leases {} held through this open file description, where \
                 the guest's own F_SETLEASE left it holding one {access} lease: a change \
                 Detcore did not see, whose timing it cannot vouch for",
                without_identity(&shown.iter().map(|row| row.lock.clone()).collect::<Vec<_>>()),
            )),
        }
    }

    /// [`Self::fdinfo_owners`] for a flock line: the flock model's taker
    /// where the model decides the file and holds the lock through
    /// `open_file` (as a rendered fdinfo shows it, `Self::flock_held_by`),
    /// whose mode must be the line's; otherwise, the file the kernel's, the
    /// kernel's number (`kernel_owner`). A file that left the model is
    /// refused by name.
    fn fdinfo_flock_owner(
        &self,
        open_file: OpenFileId,
        row: &LockRowFacts,
        listed: &dyn Fn(DetPid) -> bool,
        kernel_owner: &dyn Fn(i64) -> i64,
    ) -> Result<i64, String> {
        let inode = self
            .flock_inode_of
            .get(&open_file)
            .and_then(|key| self.flock_inodes.get(key));
        if let Some(reason) = inode.and_then(|inode| inode.refused.as_ref()) {
            // Named without the lock's object, which holds the host's device
            // and inode numbers.
            return Err(format!(
                "the flock locks of this descriptor's file left Detcore's flock model: {reason}"
            ));
        }
        let Some((mode, taker)) = self.flock_held_by(open_file) else {
            return Ok(kernel_owner(row.owner));
        };
        let access = match mode {
            FlockMode::Exclusive => "WRITE",
            FlockMode::Shared => "READ",
        };
        if row.lock.access != access {
            return Err(format!(
                "the kernel lists a {} flock held through this open file description, where \
                 Detcore's flock model holds a {access} one",
                row.lock.access
            ));
        }
        Ok(if listed(taker) {
            i64::from(taker.as_raw())
        } else {
            0
        })
    }
}

impl FlockInode {
    fn new(object: String) -> Self {
        Self {
            object,
            granted: Vec::new(),
            waiters: Vec::new(),
            host_decided: false,
            refused: None,
            lagging: BTreeMap::new(),
        }
    }

    /// The description holding the first granted lock, in grant order, that a
    /// lock of `mode` through `open_file` conflicts with
    /// (`flock_locks_conflict`: a description never conflicts with itself, and
    /// an exclusive lock conflicts with any other). Waiting requests are not
    /// looked at, as `flock_lock_inode` looks only at the granted list.
    fn first_conflict(&self, open_file: OpenFileId, mode: FlockMode) -> Option<OpenFileId> {
        self.granted
            .iter()
            .find(|grant| grant.open_file != open_file && mode.conflicts_with(grant.mode))
            .map(|grant| grant.open_file)
    }

    fn waiter(&self, thread: DetTid) -> Option<&FlockWaiter> {
        self.waiters.iter().find(|waiter| waiter.thread == thread)
    }

    /// The requests, but `except`'s, that a wake-up took off their blocker's
    /// list and whose calls have not retried yet.
    fn woken_requests(&self, except: DetTid) -> BTreeSet<DetTid> {
        self.waiters
            .iter()
            .filter(|waiter| waiter.thread != except && waiter.blocker.is_none())
            .map(|waiter| waiter.thread)
            .collect()
    }

    fn waiter_mut(&mut self, thread: DetTid) -> Option<&mut FlockWaiter> {
        self.waiters
            .iter_mut()
            .find(|waiter| waiter.thread == thread)
    }

    /// The requests blocked under `node` (`flc_blocked_requests`).
    fn blocked_list(&self, node: FlockBlocker) -> &[DetTid] {
        match node {
            FlockBlocker::Lock(open_file) => self
                .granted
                .iter()
                .find(|grant| grant.open_file == open_file)
                .map_or(&[], |grant| grant.blocked.as_slice()),
            FlockBlocker::Request(thread) => self
                .waiter(thread)
                .map_or(&[], |waiter| waiter.blocked.as_slice()),
        }
    }

    fn blocked_list_mut(&mut self, node: FlockBlocker) -> Option<&mut Vec<DetTid>> {
        match node {
            FlockBlocker::Lock(open_file) => self
                .granted
                .iter_mut()
                .find(|grant| grant.open_file == open_file)
                .map(|grant| &mut grant.blocked),
            FlockBlocker::Request(thread) => {
                self.waiter_mut(thread).map(|waiter| &mut waiter.blocked)
            }
        }
    }

    /// Wake the requests blocked under `node` (`__locks_wake_up_blocks`):
    /// each leaves the list, keeping the requests blocked under it, and its
    /// call retries in its own turn.
    fn wake_blocked_under(&mut self, node: FlockBlocker) {
        let woken = self
            .blocked_list_mut(node)
            .map(std::mem::take)
            .unwrap_or_default();
        for thread in woken {
            if let Some(waiter) = self.waiter_mut(thread) {
                waiter.blocker = None;
            }
        }
    }

    /// Block `thread`'s request, which is on no list, under the lock that
    /// `first` holds, the first granted lock it conflicts with
    /// (`__locks_insert_block`): where a request already blocked there
    /// conflicts with it, under that request instead, and so on down, at the
    /// tail of the list it ends at, so that no wake-up reaches it before the
    /// requests in its way have gone. The requests that were blocked under it
    /// are woken: they conflict with it, but perhaps not with its new
    /// blocker.
    fn insert_block(&mut self, thread: DetTid, first: OpenFileId) {
        let Some((open_file, mode)) = self
            .waiter(thread)
            .map(|waiter| (waiter.open_file, waiter.mode))
        else {
            return;
        };
        let mut blocker = FlockBlocker::Lock(first);
        while let Some(next) = self.blocked_list(blocker).iter().copied().find(|other| {
            self.waiter(*other).is_some_and(|other| {
                other.open_file != open_file && other.mode.conflicts_with(mode)
            })
        }) {
            blocker = FlockBlocker::Request(next);
        }
        if let Some(blocked) = self.blocked_list_mut(blocker) {
            blocked.push(thread);
        }
        if let Some(waiter) = self.waiter_mut(thread) {
            waiter.blocker = Some(blocker);
        }
        self.wake_blocked_under(FlockBlocker::Request(thread));
    }

    /// Take `thread`'s request out of the inode, as its call's
    /// `locks_delete_block` does when the call ends: off its blocker's list,
    /// with the requests blocked under it woken.
    fn remove_waiter(&mut self, thread: DetTid) -> Option<FlockWaiter> {
        self.wake_blocked_under(FlockBlocker::Request(thread));
        let index = self
            .waiters
            .iter()
            .position(|waiter| waiter.thread == thread)?;
        let waiter = self.waiters.remove(index);
        if let Some(blocker) = waiter.blocker
            && let Some(blocked) = self.blocked_list_mut(blocker)
        {
            blocked.retain(|other| *other != thread);
        }
        Some(waiter)
    }

    /// Delete the lock `open_file` holds, if it holds one, waking the requests
    /// blocked under it (`locks_delete_lock_ctx`). Whether it held one.
    fn delete_lock(&mut self, open_file: OpenFileId) -> bool {
        let Some(index) = self
            .granted
            .iter()
            .position(|grant| grant.open_file == open_file)
        else {
            return false;
        };
        self.wake_blocked_under(FlockBlocker::Lock(open_file));
        self.granted.remove(index);
        true
    }

    /// Append a lock of `mode` held through `open_file`, taken by `taker`
    /// (`locks_insert_lock_ctx`). Where `thread`'s request waited, the
    /// requests blocked under it are blocked under the lock now
    /// (`locks_move_blocks`): they conflict with it as with the request.
    fn grant(&mut self, open_file: OpenFileId, mode: FlockMode, taker: DetPid, thread: DetTid) {
        let moved = self
            .waiter_mut(thread)
            .map(|waiter| std::mem::take(&mut waiter.blocked))
            .unwrap_or_default();
        for other in &moved {
            if let Some(waiter) = self.waiter_mut(*other) {
                waiter.blocker = Some(FlockBlocker::Lock(open_file));
            }
        }
        self.granted.push(FlockGrant {
            open_file,
            mode,
            taker,
            blocked: moved,
        });
    }
}

/// Detcore's model of `flock(2)` on files the kernel serves (the kvm lane's
/// slice SP2), which follows Linux's (fs/locks.c, v6.17). Linux keeps an
/// inode's flock locks in one list, each owned by an open file description,
/// never by a process (`flock_make_lock`). A call (`flock_lock_inode`) asking
/// for the mode its description holds changes nothing; one asking for the
/// other mode deletes the held lock before it looks for a conflict, so a
/// conversion is a release and an acquisition; a conflict is a granted lock of
/// another description, either of them exclusive; with `LOCK_NB` a conflict
/// fails with `EWOULDBLOCK`, and without it the call's request is blocked
/// under the first conflicting lock, below the requests already blocked there
/// that conflict with it (`__locks_insert_block`), so that each lock heads a
/// tree of blocked requests. Deleting a lock, by a release, a conversion or
/// the description's last reference (`locks_remove_file`), wakes the requests
/// blocked directly under it (`__locks_wake_up_blocks`), granting none of
/// them: each woken call retries in its own run (`flock_lock_inode_wait`),
/// taking the lock where nothing conflicts, the requests blocked under it
/// following onto the lock (`locks_move_blocks`), and otherwise blocking again
/// under the conflicting lock, at the tail, which wakes the requests blocked
/// under it. A call that ends without the lock (a signal, its thread's death)
/// takes its request out of the tree and wakes the requests blocked under it
/// (`locks_delete_block`).
///
/// The model keeps the same list and trees per inode, follows each
/// description's references as the ledger follows them, and makes every
/// change in the turn of the call that causes it: a woken call's retry is its
/// own next turn ([`LockLedger::flock_poll`]), whose order among the woken
/// calls and every other thread's turns Detcore's scheduler decides, as the
/// CPU scheduler decides it on Linux.
impl LockLedger {
    /// Follow `open_file`'s references from a call through a descriptor of
    /// `process`'s table, `slots` of which name it, without touching the locks
    /// its fdinfo showed.
    fn follow(&mut self, process: DetPid, open_file: OpenFileId, slots: u32) {
        let table = self.table_of(process);
        self.set_references(open_file, table, slots);
    }

    /// Whether a granted lock on `key`'s inode that `request` could conflict
    /// with belongs to another description a table of a process with a
    /// private descriptor table references ([`Self::referenced_by_tainted`]):
    /// whether it is still held is unknown, its last reference may have gone
    /// with a table the ledger cannot follow.
    fn flock_conflicts_uncertain(&self, key: FlockInodeKey, request: &FlockRequest) -> bool {
        let Some(mode) = request.mode else {
            return false;
        };
        self.flock_inodes.get(&key).is_some_and(|inode| {
            inode.granted.iter().any(|grant| {
                grant.open_file != request.open_file
                    && mode.conflicts_with(grant.mode)
                    && self.referenced_by_tainted(grant.open_file)
            })
        })
    }

    /// `key`'s inode can no longer be decided from the model: the kernel
    /// decides it for the rest of the run where the backend's descriptors are
    /// host descriptions (every lock the model granted on it is mirrored
    /// there), and every later call on it is refused by name where they are
    /// not.
    fn flock_uncertain(&mut self, key: FlockInodeKey) {
        let host_fallback = self.flock_host_fallback;
        if let Some(inode) = self.flock_inodes.get_mut(&key) {
            if host_fallback {
                inode.host_decided = true;
            } else {
                inode
                    .refused
                    .get_or_insert_with(|| FLOCK_PRIVATE_TABLE_REFUSAL.to_owned());
            }
        }
    }

    /// `process` has just become one whose tables the ledger cannot tell
    /// apart ([`Self::mark_private_tables`]): every inode on which a
    /// description its tables reference holds or waits for a lock leaves the
    /// model ([`Self::flock_uncertain`]), so that no waiter waits for a release
    /// the model cannot place and no answer rests on one.
    fn flock_tables_became_uncertain(&mut self, process: DetPid) {
        let referenced = |ledger: &Self, open_file: OpenFileId| {
            ledger.references.get(&open_file).is_some_and(|tables| {
                tables.keys().any(|table| {
                    ledger
                        .owners
                        .get(table)
                        .is_some_and(|owners| owners.contains(&process))
                })
            })
        };
        let keys = self
            .flock_inodes
            .iter()
            .filter(|(_, inode)| !inode.host_decided && inode.refused.is_none())
            .filter(|(_, inode)| {
                inode
                    .granted
                    .iter()
                    .map(|grant| grant.open_file)
                    .chain(inode.waiters.iter().map(|waiter| waiter.open_file))
                    .any(|open_file| referenced(self, open_file))
            })
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        for key in keys {
            self.flock_uncertain(key);
        }
    }

    /// A `flock` through `request.open_file` by `thread` of `process`: its
    /// first attempt ([`Self::flock_attempt`]).
    pub(crate) fn flock(
        &mut self,
        process: DetPid,
        thread: DetTid,
        request: FlockRequest,
    ) -> FlockOutcome {
        self.flock_host_fallback = request.host_fallback;
        let key = request.inode;
        self.flock_inodes
            .entry(key)
            .or_insert_with(|| FlockInode::new(request.object.clone()));
        // A process whose tables the ledger cannot tell apart ([`Self::tainted`])
        // may hold a reference the ledger never sees go: the inode's answers
        // would rest on a release the model cannot place, so they are the
        // kernel's from now on, or refused by name where no host lock can
        // decide them. So when the caller is such a process, and when a lock it
        // could conflict with belongs to a description such a process's tables
        // reference.
        if self.tainted.contains(&process) || self.flock_conflicts_uncertain(key, &request) {
            self.flock_uncertain(key);
        }
        let inode = self.flock_inodes.get(&key).expect("inserted above");
        if let Some(reason) = &inode.refused {
            return FlockOutcome::Refused(reason.clone());
        }
        if inode.host_decided {
            return FlockOutcome::HostDecided;
        }
        let open_file = request.open_file;
        self.follow(process, open_file, request.slots);
        self.flock_inode_of.insert(open_file, key);
        if request.mapped {
            self.flock_mappers
                .entry(open_file)
                .or_default()
                .insert(process);
        }
        // A thread waits in one call at a time: a request left under its number
        // by a thread that is gone is no longer anyone's.
        self.flock_drop_waiters(|waiter| waiter.thread == thread);
        let (attempt, dropped) = self.flock_attempt(
            key,
            thread,
            process,
            open_file,
            request.mode,
            request.nonblocking,
        );
        match attempt {
            FlockAttempt::Granted => FlockOutcome::Granted {
                lagging: request
                    .mode
                    .map_or_else(Vec::new, |mode| self.flock_take_lagging(key, mode)),
            },
            FlockAttempt::AlreadyHeld => FlockOutcome::Granted {
                lagging: Vec::new(),
            },
            FlockAttempt::Unlocked => FlockOutcome::Released,
            FlockAttempt::WouldBlock => FlockOutcome::WouldBlock { dropped },
            FlockAttempt::Blocked => FlockOutcome::Queued { dropped },
        }
    }

    /// One attempt of `flock_lock_inode` on `key`'s inode, which the caller
    /// keeps in the model, by the call of `thread` of `process` through
    /// `open_file`, asking for `mode` (`None` for `LOCK_UN`): the call's first,
    /// or the retry of its woken request. The same mode as the description
    /// holds is held already; another mode, or `LOCK_UN`, deletes the held
    /// lock first (`dropped`), waking the requests blocked under it; then the
    /// lock is granted where no granted lock of another description conflicts,
    /// and otherwise `LOCK_NB` fails and a blocking call's request is blocked
    /// under the first conflicting lock.
    fn flock_attempt(
        &mut self,
        key: FlockInodeKey,
        thread: DetTid,
        process: DetPid,
        open_file: OpenFileId,
        mode: Option<FlockMode>,
        nonblocking: bool,
    ) -> (FlockAttempt, bool) {
        let inode = self
            .flock_inodes
            .get_mut(&key)
            .expect("the caller keeps the inode");
        let held = inode
            .granted
            .iter()
            .find(|grant| grant.open_file == open_file)
            .map(|grant| grant.mode);
        if held.is_some() && held == mode {
            return (FlockAttempt::AlreadyHeld, false);
        }
        let dropped = inode.delete_lock(open_file);
        let Some(mode) = mode else {
            return (FlockAttempt::Unlocked, dropped);
        };
        let attempt = match inode.first_conflict(open_file, mode) {
            None => {
                inode.grant(open_file, mode, process, thread);
                FlockAttempt::Granted
            }
            Some(_) if nonblocking => FlockAttempt::WouldBlock,
            Some(first) => {
                if inode.waiter(thread).is_none() {
                    inode.waiters.push(FlockWaiter {
                        thread,
                        process,
                        open_file,
                        mode,
                        blocker: None,
                        blocked: Vec::new(),
                    });
                }
                inode.insert_block(thread, first);
                FlockAttempt::Blocked
            }
        };
        (attempt, dropped)
    }

    /// The processes whose exit released a lock on `key`'s inode that
    /// conflicts with a grant of `mode` (any, for an exclusive grant; an
    /// exclusive one, for a shared grant), and whose host teardown has not
    /// been reported: the grant's mirror may have to wait for it. They are
    /// handed to that mirror, which is made in the grant's turn and waits for
    /// them (`Detcore::flock_mirror_after_teardown`), so no later grant waits
    /// for them again: once the mirror succeeded, the host held no lock of
    /// theirs that conflicts with `mode`, and a mirror that failed after the
    /// wait's backstop was refused by name. Only a grant whose description a
    /// descriptor of the caller's table names takes them, which is where its
    /// mirror follows on a backend that mirrors ([`Self::flock_poll`]). So on
    /// a backend that reports no teardown (DBT), only the first such grant
    /// after an exit waits, and a later grant meeting a lock from outside the
    /// run is refused at once.
    fn flock_take_lagging(&mut self, key: FlockInodeKey, mode: FlockMode) -> Vec<DetPid> {
        let torn_down = &self.flock_torn_down;
        let Some(inode) = self.flock_inodes.get_mut(&key) else {
            return Vec::new();
        };
        let taken = inode
            .lagging
            .iter()
            .filter(|(process, released)| {
                mode.conflicts_with(**released) && !torn_down.contains(process)
            })
            .map(|(process, _)| *process)
            .collect::<Vec<_>>();
        for process in &taken {
            inode.lagging.remove(process);
        }
        taken
    }

    /// One turn of `thread`'s waiting `flock` call. While its request is
    /// blocked, it goes on waiting. Once a wake-up took the request off its
    /// blocker's list, this turn is its retry ([`Self::flock_attempt`]):
    /// granted, the call returns with its lock, the requests still blocked
    /// under its request are woken (`locks_delete_block` at the end of
    /// `flock_lock_inode_wait`), and its own reference on the description
    /// goes; in conflict, the request is blocked again.
    pub(crate) fn flock_poll(&mut self, thread: DetTid) -> FlockPoll {
        let Some(key) = self.flock_waiter_inode(thread) else {
            return FlockPoll::Refused(
                "the caller's queued flock is no longer in Detcore's model".to_owned(),
            );
        };
        let inode = self.flock_inodes.get_mut(&key).expect("found above");
        if inode.refused.is_some() || inode.host_decided {
            let poll = match &inode.refused {
                Some(reason) => FlockPoll::Refused(reason.clone()),
                None => FlockPoll::HostDecided,
            };
            if let Some(waiter) = inode.remove_waiter(thread) {
                self.flock_waiter_left(waiter.open_file);
            }
            return poll;
        }
        let waiter = inode.waiter(thread).expect("found above");
        if waiter.blocker.is_some() {
            return FlockPoll::Waiting {
                dropped: false,
                woke: false,
            };
        }
        let (process, open_file, mode) = (waiter.process, waiter.open_file, waiter.mode);
        let woken_before = inode.woken_requests(thread);
        let (attempt, dropped) =
            self.flock_attempt(key, thread, process, open_file, Some(mode), false);
        let lagging = match attempt {
            FlockAttempt::Blocked => {
                // A lock the retry deleted is the host's too only while a table,
                // a copy in flight or a mapping keeps the description: the
                // host's description went with its last descriptor otherwise.
                let host_keeps = self.references.contains_key(&open_file)
                    || self.in_flight.contains_key(&open_file)
                    || self.flock_mappers.contains_key(&open_file);
                let woke = self
                    .flock_inodes
                    .get(&key)
                    .is_some_and(|inode| inode.woken_requests(thread) != woken_before);
                return FlockPoll::Waiting {
                    dropped: dropped && host_keeps,
                    woke,
                };
            }
            FlockAttempt::Granted => {
                // A grant to a description that, once the call's own
                // reference goes, a mapping alone keeps: Linux's lock stays
                // with the mapping until the last `fput` (`locks_remove_file`),
                // but no descriptor of the caller's table names the
                // description, through which its mirror would place the lock
                // on the host (`Detcore::flock_mirror_waited`), and the
                // kernel, which decides the inode from that release on
                // ([`Self::flock_last_reference`]), would hold none. The grant
                // goes back, waking the requests it moved under its lock, and
                // the call is refused by name, as where another table or a
                // copy in flight keeps the description (the Claude review of
                // slice SP2's second round: the later conflicting
                // `LOCK_EX|LOCK_NB` was granted). Where no host lock decides
                // the file (KVM), the release refuses every later call on the
                // inode instead, and the call keeps its lock.
                if self.flock_host_fallback && self.flock_kept_by_a_mapping_alone(thread, open_file)
                {
                    if let Some(inode) = self.flock_inodes.get_mut(&key) {
                        inode.delete_lock(open_file);
                    }
                    self.flock_drop_waiters(|waiter| waiter.thread == thread);
                    return FlockPoll::Refused(WAITER_DESCRIPTOR_GONE_REFUSAL.to_owned());
                }
                // The exited holders go to a grant whose description a
                // descriptor of the caller's table names, which is where its
                // mirror follows on a backend that mirrors
                // (`Detcore::flock_mirror_waited`). Where none does, no mirror
                // is made, as the lock goes with the call's own last reference
                // or the call is refused by name, so the holders stay for the
                // next conflicting grant, whose mirror waits for them (the
                // Claude review of slice SP2's third round: that mirror was
                // made at once, and a host still tearing a holder down refused
                // it where Linux grants).
                if self.flock_table_names(process, open_file) {
                    self.flock_take_lagging(key, mode)
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        self.flock_drop_waiters(|waiter| waiter.thread == thread);
        FlockPoll::Granted { lagging }
    }

    /// Whether a descriptor of `process`'s table names `open_file` (a table
    /// that names it none has no entry, [`Self::set_references`]).
    fn flock_table_names(&self, process: DetPid, open_file: OpenFileId) -> bool {
        self.process_table.get(&process).is_some_and(|table| {
            self.references
                .get(&open_file)
                .is_some_and(|tables| tables.contains_key(table))
        })
    }

    /// Whether, once `thread`'s waiting call lets go of its own reference on
    /// `open_file`, a mapping alone keeps the description: no table, copy in
    /// flight or other waiting call references it, and a process that is not
    /// exiting maps it ([`Self::flock_waiter_left`],
    /// [`Self::flock_last_reference`]).
    fn flock_kept_by_a_mapping_alone(&self, thread: DetTid, open_file: OpenFileId) -> bool {
        !self.references.contains_key(&open_file)
            && !self.in_flight.contains_key(&open_file)
            && !self.flock_inodes.values().any(|inode| {
                inode
                    .waiters
                    .iter()
                    .any(|waiter| waiter.open_file == open_file && waiter.thread != thread)
            })
            && self.flock_mappers.get(&open_file).is_some_and(|mappers| {
                mappers
                    .iter()
                    .any(|process| !self.flock_exiting.contains(process))
            })
    }

    /// `thread`'s waiting `flock` call ends without a lock, at a signal: its
    /// request leaves the model, as its `locks_delete_block` takes it out of
    /// its blocker's list and wakes the requests blocked under it, and its own
    /// reference on the description goes.
    pub(crate) fn flock_cancel(&mut self, thread: DetTid) {
        self.flock_drop_waiters(|waiter| waiter.thread == thread);
    }

    /// The inode `thread`'s waiting request is kept on.
    fn flock_waiter_inode(&self, thread: DetTid) -> Option<FlockInodeKey> {
        self.flock_inodes
            .iter()
            .find(|(_, inode)| inode.waiter(thread).is_some())
            .map(|(key, _)| *key)
    }

    /// Take every waiting request that `gone` selects out of the model
    /// ([`FlockInode::remove_waiter`]), returning the descriptions whose calls
    /// they were, whose own references are to go.
    fn flock_remove_waiters(&mut self, gone: impl Fn(&FlockWaiter) -> bool) -> Vec<OpenFileId> {
        let mut left = Vec::new();
        for inode in self.flock_inodes.values_mut() {
            let threads = inode
                .waiters
                .iter()
                .filter(|waiter| gone(waiter))
                .map(|waiter| waiter.thread)
                .collect::<Vec<_>>();
            for thread in threads {
                if let Some(waiter) = inode.remove_waiter(thread) {
                    left.push(waiter.open_file);
                }
            }
        }
        left
    }

    /// [`Self::flock_remove_waiters`], and each call's own reference goes.
    fn flock_drop_waiters(&mut self, gone: impl Fn(&FlockWaiter) -> bool) {
        for open_file in self.flock_remove_waiters(gone) {
            self.flock_waiter_left(open_file);
        }
    }

    /// Whether a waiting call, which holds its own reference on the
    /// description, still names `open_file`.
    fn flock_waited_on(&self, open_file: OpenFileId) -> bool {
        self.flock_inodes.values().any(|inode| {
            inode
                .waiters
                .iter()
                .any(|waiter| waiter.open_file == open_file)
        })
    }

    /// A waiter on `open_file` left its call: if no table, copy in flight or
    /// other waiter references the description any longer, its last reference
    /// is gone.
    fn flock_waiter_left(&mut self, open_file: OpenFileId) {
        if !self.references.contains_key(&open_file)
            && !self.in_flight.contains_key(&open_file)
            && !self.flock_waited_on(open_file)
        {
            self.flock_last_reference(open_file);
        }
    }

    /// `open_file`'s last table reference and last copy in flight are gone:
    /// its `flock` lock goes, as Linux's last `fput` releases it
    /// (`locks_remove_file`), waking the requests blocked under it, unless a
    /// waiting call still holds the description. A mapping the model cannot
    /// place the end of makes the inode host-decided where the kernel can
    /// decide it, and refused by name where it cannot.
    fn flock_last_reference(&mut self, open_file: OpenFileId) {
        let Some(key) = self.flock_inode_of.get(&open_file).copied() else {
            return;
        };
        if self.flock_waited_on(open_file) {
            return;
        }
        let exiting = self.flock_exiting.clone();
        let mappers = self
            .flock_mappers
            .remove(&open_file)
            .unwrap_or_default()
            .into_iter()
            .filter(|process| !exiting.contains(process))
            .collect::<Vec<_>>();
        self.flock_inode_of.remove(&open_file);
        let host_fallback = self.flock_host_fallback;
        let torn_down = &self.flock_torn_down;
        let Some(inode) = self.flock_inodes.get_mut(&key) else {
            return;
        };
        let Some(released) = inode
            .granted
            .iter()
            .find(|grant| grant.open_file == open_file)
            .map(|grant| grant.mode)
        else {
            return;
        };
        inode.delete_lock(open_file);
        if !mappers.is_empty() {
            if host_fallback {
                inode.host_decided = true;
            } else {
                inode
                    .refused
                    .get_or_insert_with(|| FLOCK_MAPPED_RELEASE_REFUSAL.to_owned());
            }
            return;
        }
        for process in exiting
            .into_iter()
            .filter(|process| !torn_down.contains(process))
        {
            let mode = inode.lagging.entry(process).or_insert(released);
            if released == FlockMode::Exclusive {
                *mode = FlockMode::Exclusive;
            }
        }
    }

    /// Why closing a descriptor of `process`'s table, after which `remaining`
    /// of its slots name `open_file`, would release a lock whose release the
    /// model cannot place: where the kernel cannot decide the inode (KVM), the
    /// close would drop the description's last reference while a mapping of
    /// it may remain, another process's, or the caller's own (`mapped`), which
    /// its memory map still shows (`maps_inode`). `None` when the close may
    /// go on: then a mapping of the caller's own that its memory map no longer
    /// shows (an `munmap`, which the model does not follow) holds the
    /// description no longer, so that the close releases the lock, waking its
    /// waiters (`flock_last_reference`).
    pub(crate) fn flock_close_refusal(
        &mut self,
        process: DetPid,
        open_file: OpenFileId,
        remaining: u32,
        mapped: bool,
        maps_inode: bool,
    ) -> Option<String> {
        let key = self.flock_inode_of.get(&open_file)?;
        let inode = self.flock_inodes.get(key)?;
        if inode.host_decided
            || !inode
                .granted
                .iter()
                .any(|grant| grant.open_file == open_file)
        {
            return None;
        }
        let table = self.process_table.get(&process).copied();
        let last = remaining == 0
            && !self.in_flight.contains_key(&open_file)
            && !self.flock_waited_on(open_file)
            && self.references.get(&open_file).is_none_or(|references| {
                references
                    .keys()
                    .all(|referencing| Some(*referencing) == table)
            });
        if !last {
            return None;
        }
        let others = self
            .flock_mappers
            .get(&open_file)
            .is_some_and(|mappers| mappers.iter().any(|mapper| *mapper != process));
        if others || (mapped && maps_inode) {
            return Some(FLOCK_MAPPED_RELEASE_REFUSAL.to_owned());
        }
        if let Some(mappers) = self.flock_mappers.get_mut(&open_file) {
            mappers.remove(&process);
            if mappers.is_empty() {
                self.flock_mappers.remove(&open_file);
            }
        }
        None
    }

    /// `process` maps `open_file`, a description the model follows (an mmap
    /// through one of its descriptors).
    pub(crate) fn flock_mapped(&mut self, process: DetPid, open_file: OpenFileId) {
        if self.flock_inode_of.contains_key(&open_file) {
            self.flock_mappers
                .entry(open_file)
                .or_default()
                .insert(process);
        }
    }

    /// A description outside the model (shared with another process before its
    /// first flock) took or asked for a lock on `key`'s inode through the
    /// kernel: the kernel decides the inode for the rest of the run, and its
    /// waiters take the host path at their next turn.
    pub(crate) fn flock_host_decided(&mut self, key: FlockInodeKey, object: String) {
        self.flock_inodes
            .entry(key)
            .or_insert_with(|| FlockInode::new(object))
            .host_decided = true;
    }

    /// Detcore can no longer follow `open_file`'s references (a copy of it
    /// was passed over `SCM_RIGHTS`, whose receipt may hold it under another
    /// identity, or none Detcore sees): if the model keeps a lock or a waiter
    /// of it, its inode leaves the model, host-decided where the kernel can
    /// decide it, and refused by name for the rest of the run where it cannot.
    pub(crate) fn flock_unfollowable(&mut self, open_file: OpenFileId) {
        let Some(key) = self.flock_inode_of.get(&open_file).copied() else {
            return;
        };
        let host_fallback = self.flock_host_fallback;
        let Some(inode) = self.flock_inodes.get_mut(&key) else {
            return;
        };
        if host_fallback {
            inode.host_decided = true;
        } else {
            inode
                .refused
                .get_or_insert_with(|| FLOCK_UNFOLLOWABLE_REFUSAL.to_owned());
        }
    }

    /// `process` completed an exec after which the backend rebuilds its
    /// descriptor table under new identities (`rediscovers_descriptors_after_exec`:
    /// DBT and SaBRe), so Detcore can no longer follow the references of the
    /// descriptions its old table held: the inode of each lock or waiter of
    /// one of them leaves the model ([`Self::flock_unfollowable`]). Called
    /// before [`Self::exec`] moves the process to its new table.
    pub(crate) fn flock_exec_rebuilds_table(&mut self, process: DetPid) {
        let Some(table) = self.process_table.get(&process).copied() else {
            return;
        };
        let open_files = self
            .references
            .iter()
            .filter(|(_, references)| references.contains_key(&table))
            .map(|(open_file, _)| *open_file)
            .collect::<Vec<_>>();
        for open_file in open_files {
            self.flock_unfollowable(open_file);
        }
    }

    /// The backend reported `process`'s host teardown complete: Linux has
    /// released its descriptions, and so the flock locks the model released
    /// at its exit (`exit_files` runs before `exit_notify` publishes the
    /// exit, which the backend's report follows).
    pub(crate) fn flock_torn_down(&mut self, process: DetPid) {
        self.flock_torn_down.insert(process);
        for inode in self.flock_inodes.values_mut() {
            inode.lagging.remove(&process);
        }
    }

    /// The lock the flock model holds through `open_file`, with its taker,
    /// for its fdinfo's `lock:` line where Detcore renders it (KVM). `None`
    /// where it holds none, or its inode is the kernel's.
    pub(crate) fn flock_held_by(&self, open_file: OpenFileId) -> Option<(FlockMode, DetPid)> {
        let inode = self
            .flock_inodes
            .get(self.flock_inode_of.get(&open_file)?)?;
        if inode.host_decided || inode.refused.is_some() {
            return None;
        }
        inode
            .granted
            .iter()
            .find(|grant| grant.open_file == open_file)
            .map(|grant| (grant.mode, grant.taker))
    }

    /// Why no `/proc/locks` snapshot Detcore renders (KVM) can show the flock
    /// model's rows any longer: a file left the model, refused by name
    /// ([`Self::flock_unfollowable`], or a mapping's release), after which its
    /// locks' rows, which Linux would still list until they go, cannot be
    /// placed. `None` while no file did.
    pub(crate) fn flock_rows_refusal(&self) -> Option<String> {
        self.flock_inodes
            .values()
            .find_map(|inode| inode.refused.as_ref().map(|reason| (inode, reason)))
            .map(|(inode, reason)| {
                format!(
                    "the flock locks of {} left Detcore's flock model, so their rows cannot be \
                     placed: {reason}",
                    inode.object
                )
            })
    }

    /// Whether the host teardown of any of `processes` has not been reported
    /// yet ([`Self::flock_torn_down`]).
    pub(crate) fn flock_teardown_pending(&self, processes: &[DetPid]) -> bool {
        processes
            .iter()
            .any(|process| !self.flock_torn_down.contains(process))
    }

    /// The `/proc/locks` rows of the locks the model holds and of its waiters,
    /// as Linux prints them (`locks_show`), for every inode the model decides
    /// ([`Self::flock_inode_rows`]). Host-decided inodes are the kernel's,
    /// whose own rows show them.
    pub(crate) fn flock_rows(&self, listed: &dyn Fn(DetPid) -> bool) -> Vec<RenderedLockRow> {
        self.flock_inodes
            .values()
            .filter(|inode| !inode.host_decided && inode.refused.is_none())
            .flat_map(|inode| Self::flock_inode_rows(inode, listed))
            .collect()
    }

    /// The rows of `inode`'s granted locks and waiting requests: each granted
    /// lock whose taker `listed` says the reader's PID namespace has (a lock
    /// Linux shows with pid 0 is left out, with its waiters, as `locks_show`
    /// skips a lock whose pid it cannot translate), in grant order, each
    /// followed by the tree of the requests blocked under it, depth first, in
    /// list order, at their depths, as `locks_show` walks it. A woken request,
    /// on no list until its call retries, is not shown, nor are the requests
    /// still blocked under it, as on Linux. A row's owner is its process's
    /// number, or 0 where `listed` says the reader cannot see it.
    fn flock_inode_rows(
        inode: &FlockInode,
        listed: &dyn Fn(DetPid) -> bool,
    ) -> Vec<RenderedLockRow> {
        let lock = |mode: FlockMode| HeldLock {
            class: "FLOCK".to_owned(),
            mode: "ADVISORY".to_owned(),
            access: match mode {
                FlockMode::Shared => "READ",
                FlockMode::Exclusive => "WRITE",
            }
            .to_owned(),
            object: inode.object.clone(),
            start: "0".to_owned(),
            end: "EOF".to_owned(),
        };
        let owner = |process: DetPid| {
            if listed(process) {
                i64::from(process.as_raw())
            } else {
                0
            }
        };
        let mut rows = Vec::new();
        for grant in &inode.granted {
            if !listed(grant.taker) {
                continue;
            }
            rows.push((lock(grant.mode), owner(grant.taker), 0));
            let mut stack = grant
                .blocked
                .iter()
                .rev()
                .map(|thread| (*thread, 1_u32))
                .collect::<Vec<_>>();
            while let Some((thread, depth)) = stack.pop() {
                let Some(waiter) = inode.waiter(thread) else {
                    continue;
                };
                rows.push((lock(waiter.mode), owner(waiter.process), depth));
                stack.extend(
                    waiter
                        .blocked
                        .iter()
                        .rev()
                        .map(|thread| (*thread, depth + 1)),
                );
            }
        }
        rows
    }

    /// For the kernel's `/proc/locks` capture `rows` on a backend whose guest
    /// descriptions are the host's, with `keep` the rows the guest owns
    /// (`guest_lock_rows`): drop every FLOCK row on an inode the model
    /// decides, and return the rows that replace them, the model's granted
    /// locks and waiters ([`Self::flock_inode_rows`]), as the kernel spells
    /// rows before the sanitizer numbers their identities. So the guest sees
    /// the locks the model's answers rest on, waiters (`->`) included, as on
    /// a backend whose snapshot Detcore renders (KVM), and no host timing
    /// shows: the host's mirrors of the model's locks are taken in their
    /// takers' turns, and a mirror the host keeps after the model released
    /// the lock (a holder's exit, before its teardown) is not a row.
    ///
    /// Only the FLOCK rows the guest owns can be the model's mirrors, so only
    /// they spell an inode: a row the guest does not own (an outside
    /// process's, whose presence is host timing) never does. The capture
    /// spells a decided inode as its own object where such a row has it, and
    /// otherwise, as the device a `stat` reports, which keys the model, can
    /// differ from the superblock's that `/proc/locks` prints (a btrfs
    /// subvolume's), as the one object of the such rows with its inode number
    /// that no other decided inode spells exactly, those whose owner is one of
    /// the inode's takers first. Where those rows name several objects, or two
    /// decided inodes would take one object, which row is whose cannot be told,
    /// and the snapshot is refused by name (`Err`) rather than show a lock
    /// twice or another file's as the guest's. Where no such row has the
    /// number, the model's spelling is used. The FLOCK rows dropped are those
    /// of a spelled inode, and a replacement row is spelled the same way, so
    /// one file stays one object. Its owner is the kernel's number for its
    /// process (`kernel_pid`), or 0 where `listed` says the reader cannot see
    /// it. Each granted lock and its waiters take a sequence number after the
    /// capture's last.
    pub(crate) fn flock_kernel_rows(
        &self,
        rows: &[LockRowFacts],
        keep: &mut [bool],
        listed: &dyn Fn(DetPid) -> bool,
        kernel_pid: &dyn Fn(DetPid) -> Option<i64>,
    ) -> Result<Vec<String>, String> {
        let decided = self
            .flock_inodes
            .values()
            .filter(|inode| !inode.host_decided && inode.refused.is_none())
            .collect::<Vec<_>>();
        if decided.is_empty() {
            return Ok(Vec::new());
        }
        let inode_number = |object: &str| object.rsplit(':').next().map(str::to_owned);
        // The rows that can be the model's mirrors: FLOCK rows the guest owns.
        let mirrors = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| {
                keep.get(*index).copied().unwrap_or(false) && row.lock.is_flock()
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        // An inode's own object first; an object one inode spells exactly is
        // no other inode's.
        let mut spelled: BTreeMap<usize, String> = BTreeMap::new();
        for (index, inode) in decided.iter().enumerate() {
            if mirrors
                .iter()
                .any(|row| rows[*row].lock.object == inode.object)
            {
                spelled.insert(index, inode.object.clone());
            }
        }
        let exact = spelled.values().cloned().collect::<BTreeSet<_>>();
        let mut takers_of: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, inode) in decided.iter().enumerate() {
            if spelled.contains_key(&index) {
                continue;
            }
            let number = inode_number(&inode.object);
            let same_number = mirrors
                .iter()
                .copied()
                .filter(|row| {
                    inode_number(&rows[*row].lock.object) == number
                        && !exact.contains(&rows[*row].lock.object)
                })
                .collect::<Vec<_>>();
            let takers = inode
                .granted
                .iter()
                .filter_map(|grant| kernel_pid(grant.taker))
                .collect::<BTreeSet<_>>();
            let taken = same_number
                .iter()
                .copied()
                .filter(|row| takers.contains(&rows[*row].owner))
                .collect::<Vec<_>>();
            let candidates = if taken.is_empty() { same_number } else { taken };
            let objects = candidates
                .iter()
                .map(|row| rows[*row].lock.object.clone())
                .collect::<BTreeSet<_>>();
            if objects.len() > 1 {
                return Err(format!(
                    "the guest's flock rows name {} files with inode number {}, and Detcore \
                     cannot tell which of them is the file its model locks ({}), whose device \
                     /proc/locks may spell otherwise",
                    objects.len(),
                    number.unwrap_or_default(),
                    inode.object
                ));
            }
            if let Some(object) = objects.into_iter().next() {
                takers_of.entry(object.clone()).or_default().push(index);
                spelled.insert(index, object);
            }
        }
        if let Some((object, _)) = takers_of.iter().find(|(_, inodes)| inodes.len() > 1) {
            return Err(format!(
                "two files Detcore's flock model locks would both be the guest's row file \
                 {object}, and Detcore cannot tell which it is"
            ));
        }
        for row in &mirrors {
            if spelled
                .values()
                .any(|object| *object == rows[*row].lock.object)
            {
                keep[*row] = false;
            }
        }
        let mut sequence = rows
            .iter()
            .filter_map(|row| row.sequence.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let mut lines = Vec::new();
        for (index, inode) in decided.iter().enumerate() {
            for (mut lock, owner, depth) in Self::flock_inode_rows(inode, listed) {
                if let Some(object) = spelled.get(&index) {
                    lock.object = object.clone();
                }
                let owner = if owner == 0 {
                    0
                } else {
                    i32::try_from(owner)
                        .ok()
                        .and_then(|process| kernel_pid(DetPid::from_raw(process)))
                        .unwrap_or(0)
                };
                let prefix = if depth == 0 {
                    sequence += 1;
                    String::new()
                } else {
                    format!("{:>width$}", "-> ", width = depth as usize + 2)
                };
                lines.push(format!(
                    "{sequence}: {prefix}{} {} {} {owner} {} {} {}",
                    lock.class, lock.mode, lock.access, lock.object, lock.start, lock.end
                ));
            }
        }
        Ok(lines)
    }
}

/// The smallest buffer a kernel `seq_file` such as `/proc/locks` fills in one
/// `read`: one page (`seq_read_iter` starts with `PAGE_SIZE` and only grows).
/// 4096 is the smallest page Linux uses, so a larger one only makes the rule
/// in [`locks_capture_without_repeats`] keep more.
const SEQ_FILE_MIN_BUFFER_BYTES: usize = 4096;

/// How many passes over `/proc/locks` one read takes at most, the first
/// included, before it is refused ([`locks_pass_standing`]).
pub(crate) const LOCKS_CAPTURE_PASSES: usize = 8;

/// One pass over a procfs file: the file read from offset 0 until a read
/// returned 0, as `Detcore::drain_procfs` takes it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProcfsPass {
    /// Every byte the reads returned, in order.
    pub(crate) contents: Vec<u8>,
    /// The length of each read that returned bytes, in order; the read that
    /// returned 0 is not listed.
    pub(crate) reads: Vec<usize>,
}

/// What the bytes of `pass`, a pass over `/proc/locks`, say about whether it
/// may stand as the capture, given `before`, the pass taken just before it
/// (`None` for the first).
///
/// The kernel prints `/proc/locks` through `seq_file`, which fills one page
/// per `read` ([`SEQ_FILE_MIN_BUFFER_BYTES`]) however large the caller's
/// buffer is, so a list of more than a page takes several reads. Within one
/// read the walk holds the kernel's lock lists still. But each read restarts
/// the walk at the position the last one stopped at (`start(m->index)`), and
/// between two reads the host can take a lock ahead of that position, which
/// prints the last record again, or release one, which skips a record. The
/// pass then shows the list as it was at no moment, nothing in its bytes says
/// so ([`locks_capture_without_repeats`] drops the repeats its length test can
/// tell, and no test can tell a skip), and when the host does it is the host's
/// choice. So the first pass stands when it took at most one read that
/// returned bytes (one walk printed it). Any other pass stands when it shows
/// the guest none of its rows twice and, where it took several reads, the same
/// rows as the pass before it.
///
/// What it shows the guest is the rows the guest owns. The file lists the
/// locks of other processes too, an OFD lock having no owning task and so
/// printing in every PID namespace, and Detcore drops every row the guest does
/// not own before the guest sees the list. A host whose other processes take
/// and release locks all the time changes the file between any two passes
/// without changing a row of the guest's, and a capture that waited for the
/// whole file to hold still would be refused on a busy host. Passes that say
/// the same lines agree at once ([`PassStanding::Compare`]); passes whose lines
/// differ are compared on the rows the guest owns, which the caller decides,
/// with the lock ledger, as it decides them for the capture that stands
/// ([`guest_lines`]).
///
/// A row of the guest's that a pass shows twice ([`repeats_a_row`]) is what a
/// lock taken ahead of the stop position prints, so such a pass does not
/// stand, whatever the pass before it said, and a pass of one read that
/// follows another pass is checked for it too: the capture already has a pass
/// in doubt, and a list that has shrunk to a page since is no reason to serve
/// that row again unchecked. Two passes can agree on a list
/// that never was: `locks_start` holds the lock lists still for the length of
/// one read, so a lock operation that another process attempts while a read
/// runs waits for it to end and completes in the gap before the next read. The
/// host's changes fall on the boundaries between our own reads, and a host
/// that does the same in two passes in a row shows both the same repeat (a
/// hand run saw two passes agree on two repeated rows and a missing one).
///
/// What this can still get wrong, named. A row a pass lacks leaves no
/// signature: a lock the host released ahead of the stop position makes the
/// walk skip a record, and nothing in the bytes says so. Only a pass that says
/// something else shows it, so two passes that show the same skip in a row
/// agree on a list that lacks a row. Detcore has no list of the guest's rows to
/// check a pass against: the ledger follows the OFD locks and flocks that the
/// guest's descriptions hold, read from their fdinfo, and uses them to match
/// rows by their fields, never as a set the kernel must print; the POSIX
/// record locks that `fcntl(F_SETLK)` takes it does not follow at all, and a
/// POSIX row is the guest's by its taker's pid alone ([`guest_lock_rows`]). A
/// pass of one read is trusted whole: when its walk stopped at the end of its
/// page, a host that released every later record and one of the printed ones
/// before the read that returned 0 leaves a pass that holds a lock already
/// gone and lacks the rest. Both take the host changing its list more than
/// once within the capture, at moments it chooses. A list that natively shows
/// a row of the guest's twice (two descriptions of one process holding
/// identical shared flocks, say) has no pass that stands, if it takes several
/// reads, and is refused by name; one read that returns it stands at the first
/// pass and at no later one. And a repeat or a skip of another process's
/// row is neither noticed nor kept out of the pass that stands: the rows of
/// other processes are dropped afterwards, whatever they say.
pub(crate) fn locks_pass_standing<'a>(
    before: Option<&'a ProcfsPass>,
    pass: &ProcfsPass,
) -> PassStanding<'a> {
    let one_walk = pass.reads.len() <= 1;
    match (before, one_walk) {
        (None, true) => PassStanding::Stands,
        (None, false) => PassStanding::Unconfirmed,
        (Some(_), true) => PassStanding::Checked,
        (Some(before), false) => PassStanding::Compare {
            before,
            same_lines: same_lock_lines(&before.contents, &pass.contents),
        },
    }
}

/// What the bytes of a pass say about whether it stands
/// ([`locks_pass_standing`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PassStanding<'a> {
    /// It stands: it is the first pass, and it took at most one read.
    Stands,
    /// It took several reads and no pass came before it, so nothing shows that
    /// no lock moved between its reads: another pass is taken.
    Unconfirmed,
    /// It took at most one read, and a pass came before it that did not stand.
    /// One walk printed it, so no restart can have printed a record again
    /// within it, and there is no pass for it to agree with; but the capture is
    /// in doubt, so it stands only when the rows the guest owns show none of
    /// them twice ([`repeats_a_row`]).
    Checked,
    /// It took several reads, and the pass before it is `before`. It stands
    /// when the rows the guest owns are the same in both, which `same_lines`
    /// says at once where every line is the same and the lock ledger decides
    /// where it is not, and the pass shows none of them twice
    /// ([`repeats_a_row`]).
    Compare {
        before: &'a ProcfsPass,
        same_lines: bool,
    },
}

/// What `Detcore::drain_procfs` does with a pass once it has asked what its
/// bytes alone could not say ([`PassStanding`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PassVerdict {
    /// The pass is the capture.
    Stands,
    /// The pass does not stand: the file is read again, unless it was the
    /// last pass the capture may take.
    ReadAgain,
    /// Which of the pass's rows the guest owns cannot be decided, for the
    /// reason given: the pass can be neither compared nor checked, and the read
    /// is refused by name ([`undecidable_locks_refusal`]).
    Undecidable(String),
}

/// Whether `lines`, the guest's rows of a pass ([`guest_lines`]), show a row
/// twice: two rows alike but for their sequence numbers. The kernel prints a
/// granted lock once, so a row shown twice is a record that a read printed
/// again, because a lock taken ahead of the position where the walk restarted
/// moved it down by one. Locks that natively print alike exist (two
/// descriptions of one process holding identical shared flocks), and a pass of
/// such a list is taken for a pass with a repeat.
pub(crate) fn repeats_a_row(lines: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    lines.iter().any(|line| !seen.insert(line.as_str()))
}

/// The lines of `contents`, the rows of a `/proc/locks` capture, that `kept`
/// marks as the guest's (`guest_lock_rows`: one flag for each row, in row
/// order), each without its sequence number, which counts the locks of other
/// PID namespaces too; `None` when `contents` are not whole lock lines or
/// `kept` is not one flag for each line.
pub(crate) fn guest_lines(contents: &[u8], kept: &[bool]) -> Option<Vec<String>> {
    let lines = lines_without_sequence(contents)?;
    (lines.len() == kept.len()).then(|| {
        lines
            .into_iter()
            .zip(kept)
            .filter(|(_, kept)| **kept)
            .map(|(line, _)| line.to_owned())
            .collect()
    })
}

/// Whether two passes' bytes say the same: the same lines in the same order
/// once the sequence number each begins with is taken off. That number is the
/// line's position among every lock the kernel holds, those of other PID
/// namespaces included (`locks_show` counts a lock it does not print), so a
/// lock another namespace takes or drops renumbers locks that did not change.
/// Bytes that are not whole lock lines (the sanitizer refuses them later)
/// agree only when they are identical.
fn same_lock_lines(first: &[u8], second: &[u8]) -> bool {
    match (
        lines_without_sequence(first),
        lines_without_sequence(second),
    ) {
        (Some(first), Some(second)) => first == second,
        _ => first == second,
    }
}

/// `contents` as lines, each without its `SEQ:`; `None` when the bytes are not
/// whole lines that each begin with a sequence number.
fn lines_without_sequence(contents: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(contents).ok()?;
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    text.split_inclusive('\n').map(without_sequence).collect()
}

/// `line` without the `SEQ:` it begins with; `None` when it begins with
/// anything else.
fn without_sequence(line: &str) -> Option<&str> {
    let (sequence, rest) = line.split_once(':')?;
    (!sequence.is_empty() && sequence.bytes().all(|byte| byte.is_ascii_digit())).then_some(rest)
}

/// Why a read of `/proc/locks` is refused after `passes` passes that never
/// settled ([`locks_pass_standing`]).
pub(crate) fn unsettled_locks_refusal(passes: usize) -> String {
    format!(
        "/proc/locks: the host kept changing the kernel's lock list while Detcore read the \
         file: in {passes} passes over it, none showed the guest the same \
         rows of its own as the pass before it without showing one of them twice, so none is the \
         guest's list as of one moment. The kernel restarts its walk at every read, so a lock \
         the host takes or releases between two reads shows a row twice or hides one"
    )
}

/// Why a read of `/proc/locks` is refused when its capture needs another pass
/// after pass `passes` and the descriptor cannot seek back to offset 0 to read
/// the file again.
pub(crate) fn unrewindable_locks_refusal(passes: usize) -> String {
    format!(
        "/proc/locks: the kernel prints the file a page per read and restarts its walk at every \
         read, so a capture of several reads is read again to show that no lock moved between \
         the reads, and this descriptor cannot seek back to offset 0 after pass {passes}"
    )
}

/// Why a read of `/proc/locks` is refused when pass `passes` of its capture
/// cannot be decided: `cause` says why the rows the guest owns cannot be told
/// (rows that do not parse, or a lock ledger that cannot say whose a row is).
pub(crate) fn undecidable_locks_refusal(passes: usize, cause: &str) -> String {
    format!(
        "/proc/locks: Detcore cannot tell which rows of pass {passes} over the file are the \
         guest's ({cause}), so it can neither compare the pass with another nor check it for a \
         row shown twice, and it does not serve a list it cannot check"
    )
}

/// A `/proc/locks` capture, `contents`, without the records that the kernel
/// printed again after the end of its list, given the lengths of the
/// capture's nonzero reads, in order, each through a buffer of `chunk` bytes,
/// and the read that returned 0 after them.
///
/// After the first read whose length shows it reached the end of the
/// kernel's list in its own walk, each record a later read returned is
/// dropped, its waiter lines with it, when its granted lock is a lock already
/// in the capture ([`lock_identity`]). Every other record is kept, where it
/// came. When no read passes the length test, or the bytes after it are not
/// whole records, the capture is returned as the kernel gave it.
///
/// Why repeats appear. Each `read` of a `seq_file` restarts the walk of the
/// kernel's global lock list at the index where the last one stopped
/// (`start(m->index)`). The list is a list per CPU, walked in CPU order, each
/// newest lock first. When the host adds locks ahead of that index between
/// two reads, the restarted walk prints the records that slid past it: the
/// last records the previous read returned, renumbered, and any added lock
/// that landed between the index and them (a lock added on the same CPU as
/// the guest's, ahead of the guest's own rows). The added locks are real and
/// stay; the repeats go. A repeat need not be byte for byte the record it
/// repeats: between the reads the host can queue a waiter behind the lock or
/// give one up, a lease can start breaking, and a waiter's owner can leave
/// the reader's view. None of that moves the list's index, and it is still
/// the one lock, so a repeat is recognized by its granted lock alone, and
/// the earlier record, which one walk printed, is the one kept.
///
/// The length test. One read stops before the end of the list only when the
/// caller's buffer is full (it returns `chunk` bytes) or when the next record
/// does not fit in the kernel's buffer of at least
/// [`SEQ_FILE_MIN_BUFFER_BYTES`]. A record is a granted lock and every waiter
/// queued behind it, so it has no fixed bound; but that record is the first
/// thing the next read prints, so while the list stays still, the reads after
/// a read of `n < chunk` bytes that stopped there return at least
/// `SEQ_FILE_MIN_BUFFER_BYTES - n` bytes.
///
/// Why the length test alone is not enough. The list does not stay still: the
/// record that stopped a read can lose its waiters or go between the reads,
/// and a removal ahead of the index moves the walk. The next read then
/// returns records nobody has read yet, few enough bytes to pass the length
/// test. So only repeats are dropped.
///
/// What this can still get wrong, named. A later record whose granted lock
/// prints the same identity as a lock already captured, and which is
/// genuinely another lock, is dropped, whenever the bytes after the end are
/// shorter than the length test allows: either the list changed between the
/// reads in a way the length test cannot see and the record was never read,
/// or the host added it. Identical identities of distinct locks exist
/// natively, per class:
/// - POSIX: one owner's locks on two files in two btrfs subvolumes with the
///   same inode number (every subvolume prints its one superblock device);
///   two descriptor tables of one thread group (identical shared locks);
/// - FLOCK: two descriptions under one pid holding identical shared flocks,
///   and the btrfs case;
/// - OFD: two descriptions holding identical shared ranges (the guest filter
///   already shows such a lock once), and the btrfs case;
/// - LEASE and DELEG: two descriptions under one pid holding identical
///   leases, and the btrfs case.
///
/// The snapshot then shows one of two identical rows. A record added by the
/// host that matches a guest lock is the host's, and the guest filter would
/// keep at most one row for it anyway. Content the kernel returns over
/// several reads stays exposed to the host's changes at every boundary before
/// the last, and duplicates are kept whenever no read passes the length test.
///
/// This runs on a pass that [`locks_pass_standing`] accepted, which closes that
/// exposure: a pass of one read has no later read to drop from, and the
/// passes of a settled capture of several reads agree on the guest's rows, so
/// no change the host made is known to have shown in a row of the guest's (the
/// residuals of [`locks_pass_standing`] name what that can miss), and none of
/// those rows is a repeat it is known to have caused. What it drops there is
/// a genuine row of identical text (the residual above).
///
/// Matching only the records that could have slid past the index (the last
/// few of the capture) would narrow the residual, but it is not provably
/// enough: a removal between the reads can drop one of those records and let
/// an earlier one slide in, so the whole capture is searched.
pub(crate) fn locks_capture_without_repeats(
    contents: &[u8],
    reads: &[usize],
    chunk: usize,
) -> Vec<u8> {
    if reads.iter().sum::<usize>() != contents.len() {
        return contents.to_vec();
    }
    let mut later = contents.len();
    let mut end = 0;
    for &read in reads {
        end += read;
        later -= read;
        if later > 0 && read < chunk && read + later < SEQ_FILE_MIN_BUFFER_BYTES {
            return without_repeats(contents, end).unwrap_or_else(|| contents.to_vec());
        }
    }
    contents.to_vec()
}

/// `contents` with each record past `end` dropped whose granted lock is one
/// an earlier record holds; `None` when the bytes are not whole records.
fn without_repeats(contents: &[u8], end: usize) -> Option<Vec<u8>> {
    let mut seen = lock_records(&contents[..end])?
        .into_iter()
        .map(|(identity, _)| identity)
        .collect::<BTreeSet<_>>();
    let mut out = contents[..end].to_vec();
    for (identity, bytes) in lock_records(&contents[end..])? {
        if seen.insert(identity) {
            out.extend_from_slice(bytes.as_bytes());
        }
    }
    Some(out)
}

/// `contents` as whole `/proc/locks` records, each a granted lock's line and
/// the lines of the waiters queued behind it: the identity of the record's
/// granted lock ([`lock_identity`]) and the record's bytes. A waiter's line is
/// `SEQ: -> ...`, indented between the colon and the arrow by its depth in the
/// waiter tree (`lock_get_status`). `None` when the bytes are not whole lines
/// that each begin with a sequence number, or begin with a waiter.
fn lock_records(contents: &[u8]) -> Option<Vec<(Vec<String>, &str)>> {
    let text = std::str::from_utf8(contents).ok()?;
    if !text.is_empty() && !text.ends_with('\n') {
        return None;
    }
    let mut records: Vec<(Vec<String>, std::ops::Range<usize>)> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let rest = without_sequence(line)?;
        let span = offset..offset + line.len();
        offset = span.end;
        if rest.trim_start().starts_with("->") {
            records.last_mut()?.1.end = span.end;
        } else {
            records.push((lock_identity(rest), span));
        }
    }
    Some(
        records
            .into_iter()
            .map(|(identity, bytes)| (identity, &text[bytes]))
            .collect(),
    )
}

/// The fields of a granted lock's `/proc/locks` line, its `SEQ:` removed,
/// that stay the same while it is the one lock: every field
/// (`CLASS MODE ACCESS PID MAJOR:MINOR:INODE START END`) for POSIX, OFD,
/// FLOCK and the rest; for a lease or delegation (`LEASE`/`DELEG`), all but
/// its state (`ACTIVE`, `BREAKING`, `BREAKER`) and its access, which a break
/// changes to the type it is breaking to (`target_leasetype`).
fn lock_identity(line: &str) -> Vec<String> {
    let mut fields = line
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if matches!(fields.first().map(String::as_str), Some("LEASE" | "DELEG")) && fields.len() > 3 {
        fields.drain(1..3);
    }
    fields
}

/// A `/proc/locks` capture `contents`, whose rows `kept` decides, with the
/// rows `appended` after them, each kept (the flock model's rows in place of
/// the kernel's, `LockLedger::flock_kernel_rows`).
pub(crate) fn with_appended_rows(
    mut contents: Vec<u8>,
    mut kept: Vec<bool>,
    appended: Vec<String>,
) -> (Vec<u8>, Vec<bool>) {
    if appended.is_empty() {
        return (contents, kept);
    }
    if !contents.is_empty() && !contents.ends_with(b"\n") {
        contents.push(b'\n');
    }
    for row in appended {
        contents.extend_from_slice(row.as_bytes());
        contents.push(b'\n');
        kept.push(true);
    }
    (contents, kept)
}

/// The rows of `contents` that `kept` keeps, in order. With no decision (a
/// snapshot whose rows do not parse, which the sanitizer refuses anyway, or a
/// caller that made none) every row is kept. A decision for a different
/// number of rows keeps none.
pub(crate) fn keep_lock_rows(contents: &[u8], kept: Option<&[bool]>) -> Vec<u8> {
    let Some(kept) = kept else {
        return contents.to_vec();
    };
    let Ok(text) = std::str::from_utf8(contents) else {
        return Vec::new();
    };
    let lines = text.lines().collect::<Vec<_>>();
    if lines.len() != kept.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (line, keep) in lines.into_iter().zip(kept) {
        if *keep {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        }
    }
    if !text.ends_with('\n') && !out.is_empty() {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Rows as Linux prints them, from a host where a guest in a PID namespace
    // holds a POSIX lock (namespace pid 3), an OFD lock and a flock, and the
    // host holds others. `00:2a` is a btrfs superblock device.
    const SNAPSHOT: &[u8] = b"\
1: POSIX  ADVISORY  WRITE 3 00:2a:1001 0 EOF
2: OFDLCK ADVISORY  WRITE -1 00:2a:1002 0 0
3: OFDLCK ADVISORY  WRITE -1 00:18:588084 1073741824 1073741824
4: OFDLCK ADVISORY  WRITE -1 00:2a:1002 10 10
5: FLOCK  ADVISORY  WRITE 4242 00:2a:1001 0 EOF
6: POSIX  ADVISORY  WRITE 4243 00:2a:1004 0 EOF
6: -> POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF
7: OFDLCK ADVISORY  WRITE -1 00:2a:1003 0 EOF
7: -> OFDLCK ADVISORY  WRITE -1 00:2a:1003 0 EOF
7: -> POSIX  ADVISORY  WRITE 3 00:2a:1003 0 EOF
7: -> POSIX  ADVISORY  WRITE 0 00:2a:1003 0 EOF
";

    // What fdinfo shows for the guest's descriptions: one OFD lock on inode
    // 1002 at byte 0, one flock (taken by pid 4242, since reaped) and one OFD
    // lock on inode 1003. The POSIX line is this process's own POSIX lock on
    // the same file, which fdinfo lists too.
    const FDINFO: &[u8] = b"pos:\t0\nflags:\t02100002\nmnt_id:\t31\nino:\t1002\n\
lock:\t1: OFDLCK ADVISORY  WRITE -1 00:2a:1002 0 0\n\
lock:\t2: POSIX  ADVISORY  WRITE 3 00:2a:1002 5 5\n\
lock:\t3: FLOCK  ADVISORY  WRITE 4242 00:2a:1001 0 EOF\n\
lock:\t4: OFDLCK ADVISORY  WRITE -1 00:2a:1003 0 EOF\n";

    fn guest(owner: i64) -> bool {
        owner == 3
    }

    #[test]
    fn parses_every_row_and_refuses_a_malformed_one() {
        let rows = lock_rows(SNAPSHOT).unwrap();
        assert_eq!(rows.len(), 11);
        assert_eq!(rows[2].owner, -1);
        assert_eq!(rows[2].lock.object, "00:18:588084");
        assert_eq!(rows[2].lock.start, "1073741824");
        assert!(rows[6].waiter && rows[6].sequence == "6" && rows[6].lock.class == "POSIX");
        assert_eq!(rows[10].owner, 0);
        assert!(lock_rows(b"1: POSIX ADVISORY WRITE 3 00:2a:1001 0 EOF\nnot a row\n").is_none());
        assert!(lock_rows(b"").unwrap().is_empty());
    }

    #[test]
    fn fdinfo_names_the_descriptions_ofd_and_flock_locks() {
        let held = held_locks_in_fdinfo(FDINFO);
        assert_eq!(
            held.iter()
                .map(|lock| (
                    lock.class.as_str(),
                    lock.object.as_str(),
                    lock.start.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("OFDLCK", "00:2a:1002", "0"),
                ("FLOCK", "00:2a:1001", "0"),
                ("OFDLCK", "00:2a:1003", "0"),
            ]
        );
        assert!(held_locks_in_fdinfo(b"pos:\t0\nflags:\t02\n").is_empty());
        assert!(held_locks_in_fdinfo(b"lock:\tnot a lock\n").is_empty());
    }

    #[test]
    fn host_rows_are_dropped_and_the_guests_are_kept() {
        let rows = lock_rows(SNAPSHOT).unwrap();
        let held = held_locks_in_fdinfo(FDINFO);
        assert_eq!(
            guest_lock_rows(&rows, guest, &held),
            [
                true,  // the guest's POSIX lock, by its pid
                true,  // the guest's OFD lock on 1002 at byte 0
                false, // a host OFD lock on another file
                false, // a host OFD lock on the guest's own file, another range
                // The flock a guest description holds, whose taker (4242) is
                // gone: hidden, since a flock row is kept only by its taker's
                // pid. A declared residual (module comment); Linux hides it too
                // under a PID namespace once the taker is reaped.
                false, // that flock
                false, // a host POSIX lock
                false, // the guest's waiter behind it: the group goes whole
                true,  // the guest's OFD lock on 1003
                false, // an OFD waiter, which fdinfo cannot attribute
                true,  // the guest's POSIX waiter behind its own lock
                false, // a waiter the namespace cannot see
            ]
        );
    }

    #[test]
    fn with_no_description_locks_only_guest_processes_rows_stay() {
        let rows = lock_rows(SNAPSHOT).unwrap();
        assert_eq!(
            guest_lock_rows(&rows, guest, &[]),
            [
                true, false, false, false, false, false, false, false, false, false, false
            ]
        );
        assert!(
            guest_lock_rows(&rows, |_| false, &[])
                .iter()
                .all(|keep| !keep)
        );
    }

    #[test]
    fn a_distinct_lock_admits_one_row() {
        // Two shared read locks with the same range on the same file: one the
        // guest's, one a host's. Linux prints the same row twice.
        let contents = b"\
1: OFDLCK ADVISORY READ -1 00:18:7 0 EOF
2: OFDLCK ADVISORY READ -1 00:18:7 0 EOF
";
        let rows = lock_rows(contents).unwrap();
        let held = held_locks_in_fdinfo(b"lock:\t1: OFDLCK ADVISORY READ -1 00:18:7 0 EOF\n");
        assert_eq!(guest_lock_rows(&rows, guest, &held), [true, false]);
        // Listed twice (two guest descriptions, or one the ledger knows under
        // two identities), it still admits one row: never a host's beside it,
        // at the cost of hiding a second identical guest lock.
        let twice = [held.clone(), held].concat();
        assert_eq!(guest_lock_rows(&rows, guest, &twice), [true, false]);
    }

    #[test]
    fn a_lock_on_another_device_with_the_same_inode_is_not_the_guests() {
        let contents = b"\
1: OFDLCK ADVISORY WRITE -1 00:18:7 0 EOF
2: OFDLCK ADVISORY WRITE -1 00:2a:7 0 EOF
";
        let rows = lock_rows(contents).unwrap();
        let held = held_locks_in_fdinfo(b"lock:\t1: OFDLCK ADVISORY WRITE -1 00:18:7 0 EOF\n");
        assert_eq!(guest_lock_rows(&rows, guest, &held), [true, false]);
        // Once the guest unlocks, nothing of its own remains to claim either.
        assert_eq!(guest_lock_rows(&rows, guest, &[]), [false, false]);
    }

    #[test]
    fn rows_on_the_null_device_get_no_exemption() {
        // KVM's backend-local copy of the file printed every row on device
        // `00:00`, which this filter kept until package K slice K8 rendered
        // KVM's rows from the ledger instead. A row there is now kept by the
        // rules alone: a host's OFD row and a host process's flock, never.
        let contents = b"\
1: OFDLCK ADVISORY WRITE -1 00:00:1 0 EOF
2: FLOCK ADVISORY WRITE 98765 00:00:2 0 EOF
";
        let rows = lock_rows(contents).unwrap();
        assert_eq!(guest_lock_rows(&rows, |_| false, &[]), [false, false]);
    }

    #[test]
    fn dropped_rows_shift_no_remaining_identity() {
        let rows = lock_rows(SNAPSHOT).unwrap();
        let kept = guest_lock_rows(&rows, guest, &[]);
        let mut file =
            super::super::ProcfsFile::from_path(std::path::Path::new("/proc/locks")).unwrap();
        file.initialize(
            SNAPSHOT.to_vec(),
            super::super::ProcfsSnapshotContext {
                lock_rows_kept: Some(kept),
                ..Default::default()
            },
        );
        let rendered = file.take(usize::MAX).unwrap();
        // Exactly what the guest's one row alone renders: the host's rows,
        // gone, numbered nothing.
        assert_eq!(
            rendered,
            super::super::sanitize_locks(b"1: POSIX  ADVISORY  WRITE 3 00:2a:1001 0 EOF\n")
        );
        assert_eq!(
            String::from_utf8(rendered).unwrap(),
            "1: POSIX ADVISORY WRITE 1 00:00:1 0 EOF\n"
        );
    }

    #[test]
    fn a_guest_processs_row_claims_its_match_before_another_owners() {
        // Two shared flocks on one file, the guest's (pid 3) and a host
        // process's (pid 4242), which `--no-namespace` shows both of.
        let held = held_locks_in_fdinfo(b"lock:\t1: FLOCK ADVISORY READ 3 00:2a:5 0 EOF\n");
        for (contents, want) in [
            (
                &b"1: FLOCK ADVISORY READ 3 00:2a:5 0 EOF\n2: FLOCK ADVISORY READ 4242 00:2a:5 0 EOF\n"[..],
                [true, false],
            ),
            (
                &b"1: FLOCK ADVISORY READ 4242 00:2a:5 0 EOF\n2: FLOCK ADVISORY READ 3 00:2a:5 0 EOF\n"[..],
                [false, true],
            ),
        ] {
            let rows = lock_rows(contents).unwrap();
            assert_eq!(guest_lock_rows(&rows, guest, &held), want);
        }
    }

    /// A description's recorded flock does not admit a row by its fields: a
    /// copied DBT `vfork` child can release it natively, leaving the record
    /// stale, and a host process's identical shared flock (shown under
    /// `--no-namespace`) would then pass for the guest's. Only the taker's
    /// pid keeps a flock row.
    #[test]
    fn a_recorded_flock_admits_no_row_whose_taker_is_not_the_guests() {
        let held = held_locks_in_fdinfo(b"lock:\t1: FLOCK ADVISORY READ 3 00:2a:5 0 EOF\n");
        // The guest's lock is gone (released natively); the host's remains.
        let rows = lock_rows(b"1: FLOCK ADVISORY READ 4242 00:2a:5 0 EOF\n").unwrap();
        assert_eq!(guest_lock_rows(&rows, guest, &held), [false]);
        // A flock its guest taker holds is shown whether or not it was recorded.
        let rows = lock_rows(b"1: FLOCK ADVISORY READ 3 00:2a:5 0 EOF\n").unwrap();
        assert_eq!(guest_lock_rows(&rows, guest, &held), [true]);
        assert_eq!(guest_lock_rows(&rows, guest, &[]), [true]);
    }

    fn lock(start: &str) -> HeldLock {
        held_locks_in_fdinfo(
            format!("lock:\t1: OFDLCK ADVISORY READ -1 00:18:7 {start} {start}\n").as_bytes(),
        )
        .remove(0)
    }

    fn description(sequence: u64) -> OpenFileId {
        OpenFileId::new(DetPid::from_raw(3), sequence)
    }

    #[test]
    fn a_description_counts_while_a_table_references_it() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.note_locks(parent, description(0), vec![lock("0")], 1);
        assert_eq!(ledger.held(), [lock("0")]);
        // An unlock keeps the description referenced, holding nothing.
        ledger.note_locks(parent, description(0), Vec::new(), 1);
        assert!(ledger.held().is_empty());
        ledger.note_locks(parent, description(0), vec![lock("0")], 2);
        // One of two slots closed: still referenced.
        ledger.release(parent, description(0), 1);
        assert_eq!(ledger.held(), [lock("0")]);
        // The fork's copy keeps it after the parent's last close...
        ledger.fork(parent, child, false);
        ledger.release(parent, description(0), 0);
        assert_eq!(ledger.held(), [lock("0")]);
        // ...until the child has exited, reaped or not.
        ledger.prune(|process| process != child);
        assert!(ledger.held().is_empty());
        // A release from a table the ledger never saw changes nothing.
        ledger.release(DetPid::from_raw(9), description(0), 1);
        assert!(ledger.held().is_empty());
    }

    /// A copy of a description in flight over `SCM_RIGHTS` holds its locks
    /// as a table does (https://github.com/rrnewton/hermit/issues/4930): they
    /// count after the sender's last close or its exit, the receipt hands
    /// the copy to the receiver's table, and a copy released unreceived
    /// takes them with it when no table references the description.
    #[test]
    fn a_copy_in_flight_holds_its_descriptions_locks() {
        let [sender, receiver] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        let copies = |open_file| PlaceholderCopies::Sending(vec![open_file]);

        // The sender closes first: the copy keeps the lock until the receiver
        // takes it, and the receiver's last close lets it go.
        ledger.note_locks(sender, description(0), vec![lock("0")], 1);
        ledger.placeholder_copies(copies(description(0))).unwrap();
        ledger.release(sender, description(0), 0);
        assert_eq!(ledger.held(), [lock("0")], "held in flight");
        ledger.note_locks(receiver, description(0), vec![lock("0")], 1);
        ledger
            .placeholder_copies(PlaceholderCopies::Received(description(0)))
            .unwrap();
        assert_eq!(ledger.held(), [lock("0")], "held by the receiver");
        ledger.release(receiver, description(0), 0);
        assert!(ledger.held().is_empty(), "released with the last reference");

        // The sender exits first: the same.
        ledger.note_locks(sender, description(1), vec![lock("1")], 1);
        ledger.placeholder_copies(copies(description(1))).unwrap();
        ledger.prune(|process| process != sender);
        assert_eq!(ledger.held(), [lock("1")], "held in flight after the exit");

        // A copy released unreceived takes the lock with it.
        ledger
            .placeholder_copies(PlaceholderCopies::Unsent(vec![description(1)]))
            .unwrap();
        assert!(ledger.held().is_empty(), "released with the message");

        // While a table still references the description, a release of the
        // copy leaves its locks.
        ledger.note_locks(receiver, description(2), vec![lock("2")], 1);
        ledger.placeholder_copies(copies(description(2))).unwrap();
        ledger
            .placeholder_copies(PlaceholderCopies::Unsent(vec![description(2)]))
            .unwrap();
        assert_eq!(ledger.held(), [lock("2")]);
    }

    /// `flock` through placeholder descriptors locks each directory apart,
    /// as Linux's separate inodes do: two descriptions conflict only on the
    /// same directory, a description re-asking for its mode keeps it, a
    /// refused blocking conversion keeps the earlier lock, a refused
    /// nonblocking one loses it, and the last close releases the lock.
    #[test]
    fn placeholder_flocks_lock_each_directory_apart() {
        use crate::procfs::fd_directory::DescriptorDirectoryTable;
        use crate::procfs::fd_directory::PlaceholderLockKey;
        let process = DetPid::from_raw(3);
        let fd_directory = PlaceholderLockKey::Descriptors {
            table: DescriptorDirectoryTable::Process,
            pid: 3,
            process_incarnation: 1,
            thread: None,
        };
        let flock = |key, open_file, slots, mode, nonblocking| PlaceholderFlock {
            key,
            open_file,
            slots,
            mode,
            nonblocking,
        };
        let (shared, exclusive) = (Some(FlockMode::Shared), Some(FlockMode::Exclusive));
        let mut ledger = LockLedger::default();
        let root = PlaceholderLockKey::Root;
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(0), 1, exclusive, true)),
            PlaceholderFlockOutcome::Done
        );
        // Another directory is another inode: no conflict.
        assert_eq!(
            ledger.placeholder_flock(
                process,
                flock(fd_directory, description(1), 1, exclusive, true)
            ),
            PlaceholderFlockOutcome::Done
        );
        // The same directory through another description conflicts.
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(2), 1, shared, true)),
            PlaceholderFlockOutcome::WouldBlock
        );
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(2), 1, shared, false)),
            PlaceholderFlockOutcome::Contended
        );
        // The holder asking again changes nothing.
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(0), 2, exclusive, true)),
            PlaceholderFlockOutcome::Done
        );
        // Shared locks share.
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(0), 2, shared, true)),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(2), 1, shared, true)),
            PlaceholderFlockOutcome::Done
        );
        // A refused blocking conversion keeps the shared lock...
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(2), 1, exclusive, false)),
            PlaceholderFlockOutcome::Contended
        );
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(0), 2, exclusive, true)),
            PlaceholderFlockOutcome::WouldBlock,
            "description 2 still holds its shared lock"
        );
        // ...and description 0 lost its own by asking without waiting. Once
        // description 2's last slot closes, nothing holds the root.
        ledger.release(process, description(2), 0);
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(3), 1, exclusive, true)),
            PlaceholderFlockOutcome::Done
        );
        // An unlock releases; the placeholder flocks add no /proc/locks row.
        assert_eq!(
            ledger.placeholder_flock(process, flock(root, description(3), 1, None, true)),
            PlaceholderFlockOutcome::Done
        );
        assert!(ledger.held().is_empty());
        assert_eq!(ledger.unknown(), None);
    }

    #[test]
    fn a_shared_table_closes_for_every_process_that_shares_it() {
        let [parent, sibling] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.note_locks(parent, description(0), vec![lock("0")], 1);
        ledger.fork(parent, sibling, true);
        ledger.release(sibling, description(0), 0);
        assert!(ledger.held().is_empty());
        // A shared table counts no longer for /proc/locks once the first
        // process sharing it exits.
        ledger.note_locks(parent, description(1), vec![lock("1")], 1);
        ledger.prune(|process| process != sibling);
        assert!(ledger.held().is_empty());
    }

    /// A placeholder `flock` is the description's, and goes with its last
    /// reference, as Linux's last `fput` releases it: not when the taker
    /// closes a description a child forked before the lock still holds, not
    /// at an exec its descriptor survives, but at the exit of the last
    /// process whose table holds it, also without a close, and with the last
    /// process sharing a table. A process whose tables the ledger cannot tell
    /// apart is refused a lock for the rest of its life, keeps every
    /// description it holds until it exits, and a lock that conflicts with
    /// one such a description holds is refused by name, not answered.
    #[test]
    fn a_placeholder_flock_follows_its_descriptions_references() {
        use crate::procfs::fd_directory::PlaceholderLockKey;
        let [parent, child, other, sibling] = [3, 4, 5, 6].map(DetPid::from_raw);
        let lock = |ledger: &mut LockLedger, process, open_file, mode| {
            ledger.placeholder_flock(
                process,
                PlaceholderFlock {
                    key: PlaceholderLockKey::Root,
                    open_file,
                    slots: 1,
                    mode,
                    nonblocking: true,
                },
            )
        };
        let exclusive = Some(FlockMode::Exclusive);
        let mut ledger = LockLedger::default();
        // The parent opens the directory (its description noted with no
        // lock) and forks before it locks; then it locks and closes.
        ledger.note_locks(parent, description(0), Vec::new(), 1);
        ledger.fork(parent, child, false);
        assert_eq!(
            lock(&mut ledger, parent, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        ledger.release(parent, description(0), 0);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::WouldBlock,
            "the child's copy still holds the lock"
        );
        // An exec the child's descriptor survives keeps it.
        ledger.exec(child);
        ledger.exec_kept(child, &[(description(0), 1)]);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::WouldBlock,
            "the descriptor survived the exec"
        );
        // The child exits without closing it: its last reference goes.
        ledger.prune(|process| process != child);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            lock(&mut ledger, other, description(1), None),
            PlaceholderFlockOutcome::Done
        );
        // An exec the descriptor does not survive lets the lock go.
        ledger.note_locks(sibling, description(2), Vec::new(), 1);
        assert_eq!(
            lock(&mut ledger, sibling, description(2), exclusive),
            PlaceholderFlockOutcome::Done
        );
        ledger.exec(sibling);
        ledger.exec_kept(sibling, &[]);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            lock(&mut ledger, other, description(1), None),
            PlaceholderFlockOutcome::Done
        );
        // A table two processes share holds the lock until both exit.
        let mut ledger = LockLedger::default();
        ledger.note_locks(parent, description(0), Vec::new(), 1);
        ledger.fork(parent, sibling, true);
        assert_eq!(
            lock(&mut ledger, parent, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        ledger.prune(|process| process != parent);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::WouldBlock,
            "the sibling still holds the shared table"
        );
        ledger.prune(|process| process != parent && process != sibling);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Done
        );
        // A process that got a thread with a table of its own: its tables
        // cannot be told apart for the rest of its life. It is refused a new
        // lock; its close of the lock's description is not taken (the
        // thread's copy may still hold it, and Linux releases the lock only
        // at the last reference, which may go with that thread unseen); and
        // another process's lock that conflicts with it is refused by name,
        // as is a lock in a process forked from it, until both have exited.
        let mut ledger = LockLedger::default();
        ledger.note_locks(parent, description(0), Vec::new(), 1);
        assert_eq!(
            lock(&mut ledger, parent, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        ledger.mark_private_tables(parent);
        let request = PlaceholderFlock {
            key: PlaceholderLockKey::Root,
            open_file: description(3),
            slots: 1,
            mode: Some(FlockMode::Shared),
            nonblocking: true,
        };
        assert_eq!(
            ledger.placeholder_flock(parent, request),
            PlaceholderFlockOutcome::Unfollowable
        );
        ledger.release(parent, description(0), 0);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Unfollowable,
            "the conflicting lock's last reference may be gone unseen"
        );
        ledger.fork(parent, child, false);
        assert_eq!(
            ledger.placeholder_flock(child, request),
            PlaceholderFlockOutcome::Unfollowable,
            "a process forked from it cannot be followed either"
        );
        assert_eq!(
            lock(&mut ledger, other, description(1), None),
            PlaceholderFlockOutcome::Done,
            "an unlock is answered"
        );
        ledger.prune(|process| process != parent && process != child);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Done
        );
    }

    /// No placeholder `flock` rests on a reference only a message queued
    /// over `SCM_RIGHTS` holds: a send of a locked description is refused
    /// (it names the description), a lock of one with a copy in flight is
    /// refused, and the receive (or the send's failure) lets the description
    /// lock again.
    #[test]
    fn a_placeholder_lock_never_rests_on_a_copy_in_flight() {
        use crate::procfs::fd_directory::PlaceholderLockKey;
        let [sender, receiver] = [3, 4].map(DetPid::from_raw);
        let lock = |ledger: &mut LockLedger, process, open_file, mode| {
            ledger.placeholder_flock(
                process,
                PlaceholderFlock {
                    key: PlaceholderLockKey::Root,
                    open_file,
                    slots: 1,
                    mode,
                    nonblocking: true,
                },
            )
        };
        let exclusive = Some(FlockMode::Exclusive);
        let mut ledger = LockLedger::default();
        ledger.note_locks(sender, description(0), Vec::new(), 1);
        assert_eq!(
            lock(&mut ledger, sender, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            ledger.placeholder_copies(PlaceholderCopies::Sending(vec![description(0)])),
            Err(description(0))
        );
        assert_eq!(
            lock(&mut ledger, sender, description(0), None),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            ledger.placeholder_copies(PlaceholderCopies::Sending(vec![description(0)])),
            Ok(())
        );
        assert_eq!(
            lock(&mut ledger, sender, description(0), exclusive),
            PlaceholderFlockOutcome::InFlight
        );
        // The receiver's copy is the same description: once it is received,
        // a lock through either is the description's one lock.
        assert_eq!(
            ledger.placeholder_copies(PlaceholderCopies::Received(description(0))),
            Ok(())
        );
        assert_eq!(
            lock(&mut ledger, receiver, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            lock(&mut ledger, sender, description(0), exclusive),
            PlaceholderFlockOutcome::Done,
            "the same description holds it already"
        );
        // A failed send uncounts its copies.
        assert_eq!(
            lock(&mut ledger, receiver, description(0), None),
            PlaceholderFlockOutcome::Done
        );
        assert_eq!(
            ledger.placeholder_copies(PlaceholderCopies::Sending(vec![description(0)])),
            Ok(())
        );
        assert_eq!(
            ledger.placeholder_copies(PlaceholderCopies::Unsent(vec![description(0)])),
            Ok(())
        );
        assert_eq!(
            lock(&mut ledger, sender, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
    }

    /// An exec never lets a placeholder `flock` a survivor holds go: the new
    /// table references every description of the old one that holds such a
    /// lock until the exec names what survived, so another process never
    /// finds a surviving description's lock gone in between, and then a
    /// close-on-exec one is released.
    #[test]
    fn an_exec_never_lets_a_surviving_lock_go() {
        use crate::procfs::fd_directory::PlaceholderLockKey;
        let [process, other] = [3, 4].map(DetPid::from_raw);
        let lock = |ledger: &mut LockLedger, process, open_file, mode| {
            ledger.placeholder_flock(
                process,
                PlaceholderFlock {
                    key: PlaceholderLockKey::Root,
                    open_file,
                    slots: 1,
                    mode,
                    nonblocking: true,
                },
            )
        };
        let exclusive = Some(FlockMode::Exclusive);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), Vec::new(), 1);
        assert_eq!(
            lock(&mut ledger, process, description(0), exclusive),
            PlaceholderFlockOutcome::Done
        );
        ledger.exec(process);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::WouldBlock,
            "the survivor's lock holds between the exec and its survivors"
        );
        ledger.exec_kept(process, &[(description(0), 1)]);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::WouldBlock,
            "and after"
        );
        // A close-on-exec description's lock goes with the old table.
        ledger.exec(process);
        ledger.exec_kept(process, &[]);
        assert_eq!(
            lock(&mut ledger, other, description(1), exclusive),
            PlaceholderFlockOutcome::Done
        );
    }

    #[test]
    fn an_exec_keeps_only_the_descriptions_that_survive_it() {
        let process = DetPid::from_raw(3);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), vec![lock("0")], 1);
        ledger.note_locks(process, description(1), vec![lock("1")], 1);
        ledger.exec(process);
        assert!(ledger.held().is_empty());
        // Description 1 was close-on-exec.
        ledger.exec_kept(process, &[(description(0), 1)]);
        assert_eq!(ledger.held(), [lock("0")]);
        // An exec that names nothing surviving leaves nothing.
        ledger.exec(process);
        ledger.exec_kept(process, &[]);
        assert!(ledger.held().is_empty());
        // Nor does one that names nothing at all (a backend that rediscovers
        // its table after the exec), whatever it held.
        ledger.note_locks(process, description(2), vec![lock("2")], 1);
        ledger.exec(process);
        assert!(ledger.held().is_empty());
    }

    #[test]
    fn a_reused_process_number_starts_with_nothing() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.note_locks(child, description(0), vec![lock("0")], 1);
        // A new process takes the number of one that held a lock; its parent
        // has no table the ledger knows.
        ledger.fork(parent, child, false);
        assert!(ledger.held().is_empty());
    }

    #[test]
    fn a_reference_taken_before_any_lock_is_not_followed() {
        // The parent opened the file before forking and never called through
        // it; the child locks it and exits. Linux keeps the lock while the
        // parent's slot stays open; the ledger never saw that slot, so the
        // lock is hidden (a named residual).
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.fork(parent, child, false);
        ledger.note_locks(child, description(0), vec![lock("0")], 1);
        assert_eq!(ledger.held(), [lock("0")]);
        ledger.prune(|process| process != child);
        assert!(ledger.held().is_empty());
    }

    #[test]
    fn a_table_the_ledger_cannot_follow_contributes_no_lock() {
        let [parent, sibling, child, other] = [3, 4, 5, 6].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        // CLONE_FILES before any lock: both sharers are opaque.
        ledger.fork(parent, sibling, true);
        ledger.note_locks(parent, description(0), vec![lock("0")], 1);
        assert!(ledger.held().is_empty());
        // So is a child forked from an opaque process.
        ledger.fork(parent, child, false);
        ledger.note_locks(child, description(1), vec![lock("1")], 1);
        assert!(ledger.held().is_empty());
        // A process with a private-table thread is opaque until it exits.
        ledger.note_locks(other, description(2), vec![lock("2")], 1);
        assert_eq!(ledger.held(), [lock("2")]);
        ledger.mark_opaque(other);
        assert!(ledger.held().is_empty());
        // A reused number starts transparent.
        ledger.prune(|process| process != other);
        ledger.fork(DetPid::from_raw(9), other, false);
        ledger.note_locks(other, description(3), vec![lock("3")], 1);
        assert_eq!(ledger.held(), [lock("3")]);
    }

    #[test]
    fn an_aliased_inode_contributes_no_lock() {
        let process = DetPid::from_raw(3);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), vec![lock("0")], 1);
        ledger.alias_inode(Some("8".to_string()));
        assert_eq!(ledger.held(), [lock("0")]);
        ledger.alias_inode(Some("7".to_string()));
        assert!(ledger.held().is_empty());
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), vec![lock("0")], 1);
        ledger.alias_inode(None);
        assert!(ledger.held().is_empty());
    }

    #[test]
    fn a_refusal_holds_for_the_rest_of_the_run_by_its_first_reason() {
        let process = DetPid::from_raw(3);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), vec![lock("0")], 1);
        assert_eq!(ledger.unknown(), None);
        ledger.refuse("ENFILE".to_string());
        ledger.refuse("EIO".to_string());
        assert_eq!(ledger.unknown(), Some("ENFILE"));
        // Neither a later successful read nor the end of every table clears it.
        ledger.note_locks(process, description(0), Vec::new(), 1);
        ledger.prune(|_| false);
        assert_eq!(ledger.unknown(), Some("ENFILE"));
        // It does not hide what the ledger knows: the decision is refused.
        ledger.note_locks(process, description(1), vec![lock("1")], 1);
        assert_eq!(ledger.held(), [lock("1")]);
    }

    /// Once the backend held a guest's record lock as an OFD lock on a file,
    /// no OFD lock on that file can be shown, for the rest of the run: one
    /// the guest took itself is refused with it. Another file's OFD lock, and
    /// a flock on the same file, are shown. A record lock whose file the fact
    /// could not name refuses every OFD lock.
    #[test]
    fn no_ofd_lock_shows_on_a_file_whose_record_lock_is_held_as_one() {
        let other =
            held_locks_in_fdinfo(b"lock:\t1: OFDLCK ADVISORY WRITE -1 00:18:9 0 EOF\n").remove(0);
        let mut ledger = LockLedger::default();
        assert_eq!(
            ledger.record_lock_held_as_ofd([&lock("0"), &other, &flock_held("READ")]),
            None
        );
        ledger.note_record_locks_held_as_ofd(Some(vec![lock("0").object]));
        let reason = ledger
            .record_lock_held_as_ofd([&lock("5")])
            .expect("an OFD lock on the file is refused");
        assert!(reason.contains("https://github.com/rrnewton/reverie/issues/1223"));
        assert!(
            ledger
                .record_lock_held_as_ofd([&other, &flock_held("READ")])
                .is_none()
        );
        assert!(
            ledger
                .record_lock_held_as_ofd([&other, &lock("0")])
                .is_some()
        );
        // An unlock, a close or the end of every table changes nothing.
        ledger.prune(|_| false);
        assert!(ledger.record_lock_held_as_ofd([&lock("0")]).is_some());
        ledger.note_record_locks_held_as_ofd(None);
        assert!(ledger.record_lock_held_as_ofd([&other]).is_some());
        assert!(
            ledger
                .record_lock_held_as_ofd([&flock_held("WRITE")])
                .is_none()
        );
    }

    #[test]
    fn unknown_locks_count_while_a_table_references_them() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.note_unknown(parent, description(0), "EMFILE".to_string(), 1);
        assert_eq!(ledger.unknown(), Some("EMFILE"));
        assert!(ledger.held().is_empty());
        // A fork's copy references it too; the parent's close leaves it
        // unknown until the child's table goes as well.
        ledger.fork(parent, child, false);
        ledger.release(parent, description(0), 0);
        assert_eq!(ledger.unknown(), Some("EMFILE"));
        ledger.prune(|process| process != child);
        assert_eq!(ledger.unknown(), None);
        // A later read that succeeds makes the locks known again.
        ledger.note_unknown(parent, description(1), "EIO".to_string(), 1);
        ledger.note_locks(parent, description(1), vec![lock("0")], 1);
        assert_eq!(ledger.unknown(), None);
        assert_eq!(ledger.held(), [lock("0")]);
        // An exec keeps an unknown description its table still names, and
        // drops one it does not.
        ledger.note_unknown(parent, description(1), "ENFILE".to_string(), 1);
        ledger.exec(parent);
        assert_eq!(ledger.unknown(), None);
        ledger.exec_kept(parent, &[(description(1), 1)]);
        assert_eq!(ledger.unknown(), Some("ENFILE"));
        ledger.exec(parent);
        ledger.exec_kept(parent, &[]);
        assert_eq!(ledger.unknown(), None);
    }

    #[test]
    fn kept_rows_preserve_order_and_the_final_newline() {
        let contents = b"1: A\n2: B\n3: C\n";
        assert_eq!(
            keep_lock_rows(contents, Some(&[true, false, true][..])),
            b"1: A\n3: C\n"
        );
        assert_eq!(
            keep_lock_rows(b"1: A\n2: B", Some(&[false, true][..])),
            b"2: B"
        );
        assert_eq!(keep_lock_rows(contents, Some(&[false; 3][..])), b"");
        assert_eq!(keep_lock_rows(contents, None), contents);
        assert_eq!(keep_lock_rows(contents, Some(&[true][..])), b"");
    }

    /// `rows` rows of 50 bytes each, as a host's OFD locks print, numbered
    /// from `first`: the part of a capture other tests do not care about.
    fn filler(first: usize, rows: usize) -> String {
        let mut out = String::new();
        for sequence in first..first + rows {
            let base = format!("{sequence}: OFDLCK ADVISORY  WRITE -1 00:2a: 0 EOF\n").len();
            out.push_str(&format!(
                "{sequence}: OFDLCK ADVISORY  WRITE -1 00:2a:{inode:0width$} 0 EOF\n",
                inode = 7000 + sequence,
                width = 50 - base,
            ));
        }
        assert_eq!(out.len(), rows * 50);
        out
    }

    const CHUNK: usize = 64 * 1024;

    /// What the capture keeps of `parts`, each part one read.
    fn kept(parts: &[&str]) -> String {
        let contents = parts.concat();
        let reads = parts.iter().map(|part| part.len()).collect::<Vec<_>>();
        String::from_utf8(locks_capture_without_repeats(
            contents.as_bytes(),
            &reads,
            CHUNK,
        ))
        .expect("the capture stays text")
    }

    /// The guest's own rows, in one read.
    const GUEST: &str = "\
238: OFDLCK ADVISORY  WRITE -1 00:2a:3843038210 0 EOF
239: POSIX  ADVISORY  WRITE 3 00:2a:3843038209 0 EOF
";
    /// The guest's POSIX row printed again by a closing read, renumbered.
    const REPEAT: &str = "243: POSIX  ADVISORY  WRITE 3 00:2a:3843038209 0 EOF\n";
    /// A lock the host added between the reads.
    const ADDED: &str = "241: OFDLCK ADVISORY  WRITE -1 00:2a:3843038208 0 0\n";

    #[test]
    fn the_race_repeats_are_dropped_and_an_added_lock_stays() {
        // The shape the pinned host_locks test caught (reads of 107 and 159
        // bytes): the host added four locks on the guest's CPU, ahead of the
        // guest's rows; the closing read printed the one visible added lock
        // and both guest rows again, renumbered.
        let closing =
            format!("{ADDED}242: OFDLCK ADVISORY  WRITE -1 00:2a:3843038210 0 EOF\n{REPEAT}");
        assert_eq!((GUEST.len(), closing.len()), (107, 159));
        assert_eq!(kept(&[GUEST, &closing]), format!("{GUEST}{ADDED}"));
        // One addition behind the guest's rows: the last row again; or
        // several closing reads, several times.
        assert_eq!(kept(&[GUEST, REPEAT]), GUEST);
        assert_eq!(kept(&[GUEST, REPEAT, REPEAT, REPEAT]), GUEST);
        // An added lock repeated by a later closing read goes too.
        assert_eq!(
            kept(&[GUEST, ADDED, REPEAT, ADDED]),
            format!("{GUEST}{ADDED}")
        );
        // Nothing after the read: nothing to drop.
        assert_eq!(kept(&[GUEST]), GUEST);
        assert_eq!(kept(&[]), "");
    }

    #[test]
    fn a_row_nobody_read_is_kept_although_the_lengths_pass() {
        // Codex's case: a 3000-byte read stops at a guest lock whose host
        // waiters need at least 1096 bytes; they cancel before the next read,
        // which returns the guest's root row alone, 80 bytes. The lengths
        // pass (3000 + 80 < 4096), but the row was never read, so it stays.
        let prefix = filler(1, 60);
        let shrunk = format!("61: POSIX  ADVISORY  WRITE 1 00:2a:{:038} 0 EOF\n", 1002);
        assert_eq!((prefix.len(), shrunk.len()), (3000, 80));
        assert_eq!(kept(&[&prefix, &shrunk]), format!("{prefix}{shrunk}"));
        // DS's case: a 4050-byte read stops at a host record the host then
        // releases, and the next read returns the guest's last POSIX row,
        // about 40 bytes (4050 + 41 < 4096).
        let prefix = filler(1, 81);
        let row = "82: POSIX  ADVISORY  WRITE 1 00:2a:1 0 0\n";
        assert_eq!((prefix.len(), row.len()), (4050, 41));
        assert_eq!(kept(&[&prefix, row]), format!("{prefix}{row}"));
        // A row nobody read beside a repeat: the row stays, the repeat goes.
        let new = "4: FLOCK  ADVISORY  WRITE 1 00:2a:1003 0 EOF\n";
        assert_eq!(kept(&[GUEST, REPEAT, new]), format!("{GUEST}{new}"));
        assert_eq!(kept(&[GUEST, new, REPEAT]), format!("{GUEST}{new}"));
    }

    #[test]
    fn an_identical_row_is_dropped_only_as_a_repeat_after_a_provable_end() {
        // Two identical shared OFD rows exist natively (two descriptions, one
        // range of one file). When the second stopped the first read by not
        // fitting in the page, the reads after it return at least what the
        // page had left, so the lengths keep it though it repeats the first.
        let row = "OFDLCK ADVISORY  READ  -1 00:2a:1009 0 EOF\n";
        let second = format!("82: {row}");
        let first_read = format!("{}81: {row}", filler(1, 80));
        // Widen one filler row so that the first read and the second row
        // together are exactly a page: the second row did not fit.
        let pad = 4096 - first_read.len() - second.len();
        let widened = format!(
            "{}80: OFDLCK ADVISORY  WRITE -1 00:2a:{:0width$} 0 EOF\n81: {row}",
            filler(1, 79),
            1,
            width = 50 + pad - "80: OFDLCK ADVISORY  WRITE -1 00:2a: 0 EOF\n".len(),
        );
        assert_eq!(widened.len() + second.len(), 4096);
        assert_eq!(kept(&[&widened, &second]), format!("{widened}{second}"));
        // Below the page, the same row after the same prefix can only be a
        // repeat past the end, which is what the closing read prints: dropped.
        // Were it genuine, the list changed between the reads (the residual
        // the function documents): the snapshot shows one of the two rows.
        assert!(first_read.len() + second.len() < 4096);
        assert_eq!(kept(&[&first_read, &second]), first_read);
    }

    #[test]
    fn a_repeat_is_its_granted_lock_whatever_its_waiters() {
        let tree = "\
5: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF
5: -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF
5:  -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF
";
        // The tree again, renumbered.
        let repeat = tree.replace("5:", "9:");
        assert_eq!(kept(&[tree, &repeat]), tree);
        // The same granted lock with fewer waiters (one gave up between the
        // reads), or none, or more: still the one lock, so a repeat, and the
        // tree one walk printed is the one kept.
        let fewer = "9: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF\n\
                     9: -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF\n";
        assert_eq!(kept(&[tree, fewer]), tree);
        let root = "9: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF\n";
        assert_eq!(kept(&[tree, root]), tree);
        assert_eq!(kept(&[root, tree]), root);
        // A repeated tree beside a lock nobody read: the tree goes, the new
        // lock stays.
        let other = "10: POSIX  ADVISORY  WRITE 3 00:2a:1005 0 EOF\n";
        assert_eq!(
            kept(&[tree, &format!("{fewer}{other}")]),
            format!("{tree}{other}")
        );
        // A different range, access or owner is another lock: kept.
        for changed in [
            "9: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 9\n",
            "9: POSIX  ADVISORY  READ  3 00:2a:1004 0 EOF\n",
            "9: POSIX  ADVISORY  WRITE 4 00:2a:1004 0 EOF\n",
            "9: FLOCK  ADVISORY  WRITE 3 00:2a:1004 0 EOF\n",
        ] {
            assert_eq!(kept(&[tree, changed]), format!("{tree}{changed}"));
        }
        // A tail that begins with a waiter is not whole records: all kept.
        let orphan = "9: -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF\n";
        assert_eq!(kept(&[tree, orphan]), format!("{tree}{orphan}"));
    }

    #[test]
    fn a_lease_that_started_breaking_is_a_repeat() {
        // A host open of the file starts a break between the reads: the
        // lease prints BREAKING, the access it breaks to, and the breaker
        // queued behind it. It is the same lease.
        let active = "7: LEASE  ACTIVE    WRITE 3 00:2a:1006 0 EOF\n";
        let breaking = "\
11: LEASE  BREAKING  READ  3 00:2a:1006 0 EOF
11: -> LEASE  BREAKER   UNLCK 0 00:2a:1006 0 EOF
";
        assert_eq!(kept(&[active, breaking]), active);
        // Another file's lease is another lease.
        let elsewhere = "11: LEASE  ACTIVE    WRITE 3 00:2a:1007 0 EOF\n";
        assert_eq!(kept(&[active, elsewhere]), format!("{active}{elsewhere}"));
    }

    #[test]
    fn a_guest_root_whose_host_waiters_gave_up_shows_once_through_the_filter() {
        // Codex's round-2 case: read 1 reaches the end with the guest's POSIX
        // root (pid 3) and two host waiters (pid 0, outside the namespace);
        // the waiters give up and the host adds hidden locks ahead of the
        // root, so the closing read prints the root again without them.
        let first = "\
239: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF
239: -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF
239:  -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF
";
        let closing = "243: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF\n";
        let capture = kept(&[first, closing]);
        let rows = lock_rows(capture.as_bytes()).expect("the capture parses");
        let keep = guest_lock_rows(&rows, guest, &[]);
        let shown = String::from_utf8(keep_lock_rows(capture.as_bytes(), Some(keep.as_slice())))
            .expect("the rows stay text");
        assert_eq!(shown, "239: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF\n");
    }

    #[test]
    fn only_a_short_read_below_a_page_can_end_the_capture() {
        let capture = |contents: &str, reads: &[usize], chunk: usize| {
            String::from_utf8(locks_capture_without_repeats(
                contents.as_bytes(),
                reads,
                chunk,
            ))
            .expect("the capture stays text")
        };
        // A read that filled the caller's buffer may have stopped anywhere.
        let contents = format!("{GUEST}{REPEAT}");
        assert_eq!(
            capture(&contents, &[GUEST.len(), REPEAT.len()], GUEST.len()),
            contents
        );
        // A host list over several pages, each read stopping at a page, whose
        // last read reached the end, followed by a repeat of its last row.
        let (one, two) = (filler(1, 81), filler(82, 81));
        let three = format!("{}{GUEST}", filler(163, 70));
        let all = format!("{one}{two}{three}");
        assert_eq!(kept(&[&one, &two, &three, REPEAT]), all);
        assert_eq!(kept(&[&one, &two, &three]), all);
        // A burst of additions too large for the length test, in one closing
        // read with the repeat: all kept.
        let burst = format!("{}{REPEAT}", filler(400, 80));
        assert_eq!(kept(&[GUEST, &burst]), format!("{GUEST}{burst}"));
        // Lengths that disagree with the bytes decide nothing.
        assert_eq!(capture(&contents, &[GUEST.len()], CHUNK), contents);
        // Bytes that are not whole lock rows are never dropped.
        assert_eq!(kept(&[GUEST, "garbage\n"]), format!("{GUEST}garbage\n"));
        let unterminated = REPEAT.trim_end();
        assert_eq!(
            kept(&[GUEST, unterminated]),
            format!("{GUEST}{unterminated}")
        );
    }

    /// A pass whose reads are `parts`.
    fn pass(parts: &[&str]) -> ProcfsPass {
        ProcfsPass {
            contents: parts.concat().into_bytes(),
            reads: parts.iter().map(|part| part.len()).collect(),
        }
    }

    /// `text` with the sequence number of every line moved up by `by`.
    fn renumbered(text: &str, by: usize) -> String {
        text.lines()
            .map(|line| {
                let (sequence, rest) = line.split_once(':').expect("a numbered line");
                let sequence: usize = sequence.parse().expect("a number");
                format!("{}:{rest}\n", sequence + by)
            })
            .collect()
    }

    /// Whether the bytes of `pass` alone say that it stands, given `before`: it
    /// took at most one read.
    fn stands(before: Option<&ProcfsPass>, pass: &ProcfsPass) -> bool {
        locks_pass_standing(before, pass) == PassStanding::Stands
    }

    /// What a pass of several reads is, where `before` came before it: to be
    /// compared with `before`, whose lines are the same as its own or not.
    fn compared(before: &ProcfsPass, same_lines: bool) -> PassStanding<'_> {
        PassStanding::Compare { before, same_lines }
    }

    #[test]
    fn the_first_pass_of_at_most_one_read_stands_alone() {
        assert!(stands(None, &pass(&[])));
        assert!(stands(None, &pass(&[GUEST])));
        assert!(stands(None, &pass(&[REPEAT])));
    }

    /// A pass that follows another is one the capture has reason to doubt:
    /// however few reads it took, it is checked for a row shown twice, and the
    /// bytes alone never say that it stands.
    #[test]
    fn a_pass_of_at_most_one_read_that_follows_another_pass_is_checked() {
        let several = pass(&[GUEST, REPEAT]);
        let one = pass(&[GUEST]);
        for before in [&several, &one] {
            for later in [pass(&[]), pass(&[GUEST]), pass(&[REPEAT])] {
                assert_eq!(
                    locks_pass_standing(Some(before), &later),
                    PassStanding::Checked
                );
                assert!(!stands(Some(before), &later));
            }
        }
    }

    #[test]
    fn a_pass_of_several_reads_is_compared_with_the_pass_before_it() {
        let (one, two) = (filler(1, 81), filler(82, 20));
        let several = pass(&[&one, &two]);
        // The first pass has nothing to be compared with.
        assert_eq!(
            locks_pass_standing(None, &several),
            PassStanding::Unconfirmed
        );
        let same = pass(&[&one, &two]);
        assert_eq!(
            locks_pass_standing(Some(&same), &several),
            compared(&same, true)
        );
        // What the passes say is compared, not where the reads split it.
        let joined = pass(&[&format!("{one}{two}")]);
        assert_eq!(
            locks_pass_standing(Some(&joined), &several),
            compared(&joined, true)
        );
        // One lock fewer, one more, another, or the same locks in another
        // order: the lines differ, and the rows the guest owns decide.
        let (fewer, more, other) = (filler(82, 19), filler(82, 21), filler(83, 20));
        for before in [
            pass(&[&one, &fewer]),
            pass(&[&one, &more]),
            pass(&[&one, &other]),
            pass(&[&two, &one]),
        ] {
            assert_eq!(
                locks_pass_standing(Some(&before), &several),
                compared(&before, false)
            );
        }
    }

    #[test]
    fn passes_say_the_same_whatever_their_sequence_numbers_say() {
        // A lock of another PID namespace, taken between the passes, moves the
        // number of every line after it up by one: the lines are the same.
        let (one, two) = (filler(1, 81), filler(82, 20));
        let later = pass(&[&renumbered(&one, 1), &renumbered(&two, 1)]);
        let earlier = pass(&[&one, &two]);
        assert_eq!(
            locks_pass_standing(Some(&earlier), &later),
            compared(&earlier, true)
        );
        // What follows the number is the line: another range, owner, depth of a
        // waiter or access is another lock, and a waiter that left is a change.
        let tree = "\
5: POSIX  ADVISORY  WRITE 3 00:2a:1004 0 EOF
5: -> POSIX  ADVISORY  WRITE 0 00:2a:1004 0 EOF
";
        let before = pass(&[&one, tree]);
        for changed in [
            tree.replace(" 0 EOF", " 0 9"),
            tree.replace("WRITE 3", "WRITE 4"),
            tree.replace("5: -> POSIX", "5:  -> POSIX"),
            tree.replace("-> POSIX  ADVISORY  WRITE 0", "-> POSIX  ADVISORY  READ  0"),
            tree.lines().next().expect("a root").to_owned() + "\n",
        ] {
            let after = pass(&[&one, &changed]);
            assert_eq!(
                locks_pass_standing(Some(&before), &after),
                compared(&before, false),
                "{changed}"
            );
        }
    }

    #[test]
    fn bytes_that_are_not_lock_lines_say_the_same_only_when_identical() {
        let garbage = pass(&["garbage\n", "more\n"]);
        let identical = pass(&["garbage\n", "more\n"]);
        assert_eq!(
            locks_pass_standing(Some(&identical), &garbage),
            compared(&identical, true)
        );
        let other = pass(&["garbage\n", "other\n"]);
        assert_eq!(
            locks_pass_standing(Some(&other), &garbage),
            compared(&other, false)
        );
        // Numbered lines are compared without their numbers, but a pass that is
        // not whole lines (here, without its last newline) has its bytes compared.
        let numbered = pass(&["1: A\n", "2: B\n"]);
        let renumbered_whole = pass(&["7: A\n", "8: B\n"]);
        assert_eq!(
            locks_pass_standing(Some(&renumbered_whole), &numbered),
            compared(&renumbered_whole, true)
        );
        let unterminated = pass(&["1: A\n", "2: B"]);
        let renumbered_cut = pass(&["7: A\n", "8: B"]);
        assert_eq!(
            locks_pass_standing(Some(&renumbered_cut), &unterminated),
            compared(&renumbered_cut, false)
        );
        let same_cut = pass(&["1: A\n", "2: B"]);
        assert_eq!(
            locks_pass_standing(Some(&same_cut), &unterminated),
            compared(&same_cut, true)
        );
    }

    /// A row the guest is shown twice is a record that a read printed again:
    /// the walk of the next read restarted one record early, because a lock
    /// had been taken ahead of where the last one stopped.
    #[test]
    fn a_record_a_read_printed_again_is_a_row_shown_twice() {
        let rows = "\
1: POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF
2: POSIX  ADVISORY  WRITE 1 00:2a:1001 0 EOF
";
        let lines = guest_lines(rows.as_bytes(), &[true, true]).expect("whole rows");
        assert!(!repeats_a_row(&lines));
        assert!(!repeats_a_row(&[]));
        // The last record again, under the number after it.
        let again = format!("{rows}3: POSIX  ADVISORY  WRITE 1 00:2a:1001 0 EOF\n");
        let lines = guest_lines(again.as_bytes(), &[true, true, true]).expect("whole rows");
        assert!(repeats_a_row(&lines));
        // A block of two records printed again is no adjacent pair.
        let block = format!("{rows}3: POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF\n");
        let lines = guest_lines(block.as_bytes(), &[true, true, true]).expect("whole rows");
        assert!(repeats_a_row(&lines));
        // Only the guest's rows count: another process's record, printed again
        // or alike, is dropped afterwards and is not looked at.
        let lines = guest_lines(again.as_bytes(), &[true, true, false]).expect("whole rows");
        assert!(!repeats_a_row(&lines));
        // A lock and the waiter behind it are two lines, not one.
        let waiting = "\
1: POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF
1: -> POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF
";
        let lines = guest_lines(waiting.as_bytes(), &[true, true]).expect("whole rows");
        assert!(!repeats_a_row(&lines));
    }

    /// `lock_rows` makes one row of each line of a capture, a waiter's too, and
    /// `guest_lock_rows` decides each, so the decision made for a capture has
    /// the one flag for each line that `guest_lines` needs from it.
    #[test]
    fn the_decision_made_for_a_capture_has_a_flag_for_each_of_its_lines() {
        let contents = "\
1: POSIX  ADVISORY  WRITE 7 00:2a:1000 0 EOF
1: -> POSIX  ADVISORY  WRITE 8 00:2a:1000 0 EOF
2: POSIX  ADVISORY  WRITE 9 00:2a:1001 0 EOF
3: OFDLCK ADVISORY  WRITE -1 00:2a:2000 0 EOF
";
        let rows = lock_rows(contents.as_bytes()).expect("whole rows");
        assert_eq!(rows.len(), contents.lines().count());
        let kept = guest_lock_rows(&rows, |owner| owner == 7 || owner == 8, &[]);
        assert_eq!(kept, [true, true, false, false]);
        assert_eq!(
            guest_lines(contents.as_bytes(), &kept),
            Some(vec![
                " POSIX  ADVISORY  WRITE 7 00:2a:1000 0 EOF\n".to_owned(),
                " -> POSIX  ADVISORY  WRITE 8 00:2a:1000 0 EOF\n".to_owned(),
            ])
        );
    }

    #[test]
    fn the_guests_lines_are_the_rows_kept_without_their_numbers() {
        let rows = "\
1: POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF
2: OFDLCK ADVISORY  WRITE -1 00:2a:2000 0 EOF
3: POSIX  ADVISORY  WRITE 1 00:2a:1001 0 EOF
3: -> POSIX  ADVISORY  WRITE 7 00:2a:1001 0 EOF
";
        let kept = [true, false, true, true];
        assert_eq!(
            guest_lines(rows.as_bytes(), &kept),
            Some(vec![
                " POSIX  ADVISORY  WRITE 1 00:2a:1000 0 EOF\n".to_owned(),
                " POSIX  ADVISORY  WRITE 1 00:2a:1001 0 EOF\n".to_owned(),
                " -> POSIX  ADVISORY  WRITE 7 00:2a:1001 0 EOF\n".to_owned(),
            ])
        );
        // The numbers count every lock, so they do not enter a row's line.
        assert_eq!(
            guest_lines(renumbered(rows, 40).as_bytes(), &kept),
            guest_lines(rows.as_bytes(), &kept)
        );
        // No rows, no flags: nothing is the guest's.
        assert_eq!(guest_lines(b"", &[]), Some(Vec::new()));
        // One flag for each line, and whole lock lines, or no answer.
        assert_eq!(guest_lines(rows.as_bytes(), &kept[..3]), None);
        assert_eq!(guest_lines(b"garbage\n", &[true]), None);
        assert_eq!(guest_lines(b"1: A\n2: B", &[true, true]), None);
    }

    #[test]
    fn a_refused_read_names_the_file_and_the_passes() {
        // A refusal about this file begins `/proc/locks: ` (docs/ERROR_CATALOG.md).
        let text = unsettled_locks_refusal(8);
        assert!(text.starts_with("/proc/locks: "), "{text}");
        assert!(text.contains("in 8 passes"), "{text}");
        // A refused capture need not have taken several reads in every pass: a list that
        // shrinks to one read after two passes is refused after eight, so the text says
        // only what holds of every such capture.
        assert!(
            text.contains("in 8 passes over it, none showed the guest the same rows of its own"),
            "{text}"
        );
        let text = unrewindable_locks_refusal(3);
        assert!(text.starts_with("/proc/locks: "), "{text}");
        assert!(text.contains("cannot seek back to offset 0"), "{text}");
        assert!(text.contains("after pass 3"), "{text}");
        let text = undecidable_locks_refusal(2, "its rows do not parse as lock lines");
        assert!(text.starts_with("/proc/locks: "), "{text}");
        assert!(text.contains("pass 2"), "{text}");
        assert!(
            text.contains("its rows do not parse as lock lines"),
            "{text}"
        );
    }

    /// The changelog, the refusal's text and the catalog all say eight.
    #[test]
    fn a_capture_takes_at_most_eight_passes() {
        assert_eq!(LOCKS_CAPTURE_PASSES, 8);
    }

    fn flock_held(access: &str) -> HeldLock {
        held_locks_in_fdinfo(
            format!("lock:\t1: FLOCK  ADVISORY  {access} 3 00:18:7 0 EOF\n").as_bytes(),
        )
        .remove(0)
    }

    /// The ledger names the guest process that took each lock where a call
    /// proved it took it (`note_locks_taken`'s `taken`), which a rendered
    /// lock line shows: an OFD lock as -1 whoever took it; any other lock as
    /// its taker while the reader's namespace lists it, else 0, as Linux shows
    /// a taker it cannot see; a lock the description already held when first
    /// read as 0. A repeated request keeps the first taker; a conversion is a
    /// new lock, its caller's; an unlock forgets the taker, and so does the
    /// description's last close.
    #[test]
    fn a_lock_line_names_the_process_that_took_the_lock() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        // Received or inherited already locked: no taker.
        ledger.note_locks(parent, description(0), vec![flock_held("READ")], 1);
        assert_eq!(
            ledger.owners(description(0), &[flock_held("READ")], &listed_all),
            [0]
        );
        ledger.note_locks_taken(
            child,
            description(1),
            vec![flock_held("READ"), lock("5")],
            vec![flock_held("READ")],
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(
                description(1),
                &[flock_held("READ"), lock("5")],
                &listed_all
            ),
            [4, -1]
        );
        // The same lock asked for again by another process keeps its taker:
        // the call took nothing new.
        ledger.note_locks_taken(
            parent,
            description(1),
            vec![flock_held("READ"), lock("5")],
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(1), &[flock_held("READ")], &listed_all),
            [4]
        );
        // A conversion is a new lock, the converting process's.
        ledger.note_locks_taken(
            parent,
            description(1),
            vec![flock_held("WRITE")],
            vec![flock_held("WRITE")],
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(1), &[flock_held("WRITE")], &listed_all),
            [3]
        );
        // A taker the namespace no longer lists (it exited and was reaped).
        assert_eq!(
            ledger.owners(description(1), &[flock_held("WRITE")], &|process| process
                != parent),
            [0]
        );
        // An unlock forgets the taker: taken again, it is the new caller's.
        ledger.note_locks_taken(
            parent,
            description(1),
            Vec::new(),
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        ledger.note_locks_taken(
            child,
            description(1),
            vec![flock_held("WRITE")],
            vec![flock_held("WRITE")],
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(1), &[flock_held("WRITE")], &listed_all),
            [4]
        );
        // The last close forgets the description, and its takers with it.
        ledger.release(parent, description(1), 0);
        ledger.release(child, description(1), 0);
        ledger.note_locks(child, description(1), vec![flock_held("WRITE")], 1);
        assert_eq!(
            ledger.owners(description(1), &[flock_held("WRITE")], &listed_all),
            [0]
        );
    }

    /// A description the ledger first sees through a call that took nothing
    /// (an inherited standard input already holding a host's flock, through
    /// the guest's first OFD unlock) names no taker for the lock it held:
    /// its line shows 0 and `/proc/locks` leaves its row out, as Linux does
    /// for a taker outside the reader's PID namespace.
    #[test]
    fn a_lock_held_before_the_first_call_names_no_taker() {
        let guest = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            guest,
            description(0),
            vec![flock_held("WRITE")],
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(0), &[flock_held("WRITE")], &listed_all),
            [0]
        );
        assert!(ledger.rendered_rows(&listed_all).is_empty());
    }

    /// A lease, as `syscalls::files::held_locks_of_status` spells one (an
    /// fdinfo's lease line is not a description's lock for the kernel
    /// snapshot's filter, so `held_locks_in_fdinfo` keeps none).
    fn lease_held(access: &str) -> HeldLock {
        HeldLock {
            class: "LEASE".to_owned(),
            mode: "ACTIVE".to_owned(),
            access: access.to_owned(),
            object: "00:18:7".to_owned(),
            start: "0".to_owned(),
            end: "EOF".to_owned(),
        }
    }

    /// A lease another call changed in place (`F_SETLEASE` of another type
    /// through the same description) keeps its taker, as Linux changes the
    /// type of the existing lease (`lease_modify`); released and taken
    /// again, it is the new caller's.
    #[test]
    fn a_changed_lease_keeps_its_taker() {
        let [first, second] = [3, 4].map(DetPid::from_raw);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            first,
            description(0),
            vec![lease_held("READ")],
            vec![lease_held("READ")],
            2,
            LedgerIdentity::Own,
        );
        ledger.note_locks_taken(
            second,
            description(0),
            vec![lease_held("WRITE")],
            Vec::new(),
            2,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(0), &[lease_held("WRITE")], &listed_all),
            [3]
        );
        ledger.note_locks_taken(
            second,
            description(0),
            Vec::new(),
            Vec::new(),
            2,
            LedgerIdentity::Own,
        );
        ledger.note_locks_taken(
            second,
            description(0),
            vec![lease_held("READ")],
            vec![lease_held("READ")],
            2,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(0), &[lease_held("READ")], &listed_all),
            [4]
        );
    }

    /// The `/proc/locks` rows Detcore renders from the ledger: one row per
    /// lock of each referenced description, as Linux lists each lock object,
    /// an OFD lock with owner -1, a flock with its taker, and no row for a
    /// lock whose owner the namespace cannot see (a taker gone, or none
    /// known), as `locks_show` leaves out a row whose owner translates to 0.
    /// Two descriptions holding identical shared locks (two opens of one
    /// file) are two rows; one description however many slots name it is
    /// one; a description recorded on reception as one of its own, which may be a second
    /// identity of another, shares the row of an identical lock. A
    /// description no table references any more shows nothing.
    #[test]
    fn rendered_rows_are_the_referenced_locks_with_their_owners() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            parent,
            description(0),
            vec![lock("0"), flock_held("WRITE")],
            vec![flock_held("WRITE")],
            2,
            LedgerIdentity::Own,
        );
        // An identical shared lock of an independent description: its own
        // row.
        ledger.note_locks_taken(
            child,
            description(1),
            vec![lock("0")],
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        // A flock the description held already when first read: no owner.
        ledger.note_locks(parent, description(2), vec![flock_held("READ")], 1);
        // A description recorded on reception as one of its own, holding the same lock as
        // description 0: one row with it.
        ledger.note_second_identity_locks(child, description(3), vec![lock("0")], 1);
        assert_eq!(
            ledger.rendered_rows(&listed_all),
            [(lock("0"), -1), (flock_held("WRITE"), 3), (lock("0"), -1)]
        );
        // Its taker gone, the flock's row goes; the OFD locks' stay.
        assert_eq!(
            ledger.rendered_rows(&|process| process != parent),
            [(lock("0"), -1), (lock("0"), -1)]
        );
        // Closed everywhere, nothing.
        ledger.release(parent, description(0), 0);
        ledger.release(child, description(1), 0);
        ledger.release(parent, description(2), 0);
        ledger.release(child, description(3), 0);
        assert!(ledger.rendered_rows(&listed_all).is_empty());
    }

    /// The alias group of the container's standard streams `0` and `1`, which
    /// `kcmp(KCMP_FILE)` said are one open file description, as the caller's
    /// table names `members` of them, one slot each.
    fn streams(members: &[u64]) -> LedgerIdentity {
        LedgerIdentity::StandardStreams {
            group: description(0),
            members: members
                .iter()
                .map(|member| (description(*member), 1))
                .collect(),
        }
    }

    /// Two standard streams that are one open file description
    /// (`<>file >&0`): the one lock taken through either is one row, as Linux
    /// lists the one lock once, and an unlock through either leaves none, also
    /// after an exec that keeps both streams.
    #[test]
    fn standard_streams_that_are_one_description_share_a_row() {
        let process = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        let both = || streams(&[0, 1]);
        ledger.note_locks_taken(
            process,
            description(0),
            vec![lock("0")],
            Vec::new(),
            1,
            both(),
        );
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
        ledger.note_locks_taken(
            process,
            description(1),
            vec![lock("0")],
            Vec::new(),
            1,
            both(),
        );
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
        ledger.note_locks_taken(process, description(1), Vec::new(), Vec::new(), 1, both());
        assert!(ledger.rendered_rows(&listed_all).is_empty());
        ledger.note_locks_taken(
            process,
            description(0),
            vec![lock("0")],
            Vec::new(),
            1,
            both(),
        );
        ledger.exec(process);
        ledger.exec_kept(process, &[(description(0), 1), (description(1), 1)]);
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
        ledger.note_locks_taken(process, description(1), Vec::new(), Vec::new(), 1, both());
        assert!(ledger.rendered_rows(&listed_all).is_empty());
    }

    /// Standard input and output are one description and hold a lock taken
    /// through standard input; after a fork the parent closes standard output
    /// and the child standard input, so each identity is left in one table
    /// only. The parent's unlock through standard input releases the one
    /// lock, so no table shows it any more, as on Linux.
    #[test]
    fn an_unlock_through_one_alias_releases_the_lock_in_every_table() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            parent,
            description(0),
            vec![lock("0")],
            Vec::new(),
            1,
            streams(&[0, 1]),
        );
        ledger.fork(parent, child, false);
        ledger.release(parent, description(1), 0);
        ledger.release(child, description(0), 0);
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
        ledger.note_locks_taken(
            parent,
            description(0),
            Vec::new(),
            Vec::new(),
            1,
            streams(&[0]),
        );
        assert!(ledger.rendered_rows(&listed_all).is_empty());
    }

    /// Standard input and output are one description and hold a lock taken
    /// through standard input. The process sends standard input over
    /// `SCM_RIGHTS` and closes it, so only the copy in flight holds that
    /// identity, then unlocks through standard output. The copy in flight
    /// takes the unlock too, as the one description it is, so no row is left
    /// while it is in flight, nor after its receipt, as on Linux (Claude's
    /// narrow check of K8-h reb6, finding 2: before, the copy kept the lock,
    /// and its row stayed until the receipt).
    #[test]
    fn an_unlock_through_one_alias_reaches_an_identity_only_a_copy_in_flight_holds() {
        let process = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            process,
            description(0),
            vec![lock("0")],
            Vec::new(),
            1,
            streams(&[0, 1]),
        );
        ledger
            .placeholder_copies(PlaceholderCopies::Sending(vec![description(0)]))
            .unwrap();
        ledger.release(process, description(0), 0);
        assert_eq!(
            ledger.rendered_rows(&listed_all),
            [(lock("0"), -1)],
            "the one lock, held through standard output and the copy in flight"
        );
        ledger.note_locks_taken(
            process,
            description(1),
            Vec::new(),
            Vec::new(),
            1,
            streams(&[1]),
        );
        assert!(
            ledger.rendered_rows(&listed_all).is_empty(),
            "the unlock reached the identity only the copy in flight holds"
        );
        ledger.note_locks(process, description(0), Vec::new(), 1);
        ledger
            .placeholder_copies(PlaceholderCopies::Received(description(0)))
            .unwrap();
        assert!(
            ledger.rendered_rows(&listed_all).is_empty(),
            "after the receipt"
        );
    }

    /// Two standard streams that are independent opens of one file
    /// (`kcmp(KCMP_FILE)` said they are two descriptions, so neither is in an
    /// alias group), each holding the same shared OFD lock: two rows, as
    /// Linux lists each lock object, and an unlock through one leaves the
    /// other's row.
    #[test]
    fn standard_streams_of_their_own_keep_a_row_each() {
        let process = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        for stream in [0, 1] {
            ledger.note_locks_taken(
                process,
                description(stream),
                vec![lock("0")],
                Vec::new(),
                1,
                LedgerIdentity::Own,
            );
        }
        assert_eq!(
            ledger.rendered_rows(&listed_all),
            [(lock("0"), -1), (lock("0"), -1)]
        );
        ledger.note_locks_taken(
            process,
            description(1),
            Vec::new(),
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
    }

    /// A process that receives its own locked description over `SCM_RIGHTS`
    /// holds it under two identities where Detcore could not join the second
    /// to the first on reception:
    /// the one lock is one row, and stays one through an exec that keeps both
    /// descriptors, which keeps the second identity's mark with it.
    #[test]
    fn a_second_identity_keeps_sharing_its_row_across_an_exec() {
        let process = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        ledger.note_locks_taken(
            process,
            description(0),
            vec![lock("0")],
            Vec::new(),
            1,
            LedgerIdentity::Own,
        );
        ledger.note_second_identity_locks(process, description(1), vec![lock("0")], 1);
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
        ledger.exec(process);
        ledger.exec_kept(process, &[(description(0), 1), (description(1), 1)]);
        assert_eq!(ledger.rendered_rows(&listed_all), [(lock("0"), -1)]);
    }

    /// A lock a call of the process took keeps its taker through an exec
    /// that keeps the description, as Linux keeps a lock's `fl_pid` (the
    /// taker's tgid, which an exec does not change): its line still names the
    /// process, and `/proc/locks` still shows its row.
    #[test]
    fn a_lock_keeps_its_taker_across_an_exec() {
        let process = DetPid::from_raw(3);
        let listed_all = |_: DetPid| true;
        let mut ledger = LockLedger::default();
        let held = flock_held("WRITE");
        ledger.note_locks_taken(
            process,
            description(0),
            vec![held.clone()],
            vec![held.clone()],
            1,
            LedgerIdentity::Own,
        );
        assert_eq!(
            ledger.owners(description(0), std::slice::from_ref(&held), &listed_all),
            [3]
        );
        ledger.exec(process);
        ledger.exec_kept(process, &[(description(0), 1)]);
        assert_eq!(
            ledger.owners(description(0), std::slice::from_ref(&held), &listed_all),
            [3]
        );
        assert_eq!(ledger.rendered_rows(&listed_all), [(held, 3)]);
    }

    // The flock model (the kvm lane's slice SP2).

    const INODE: FlockInodeKey = FlockInodeKey {
        dev: 0x2a,
        ino: 1001,
    };

    fn flock_request(
        open_file: OpenFileId,
        mode: Option<FlockMode>,
        nonblocking: bool,
    ) -> FlockRequest {
        FlockRequest {
            inode: INODE,
            object: "00:2a:1001".to_owned(),
            open_file,
            slots: 1,
            mode,
            nonblocking,
            mapped: false,
            host_fallback: true,
        }
    }

    /// The model's rows: access, owner, depth.
    fn flock_rows_of(ledger: &LockLedger) -> Vec<(String, i64, u32)> {
        ledger
            .flock_rows(&|_| true)
            .into_iter()
            .map(|(lock, owner, depth)| (lock.access, owner, depth))
            .collect()
    }

    fn row(access: &str, owner: i64, depth: u32) -> (String, i64, u32) {
        (access.to_owned(), owner, depth)
    }

    const SH: Option<FlockMode> = Some(FlockMode::Shared);
    const EX: Option<FlockMode> = Some(FlockMode::Exclusive);
    const UN: Option<FlockMode> = None;

    fn granted() -> FlockOutcome {
        FlockOutcome::Granted {
            lagging: Vec::new(),
        }
    }

    /// A poll of a call still blocked, or blocked again without waking
    /// another request.
    const WAITING: FlockPoll = FlockPoll::Waiting {
        dropped: false,
        woke: false,
    };

    /// A poll whose retry took the lock, naming `lagging`.
    fn granted_poll(lagging: &[DetPid]) -> FlockPoll {
        FlockPoll::Granted {
            lagging: lagging.to_vec(),
        }
    }

    /// A process with a thread whose descriptor table is its own
    /// (`LockLedger::mark_private_tables`) may drop a description's last
    /// reference where the ledger cannot see it. So an inode on which a
    /// description its tables reference holds or waits for a lock leaves the
    /// model at once: a waiter takes the host path, and a fresh request is the
    /// kernel's, which knows whether the lock is still held, where the model
    /// would answer from a reference that may be gone (Codex review of slice
    /// SP2: after every real reference closed, a fresh opener got
    /// EWOULDBLOCK).
    #[test]
    fn a_private_table_makes_its_locks_inodes_the_kernels() {
        let [parent, waiter, opener] = [3, 4, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        assert_eq!(
            ledger.flock(parent, parent, flock_request(description(0), EX, false)),
            granted()
        );
        assert_eq!(
            ledger.flock(waiter, waiter, flock_request(description(1), EX, false)),
            FlockOutcome::Queued { dropped: false }
        );
        ledger.mark_private_tables(parent);
        assert_eq!(ledger.flock_poll(waiter), FlockPoll::HostDecided);
        assert_eq!(
            ledger.flock(opener, opener, flock_request(description(2), EX, true)),
            FlockOutcome::HostDecided
        );
        assert!(flock_rows_of(&ledger).is_empty());
    }

    /// The same where no host lock can decide the file (KVM), refused by name;
    /// and a caller with a private table is never answered from the model.
    #[test]
    fn a_private_table_refuses_its_locks_inodes_without_a_host_lock() {
        let [parent, opener] = [3, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        let request = |open_file, mode| FlockRequest {
            host_fallback: false,
            ..flock_request(open_file, mode, true)
        };
        assert_eq!(
            ledger.flock(parent, parent, request(description(0), EX)),
            granted()
        );
        ledger.mark_private_tables(parent);
        assert_eq!(
            ledger.flock(opener, opener, request(description(2), EX)),
            FlockOutcome::Refused(FLOCK_PRIVATE_TABLE_REFUSAL.to_owned())
        );
        let mut ledger = LockLedger::default();
        ledger.mark_private_tables(parent);
        assert_eq!(
            ledger.flock(parent, parent, request(description(0), SH)),
            FlockOutcome::Refused(FLOCK_PRIVATE_TABLE_REFUSAL.to_owned())
        );
    }

    /// A lock whose description a private-table process's tables reference,
    /// whichever process took it, answers no conflicting request from the
    /// model; a request it cannot conflict with is the model's as before.
    #[test]
    fn a_conflict_with_a_description_a_private_table_references_is_the_kernels() {
        let [holder, private, opener] = [3, 6, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        assert_eq!(
            ledger.flock(holder, holder, flock_request(description(0), SH, false)),
            granted()
        );
        ledger.mark_private_tables(private);
        ledger.follow(private, description(0), 1);
        assert_eq!(
            ledger.flock(opener, opener, flock_request(description(2), SH, true)),
            granted()
        );
        assert_eq!(
            ledger.flock(opener, opener, flock_request(description(3), EX, true)),
            FlockOutcome::HostDecided
        );
    }

    /// `flock_lock_inode`: a description never conflicts with itself, the
    /// same mode again changes nothing, and an exclusive lock conflicts with
    /// any other description's lock; `LOCK_NB` fails with `EWOULDBLOCK`.
    #[test]
    fn flock_conflicts_between_descriptions_only() {
        let [a, b] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        assert_eq!(
            ledger.flock(a, a, flock_request(description(0), SH, false)),
            granted()
        );
        assert_eq!(
            ledger.flock(b, b, flock_request(description(1), SH, false)),
            granted()
        );
        assert_eq!(
            ledger.flock(b, b, flock_request(description(2), EX, true)),
            FlockOutcome::WouldBlock { dropped: false }
        );
        // The same mode again: nothing changes, the taker stays.
        assert_eq!(
            ledger.flock(b, b, flock_request(description(0), SH, false)),
            granted()
        );
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 3, 0), row("READ", 4, 0)]
        );
        // A conversion of the only holder succeeds.
        ledger.flock(b, b, flock_request(description(1), UN, false));
        assert_eq!(
            ledger.flock(a, a, flock_request(description(0), EX, true)),
            granted()
        );
        assert_eq!(flock_rows_of(&ledger), [row("WRITE", 3, 0)]);
    }

    /// A conversion deletes the held lock before it looks for a conflict
    /// (`flock_lock_inode`), so a contended `LOCK_NB` conversion leaves the
    /// description holding nothing, and a contended blocking one waits holding
    /// nothing.
    #[test]
    fn a_contended_conversion_drops_the_held_lock_first() {
        let [a, b] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(a, a, flock_request(description(0), SH, false));
        ledger.flock(b, b, flock_request(description(1), SH, false));
        assert_eq!(
            ledger.flock(b, b, flock_request(description(1), EX, true)),
            FlockOutcome::WouldBlock { dropped: true }
        );
        assert_eq!(flock_rows_of(&ledger), [row("READ", 3, 0)]);
        ledger.flock(b, b, flock_request(description(1), SH, false));
        assert_eq!(
            ledger.flock(b, b, flock_request(description(1), EX, false)),
            FlockOutcome::Queued { dropped: true }
        );
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 3, 0), row("WRITE", 4, 1)]
        );
        assert_eq!(ledger.flock_poll(b), WAITING);
        ledger.flock(a, a, flock_request(description(0), UN, false));
        assert_eq!(ledger.flock_poll(b), granted_poll(&[]));
        assert_eq!(flock_rows_of(&ledger), [row("WRITE", 4, 0)]);
    }

    /// A release grants nothing: it wakes the requests blocked directly under
    /// the lock (`__locks_wake_up_blocks`), each of which retries in its own
    /// call's turn, taking the lock where nothing conflicts, with the requests
    /// blocked under it following onto the lock (`locks_move_blocks`). A
    /// request blocked under another stays blocked, and a woken request shows
    /// in no row until its retry, as Linux's `/proc/locks` walks only the
    /// trees under granted locks.
    #[test]
    fn a_release_wakes_its_waiters_to_retry_in_their_own_turns() {
        let [h, w1, w2, w3, w4] = [3, 4, 5, 6, 7].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(h, h, flock_request(description(0), EX, false));
        for (waiter, sequence, mode) in [(w1, 1, SH), (w2, 2, EX), (w3, 3, SH), (w4, 4, EX)] {
            assert_eq!(
                ledger.flock(
                    waiter,
                    waiter,
                    flock_request(description(sequence), mode, false)
                ),
                FlockOutcome::Queued { dropped: false }
            );
        }
        // Linux's tree: w1 and w3 under the holder, w2 under w1, w4 under w2.
        assert_eq!(
            flock_rows_of(&ledger),
            [
                row("WRITE", 3, 0),
                row("READ", 4, 1),
                row("WRITE", 5, 2),
                row("WRITE", 7, 3),
                row("READ", 6, 1),
            ]
        );
        ledger.flock(h, h, flock_request(description(0), UN, false));
        // Woken, w1 and w3 are on no list until they retry, w2 and w4 with
        // them under w1: no row.
        assert!(flock_rows_of(&ledger).is_empty());
        assert_eq!(ledger.flock_poll(w2), WAITING);
        assert_eq!(ledger.flock_poll(w3), granted_poll(&[]));
        assert_eq!(flock_rows_of(&ledger), [row("READ", 6, 0)]);
        assert_eq!(ledger.flock_poll(w1), granted_poll(&[]));
        assert_eq!(
            flock_rows_of(&ledger),
            [
                row("READ", 6, 0),
                row("READ", 4, 0),
                row("WRITE", 5, 1),
                row("WRITE", 7, 2),
            ]
        );
        assert_eq!(ledger.flock_poll(w4), WAITING);
        // w3's release wakes nothing; w1's wakes w2, whose retry takes the
        // lock, w4 following it.
        ledger.flock(w3, w3, flock_request(description(3), UN, false));
        assert_eq!(ledger.flock_poll(w2), WAITING);
        ledger.flock(w1, w1, flock_request(description(1), UN, false));
        assert_eq!(ledger.flock_poll(w4), WAITING);
        assert_eq!(ledger.flock_poll(w2), granted_poll(&[]));
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 5, 0), row("WRITE", 7, 1)]
        );
    }

    /// The Claude review's upgrade case: A and B hold `LOCK_SH`, X waits for
    /// `LOCK_EX` under A's lock, and A converts with a blocking `LOCK_EX`.
    /// The conversion deletes A's lock, which wakes X, and blocks A's request
    /// under B's lock; X's retry finds B's lock and blocks under A's request,
    /// which conflicts with it (`__locks_insert_block`). B's release then
    /// wakes A's request alone: A takes the lock and X follows it, as natively.
    /// Had X not retried before B's release, both retry, and the first to run
    /// takes the lock: the order of their turns decides, as Linux's scheduler
    /// decides it.
    #[test]
    fn a_blocking_upgrade_blocks_ahead_of_the_waiter_its_conversion_woke() {
        let [a, b, x] = [3, 4, 5].map(DetPid::from_raw);
        let setup = || {
            let mut ledger = LockLedger::default();
            ledger.flock(a, a, flock_request(description(0), SH, false));
            ledger.flock(b, b, flock_request(description(1), SH, false));
            assert_eq!(
                ledger.flock(x, x, flock_request(description(2), EX, false)),
                FlockOutcome::Queued { dropped: false }
            );
            assert_eq!(
                ledger.flock(a, a, flock_request(description(0), EX, false)),
                FlockOutcome::Queued { dropped: true }
            );
            ledger
        };
        let mut ledger = setup();
        assert_eq!(ledger.flock_poll(x), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 4, 0), row("WRITE", 3, 1), row("WRITE", 5, 2)]
        );
        ledger.flock(b, b, flock_request(description(1), UN, false));
        assert_eq!(ledger.flock_poll(x), WAITING);
        assert_eq!(ledger.flock_poll(a), granted_poll(&[]));
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 3, 0), row("WRITE", 5, 1)]
        );
        // X's retry comes after B's release: whichever turn comes first wins.
        let mut ledger = setup();
        ledger.flock(b, b, flock_request(description(1), UN, false));
        assert_eq!(ledger.flock_poll(x), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(a), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 5, 0), row("WRITE", 3, 1)]
        );
    }

    /// The Claude review's interrupted-waiter case: G holds `LOCK_EX`; X
    /// (`LOCK_SH`) waits under G, V (`LOCK_EX`) under X, and Y (`LOCK_SH`)
    /// under G after X, which it does not conflict with. A signal ends X's
    /// wait, which wakes V (`locks_delete_block`); V's retry blocks under Y.
    /// G's release wakes Y alone, which takes the lock before V, as natively.
    #[test]
    fn a_cancelled_waiter_wakes_the_requests_blocked_under_it() {
        let [g, x, v, y] = [3, 4, 5, 6].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(g, g, flock_request(description(0), EX, false));
        for (waiter, sequence, mode) in [(x, 1, SH), (v, 2, EX), (y, 3, SH)] {
            ledger.flock(
                waiter,
                waiter,
                flock_request(description(sequence), mode, false),
            );
        }
        assert_eq!(
            flock_rows_of(&ledger),
            [
                row("WRITE", 3, 0),
                row("READ", 4, 1),
                row("WRITE", 5, 2),
                row("READ", 6, 1),
            ]
        );
        ledger.flock_cancel(x);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 3, 0), row("READ", 6, 1)]
        );
        assert_eq!(ledger.flock_poll(v), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 3, 0), row("READ", 6, 1), row("WRITE", 5, 2)]
        );
        ledger.flock(g, g, flock_request(description(0), UN, false));
        assert_eq!(ledger.flock_poll(v), WAITING);
        assert_eq!(ledger.flock_poll(y), granted_poll(&[]));
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 6, 0), row("WRITE", 5, 1)]
        );
        ledger.flock(y, y, flock_request(description(3), UN, false));
        assert_eq!(ledger.flock_poll(v), granted_poll(&[]));
    }

    /// The Claude review's conversion case: threads T2 and T1 of one process
    /// share description d and wait for `LOCK_EX` and `LOCK_SH` behind y's
    /// lock, with W0 (`LOCK_SH`, its own description) queued between them,
    /// under T2's request. y's release wakes T2 and T1. Where T2 retries first
    /// it takes `LOCK_EX`, W0 following it, and T1's retry converts d's lock to
    /// `LOCK_SH`, which deletes the exclusive lock and wakes W0, whose retry
    /// then takes `LOCK_SH`. Where T1 retries first, T2's conversion leaves W0
    /// blocked under d's `LOCK_EX`. Either way a state Linux reaches.
    #[test]
    fn a_retry_that_converts_its_descriptions_lock_wakes_that_locks_waiters() {
        let [holder, process] = [3, 4].map(DetPid::from_raw);
        let [t2, w0, t1] = [40, 41, 42].map(DetTid::from_raw);
        let d = description(1);
        let setup = || {
            let mut ledger = LockLedger::default();
            ledger.flock(holder, holder, flock_request(description(0), EX, false));
            ledger.flock(process, t2, flock_request(d, EX, false));
            ledger.flock(process, w0, flock_request(description(2), SH, false));
            ledger.flock(process, t1, flock_request(d, SH, false));
            assert_eq!(
                flock_rows_of(&ledger),
                [
                    row("WRITE", 3, 0),
                    row("WRITE", 4, 1),
                    row("READ", 4, 2),
                    row("READ", 4, 1),
                ]
            );
            ledger.flock(holder, holder, flock_request(description(0), UN, false));
            ledger
        };
        let mut ledger = setup();
        assert_eq!(ledger.flock_poll(t2), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(t1), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(w0), granted_poll(&[]));
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 4, 0), row("READ", 4, 0)]
        );
        assert_eq!(
            ledger.flock(holder, holder, flock_request(description(3), SH, true)),
            granted()
        );
        let mut ledger = setup();
        assert_eq!(ledger.flock_poll(t1), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(t2), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(w0), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 4, 0), row("READ", 4, 1)]
        );
        assert_eq!(
            ledger.flock(holder, holder, flock_request(description(3), SH, true)),
            FlockOutcome::WouldBlock { dropped: false }
        );
    }

    /// A woken request whose retry finds its description holding the other
    /// mode deletes that lock before it blocks again, as a conversion does:
    /// the poll says so while the host keeps the description, so that the
    /// caller mirrors the release.
    #[test]
    fn a_retry_that_blocks_again_after_deleting_its_descriptions_lock_says_so() {
        let [holder, other, process] = [3, 4, 5].map(DetPid::from_raw);
        let [waiter, sibling] = [50, 51].map(DetTid::from_raw);
        let d = description(1);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(process, waiter, flock_request(d, EX, false));
        ledger.flock(holder, holder, flock_request(description(0), UN, false));
        // Before the waiter retries, its sibling takes LOCK_SH through d, and
        // another description LOCK_SH too.
        assert_eq!(
            ledger.flock(process, sibling, flock_request(d, SH, false)),
            granted()
        );
        assert_eq!(
            ledger.flock(other, other, flock_request(description(2), SH, false)),
            granted()
        );
        assert_eq!(
            ledger.flock_poll(waiter),
            FlockPoll::Waiting {
                dropped: true,
                woke: false
            }
        );
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 4, 0), row("WRITE", 5, 1)]
        );
    }

    /// Linux releases a description's flock at its last reference: a fork's
    /// copy keeps it after the parent's close, and the child's exit releases
    /// it, waking the waiter, whose grant names the exited process as the one
    /// whose host teardown its mirror may wait for. That mirror, made in the
    /// grant's turn, waits for it, so no later grant waits for it again (the
    /// Claude review of slice SP2's second round: on DBT, which reports no
    /// teardown, every later grant on the inode waited, and a lock from
    /// outside the run held each one for the 30-second backstop).
    #[test]
    fn the_last_reference_releases_and_names_the_exited_holder() {
        let [parent, child, waiter, later] = [3, 4, 5, 6].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(parent, parent, flock_request(description(0), EX, false));
        ledger.fork(parent, child, false);
        ledger.release(parent, description(0), 0);
        assert_eq!(
            ledger.flock(waiter, waiter, flock_request(description(1), EX, false)),
            FlockOutcome::Queued { dropped: false }
        );
        assert_eq!(ledger.flock_poll(waiter), WAITING);
        ledger.prune(|process| process != child);
        assert_eq!(ledger.flock_poll(waiter), granted_poll(&[child]));
        ledger.flock(waiter, waiter, flock_request(description(1), UN, false));
        assert_eq!(
            ledger.flock(later, later, flock_request(description(2), SH, false)),
            granted()
        );
        assert!(ledger.flock_teardown_pending(&[child]));
        ledger.flock_torn_down(child);
        assert!(!ledger.flock_teardown_pending(&[child]));
        assert_eq!(
            ledger.flock(waiter, waiter, flock_request(description(1), SH, false)),
            granted()
        );
        // A later process with the same number has not been torn down.
        ledger.fork(parent, child, false);
        assert!(ledger.flock_teardown_pending(&[child]));
    }

    /// A grant waits only for the exited holders whose released lock its own
    /// conflicts with, each once: a shared grant for those that released an
    /// exclusive lock, an exclusive grant for every one. A holder whose
    /// teardown was reported is waited for by none.
    #[test]
    fn a_grant_waits_once_for_the_exited_holders_its_lock_conflicts_with() {
        let [reader, writer, sharer, taker, gone] = [3, 4, 5, 6, 7].map(DetPid::from_raw);
        let lagging = |processes: &[DetPid]| FlockOutcome::Granted {
            lagging: processes.to_vec(),
        };
        let mut ledger = LockLedger::default();
        ledger.flock(reader, reader, flock_request(description(0), SH, false));
        ledger.prune(|process| process != reader);
        // A shared grant does not conflict with the exited reader's lock.
        assert_eq!(
            ledger.flock(sharer, sharer, flock_request(description(2), SH, false)),
            granted()
        );
        ledger.flock(sharer, sharer, flock_request(description(2), UN, false));
        // An exclusive grant does, once.
        assert_eq!(
            ledger.flock(writer, writer, flock_request(description(1), EX, false)),
            lagging(&[reader])
        );
        ledger.flock(writer, writer, flock_request(description(1), UN, false));
        assert_eq!(
            ledger.flock(taker, taker, flock_request(description(3), EX, false)),
            granted()
        );
        ledger.flock(taker, taker, flock_request(description(3), UN, false));
        // An exited writer's lock conflicts with a shared grant, once.
        ledger.flock(writer, writer, flock_request(description(1), EX, false));
        ledger.prune(|process| process != reader && process != writer);
        assert_eq!(
            ledger.flock(sharer, sharer, flock_request(description(2), SH, false)),
            lagging(&[writer])
        );
        ledger.flock(sharer, sharer, flock_request(description(2), UN, false));
        assert_eq!(
            ledger.flock(taker, taker, flock_request(description(3), EX, false)),
            granted()
        );
        ledger.flock(taker, taker, flock_request(description(3), UN, false));
        // A holder whose teardown the backend reported is waited for by none.
        ledger.flock(gone, gone, flock_request(description(4), EX, false));
        ledger.prune(|process| process != reader && process != writer && process != gone);
        ledger.flock_torn_down(gone);
        assert_eq!(
            ledger.flock(taker, taker, flock_request(description(3), EX, false)),
            granted()
        );
    }

    /// A waited grant that no mirror follows hands over no exited holder. The
    /// waiting call's descriptor was the last of its table to name the
    /// description, and a sibling closed it: the call's own reference was the
    /// description's last, so the lock goes with the call, or another
    /// process's table keeps the description and the call is refused by name,
    /// after which the model lets the grant go (`Detcore::flock_revoke`).
    /// Either way nothing is mirrored, and the next conflicting grant, whose
    /// mirror is made, must still wait for the holder's teardown (the Claude
    /// review of slice SP2's third round: it mirrored at once, so a host still
    /// tearing the holder down refused a call Linux grants).
    #[test]
    fn a_waited_grant_that_no_mirror_follows_leaves_the_exited_holders() {
        let [holder, process, child, later] = [3, 4, 5, 6].map(DetPid::from_raw);
        let waiter = DetTid::from_raw(40);
        for kept_by_a_child in [false, true] {
            let mut ledger = LockLedger::default();
            ledger.flock(holder, holder, flock_request(description(0), EX, false));
            assert_eq!(
                ledger.flock(process, waiter, flock_request(description(1), EX, false)),
                FlockOutcome::Queued { dropped: false }
            );
            if kept_by_a_child {
                ledger.fork(process, child, false);
            }
            ledger.release(process, description(1), 0);
            ledger.prune(|exited| exited != holder);
            assert_eq!(
                ledger.flock_poll(waiter),
                granted_poll(&[]),
                "kept by a child: {kept_by_a_child}"
            );
            if kept_by_a_child {
                let revoke = FlockRequest {
                    slots: 0,
                    ..flock_request(description(1), UN, false)
                };
                assert_eq!(
                    ledger.flock(process, waiter, revoke),
                    FlockOutcome::Released
                );
            }
            assert_eq!(
                ledger.flock(later, later, flock_request(description(2), EX, false)),
                FlockOutcome::Granted {
                    lagging: vec![holder]
                },
                "kept by a child: {kept_by_a_child}"
            );
        }
    }

    /// A retry that blocks again wakes the requests that were blocked under
    /// its request (`__locks_insert_block`), whose own retries may succeed:
    /// the poll says so, which the scheduler counts as progress (the Claude
    /// review of slice SP2's second round: counted as none, the run's
    /// idle-poller check could end a run whose woken request was about to
    /// take its lock). A poll of a call still blocked, or a retry that wakes
    /// none, does not.
    #[test]
    fn a_retry_that_blocks_again_and_wakes_requests_says_so() {
        let [main, writer, reader] = [3, 4, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(main, main, flock_request(description(0), EX, false));
        assert_eq!(
            ledger.flock(writer, writer, flock_request(description(1), EX, false)),
            FlockOutcome::Queued { dropped: false }
        );
        // The reader's request blocks under the writer's, which it conflicts
        // with.
        assert_eq!(
            ledger.flock(reader, reader, flock_request(description(2), SH, false)),
            FlockOutcome::Queued { dropped: false }
        );
        // The downgrade wakes the writer only.
        assert_eq!(
            ledger.flock(main, main, flock_request(description(0), SH, false)),
            granted()
        );
        assert_eq!(ledger.flock_poll(reader), WAITING);
        assert_eq!(
            ledger.flock_poll(writer),
            FlockPoll::Waiting {
                dropped: false,
                woke: true
            }
        );
        assert_eq!(ledger.flock_poll(reader), granted_poll(&[]));
        assert_eq!(ledger.flock_poll(writer), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("READ", 3, 0), row("WRITE", 4, 1), row("READ", 5, 0)]
        );
    }

    /// A grant to a waiting call's description that, once the call's own
    /// reference goes, a mapping alone keeps cannot be placed on the host: no
    /// descriptor of the caller's table names the description. The poll
    /// refuses the call by name and takes the grant back, waking the
    /// requests the grant moved under its lock, and the inode stays the
    /// model's, the description holding no lock, as the guest, told the call
    /// failed, believes (the Claude review of slice SP2's second round: the
    /// call got 0 and the kernel, deciding the inode from then on, granted a
    /// conflicting `LOCK_EX|LOCK_NB`). Where no host lock decides the file
    /// (KVM), the call keeps its lock, and the release refuses every later
    /// call on the inode by name.
    #[test]
    fn a_waited_grant_that_a_mapping_alone_keeps_is_refused_by_name() {
        let [main, process, other] = [3, 4, 5].map(DetPid::from_raw);
        let waiter = DetTid::from_raw(40);
        for host_fallback in [true, false] {
            let request = |open_file, mode, nonblocking| FlockRequest {
                host_fallback,
                ..flock_request(open_file, mode, nonblocking)
            };
            let mut ledger = LockLedger::default();
            ledger.flock(main, main, request(description(0), EX, false));
            let mut mapped = request(description(1), EX, false);
            mapped.mapped = true;
            assert_eq!(
                ledger.flock(process, waiter, mapped),
                FlockOutcome::Queued { dropped: false }
            );
            // Another process's request blocks under the waiter's.
            assert_eq!(
                ledger.flock(other, other, request(description(2), EX, false)),
                FlockOutcome::Queued { dropped: false }
            );
            // A sibling closes the waiting call's descriptor, the last.
            ledger.release(process, description(1), 0);
            assert_eq!(
                ledger.flock(main, main, request(description(0), UN, false)),
                FlockOutcome::Released
            );
            if host_fallback {
                assert_eq!(
                    ledger.flock_poll(waiter),
                    FlockPoll::Refused(WAITER_DESCRIPTOR_GONE_REFUSAL.to_owned())
                );
                assert_eq!(ledger.flock_held_by(description(1)), None);
                assert_eq!(ledger.flock_poll(other), granted_poll(&[]));
                assert_eq!(
                    ledger.flock(main, main, request(description(0), EX, true)),
                    FlockOutcome::WouldBlock { dropped: false }
                );
            } else {
                assert_eq!(ledger.flock_poll(waiter), granted_poll(&[]));
                assert_eq!(
                    ledger.flock_poll(other),
                    FlockPoll::Refused(FLOCK_MAPPED_RELEASE_REFUSAL.to_owned())
                );
            }
        }
    }

    /// A blocked call holds its own reference to the description, as Linux's
    /// `fdget` does where the table is shared: a sibling's close of the last
    /// descriptor releases nothing until the call returns, with its lock,
    /// which then goes with the call's reference.
    #[test]
    fn a_waiting_call_keeps_its_description() {
        let [holder, process] = [3, 4].map(DetPid::from_raw);
        let waiter = DetTid::from_raw(4);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(process, waiter, flock_request(description(1), EX, false));
        ledger.release(process, description(1), 0);
        assert_eq!(ledger.flock_poll(waiter), WAITING);
        ledger.flock(holder, holder, flock_request(description(0), UN, false));
        assert_eq!(ledger.flock_poll(waiter), granted_poll(&[]));
        assert!(flock_rows_of(&ledger).is_empty());
    }

    /// A signal ends a wait: the request leaves the tree, and a later release
    /// wakes the requests that remain. A request woken but not yet retried
    /// whose call a signal ends leaves without the lock.
    #[test]
    fn a_cancelled_waiter_leaves_the_queue() {
        let [holder, first, second] = [3, 4, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(first, first, flock_request(description(1), EX, false));
        ledger.flock(second, second, flock_request(description(2), EX, false));
        ledger.flock_cancel(first);
        ledger.flock(holder, holder, flock_request(description(0), UN, false));
        assert_eq!(ledger.flock_poll(second), granted_poll(&[]));
        ledger.flock(first, first, flock_request(description(1), EX, false));
        ledger.flock(second, second, flock_request(description(2), UN, false));
        ledger.flock_cancel(first);
        assert!(flock_rows_of(&ledger).is_empty());
        assert!(matches!(ledger.flock_poll(first), FlockPoll::Refused(_)));
    }

    /// A waiting process that exits leaves the tree, waking the requests
    /// blocked under its request: a woken one that exits before its retry
    /// took no lock, and one that took the lock before it exits releases it
    /// at its exit, its waiters' grants naming it as an exited holder.
    #[test]
    fn an_exited_waiter_leaves_the_queue_and_its_lock() {
        let [holder, first, second] = [3, 4, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(first, first, flock_request(description(1), EX, false));
        ledger.flock(second, second, flock_request(description(2), EX, false));
        ledger.flock(holder, holder, flock_request(description(0), UN, false));
        // first, woken, exits before it retries: second, blocked under it, is
        // woken in its turn and takes the lock no exited process held.
        ledger.prune(|process| process != first);
        assert_eq!(ledger.flock_poll(second), granted_poll(&[]));
        let third = DetPid::from_raw(6);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(first, first, flock_request(description(1), EX, false));
        ledger.flock(third, third, flock_request(description(3), EX, false));
        ledger.flock(holder, holder, flock_request(description(0), UN, false));
        assert_eq!(ledger.flock_poll(first), granted_poll(&[]));
        ledger.prune(|process| process != first);
        assert_eq!(ledger.flock_poll(third), granted_poll(&[first]));
    }

    /// An exec kills the caller's other threads before it closes the
    /// close-on-exec descriptors (`de_thread`): a sibling waiting in a flock
    /// leaves the tree, so the lock its process held goes at the exec, and a
    /// request another process blocked under the sibling's is woken. The
    /// review's exec case: the new image's `LOCK_EX|LOCK_NB` is granted.
    #[test]
    fn an_exec_ends_the_waits_of_the_threads_it_killed() {
        let [process, other] = [3, 4].map(DetPid::from_raw);
        let sibling = DetTid::from_raw(30);
        let mut ledger = LockLedger::default();
        ledger.flock(process, process, flock_request(description(0), EX, false));
        assert_eq!(
            ledger.flock(process, sibling, flock_request(description(1), EX, false)),
            FlockOutcome::Queued { dropped: false }
        );
        ledger.flock(other, other, flock_request(description(2), EX, false));
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 3, 0), row("WRITE", 3, 1), row("WRITE", 4, 2)]
        );
        ledger.exec(process);
        ledger.exec_kept(process, &[]);
        assert!(matches!(ledger.flock_poll(sibling), FlockPoll::Refused(_)));
        assert!(flock_rows_of(&ledger).is_empty());
        assert_eq!(
            ledger.flock(process, process, flock_request(description(5), EX, true)),
            granted()
        );
        assert_eq!(ledger.flock_poll(other), WAITING);
        assert_eq!(
            flock_rows_of(&ledger),
            [row("WRITE", 3, 0), row("WRITE", 4, 1)]
        );
    }

    /// A mapping keeps a description's lock after its last descriptor goes:
    /// where the kernel can decide the inode it does so from then on. Where it
    /// cannot (KVM), a close that would drop the last reference while the
    /// caller's memory map still shows a mapping is refused by name; once the
    /// map shows none, the close goes on and releases the lock, waking its
    /// waiters, as the design says.
    #[test]
    fn a_mapped_description_leaves_the_model_at_its_last_close() {
        let [mapper, other] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        let mut request = flock_request(description(0), EX, false);
        request.mapped = true;
        ledger.flock(mapper, mapper, request);
        ledger.release(mapper, description(0), 0);
        assert_eq!(
            ledger.flock(other, other, flock_request(description(1), EX, true)),
            FlockOutcome::HostDecided
        );

        let kvm = |open_file, mode, nonblocking| FlockRequest {
            host_fallback: false,
            ..flock_request(open_file, mode, nonblocking)
        };
        let mut ledger = LockLedger::default();
        let mut request = kvm(description(0), EX, false);
        request.mapped = true;
        ledger.flock(mapper, mapper, request);
        assert_eq!(
            ledger.flock(other, other, kvm(description(1), EX, false)),
            FlockOutcome::Queued { dropped: false }
        );
        assert_eq!(
            ledger.flock_close_refusal(mapper, description(0), 0, true, true),
            Some(FLOCK_MAPPED_RELEASE_REFUSAL.to_owned())
        );
        assert_eq!(
            ledger.flock_close_refusal(mapper, description(0), 0, true, false),
            None
        );
        ledger.release(mapper, description(0), 0);
        assert_eq!(ledger.flock_poll(other), granted_poll(&[]));
        assert_eq!(flock_rows_of(&ledger), [row("WRITE", 4, 0)]);
    }

    /// A mapping of a description the model follows that another process
    /// holds makes a close refusal name it, and a fork copies it, an exec drops
    /// it.
    #[test]
    fn mappings_follow_forks_and_execs() {
        let [parent, child] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        let mut request = flock_request(description(0), EX, false);
        request.host_fallback = false;
        ledger.flock(parent, parent, request);
        ledger.flock_mapped(parent, description(0));
        ledger.fork(parent, child, false);
        ledger.release(child, description(0), 0);
        // The child's mapping remains: the parent's last close is refused.
        assert!(
            ledger
                .flock_close_refusal(parent, description(0), 0, false, false)
                .is_some()
        );
        ledger.exec(child);
        ledger.exec(parent);
        assert!(
            ledger
                .flock_close_refusal(parent, description(0), 0, false, false)
                .is_none()
        );
    }

    /// A description passed over `SCM_RIGHTS`, or one whose table a backend
    /// rebuilds at exec, takes its inode out of the model.
    #[test]
    fn an_unfollowable_description_takes_its_inode_out_of_the_model() {
        let [holder, waiter] = [3, 4].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        ledger.flock(holder, holder, flock_request(description(0), EX, false));
        ledger.flock(waiter, waiter, flock_request(description(1), EX, false));
        ledger.flock_unfollowable(description(0));
        assert_eq!(ledger.flock_poll(waiter), FlockPoll::HostDecided);
        assert!(flock_rows_of(&ledger).is_empty());
        assert_eq!(
            ledger.flock(waiter, waiter, flock_request(description(1), EX, true)),
            FlockOutcome::HostDecided
        );

        let mut ledger = LockLedger::default();
        let mut request = flock_request(description(0), SH, false);
        request.host_fallback = false;
        ledger.flock(holder, holder, request);
        ledger.flock_exec_rebuilds_table(holder);
        let mut request = flock_request(description(1), SH, true);
        request.host_fallback = false;
        assert!(matches!(
            ledger.flock(waiter, waiter, request),
            FlockOutcome::Refused(_)
        ));
    }

    /// On a backend whose descriptions are the host's, the kernel's FLOCK
    /// rows on an inode the model decides give way to the model's: a mirror
    /// the host keeps after the model released the lock (an exited holder's,
    /// before its teardown) is no row, and the model's waiter, which the host
    /// never holds (mirrors are `LOCK_NB`), is a `->` row under the lock it
    /// waits for, with its sequence number. Rows of other files stay. The
    /// replacement rows spell the file as the capture does, matched by inode
    /// number where the device differs (a btrfs subvolume's `st_dev`), and
    /// give each owner in the kernel's numbering.
    #[test]
    fn kernel_flock_rows_on_a_modelled_inode_give_way_to_the_models_rows() {
        let [holder, waiter, exited] = [3, 4, 5].map(DetPid::from_raw);
        let mut ledger = LockLedger::default();
        let mut request = flock_request(description(0), SH, false);
        request.object = "00:2b:1001".to_owned();
        ledger.flock(holder, holder, request.clone());
        request.open_file = description(1);
        request.mode = EX;
        assert_eq!(
            ledger.flock(waiter, waiter, request),
            FlockOutcome::Queued { dropped: false }
        );
        // The holder's mirror, an exited process's mirror the host has not torn
        // down, a POSIX lock on the same file, and another file's flock.
        let snapshot = b"\
1: FLOCK  ADVISORY  READ 103 00:2a:1001 0 EOF
2: FLOCK  ADVISORY  READ 105 00:2a:1001 0 EOF
3: POSIX  ADVISORY  WRITE 104 00:2a:1001 0 EOF
4: FLOCK  ADVISORY  WRITE 104 00:2a:2002 0 EOF
";
        let rows = lock_rows(snapshot).unwrap();
        let mut keep = vec![true; rows.len()];
        let kernel_pid = |process: DetPid| match process.as_raw() {
            3 => Some(103),
            4 => Some(104),
            _ => None,
        };
        let replacement = ledger
            .flock_kernel_rows(&rows, &mut keep, &|process| process != exited, &kernel_pid)
            .unwrap();
        assert_eq!(keep, [false, false, true, true]);
        assert_eq!(
            replacement,
            [
                "5: FLOCK ADVISORY READ 103 00:2a:1001 0 EOF",
                "5: -> FLOCK ADVISORY WRITE 104 00:2a:1001 0 EOF",
            ]
        );
        // The sanitizer groups the waiter with its lock, as Linux prints them.
        let (contents, kept) = with_appended_rows(snapshot.to_vec(), keep, replacement);
        let kept_rows = keep_lock_rows(&contents, Some(&kept));
        assert_eq!(
            String::from_utf8(kept_rows).unwrap(),
            "3: POSIX  ADVISORY  WRITE 104 00:2a:1001 0 EOF\n\
             4: FLOCK  ADVISORY  WRITE 104 00:2a:2002 0 EOF\n\
             5: FLOCK ADVISORY READ 103 00:2a:1001 0 EOF\n\
             5: -> FLOCK ADVISORY WRITE 104 00:2a:1001 0 EOF\n"
        );
    }

    /// A decided inode's mirror spelled with the superblock's device (a btrfs
    /// subvolume's) is found among the guest's FLOCK rows with its inode
    /// number, after every other decided inode took its own object, its
    /// takers' rows first, and a row the guest does not own never counts: one
    /// row per lock, never a mirror kept beside the model's row (Codex review
    /// of slice SP2). Where the rows that remain name several files, or two
    /// inodes would take one row's file, the snapshot is refused by name.
    /// Where no row has the number, the model's spelling is used.
    #[test]
    fn kernel_rows_spell_each_modelled_inode_once_or_refuse_the_snapshot() {
        let [btrfs, ext4] = [3, 4].map(DetPid::from_raw);
        let kernel_pid = |process: DetPid| Some(100 + i64::from(process.as_raw()));
        let request = |dev: u64, object: &str, open_file: OpenFileId| FlockRequest {
            inode: FlockInodeKey { dev, ino: 1001 },
            object: object.to_owned(),
            ..flock_request(open_file, EX, false)
        };
        let replace = |ledger: &LockLedger, snapshot: &[u8], keep: Option<Vec<bool>>| {
            let rows = lock_rows(snapshot).unwrap();
            let mut keep = keep.unwrap_or_else(|| vec![true; rows.len()]);
            let replacement = ledger.flock_kernel_rows(&rows, &mut keep, &|_| true, &kernel_pid);
            (keep, replacement)
        };
        // A btrfs file the model spells 00:2b:1001 and the kernel 00:2a:1001,
        // and an ext4 file with the same inode number, each locked.
        let mut ledger = LockLedger::default();
        ledger.flock(btrfs, btrfs, request(0x2b, "00:2b:1001", description(0)));
        ledger.flock(ext4, ext4, request(0x801, "08:01:1001", description(1)));
        let (keep, replacement) = replace(
            &ledger,
            b"1: FLOCK  ADVISORY  WRITE 103 00:2a:1001 0 EOF\n\
              2: FLOCK  ADVISORY  WRITE 104 08:01:1001 0 EOF\n",
            None,
        );
        assert_eq!(keep, [false, false]);
        assert_eq!(
            replacement.unwrap(),
            [
                "3: FLOCK ADVISORY WRITE 103 00:2a:1001 0 EOF",
                "4: FLOCK ADVISORY WRITE 104 08:01:1001 0 EOF",
            ]
        );
        // Only the btrfs file: the guest's other file with that number, which
        // the model does not decide, is not the inode's, as its owner says.
        let mut ledger = LockLedger::default();
        ledger.flock(btrfs, btrfs, request(0x2b, "00:2b:1001", description(0)));
        let (keep, replacement) = replace(
            &ledger,
            b"1: FLOCK  ADVISORY  WRITE 103 00:2a:1001 0 EOF\n\
              2: FLOCK  ADVISORY  WRITE 104 00:2c:1001 0 EOF\n",
            None,
        );
        assert_eq!(keep, [false, true]);
        assert_eq!(
            replacement.unwrap(),
            ["3: FLOCK ADVISORY WRITE 103 00:2a:1001 0 EOF"]
        );
        // A row the guest does not own, an outside process's OFD lock on a
        // third file with that number, changes nothing.
        let (keep, replacement) = replace(
            &ledger,
            b"1: FLOCK  ADVISORY  WRITE 103 00:2a:1001 0 EOF\n\
              2: OFDLCK ADVISORY  WRITE -1 00:2d:1001 0 EOF\n",
            Some(vec![true, false]),
        );
        assert_eq!(keep, [false, false]);
        assert_eq!(
            replacement.unwrap(),
            ["3: FLOCK ADVISORY WRITE 103 00:2a:1001 0 EOF"]
        );
        // The same taker holds flocks on two such files: which is the inode's
        // cannot be told, and the snapshot is refused.
        let (_, replacement) = replace(
            &ledger,
            b"1: FLOCK  ADVISORY  WRITE 103 00:2a:1001 0 EOF\n\
              2: FLOCK  ADVISORY  WRITE 103 00:2c:1001 0 EOF\n",
            None,
        );
        assert!(replacement.is_err(), "{replacement:?}");
        // No row with the number: the model's spelling.
        let mut keep = Vec::new();
        assert_eq!(
            ledger
                .flock_kernel_rows(&[], &mut keep, &|_| true, &kernel_pid)
                .unwrap(),
            ["1: FLOCK ADVISORY WRITE 103 00:2b:1001 0 EOF"]
        );
    }

    /// Without an inode the model decides, the kernel's rows are the rows.
    #[test]
    fn without_a_modelled_inode_the_kernel_rows_stay() {
        let ledger = LockLedger::default();
        let rows = lock_rows(b"1: FLOCK  ADVISORY  WRITE 103 00:2a:1001 0 EOF\n").unwrap();
        let mut keep = vec![true];
        assert!(
            ledger
                .flock_kernel_rows(&rows, &mut keep, &|_| true, &|_| None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(keep, [true]);
        assert_eq!(
            with_appended_rows(b"x\n".to_vec(), vec![true], Vec::new()),
            (b"x\n".to_vec(), vec![true])
        );
        assert_eq!(
            with_appended_rows(b"x".to_vec(), vec![true], vec!["y".to_owned()]),
            (b"x\ny\n".to_vec(), vec![true, true])
        );
    }

    // The lock lines of a fdinfo the kernel printed (`LockLedger::fdinfo_owners`).

    /// `lines`, each a `lock:` line's text after its number, as the rows of
    /// a fdinfo the kernel printed.
    fn fdinfo_rows(lines: &[&str]) -> Vec<LockRowFacts> {
        let text = lines
            .iter()
            .enumerate()
            .map(|(index, line)| format!("lock:\t{}: {line}\n", index + 1))
            .collect::<String>();
        fdinfo_lock_rows(text.as_bytes()).expect("every line is a lock row")
    }

    /// Kernel owner number 3 names guest process 3; no other number names a
    /// guest process.
    fn guest_three(owner: i64) -> Option<DetPid> {
        (owner == 3).then(|| DetPid::from_raw(3))
    }

    /// The container's `/proc` lists guest process 3 alone.
    fn listed_three(process: DetPid) -> bool {
        process.as_raw() == 3
    }

    /// Every `lock:` line, of every class, in order, with its owner: the
    /// POSIX line too, which `held_locks_in_fdinfo` leaves out; a `lock:`
    /// line that is not a lock row refuses the whole file.
    #[test]
    fn fdinfo_rows_are_every_lock_line_or_none() {
        assert_eq!(fdinfo_lock_rows(b"pos:\t0\nflags:\t02\n"), Some(Vec::new()));
        let rows = fdinfo_lock_rows(FDINFO).expect("FDINFO's lock lines are lock rows");
        assert_eq!(
            rows.iter()
                .map(|row| (row.lock.class.as_str(), row.owner))
                .collect::<Vec<_>>(),
            [
                ("OFDLCK", -1),
                ("POSIX", 3),
                ("FLOCK", 4242),
                ("OFDLCK", -1)
            ]
        );
        assert_eq!(fdinfo_lock_rows(b"lock:\t1: not a lock\n"), None);
        assert_eq!(fdinfo_lock_rows(b"lock:\t\n"), None);
    }

    /// A flock Detcore's flock model decides shows the model's taker, or 0
    /// once the container's `/proc` no longer lists it, whatever number the
    /// kernel's mirror of it printed (77 names no guest process here); a mode
    /// other than the model's is refused by name.
    #[test]
    fn a_modelled_flock_shows_its_takers_number() {
        let process = DetPid::from_raw(3);
        let mut ledger = LockLedger::default();
        assert_eq!(
            ledger.flock(process, process, flock_request(description(0), SH, true)),
            granted()
        );
        let shared = fdinfo_rows(&["FLOCK  ADVISORY  READ 77 00:2a:1001 0 EOF"]);
        ledger.note_locks(process, description(0), vec![shared[0].lock.clone()], 1);
        assert_eq!(
            ledger.fdinfo_owners(description(0), &shared, &listed_three, &guest_three, None),
            Ok(vec![3]),
            "the model's taker, listed"
        );
        assert_eq!(
            ledger.fdinfo_owners(description(0), &shared, &|_| false, &guest_three, None),
            Ok(vec![0]),
            "the model's taker, no longer listed"
        );
        let exclusive = fdinfo_rows(&["FLOCK  ADVISORY  WRITE 3 00:2a:1001 0 EOF"]);
        ledger.note_locks(process, description(0), vec![exclusive[0].lock.clone()], 1);
        let refusal = ledger
            .fdinfo_owners(
                description(0),
                &exclusive,
                &listed_three,
                &guest_three,
                None,
            )
            .expect_err("a mode other than the model's is refused");
        assert!(
            refusal.contains("flock model holds a READ one"),
            "{refusal}"
        );
    }

    /// When the last OFD or flock line is gone from a description's fdinfo,
    /// the locks the ledger last read it holding must be gone too: a
    /// description it read holding an OFD lock or a flock, whose fdinfo now
    /// lists none (another holder unlocked it on the host's clock), is refused
    /// by name, not served as clean, whether the fdinfo has no lock line at
    /// all or only a POSIX lock's, which the ledger does not follow.
    #[test]
    fn a_description_lock_gone_from_its_fdinfo_is_refused_not_served_clean() {
        let process = DetPid::from_raw(3);
        let posix_only = fdinfo_rows(&["POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9"]);
        for held in [
            "OFDLCK ADVISORY  WRITE -1 00:2a:1001 0 EOF",
            "FLOCK  ADVISORY  WRITE 3 00:2a:1001 0 EOF",
        ] {
            let mut ledger = LockLedger::default();
            let rows = fdinfo_rows(&[held]);
            ledger.note_locks(process, description(0), vec![rows[0].lock.clone()], 1);
            assert!(
                ledger
                    .fdinfo_owners(description(0), &rows, &listed_three, &guest_three, None)
                    .is_ok(),
                "{held}: the held lock, listed"
            );
            for (shown, what) in [(&[][..], "no lock line"), (&posix_only[..], "a POSIX line")] {
                let refusal = ledger
                    .fdinfo_owners(
                        description(0),
                        shown,
                        &listed_three,
                        &guest_three,
                        Some("1001"),
                    )
                    .expect_err("a held lock gone from the fdinfo is refused");
                let class = held.split_whitespace().next().expect("a class");
                assert!(
                    refusal.contains("lists no OFD or flock lock") && refusal.contains(class),
                    "{held}, {what}: {refusal}"
                );
            }
        }
    }

    /// An empty set of OFD and flock lines is vouched for as any other: a
    /// description the ledger read holding nothing, or never read (no lock
    /// Detcore saw taken through it), shows its fdinfo as it is, a POSIX
    /// line's owner translated; but where its record of the description may
    /// be stale (the run's refusal, the file's inode aliased, or, with no
    /// inode to tell, any inode aliased) or is unknown, the read is refused by
    /// that reason, as a fdinfo listing a lock would be.
    #[test]
    fn an_empty_set_of_description_locks_is_vouched_for_as_any_other() {
        let process = DetPid::from_raw(3);
        let posix_only = fdinfo_rows(&["POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9"]);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), Vec::new(), 1);
        for open_file in [description(0), description(1)] {
            assert_eq!(
                ledger.fdinfo_owners(open_file, &[], &listed_three, &guest_three, Some("1001")),
                Ok(Vec::new()),
                "{open_file:?}: no lock line"
            );
            assert_eq!(
                ledger.fdinfo_owners(open_file, &posix_only, &listed_three, &guest_three, None),
                Ok(vec![3]),
                "{open_file:?}: a POSIX line"
            );
        }

        let mut aliased = LockLedger::default();
        aliased.note_locks(process, description(0), Vec::new(), 1);
        aliased.alias_inode(Some("1001".to_owned()));
        for file_inode in [Some("1001"), None] {
            let refusal = aliased
                .fdinfo_owners(description(0), &[], &listed_three, &guest_three, file_inode)
                .expect_err("an aliased file's empty set is refused");
            assert!(
                refusal.contains("may know under another identity"),
                "{file_inode:?}: {refusal}"
            );
        }
        assert_eq!(
            aliased.fdinfo_owners(
                description(0),
                &[],
                &listed_three,
                &guest_three,
                Some("2002")
            ),
            Ok(Vec::new()),
            "another file's aliasing says nothing of this one"
        );
        assert_eq!(
            aliased.fdinfo_owners(
                description(1),
                &[],
                &listed_three,
                &guest_three,
                Some("1001")
            ),
            Ok(Vec::new()),
            "a description never read has no record to be stale"
        );

        let mut refused = LockLedger::default();
        refused.note_locks(process, description(0), Vec::new(), 1);
        refused.refuse("after flock on fd 4, its fdinfo could not be read (ENOMEM)".to_owned());
        let refusal = refused
            .fdinfo_owners(
                description(0),
                &[],
                &listed_three,
                &guest_three,
                Some("1001"),
            )
            .expect_err("the run's refusal stands for an empty set");
        assert!(refusal.contains("(ENOMEM)"), "{refusal}");

        let mut unknown = LockLedger::default();
        unknown.note_unknown(
            process,
            description(0),
            "after F_OFD_SETLK on fd 3, its fdinfo could not be read (EMFILE)".to_owned(),
            1,
        );
        for shown in [&[][..], &posix_only[..]] {
            let refusal = unknown
                .fdinfo_owners(
                    description(0),
                    shown,
                    &listed_three,
                    &guest_three,
                    Some("1001"),
                )
                .expect_err("an unknown record cannot vouch for an empty set");
            assert!(refusal.contains("(EMFILE)"), "{refusal}");
        }
    }

    /// POSIX locks, which the ledger does not follow, and the active lease
    /// the guest took, show the guest process the kernel's number names, or
    /// 0 where it names none (a host process's 4242); a lease being broken, a
    /// class Detcore does not serve and a waiter, which fdinfo never lists,
    /// are refused by name.
    #[test]
    fn record_locks_and_leases_show_the_kernels_number_translated() {
        let mut ledger = LockLedger::default();
        let posix = fdinfo_rows(&[
            "POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9",
            "POSIX  ADVISORY  READ 4242 00:2a:1001 20 29",
        ]);
        assert_eq!(
            ledger.fdinfo_owners(description(0), &posix, &listed_three, &guest_three, None),
            Ok(vec![3, 0])
        );
        ledger.note_lease(
            DetPid::from_raw(3),
            description(0),
            Some("READ".to_owned()),
            1,
        );
        let rows = fdinfo_rows(&[
            "POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9",
            "POSIX  ADVISORY  READ 4242 00:2a:1001 20 29",
            "LEASE  ACTIVE    READ 3 00:2a:1001 0 EOF",
        ]);
        assert_eq!(
            ledger.fdinfo_owners(description(0), &rows, &listed_three, &guest_three, None),
            Ok(vec![3, 0, 3])
        );
        for (line, reason) in [
            (
                "LEASE  BREAKING  READ 3 00:2a:1001 0 EOF",
                "a lease in state BREAKING",
            ),
            (
                "LEASE  BREAKER   READ 3 00:2a:1001 0 EOF",
                "a lease in state BREAKER",
            ),
            (
                "DELEG  ACTIVE    READ 3 00:2a:1001 0 EOF",
                "DELEG lock line",
            ),
            ("ACCESS ADVISORY  READ 3 00:2a:1001 0 9", "ACCESS lock line"),
            (
                "-> POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9",
                "names a waiter",
            ),
        ] {
            let refusal = LockLedger::default()
                .fdinfo_owners(
                    description(0),
                    &fdinfo_rows(&[line]),
                    &listed_three,
                    &guest_three,
                    None,
                )
                .expect_err("refused by name");
            assert!(refusal.contains(reason), "{line}: {refusal}");
        }
    }

    /// A description's active lease line is served only as the lease the
    /// guest's own `F_SETLEASE` left it holding (`LockLedger::note_lease`):
    /// one the guest did not take (inherited, a host holder's), one of
    /// another access (a host holder of the description changed it), and the
    /// guest's lease gone from the fdinfo (the kernel removed it after a
    /// break, on its own clock), with other lock lines or none, are refused
    /// by name; after the guest's own `F_UNLCK`, no lease line is right.
    /// Version 479474115 served every one of these on the kernel's word.
    #[test]
    fn a_lease_is_served_only_as_the_guests_own_f_setlease_left_it() {
        let process = DetPid::from_raw(3);
        let read = fdinfo_rows(&["LEASE  ACTIVE    READ 3 00:2a:1001 0 EOF"]);
        let write = fdinfo_rows(&["LEASE  ACTIVE    WRITE 3 00:2a:1001 0 EOF"]);
        let posix = fdinfo_rows(&["POSIX  ADVISORY  WRITE 3 00:2a:1001 0 9"]);
        let owners = |ledger: &LockLedger, rows: &[LockRowFacts]| {
            ledger.fdinfo_owners(description(0), rows, &listed_three, &guest_three, None)
        };
        let refused = |ledger: &LockLedger, rows: &[LockRowFacts], reason: &str| {
            let refusal = owners(ledger, rows).expect_err("refused by name");
            assert!(refusal.contains(reason), "{refusal}");
            assert!(!refusal.contains("00:2a"), "no host identity: {refusal}");
        };

        // Inherited, or a host holder's: the guest never took a lease.
        let mut ledger = LockLedger::default();
        refused(&ledger, &read, "that the guest did not take through it");

        // The guest's own READ lease is served with its taker.
        ledger.note_lease(process, description(0), Some("READ".to_owned()), 1);
        assert_eq!(owners(&ledger, &read), Ok(vec![3]));

        // A host holder changed it to a WRITE lease between the guest's turns.
        refused(&ledger, &write, "where the guest's own F_SETLEASE left it");

        // A host holder unlocked it and took a new READ lease of its own: the
        // same access, but the kernel prints the host's number (4242, which
        // names no guest process).
        let host_read = fdinfo_rows(&["LEASE  ACTIVE    READ 4242 00:2a:1001 0 EOF"]);
        refused(
            &ledger,
            &host_read,
            "with another owner than the guest process",
        );

        // The taker is gone from the container's /proc: unprovable.
        let refusal = ledger
            .fdinfo_owners(description(0), &read, &|_| false, &guest_three, None)
            .expect_err("a gone taker is not vouched for");
        assert!(refusal.contains("is gone"), "{refusal}");

        // The kernel removed it after a break, on its own clock: gone, with
        // other lines beside it or with no lock line at all.
        refused(&ledger, &posix, "is gone from its fdinfo");
        refused(&ledger, &[], "is gone from its fdinfo");

        // The guest's own F_UNLCK: no lease is right, and one is refused.
        ledger.note_lease(process, description(0), None, 1);
        assert_eq!(owners(&ledger, &[]), Ok(Vec::new()));
        refused(&ledger, &read, "that the guest did not take through it");

        // A record that may be stale vouches for no lease line.
        ledger.note_lease(process, description(0), Some("READ".to_owned()), 1);
        ledger.alias_inode(Some("1001".to_owned()));
        refused(&ledger, &read, "may be stale");
    }

    /// A lease belongs to its open file description: taken through one of
    /// the description's descriptors (two slots, as after a `dup`), it is
    /// served through another, in the taker's table and in a forked child's,
    /// which references the same description. Its owner is the process whose
    /// call created it: a type change through the description keeps it
    /// (`lease_modify`), while a new lease after an unlock is its caller's,
    /// so the child's new lease shows the child, and a line still naming the
    /// parent is refused. The description's last reference forgets it.
    #[test]
    fn a_lease_belongs_to_its_description_through_every_table() {
        let parent = DetPid::from_raw(3);
        let child = DetPid::from_raw(4);
        let row = |access: &str, owner: i32| {
            fdinfo_rows(&[&format!(
                "LEASE  ACTIVE    {access} {owner} 00:2a:1001 0 EOF"
            )])
        };
        let listed = |process: DetPid| matches!(process.as_raw(), 3 | 4);
        let guest = |owner: i64| matches!(owner, 3 | 4).then(|| DetPid::from_raw(owner as i32));
        let owners = |ledger: &LockLedger, rows: &[LockRowFacts]| {
            ledger.fdinfo_owners(description(0), rows, &listed, &guest, None)
        };
        let mut ledger = LockLedger::default();
        ledger.note_lease(parent, description(0), Some("READ".to_owned()), 2);
        assert_eq!(
            owners(&ledger, &row("READ", 3)),
            Ok(vec![3]),
            "the taker's table"
        );
        ledger.fork(parent, child, false);
        assert_eq!(
            owners(&ledger, &row("READ", 3)),
            Ok(vec![3]),
            "the forked child's"
        );
        // The child changes its type in place: the parent still owns it.
        ledger.note_lease(child, description(0), Some("WRITE".to_owned()), 2);
        assert_eq!(
            owners(&ledger, &row("WRITE", 3)),
            Ok(vec![3]),
            "a type change keeps its owner"
        );
        assert!(owners(&ledger, &row("WRITE", 4)).is_err());
        ledger.note_lease(child, description(0), None, 2);
        assert_eq!(
            owners(&ledger, &[]),
            Ok(Vec::new()),
            "the child released it"
        );
        ledger.note_lease(child, description(0), Some("READ".to_owned()), 2);
        assert_eq!(
            owners(&ledger, &row("READ", 4)),
            Ok(vec![4]),
            "the child's new lease is the child's"
        );
        assert!(
            owners(&ledger, &row("READ", 3)).is_err(),
            "a line naming the parent is not the child's new lease"
        );
        ledger.release(parent, description(0), 0);
        ledger.release(child, description(0), 0);
        assert!(
            owners(&ledger, &row("READ", 4)).is_err(),
            "forgotten with the description"
        );
    }

    /// A refusal names the locks it compared without their objects, which
    /// hold the host's device and inode numbers.
    #[test]
    fn a_multiset_refusal_names_no_host_identity() {
        let process = DetPid::from_raw(3);
        let ofd = fdinfo_rows(&["OFDLCK ADVISORY  READ -1 00:18:7 0 0"]);
        let other = fdinfo_rows(&["OFDLCK ADVISORY  WRITE -1 00:18:7 0 0"]);
        let mut ledger = LockLedger::default();
        ledger.note_locks(process, description(0), vec![ofd[0].lock.clone()], 1);
        let refusal = ledger
            .fdinfo_owners(description(0), &other, &listed_three, &guest_three, None)
            .expect_err("a change Detcore did not see");
        assert!(refusal.contains("OFDLCK ADVISORY WRITE 0-0"), "{refusal}");
        assert!(refusal.contains("OFDLCK ADVISORY READ 0-0"), "{refusal}");
        assert!(!refusal.contains("00:18"), "{refusal}");
    }

    /// Where the ledger's record of the description may be stale, its OFD
    /// and flock lines are refused by name rather than vouched for: after a
    /// lock call through another identity of the file's inode, and while a
    /// table the ledger cannot follow references the description.
    #[test]
    fn a_record_that_may_be_stale_refuses_the_descriptions_lines() {
        let process = DetPid::from_raw(3);
        let ofd = fdinfo_rows(&["OFDLCK ADVISORY  READ -1 00:18:7 0 0"]);
        let ledger = || {
            let mut ledger = LockLedger::default();
            ledger.note_locks(process, description(0), vec![ofd[0].lock.clone()], 1);
            ledger
        };
        assert_eq!(
            ledger().fdinfo_owners(description(0), &ofd, &listed_three, &guest_three, None),
            Ok(vec![-1])
        );
        let mut aliased = ledger();
        aliased.alias_inode(Some("7".to_owned()));
        let refusal = aliased
            .fdinfo_owners(description(0), &ofd, &listed_three, &guest_three, None)
            .expect_err("an aliased inode is refused");
        assert!(refusal.contains("another identity"), "{refusal}");
        let mut opaque = ledger();
        opaque.mark_opaque(process);
        let refusal = opaque
            .fdinfo_owners(description(0), &ofd, &listed_three, &guest_three, None)
            .expect_err("an opaque table is refused");
        assert!(refusal.contains("cannot follow"), "{refusal}");
    }
}
