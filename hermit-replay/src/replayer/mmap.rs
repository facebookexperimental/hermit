/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! `mmap` is a tricky case. When using `MAP_ANONYMOUS` with a file descriptor of
//! -1, we are effectively allocating memory. If ASLR is turned off, this should
//! be deterministic and the mmap can be let through in this case. However, when
//! mapping a file descriptor, things get tricky. Memory writes from one thread
//! can affect the memory reads from another thread. During recording, we should
//! record the entire contents of the buffer. During replay, we need some way to
//! allocate the same size buffer at the same address. We do this by injecting
//!
//! ```ignore
//! mmap(desired_addr, length, flags | MAP_ANONYMOUS, -1, 0)
//! ```
//!
//! in order to get a blank memory map of the right size. We can then fill this
//! with the previously recorded bytes.
//!
//! A `MAP_SHARED` mapping of a file cannot be a copy: Linux backs every shared
//! mapping of one file with the file's own pages, so a store through one is
//! read through all the others. Replay backs each recorded shared file with
//! one file of its own ([`SharedBacking`]) and maps every shared mapping of
//! the file as a real `MAP_SHARED` view of that file at the recorded offset.
//! Overlapping, adjacent, split, shrunk and moved mappings then share exactly
//! the pages Linux shares, because the kernel keeps them as mappings of one
//! file. A mapping of `/dev/zero` is recorded as a mapping of the new shmem
//! object Linux made for it, so it gets a backing of its own, which its
//! copies in forked children share. Recording refuses a mapping of the
//! object's own file (`/proc/<pid>/map_files`).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::fmt::Display;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::fd::RawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;

use reverie::Errno;
use reverie::Guest;
use reverie::Pid;
use reverie::Stack;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Close;
use reverie::syscalls::Madvise;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Mmap;
use reverie::syscalls::Mprotect;
use reverie::syscalls::OFlag;
use reverie::syscalls::Openat;
use reverie::syscalls::PathPtr;
use reverie::syscalls::Prlimit64;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Recvmsg;
use reverie::syscalls::Socketpair;

use super::ReplayerWithHost;
use crate::event::MadviseRefill;
use crate::event::MmapEvent;
use crate::event::SharedMapping;
use crate::host::DescriptorAccess;
use crate::host::RecordHost;

const PAGE_SIZE: usize = 4096;

/// How replay refuses a `MAP_SHARED` file mapping it cannot make a view of
/// the recorded file's backing. A copy in its place would not share stores
/// with the file's other mappings, so the guest would read stale bytes where
/// it read fresh ones while recording, and replay would go on wrong.
pub(super) const SHARED_MAPPING_REFUSAL: &str = "replay refused: replay cannot make a \
    MAP_SHARED file mapping share the file's memory with its other mappings";

pub(super) fn refuse(step: &str, error: impl Display) -> ! {
    panic!("{SHARED_MAPPING_REFUSAL}: {step}: {error}")
}

/// How replay refuses a recorded file mapping it cannot put at the address
/// the recording gave it, because the replayed guest already maps part of
/// that range (`EEXIST`). Anywhere else the guest would find the mapping at
/// another address than it was given while recording.
pub(super) const MAPPING_PLACEMENT_REFUSAL: &str = "replay refused: the address range \
    a recorded mapping occupied is already mapped in the replayed guest";

/// The flags that put a replayed file mapping exactly at its recorded
/// address. A guest that asked for a fixed address keeps what it asked for:
/// `MAP_FIXED` replaced the mappings in the range while recording, and does
/// so again. Every other mapping gets `MAP_FIXED_NOREPLACE`. The recorded
/// address must not be a hint: Linux takes a free hint only where its own
/// placement agrees, and a file system that aligns large mappings
/// (`thp_get_unmapped_area`) asks for the length plus 2 MiB at the hint, so
/// a recorded mapping that ends where the next mapping starts lands
/// elsewhere though its range is free.
///
/// Whether or not the guest asked for a fixed address, a mapping made with
/// `MAP_SHARED_VALIDATE` is placed as `MAP_SHARED`, and the one flag only
/// `MAP_SHARED_VALIDATE` admits, `MAP_SYNC`, is dropped (see
/// [`for_replay_backing`]).
fn at_recorded_address(flags: MapFlags) -> MapFlags {
    let flags = for_replay_backing(flags);
    if flags.intersects(MapFlags::MAP_FIXED | MapFlags::MAP_FIXED_NOREPLACE) {
        flags
    } else {
        flags | MapFlags::MAP_FIXED_NOREPLACE
    }
}

/// The flags of a recorded mapping as replay's own memory can take them,
/// which is not the recorded file. `MAP_SHARED_VALIDATE` refuses
/// `MAP_FIXED_NOREPLACE` (`EOPNOTSUPP`: it is not a legacy flag), so it
/// becomes `MAP_SHARED`; the recording's call already passed that
/// validation. `MAP_SYNC`, which only `MAP_SHARED_VALIDATE` admits, is
/// dropped. It makes a DAX file's metadata durable before a write fault
/// completes; it moves no address and changes no byte the guest reads, and
/// the replay backing is a temporary file the tracer deletes, where
/// durability means nothing. Kept, it would fail with `EOPNOTSUPP` on every
/// backing that is not DAX: a memfd, tmpfs, btrfs, or ext4 and XFS without
/// `-o dax`, with or without `MAP_FIXED`.
fn for_replay_backing(flags: MapFlags) -> MapFlags {
    let validate = MapFlags::from_bits_retain(libc::MAP_SHARED_VALIDATE);
    if flags.contains(validate) {
        flags.difference(validate | MapFlags::from_bits_retain(libc::MAP_SYNC))
            | MapFlags::MAP_SHARED
    } else {
        flags
    }
}

/// The result of placing a replayed mapping at `address` with
/// [`at_recorded_address`]'s flags: `EEXIST` is a range the guest already
/// maps, refused by name. A kernel older than `MAP_FIXED_NOREPLACE` (4.17)
/// treats it as a hint and may map elsewhere, which is refused the same way.
fn placed_at(result: Result<i64, Errno>, address: usize, len: usize) -> Result<i64, Errno> {
    let end = address.saturating_add(len);
    match result {
        Err(Errno::EEXIST) => panic!(
            "{MAPPING_PLACEMENT_REFUSAL}: [{address:#x}, {end:#x}): mmap with \
             MAP_FIXED_NOREPLACE failed with EEXIST"
        ),
        Ok(ptr) if ptr as usize != address => panic!(
            "{MAPPING_PLACEMENT_REFUSAL}: [{address:#x}, {end:#x}): the kernel mapped it \
             at {ptr:#x} instead"
        ),
        result => result,
    }
}

/// Failed mappings retain their recorded errno. A successful shared mapping
/// must name its file before replay can create any mapping in the guest.
fn replay_mmap_event(event: Result<MmapEvent, Errno>, flags: MapFlags) -> Result<MmapEvent, Errno> {
    let event = event?;
    if flags.contains(MapFlags::MAP_SHARED) && event.shared.is_none() {
        refuse(
            "read recorded sharing identity",
            "the successful mmap event has none",
        );
    }
    Ok(event)
}

/// A file by device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// A recorded shared file in one replay: the replay's root directory, the
/// container's private root every guest process of the replay shares,
/// whatever PID namespace it is in, and the file's identity in the
/// recording. PID namespaces do not divide a file's pages: Linux keeps one
/// page cache per file, which every process maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SharedFile {
    root: FileId,
    recorded: FileId,
}

/// The memory behind every replay mapping of one recorded shared file.
///
/// Linux keeps one copy of a file's pages, which every shared mapping of it
/// maps, in every process. The backing is that copy: a file this tracer
/// holds, which each replayed shared mapping of the file maps at its recorded
/// offset, in whichever guest process makes it. A fork's child inherits its
/// parent's mappings as mappings of the same file, as Linux has the child map
/// the same file. The backing outlives its mappings until no guest task maps
/// it ([`prune`]), so a mapping made after the others went away starts from a
/// fresh one, filled from its own recorded bytes.
///
/// The backing is a file with a fresh name of its own directly beneath the
/// replay's root, made when the backing is and unlinked when it is dropped,
/// which the guest opens by that name ([`Replayer::open_view`]). The guest
/// learns the name from no call but that injected open: replay answers the
/// guest's directory reads, stats and opens from the recording, which never
/// held it. Where no file can be made there, the backing is a memfd, which
/// only a guest receive can install ([`Replayer::push_descriptor`]).
#[derive(Debug)]
struct SharedBacking {
    file: OwnedFd,
    /// The backing's identity as `stat` gives it.
    file_id: FileId,
    /// The backing's identity as `/proc/<pid>/maps` names a mapping of it,
    /// read from the first view replay makes of it ([`note_view`]): the
    /// device a file system shows there need not be the one `stat` gives (a
    /// btrfs subvolume's `stat` device is its own, its mappings show the file
    /// system's). `None` until it is read, and a backing whose listed
    /// identity is unknown is never pruned, since no listing could show it.
    view: Option<FileId>,
    /// The replay root, as a path descriptor. Held for the backing's life, so
    /// the root's inode cannot be given to another replay's root while the
    /// key names it.
    root: OwnedFd,
    /// The backing's name beneath the root, when it is a file there.
    name: Option<String>,
    /// The replay objects through which the guest writes the recorded file:
    /// the file a descriptor of a mapping named, when replay holds a regular
    /// file of its own there (a file it materialized, or a memfd the guest
    /// made in replay). Each is held open, so its inode cannot name another
    /// file while it is linked here.
    objects: Vec<(FileId, OwnedFd)>,
    /// `eventfd-id`s of placeholder descriptors of mappings of
    /// this file, for descriptors that name no replay object (a
    /// virtual open under the rr-like default). The description
    /// registry owns the pin that keeps each id from being
    /// reused; this list is scrubbed when a description drops.
    placeholders: Vec<String>,
}

impl SharedBacking {
    /// A new backing: a file of a fresh name beneath the replay root `root`,
    /// or a memfd when none can be made there — or directly when
    /// `prefer_memfd` (the rr-like replay default, 6805 slice 4: no
    /// backing file is created in the root at all).
    fn new(root: OwnedFd, prefer_memfd: bool) -> io::Result<Self> {
        let name = backing_name();
        let path = std::ffi::CString::new(name.as_str()).expect("a backing name holds no NUL");
        // SAFETY: the path is a valid C string; the result is checked.
        let fd = if prefer_memfd {
            -1
        } else {
            unsafe {
                libc::openat(
                    root.as_raw_fd(),
                    path.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            }
        };
        let (file, name) = if fd >= 0 {
            // SAFETY: openat returned a new descriptor that nothing else owns.
            (unsafe { OwnedFd::from_raw_fd(fd) }, Some(name))
        } else {
            if !prefer_memfd {
                tracing::debug!(
                    error = %io::Error::last_os_error(),
                    "cannot make a file beneath the replay root; backing a shared file with a memfd"
                );
            }
            // SAFETY: the name is a valid C string; the result is checked.
            let fd = unsafe {
                libc::memfd_create(c"hermit-replay-shared-file".as_ptr(), libc::MFD_CLOEXEC)
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: memfd_create returned a new descriptor that nothing else owns.
            (unsafe { OwnedFd::from_raw_fd(fd) }, None)
        };
        let backing = Self {
            file_id: FileId::of(&File::from(file.try_clone()?).metadata()?),
            view: None,
            file,
            root,
            name,
            objects: Vec::new(),
            placeholders: Vec::new(),
        };
        Ok(backing)
    }
}

impl Drop for SharedBacking {
    fn drop(&mut self) {
        if let Some(name) = &self.name
            && let Err(error) = unlink_backing(self.root.as_fd(), name)
        {
            tracing::debug!(%error, name, "cannot unlink a shared file's backing");
        }
    }
}

type SharedBackings = HashMap<SharedFile, SharedBacking>;

fn shared_backings() -> MutexGuard<'static, SharedBackings> {
    static BACKINGS: OnceLock<Mutex<SharedBackings>> = OnceLock::new();
    BACKINGS
        .get_or_init(Default::default)
        .lock()
        .expect("should not be poisoned: no code panics while holding it")
}

/// Run-owned descriptor-table/description state for placeholder
/// coherence (6805 round 3). Table identity is not derived here:
/// the Detcore lifecycle bridge delivers each new thread's
/// shared-versus-copied relationship, and this state only keeps
/// the replay-specific rows that hang off it. Resolution is by
/// the kernel eventfd id first (a held pin makes the id name
/// exactly one live description); the (table, fd) alias row is a
/// consistency cross-check, never the primary key.
#[derive(Default)]
struct ReplayFileState {
    next_table: u64,
    next_thread: u64,
    /// Stable per-ThreadState membership token -> descriptor table.
    /// The token travels in `ReplayerThreadState`, so an exec that
    /// transfers that state to the leader TID does not alias the
    /// displaced leader's membership merely because both callbacks
    /// name the same physical TID.
    thread_table: BTreeMap<u64, u64>,
    /// Current physical TID -> membership token, for syscall-time
    /// lookups and for a parent lookup at clone delivery. The
    /// post-exec handoff rewrites this map for the survivor token.
    tid_thread: BTreeMap<libc::pid_t, u64>,
    /// Survivor alias rows preserved at Detcore's exec
    /// preparation, by membership token, with one description
    /// reference already taken for each row. After a successful
    /// exec another holder of the old shared table may run before
    /// the survivor's continuation, so the commit installs these
    /// owned rows instead of copying whatever the old table then
    /// holds. A failed exec abandons (and un-counts) them.
    pending_exec: BTreeMap<u64, BTreeMap<RawFd, Alias>>,
    tables: BTreeMap<u64, DescriptorTable>,
    descriptions: BTreeMap<String, OpenDescription>,
}

#[derive(Default)]
struct DescriptorTable {
    users: usize,
    aliases: BTreeMap<RawFd, Alias>,
}

#[derive(Clone)]
struct Alias {
    id: String,
    cloexec: bool,
}

struct OpenDescription {
    recorded: FileId,
    root: FileId,
    #[allow(dead_code, reason = "held open so its eventfd-id cannot be reused")]
    pin: OwnedFd,
    aliases: usize,
}

fn replay_file_state() -> MutexGuard<'static, ReplayFileState> {
    static STATE: OnceLock<Mutex<ReplayFileState>> = OnceLock::new();
    STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poison| {
            // A named refusal can panic while this guard is held
            // (for example binding for a thread with no delivered
            // table). Recover the state so the original refusal is
            // the failure other tasks observe, not a secondary
            // poisoned-lock panic during shutdown.
            poison.into_inner()
        })
}

impl ReplayFileState {
    fn fresh_table(&mut self) -> u64 {
        let id = self.next_table;
        self.next_table += 1;
        self.tables.insert(
            id,
            DescriptorTable {
                users: 0,
                aliases: BTreeMap::new(),
            },
        );
        id
    }

    fn thread_for(&self, tid: Pid) -> Option<u64> {
        self.tid_thread.get(&tid.as_raw()).copied()
    }

    fn table_of_thread(&self, thread: u64) -> Option<u64> {
        self.thread_table.get(&thread).copied()
    }

    fn table_of(&self, tid: Pid) -> Option<u64> {
        self.thread_for(tid)
            .and_then(|thread| self.table_of_thread(thread))
    }

    fn drop_alias(&mut self, id: &str) {
        let Some(description) = self.descriptions.get_mut(id) else {
            return;
        };
        description.aliases = description.aliases.saturating_sub(1);
        if description.aliases == 0 {
            self.descriptions.remove(id);
        }
    }

    fn retire_alias(&mut self, table: u64, fd: RawFd) {
        let Some(alias) = self
            .tables
            .get_mut(&table)
            .and_then(|table| table.aliases.remove(&fd))
        else {
            return;
        };
        self.drop_alias(&alias.id);
    }

    fn drop_pending(&mut self, thread: u64) {
        if let Some(rows) = self.pending_exec.remove(&thread) {
            for alias in rows.values() {
                self.drop_alias(&alias.id);
            }
        }
    }

    fn drop_table(&mut self, table: u64) {
        let Some(table) = self.tables.remove(&table) else {
            return;
        };
        for alias in table.aliases.values() {
            if let Some(description) = self.descriptions.get_mut(&alias.id) {
                description.aliases = description.aliases.saturating_sub(1);
            }
        }
        self.descriptions.retain(|_, d| d.aliases > 0);
    }
}

/// Attaches a new thread to its descriptor table, as delivered by
/// the lifecycle bridge before the child's state exists: shared
/// joins the parent's table, copied clones its alias rows under a
/// fresh table, and the root thread starts one. Returns the
/// stable membership token `init_thread_state` stores in the
/// child's ThreadState; a later exec transfers that state (and
/// thus this membership) even when the physical TID changes.
pub(super) fn table_init(
    child: Pid,
    parent: Option<Pid>,
    init: reverie::DescriptorTableInit,
) -> u64 {
    let mut state = replay_file_state();
    let thread = state.next_thread;
    state.next_thread += 1;
    let table = match init {
        reverie::DescriptorTableInit::Fresh => state.fresh_table(),
        reverie::DescriptorTableInit::SharedWithParent => {
            match parent.and_then(|parent| state.table_of(parent)) {
                Some(table) => table,
                None => state.fresh_table(),
            }
        }
        reverie::DescriptorTableInit::CopiedFromParent => {
            let rows = parent
                .and_then(|parent| state.table_of(parent))
                .and_then(|table| state.tables.get(&table))
                .map(|table| table.aliases.clone())
                .unwrap_or_default();
            let table = state.fresh_table();
            for alias in rows.values() {
                if let Some(description) = state.descriptions.get_mut(&alias.id) {
                    description.aliases += 1;
                }
            }
            if let Some(new_table) = state.tables.get_mut(&table) {
                new_table.aliases = rows;
            }
            table
        }
    };
    if let Some(table) = state.tables.get_mut(&table) {
        table.users += 1;
    }
    state.thread_table.insert(thread, table);
    state.tid_thread.insert(child.as_raw(), thread);
    thread
}

/// The membership token the lifecycle bridge just delivered for
/// `child`, for `init_thread_state` to carry in its ThreadState.
pub(super) fn table_thread_for(child: Pid) -> Option<u64> {
    replay_file_state().thread_for(child)
}

/// Binds descriptor `fd` of `tid`'s table to the description for
/// placeholder identity `id` and recorded file `recorded`,
/// creating the description (and its one pin) on first bind. A
/// live description whose recorded file or run disagrees is a
/// named refusal: one eventfd names one recorded file per run.
pub(super) fn bind_placeholder(
    tid: Pid,
    fd: RawFd,
    id: String,
    pin: OwnedFd,
    recorded: (u64, u64),
    root: (u64, u64),
    cloexec: bool,
) {
    let recorded = FileId {
        device: recorded.0,
        inode: recorded.1,
    };
    let root = FileId {
        device: root.0,
        inode: root.1,
    };
    let mut state = replay_file_state();
    let Some(table) = state.table_of(tid) else {
        refuse(
            "bind a placeholder for a thread with no descriptor table",
            "no table delivered for this thread",
        )
    };
    match state.descriptions.get(&id) {
        Some(description) if description.recorded != recorded || description.root != root => {
            refuse(
                "bind a placeholder to its recorded file",
                format_args!(
                    "placeholder id {id} already names recorded file {:?} of another run/file",
                    description.recorded
                ),
            );
        }
        Some(_) => {}
        None => {
            state.descriptions.insert(
                id.clone(),
                OpenDescription {
                    recorded,
                    root,
                    pin,
                    aliases: 0,
                },
            );
        }
    }
    state.retire_alias(table, fd);
    if let Some(description) = state.descriptions.get_mut(&id) {
        description.aliases += 1;
    }
    if let Some(table) = state.tables.get_mut(&table) {
        table.aliases.insert(fd, Alias { id, cloexec });
    }
    // Rebinding this number may have retired the description that
    // kept a mapped link's eventfd id un-reusable; that link dies
    // with it rather than resolving a later recycled id.
    scrub_link_pins(&state);
}

/// The recorded file a placeholder identity names in this run,
/// with its root key.
fn description_recorded_in(state: &ReplayFileState, id: &str) -> Option<(FileId, FileId)> {
    state
        .descriptions
        .get(id)
        .map(|description| (description.root, description.recorded))
}

/// Resolves placeholder identity `id` on descriptor `fd` of
/// `tid` to its recorded (root, file), cross-checking the alias
/// row when one exists; a mismatch is an error, never a guess.
fn resolve_placeholder(
    state: &ReplayFileState,
    tid: Pid,
    fd: RawFd,
    id: &str,
) -> io::Result<Option<(FileId, FileId)>> {
    let Some(found) = description_recorded_in(state, id) else {
        return Ok(None);
    };
    if let Some(alias) = state
        .table_of(tid)
        .and_then(|table| state.tables.get(&table))
        .and_then(|table| table.aliases.get(&fd))
        && alias.id != id
    {
        return Err(io::Error::other(format!(
            "placeholder identity mismatch: descriptor names eventfd {id} but its alias row names {}",
            alias.id
        )));
    }
    Ok(Some(found))
}

/// Ends the alias at (`tid`'s table, `fd`), as a close does.
pub(super) fn retire_placeholder_binding(tid: Pid, fd: RawFd) {
    let mut state = replay_file_state();
    let Some(table) = state.table_of(tid) else {
        return;
    };
    state.retire_alias(table, fd);
    scrub_link_pins(&state);
}

/// Ends or reflags aliases in `[first, last]` of `tid`'s table,
/// as `close_range` does. A CLOEXEC range only flags them.
pub(super) fn retire_placeholder_bindings_in_range(
    tid: Pid,
    first: RawFd,
    last: RawFd,
    cloexec_only: bool,
) {
    let mut state = replay_file_state();
    let Some(table_id) = state.table_of(tid) else {
        return;
    };
    if cloexec_only {
        if let Some(table) = state.tables.get_mut(&table_id) {
            for (fd, alias) in &mut table.aliases {
                if (first..=last).contains(fd) {
                    alias.cloexec = true;
                }
            }
        }
        return;
    }
    let fds: Vec<RawFd> = state
        .tables
        .get(&table_id)
        .map(|table| {
            table
                .aliases
                .keys()
                .copied()
                .filter(|fd| (first..=last).contains(fd))
                .collect()
        })
        .unwrap_or_default();
    for fd in fds {
        state.retire_alias(table_id, fd);
    }
    scrub_link_pins(&state);
}

/// Sets or clears one alias's close-on-exec bit, as F_SETFD and
/// FIOCLEX/FIONCLEX do.
pub(super) fn set_placeholder_cloexec(tid: Pid, fd: RawFd, cloexec: bool) {
    let mut state = replay_file_state();
    let Some(table) = state.table_of(tid) else {
        return;
    };
    if let Some(alias) = state
        .tables
        .get_mut(&table)
        .and_then(|table| table.aliases.get_mut(&fd))
    {
        alias.cloexec = cloexec;
    }
}

/// Adds an alias row for `newfd` cloned from `oldfd`'s, as every
/// dup form does: the target number's previous alias and link
/// end first (dup2 onto itself keeps its own).
pub(super) fn follow_binding_through_dup(tid: Pid, oldfd: RawFd, newfd: RawFd, cloexec: bool) {
    if oldfd == newfd {
        // Linux `dup2(fd, fd)` is a no-op and leaves FD_CLOEXEC
        // exactly as it was; it does not apply the call's flags.
        return;
    }
    retire_placeholder_binding(tid, newfd);
    let mut state = replay_file_state();
    let Some(table) = state.table_of(tid) else {
        return;
    };
    let Some(mut alias) = state
        .tables
        .get(&table)
        .and_then(|table| table.aliases.get(&oldfd).cloned())
    else {
        return;
    };
    alias.cloexec = cloexec;
    if let Some(description) = state.descriptions.get_mut(&alias.id) {
        description.aliases += 1;
    }
    if let Some(table) = state.tables.get_mut(&table) {
        table.aliases.insert(newfd, alias);
    }
}

/// Joins descriptor `fd` returned by `pidfd_getfd` to the live
/// placeholder description its eventfd id names. The kernel
/// returns a fresh close-on-exec alias of the *same* open file
/// description, so it must independently keep that description
/// (and its pin/backing association) alive after every source
/// alias closes. An untracked or non-placeholder result has no
/// replay placeholder lifetime to join.
pub(super) fn follow_binding_through_pidfd_getfd(tid: Pid, fd: RawFd, id: Option<String>) {
    let Some(id) = id else {
        return;
    };
    let mut state = replay_file_state();
    let Some(table_id) = state.table_of(tid) else {
        return;
    };
    if !state.descriptions.contains_key(&id) {
        return;
    }
    let existing = state
        .tables
        .get(&table_id)
        .and_then(|table| table.aliases.get(&fd).cloned());
    if let Some(existing) = &existing
        && existing.id == id
    {
        if let Some(alias) = state
            .tables
            .get_mut(&table_id)
            .and_then(|table| table.aliases.get_mut(&fd))
        {
            alias.cloexec = true;
        }
        return;
    }
    if let Some(description) = state.descriptions.get_mut(&id) {
        description.aliases += 1;
    }
    if let Some(table) = state.tables.get_mut(&table_id) {
        table.aliases.insert(fd, Alias { id, cloexec: true });
    }
    if let Some(existing) = existing {
        state.drop_alias(&existing.id);
    }
    scrub_link_pins(&state);
}

/// Preserves the survivor alias rows at Detcore's exec
/// preparation, while the exec'ing thread still holds its turn:
/// clones exactly the rows whose numbers Detcore's prepared
/// post-exec table retains and takes one description reference
/// for each, so no later old-table mutation by another sharer
/// can lose or replace the survivor's associations. Committed
/// by [`exec_detach_table`] on success and discarded by
/// [`abandon_exec_table`] on failure.
pub(super) fn prepare_exec_table(tid: Pid, surviving_fds: &[RawFd], unaccounted: bool) {
    let mut state = replay_file_state();
    let Some(thread) = state.thread_for(tid) else {
        return;
    };
    let Some(old_table) = state.table_of_thread(thread) else {
        return;
    };
    state.drop_pending(thread);
    let surviving: std::collections::BTreeSet<RawFd> = surviving_fds.iter().copied().collect();
    // With unaccounted receipts Detcore's survivor set may omit
    // a descriptor it never modelled; keep every non-CLOEXEC row
    // as well rather than losing its association (lost
    // coherence is the only cost of the omission).
    let rows: BTreeMap<RawFd, Alias> = state
        .tables
        .get(&old_table)
        .map(|table| {
            table
                .aliases
                .iter()
                .filter(|(fd, alias)| surviving.contains(fd) || (unaccounted && !alias.cloexec))
                .map(|(fd, alias)| (*fd, alias.clone()))
                .collect()
        })
        .unwrap_or_default();
    for alias in rows.values() {
        if let Some(description) = state.descriptions.get_mut(&alias.id) {
            description.aliases += 1;
        }
    }
    state.pending_exec.insert(thread, rows);
}

/// Discards a failed exec's preserved rows, un-counting their
/// description references; the old table runs on untouched.
pub(super) fn abandon_exec_table(tid: Pid) {
    let mut state = replay_file_state();
    if let Some(thread) = state.thread_for(tid) {
        state.drop_pending(thread);
        scrub_link_pins(&state);
    }
}

/// Detaches the exec'ing thread into the private table Detcore
/// delivered for the successful exec. Its rows are the owned
/// snapshot [`prepare_exec_table`] took at the authoritative
/// transition — never a copy of whatever the old shared table
/// holds by the time the survivor's continuation runs (another
/// holder may have closed or rebound a number meanwhile). Only
/// an exec Detcore did not prepare (a launcher-resolved image)
/// falls back to copying the current rows. This state does not
/// decide close-on-exec or table copying itself; it only moves
/// its replay-specific rows and description references.
pub(super) fn exec_detach_table(tid: Pid, surviving_fds: &[RawFd], unaccounted: bool) {
    let mut state = replay_file_state();
    let Some(thread) = state.thread_for(tid) else {
        return;
    };
    let Some(old_table) = state.table_of_thread(thread) else {
        state.drop_pending(thread);
        return;
    };
    let surviving: std::collections::BTreeSet<RawFd> = surviving_fds.iter().copied().collect();
    let rows: BTreeMap<RawFd, Alias> = match state.pending_exec.remove(&thread) {
        Some(mut pending) => {
            // The snapshot's references were taken at
            // preparation. A number the delivered survivor set
            // does not retain is not installed; un-count it.
            pending.retain(|fd, alias| {
                let keep = unaccounted || surviving.contains(fd);
                if !keep {
                    state.drop_alias(&alias.id);
                }
                keep
            });
            pending
        }
        None => {
            let rows: BTreeMap<RawFd, Alias> = state
                .tables
                .get(&old_table)
                .map(|table| {
                    table
                        .aliases
                        .iter()
                        .filter(|(fd, alias)| {
                            surviving.contains(fd) || (unaccounted && !alias.cloexec)
                        })
                        .map(|(fd, alias)| (*fd, alias.clone()))
                        .collect()
                })
                .unwrap_or_default();
            // Take the survivor table's references first. If
            // another user still holds the old table, its rows
            // keep their own references and only this thread's
            // *user* count leaves it below. If this was its last
            // user, dropping it after the copy decrements all old
            // rows: surviving rows net to the same count, while
            // dropped rows lose their one reference. Reversing
            // this order transiently drops sole-owner descriptions
            // (and their pins) before the survivor rows are counted.
            for alias in rows.values() {
                if let Some(description) = state.descriptions.get_mut(&alias.id) {
                    description.aliases += 1;
                }
            }
            rows
        }
    };
    let new_table = state.fresh_table();
    if let Some(table) = state.tables.get_mut(&new_table) {
        table.users = 1;
        table.aliases = rows;
    }
    state.thread_table.insert(thread, new_table);

    let drop_old = match state.tables.get_mut(&old_table) {
        Some(table) => {
            table.users = table.users.saturating_sub(1);
            table.users == 0
        }
        None => false,
    };
    if drop_old {
        state.drop_table(old_table);
    }
    scrub_link_pins(&state);
}

/// Rebinds a transferred ThreadState's membership token to the
/// physical TID it runs under after exec. The token (not the old
/// TID) is the membership identity, so the displaced leader's
/// exit callback, also delivered under this TID with *its* state
/// token, cannot release the survivor's table.
pub(super) fn exec_thread_handoff(thread: Option<u64>, tid: Pid) {
    let Some(thread) = thread else {
        return;
    };
    let mut state = replay_file_state();
    if !state.thread_table.contains_key(&thread) {
        return;
    }
    state.tid_thread.retain(|_, candidate| *candidate != thread);
    state.tid_thread.insert(tid.as_raw(), thread);
}

/// Releases the membership carried by one exiting ThreadState,
/// identified by its stable token rather than the physical TID
/// in the callback. The table's last user drops it and aliases.
pub(super) fn release_table_thread(thread: u64) {
    let mut state = replay_file_state();
    state.drop_pending(thread);
    let Some(table) = state.thread_table.remove(&thread) else {
        return;
    };
    state.tid_thread.retain(|_, candidate| *candidate != thread);
    let drop_it = match state.tables.get_mut(&table) {
        Some(table) => {
            table.users = table.users.saturating_sub(1);
            table.users == 0
        }
        None => false,
    };
    if drop_it {
        state.drop_table(table);
    }
    scrub_link_pins(&state);
}

/// Removes one run's descriptions (and the alias rows naming
/// them) at materialization-scope drop, leaving other runs'
/// state untouched.
pub(super) fn clear_file_state_for_root(root: (u64, u64)) {
    let root = FileId {
        device: root.0,
        inode: root.1,
    };
    let mut state = replay_file_state();
    state.descriptions.retain(|_, d| d.root != root);
    let live: std::collections::HashSet<String> = state.descriptions.keys().cloned().collect();
    for table in state.tables.values_mut() {
        table.aliases.retain(|_, alias| live.contains(&alias.id));
    }
    scrub_link_pins(&state);
}

/// Drops mapped-link placeholder ids whose description is gone:
/// a link pin must not outlive the description whose identity it
/// kept un-reusable.
fn scrub_link_pins(state: &ReplayFileState) {
    for backing in shared_backings().values_mut() {
        backing
            .placeholders
            .retain(|id| state.descriptions.contains_key(id));
    }
}

/// Every guest task replay has started (`track_task`), whose mappings decide
/// which backings are still mapped ([`prune`]).
fn tracked_tasks() -> MutexGuard<'static, std::collections::BTreeSet<i32>> {
    static TASKS: OnceLock<Mutex<std::collections::BTreeSet<i32>>> = OnceLock::new();
    TASKS
        .get_or_init(Default::default)
        .lock()
        .expect("should not be poisoned: no code panics while holding it")
}

/// Remembers guest task `tid`, which replay has just started, as one whose
/// mappings keep backings alive.
pub(super) fn track_task(tid: i32) {
    tracked_tasks().insert(tid);
}

/// Adds the files a `/proc/<pid>/maps` listing maps to `mapped`.
fn add_mapped_files(maps: &str, mapped: &mut HashSet<FileId>) {
    for line in maps.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(_range), Some(_perms), Some(_offset), Some(device), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let Some((major, minor)) = device.split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor), Ok(inode)) = (
            u32::from_str_radix(major, 16),
            u32::from_str_radix(minor, 16),
            inode.parse::<u64>(),
        ) else {
            continue;
        };
        if inode != 0 {
            mapped.insert(FileId {
                device: libc::makedev(major, minor),
                inode,
            });
        }
    }
}

/// The file a `/proc/<pid>/maps` listing shows mapped at `address`, the start
/// of a mapping.
fn mapping_at(maps: &str, address: usize) -> Option<FileId> {
    let line = maps.lines().find(|line| {
        line.split_once('-')
            .and_then(|(start, _)| usize::from_str_radix(start, 16).ok())
            == Some(address)
    })?;
    let mut mapped = HashSet::new();
    add_mapped_files(line, &mut mapped);
    mapped.into_iter().next()
}

/// Remembers how `/proc/<tid>/maps` names `file`'s backing, from the view of
/// it guest task `tid` has just mapped at `address`.
fn note_view(file: SharedFile, tid: Pid, address: usize) {
    let shown = std::fs::read_to_string(format!("/proc/{}/maps", tid.as_raw()))
        .ok()
        .and_then(|maps| mapping_at(&maps, address));
    match (shown, shared_backings().get_mut(&file)) {
        (Some(shown), Some(backing)) => backing.view = Some(shown),
        // Kept until a later view shows how it is listed (`SharedBacking::view`).
        (None, Some(backing)) => tracing::debug!(
            ?file,
            stat = ?backing.file_id,
            "cannot read how a backing's view is listed"
        ),
        (_, None) => {}
    }
}

/// The files the tasks `tids` map, read with `maps` (`/proc/<tid>/maps`),
/// and the tasks that are gone, whose listing does not exist. `None` when any
/// other listing could not be read: the result would be incomplete, and a
/// backing missing from it may still be mapped.
fn mapped_files(
    tids: impl IntoIterator<Item = i32>,
    maps: impl Fn(i32) -> io::Result<String>,
) -> (Option<HashSet<FileId>>, Vec<i32>) {
    let mut mapped = HashSet::new();
    let mut gone = Vec::new();
    for tid in tids {
        match maps(tid) {
            Ok(listing) => add_mapped_files(&listing, &mut mapped),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                gone.push(tid)
            }
            Err(error) => {
                tracing::debug!(tid, %error, "cannot list a guest task's mappings");
                return (None, gone);
            }
        }
    }
    (Some(mapped), gone)
}

/// Drops the backings no tracked guest task maps any more. A later mapping of
/// the file starts from a new backing and its own recorded bytes, which are
/// the file's contents when it was made. Only a complete listing drops
/// anything: when any task's mappings cannot be read, every backing is kept,
/// since keeping an unmapped one until the tracer exits costs only memory and
/// dropping a mapped one would end its sharing.
fn prune(backings: &mut SharedBackings) {
    if backings.is_empty() {
        return;
    }
    let tids: Vec<i32> = tracked_tasks().iter().copied().collect();
    let (mapped, gone) = mapped_files(tids, |tid| {
        std::fs::read_to_string(format!("/proc/{tid}/maps"))
    });
    {
        let mut tasks = tracked_tasks();
        for tid in gone {
            tasks.remove(&tid);
        }
    }
    retain_mapped(backings, mapped.as_ref());
}

/// Keeps the backings `mapped` names, or every backing when the listing is
/// incomplete (`None`).
fn retain_mapped(backings: &mut SharedBackings, mapped: Option<&HashSet<FileId>>) {
    if let Some(mapped) = mapped {
        backings.retain(|_, backing| backing.view.is_none_or(|view| mapped.contains(&view)));
    }
}

/// How a guest process opens a backing for a view of it.
enum Opening {
    /// By its name beneath the replay root, which is the process's root.
    Name(String),
    /// By a link of that name into the process's own root, made for the open
    /// only: the process chrooted away from the replay root (`real_root`).
    Link { real_root: OwnedFd, name: String },
    /// By a receive: the backing is a memfd, which no name reaches.
    Receive,
}

/// A shared file's backing, at least `end` bytes long, made if replay holds
/// none: a duplicate of its file, and how guest process `pid` opens it. The
/// backing belongs to the replay, by the replay's real root (its
/// `TempChroot`, `super::replay_root_of`) whatever root the process chrooted
/// into, and is made beneath that real root; without a known replay root,
/// the process's own root stands for it.
fn backing_of(
    pid: Pid,
    recorded: FileId,
    end: u64,
    prefer_memfd: bool,
) -> io::Result<(SharedFile, File, Opening)> {
    let own = FileId::of(&std::fs::metadata(format!("/proc/{}/root", pid.as_raw()))?);
    let (root, real_root) = match super::replay_root_of(pid) {
        Some(((device, inode), real_root)) => (FileId { device, inode }, Some(real_root)),
        None => (own, None),
    };
    let file = SharedFile { root, recorded };
    let (backing, opening) = {
        let mut backings = shared_backings();
        prune(&mut backings);
        let backing = match backings.entry(file) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(SharedBacking::new(
                match real_root {
                    Some(real_root) => real_root,
                    None => crate::record_replay_path::open_process_root(pid)?,
                },
                prefer_memfd,
            )?),
        };
        let opening = match &backing.name {
            None => Opening::Receive,
            Some(name) if own == root => Opening::Name(name.clone()),
            Some(name) => Opening::Link {
                real_root: backing.root.try_clone()?,
                name: name.clone(),
            },
        };
        (backing.file.try_clone()?, opening)
    };
    let backing = File::from(backing);
    if backing.metadata()?.len() < end {
        backing.set_len(end)?;
    }
    Ok((file, backing, opening))
}

/// A link of a backing's name into a chrooted guest's root, for one open;
/// dropping it unlinks it.
struct BackingAlias {
    root: OwnedFd,
    name: String,
}

impl BackingAlias {
    /// Links `name` beneath `real_root` as a fresh name beneath `root`.
    fn link(real_root: BorrowedFd<'_>, name: &str, root: OwnedFd) -> io::Result<Self> {
        let alias = backing_name();
        let (source, target) = (
            std::ffi::CString::new(name).expect("a backing name holds no NUL"),
            std::ffi::CString::new(alias.as_str()).expect("a backing name holds no NUL"),
        );
        // SAFETY: both names are valid C strings and both descriptors are open.
        let linked = unsafe {
            libc::linkat(
                real_root.as_raw_fd(),
                source.as_ptr(),
                root.as_raw_fd(),
                target.as_ptr(),
                0,
            )
        };
        if linked != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { root, name: alias })
    }
}

impl Drop for BackingAlias {
    fn drop(&mut self) {
        if let Err(error) = unlink_backing(self.root.as_fd(), &self.name) {
            tracing::debug!(%error, name = self.name, "cannot unlink a backing's alias");
        }
    }
}

/// The descriptor of `backing` a receive hands the guest for a mapping of a
/// descriptor opened with `access`: one reopened read-only for a read-only
/// one, so the guest never holds the backing open for writing where the
/// recording did not, and the backing itself otherwise.
fn handed_descriptor(backing: &File, access: i32) -> io::Result<OwnedFd> {
    if access & libc::O_ACCMODE != libc::O_RDONLY {
        return Ok(backing.try_clone()?.into());
    }
    let path = std::ffi::CString::new(format!("/proc/self/fd/{}", backing.as_raw_fd()))
        .expect("a descriptor path holds no NUL");
    // SAFETY: the path is a valid C string; the result is checked.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The replay object descriptor `fd` of thread `tid` names, if it is a
/// regular file of its own: an eventfd or other anonymous inode that stands
/// in for a file shares its inode with every other one, so it names nothing.
fn replay_object(tid: Pid, fd: RawFd) -> io::Result<Option<FileId>> {
    let path = format!("/proc/{}/fd/{fd}", tid.as_raw());
    replay_object_with(std::fs::metadata(&path), || std::fs::read_link(&path))
}

fn replay_object_with(
    metadata: io::Result<std::fs::Metadata>,
    read_link: impl FnOnce() -> io::Result<std::path::PathBuf>,
) -> io::Result<Option<FileId>> {
    let metadata = metadata?;
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    let target = read_link()?;
    let anonymous = target
        .as_os_str()
        .as_encoded_bytes()
        .starts_with(b"anon_inode:");
    Ok((!anonymous).then(|| FileId::of(&metadata)))
}

/// Links the replay object descriptor `fd` of thread `tid` in process `pid`
/// names to `file`'s backing, so that replayed writes through it reach the
/// backing too.
fn link_object<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    file: SharedFile,
    pid: Pid,
    tid: Pid,
    fd: RawFd,
) -> io::Result<()> {
    let object = replay_object(tid, fd)?;
    if object.is_none() {
        // No replay object: under the rr-like default the descriptor
        // may be a placeholder eventfd for a virtual open. Link it
        // only when its virtual open bound it to this recorded file:
        // a placeholder with no binding (a /dev/zero descriptor, each
        // of whose mappings is a distinct recorded object through
        // the same descriptor) cannot be keyed by descriptor at
        // all, and writes through it are not regular-file writes.
        // The duplicate pin keeps the eventfd id from being reused
        // while the link lives (Astra B1).
        if let Some(id) = super::placeholder_eventfd_id::<H, G>(access, fd)?
            && description_recorded_in(&replay_file_state(), &id)
                == Some((file.root, file.recorded))
        {
            return link_placeholder_in(&mut shared_backings(), file, id);
        }
        return Ok(());
    }
    link_object_in(&mut shared_backings(), file, object, || {
        H::duplicate_guest_thread_fd(access, pid, tid, fd)
    })
}

/// Links placeholder eventfd `id` to `file`'s backing, with the same
/// one-name-one-file rule as [`link_object_in`]. `pin` is a duplicate
/// of the placeholder held open for the link's life: the kernel
/// reuses an eventfd id once its last descriptor closes, so only the
/// pin keeps the name from coming to name another descriptor while
/// it is linked here (Astra B1).
fn link_placeholder_in(
    backings: &mut SharedBackings,
    file: SharedFile,
    id: String,
) -> io::Result<()> {
    if backings
        .iter()
        .any(|(other, backing)| *other != file && backing.placeholders.contains(&id))
    {
        return Err(io::Error::other(
            "replay object already backs another shared file",
        ));
    }
    let Some(backing) = backings.get_mut(&file) else {
        return Err(io::Error::other(
            "shared file backing disappeared before object pinning",
        ));
    };
    if !backing.placeholders.contains(&id) {
        backing.placeholders.push(id);
    }
    Ok(())
}

fn link_object_in(
    backings: &mut SharedBackings,
    file: SharedFile,
    object: Option<FileId>,
    pin: impl FnOnce() -> io::Result<OwnedFd>,
) -> io::Result<()> {
    let Some(object) = object else {
        return Ok(());
    };
    if backings.iter().any(|(other, backing)| {
        *other != file && backing.objects.iter().any(|(id, _)| *id == object)
    }) {
        // One replay object names one recorded file. Two names would mean
        // replay lost track of a descriptor; writes through it reach neither.
        return Err(io::Error::other(
            "replay object already backs another shared file",
        ));
    }
    let Some(backing) = backings.get_mut(&file) else {
        return Err(io::Error::other(
            "shared file backing disappeared before object pinning",
        ));
    };
    if backing.objects.iter().any(|(id, _)| *id == object) {
        return Ok(());
    }
    backing.objects.push((object, pin()?));
    Ok(())
}

/// The replay-root identity `backing_of` keys this task's
/// backings by: the replay's real root when known, else the
/// process's own root. Recorded-file resolution must carry the
/// same key, or two runs sharing a recorded identity could select
/// each other's backing.
pub(super) fn root_file_id(tid: Pid) -> io::Result<(u64, u64)> {
    match super::replay_root_of(tid) {
        Some((identity, _)) => Ok(identity),
        None => {
            let identity = FileId::of(&std::fs::metadata(format!("/proc/{}/root", tid.as_raw()))?);
            Ok((identity.device, identity.inode))
        }
    }
}

/// The backing that descriptor `fd` of thread `tid` writes, if it names a
/// replay object linked to one. `tid`'s own descriptor table is the one
/// read: a thread made without `CLONE_FILES` has a table of its own.
/// The placeholder identity is read through the same run-bound
/// descriptor interface that registered it (Astra B5): a failed
/// required lookup is an error, never "no backing".
fn object_backing<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    tid: Pid,
    fd: RawFd,
) -> io::Result<Option<File>> {
    // Lock order is file state before backings everywhere (the
    // retire paths scrub backing links while holding the state).
    let file_state = replay_file_state();
    let backings = shared_backings();
    // A placeholder descriptor names no replay object; resolve it by
    // the eventfd id a shared view linked for it, or by the recorded
    // file its virtual open bound it to, before the file-identity
    // lookup real descriptors take. The fdinfo read happens only
    // when a placeholder link or binding could resolve it.
    // No backing can resolve anything until a shared mapping has
    // made one, so the fdinfo read is skipped entirely then: this
    // lookup sits on every replayed regular-file write.
    let want_id = !backings.is_empty()
        && (backings
            .values()
            .any(|backing| !backing.placeholders.is_empty())
            || !file_state.descriptions.is_empty());
    let id = if want_id {
        match H::fdinfo_text_at(access, fd)? {
            Some(fdinfo) => super::parse_eventfd_id(&fdinfo),
            None => None,
        }
    } else {
        None
    };
    if let Some(id) = &id
        && let Some(backing) =
            placeholder_backing_for(&file_state, &backings, tid, fd, id, OwnedFd::try_clone)?
    {
        return Ok(Some(backing));
    }
    object_backing_in(&backings, || replay_object(tid, fd), OwnedFd::try_clone)
}

/// The linked backing for an inspected placeholder id, only
/// where that link names `expected`. A failed required identity
/// inspection propagates; it is never "no backing".
fn placeholder_backing_in(
    backings: &SharedBackings,
    expected: SharedFile,
    inspect: impl FnOnce() -> io::Result<Option<String>>,
    duplicate: impl Fn(&OwnedFd) -> io::Result<OwnedFd>,
) -> io::Result<Option<File>> {
    if backings.is_empty() {
        return Ok(None);
    }
    let Some(id) = inspect()? else {
        return Ok(None);
    };
    let Some((linked_file, backing)) = backings
        .iter()
        .find(|(_, backing)| backing.placeholders.contains(&id))
    else {
        return Ok(None);
    };
    if *linked_file != expected {
        return Err(io::Error::other(format!(
            "placeholder identity mismatch: eventfd {id} is linked to {linked_file:?} \
             but its live description names {expected:?}"
        )));
    }
    Ok(Some(File::from(duplicate(&backing.file)?)))
}

/// The backing for placeholder `id` on (`tid`, `fd`), through
/// the production resolution path: kernel identity first, the
/// alias row as a cross-check, and a mapped link only for the
/// same recorded file that live description still names. A
/// stale link left by a dropped description resolves nothing,
/// so a recycled eventfd id cannot write the old file.
fn placeholder_backing_for(
    state: &ReplayFileState,
    backings: &SharedBackings,
    tid: Pid,
    fd: RawFd,
    id: &str,
    duplicate: impl Fn(&OwnedFd) -> io::Result<OwnedFd>,
) -> io::Result<Option<File>> {
    let Some((root, recorded)) = resolve_placeholder(state, tid, fd, id)? else {
        return Ok(None);
    };
    let file = SharedFile { root, recorded };
    if let Some(backing) =
        placeholder_backing_in(backings, file, || Ok(Some(id.to_owned())), &duplicate)?
    {
        return Ok(Some(backing));
    }
    let Some(backing) = backings.get(&file) else {
        return Ok(None);
    };
    Ok(Some(File::from(duplicate(&backing.file)?)))
}

fn object_backing_in(
    backings: &SharedBackings,
    inspect: impl FnOnce() -> io::Result<Option<FileId>>,
    duplicate: impl FnOnce(&OwnedFd) -> io::Result<OwnedFd>,
) -> io::Result<Option<File>> {
    if backings.is_empty() {
        return Ok(None);
    }
    let Some(object) = inspect()? else {
        return Ok(None);
    };
    let Some(backing) = backings
        .values()
        .find(|backing| backing.objects.iter().any(|(id, _)| *id == object))
    else {
        return Ok(None);
    };
    Ok(Some(File::from(duplicate(&backing.file)?)))
}

/// Resolve a required side effect before treating a missing association as a
/// no-op. The lookup has returned and released its registry lock before a
/// failure becomes a named refusal.
fn shared_write_target(lookup: impl FnOnce() -> io::Result<Option<File>>) -> Option<File> {
    lookup().unwrap_or_else(|error| refuse("look up the shared file's backing", error))
}

fn pin_shared_object(pin: impl FnOnce() -> io::Result<()>) {
    pin().unwrap_or_else(|error| refuse("pin the shared file's replay object", error));
}

/// Whether replayed writes through descriptor `fd` of thread `tid` reach a
/// shared file's backing.
pub(super) fn writes_shared_backing<H: RecordHost>(
    access: &DescriptorAccess<'_, H, ()>,
    tid: Pid,
    fd: RawFd,
) -> bool {
    shared_write_target(|| object_backing(access, tid, fd)).is_some()
}

/// Applies a replayed write of `bytes` at `offset` through descriptor `fd` of
/// thread `tid` to the backing of the shared file it names, as Linux applies
/// a write to the pages every mapping of the file maps.
pub(super) fn write_shared_backing<H: RecordHost>(
    access: &DescriptorAccess<'_, H, ()>,
    tid: Pid,
    fd: RawFd,
    bytes: &[u8],
    offset: u64,
) -> io::Result<()> {
    match shared_write_target(|| object_backing(access, tid, fd)) {
        Some(backing) => backing.write_all_at(bytes, offset),
        None => Ok(()),
    }
}

/// Applies a replayed `ftruncate` to `length` through descriptor `fd` of
/// thread `tid` to the backing of the shared file it names: the bytes past
/// `length` read as zeros again, as Linux drops a truncated file's pages.
/// The backing keeps its size, so a mapping past the end reads zeros where
/// Linux would raise SIGBUS, as replay's copies always did.
pub(super) fn truncate_shared_backing<H: RecordHost>(
    access: &DescriptorAccess<'_, H, ()>,
    tid: Pid,
    fd: RawFd,
    length: u64,
) -> io::Result<()> {
    let Some(backing) = shared_write_target(|| object_backing(access, tid, fd)) else {
        return Ok(());
    };
    truncate_backing_file(&backing, length)
}

/// Applies a replayed hole-punching/zeroing `fallocate` through
/// descriptor `fd` of thread `tid` to the backing it names, as one
/// sparse kernel operation on the backing file: the range is
/// resolved once and never materialized as allocated zero writes,
/// however large `len` is (Astra round-2 finding 2). No backing,
/// no work.
pub(super) fn punch_shared_backing<H: RecordHost>(
    access: &DescriptorAccess<'_, H, ()>,
    tid: Pid,
    fd: RawFd,
    mode: libc::c_int,
    offset: u64,
    len: u64,
) -> io::Result<()> {
    let Some(backing) = shared_write_target(|| object_backing(access, tid, fd)) else {
        return Ok(());
    };
    let (offset, len) = (
        libc::off_t::try_from(offset).map_err(io::Error::other)?,
        libc::off_t::try_from(len).map_err(io::Error::other)?,
    );
    // SAFETY: backing is an open file; mode/offset/len are the
    // recorded call's own, which Linux accepted.
    let result = unsafe { libc::fallocate(backing.as_raw_fd(), mode, offset, len) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::EOPNOTSUPP) {
        return Err(error);
    }
    // No sparse punch on this filesystem: zero only the part of
    // the range the backing actually holds, bounded by its size.
    let size = backing.metadata()?.len();
    let start = u64::try_from(offset).map_err(io::Error::other)?;
    if start >= size {
        return Ok(());
    }
    let end = start
        .saturating_add(u64::try_from(len).map_err(io::Error::other)?)
        .min(size);
    let zeros = vec![0u8; 64 * 1024];
    let mut at = start;
    while at < end {
        let chunk = usize::try_from(end - at).map_or(zeros.len(), |left| left.min(zeros.len()));
        backing.write_all_at(&zeros[..chunk], at)?;
        at += chunk as u64;
    }
    Ok(())
}

/// Truncates the backing of recorded file `recorded`, if one exists,
/// as a successful virtual `O_TRUNC` open of that file does (Astra
/// B2): the recorded result stands either way, and mapped loads
/// must not keep reading bytes the truncation dropped.
pub(super) fn truncate_recorded_backing(tid: Pid, recorded: (u64, u64)) -> io::Result<()> {
    truncate_recorded_backing_to(tid, recorded, 0)
}

/// Truncates the backing of recorded file `recorded` in `tid`'s
/// replay run to `length`, if one exists.
pub(super) fn truncate_recorded_backing_to(
    tid: Pid,
    recorded: (u64, u64),
    length: u64,
) -> io::Result<()> {
    let recorded = FileId {
        device: recorded.0,
        inode: recorded.1,
    };
    let root = root_file_id(tid).map(|(device, inode)| FileId { device, inode })?;
    let backings = shared_backings();
    let Some(backing) = backings
        .get(&SharedFile { root, recorded })
        .map(|backing| backing.file.try_clone())
    else {
        return Ok(());
    };
    truncate_backing_file(&File::from(backing?), length)
}

fn truncate_backing_file(backing: &File, length: u64) -> io::Result<()> {
    let size = backing.metadata()?.len();
    if length >= size {
        return Ok(());
    }
    let (start, len) = (
        libc::off_t::try_from(length).map_err(io::Error::other)?,
        libc::off_t::try_from(size - length).map_err(io::Error::other)?,
    );
    // SAFETY: backing is an open file; the range is checked above.
    let result = unsafe {
        libc::fallocate(
            backing.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            start,
            len,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::EOPNOTSUPP) {
        return Err(error);
    }
    // A file system that punches no holes: the same zeros, written.
    let zeros = vec![0u8; 64 * 1024];
    let mut offset = length;
    while offset < size {
        let chunk =
            usize::try_from(size - offset).map_or(zeros.len(), |left| left.min(zeros.len()));
        backing.write_all_at(&zeros[..chunk], offset)?;
        offset += chunk as u64;
    }
    Ok(())
}

/// The value of `field` (such as `Seccomp_filters`) in a `/proc/<pid>/status`
/// listing.
fn status_field(status: &str, field: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        line.strip_prefix(field)?
            .strip_prefix(':')?
            .trim()
            .parse()
            .ok()
    })
}

/// Whether the calls replay adds to a guest to make a view (`openat`, `mmap`
/// and `close`; `prlimit64` at a full table; `socketpair` and `recvmsg` on the
/// fallback) can meet no seccomp filter but Reverie's own, from the tracer's
/// own status listing `tracer`, or why not. The guest cannot install a filter
/// (Detcore refuses `seccomp(2)` and `PR_SET_SECCOMP`), so its filters are
/// Reverie's, which admits Reverie's injections, and those the tracer
/// inherited from whatever launched it. Such a filter is unknown: whatever it
/// allowed of the recorded calls, it may kill or trap a call replay adds, at
/// Reverie's injection address, before any named refusal. The command line
/// refuses to start under one unless `--unsafe-ignore-host-seccomp` admits
/// it, and a library caller of replay is not checked there.
fn injected_calls_admitted(tracer: &str) -> Result<(), String> {
    match status_field(tracer, "Seccomp") {
        None | Some(0) => Ok(()),
        Some(mode) => Err(format!(
            "the replay runs under a seccomp filter it inherited from whatever launched it \
             (Seccomp: {mode}, Seccomp_filters: {}), which is not known to allow the calls \
             replay would add to the guest to make the view, and could kill or trap one",
            status_field(tracer, "Seccomp_filters").map_or("unknown".to_owned(), |n| n.to_string())
        )),
    }
}

/// `injected_calls_admitted` for this tracer thread.
fn tracer_admits_injected_calls() -> Result<(), String> {
    let path = "/proc/thread-self/status";
    injected_calls_admitted(
        &std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?,
    )
}

/// A name for a backing beneath the replay root: one no guest file is likely
/// to have, and never the same twice in this tracer.
fn backing_name() -> String {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        ".hermit-shared-file-{}-{nanos:x}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Unlinks `name` beneath the directory `root`.
fn unlink_backing(root: BorrowedFd<'_>, name: &str) -> io::Result<()> {
    let name = std::ffi::CString::new(name).expect("a view name holds no NUL");
    // SAFETY: the path is a valid C string and the descriptor is open.
    if unsafe { libc::unlinkat(root.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sends `fd` over the datagram socket `socket` in one `SCM_RIGHTS` message.
fn send_descriptor(socket: BorrowedFd<'_>, fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: all-zero is a valid `msghdr`.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = space;
    // SAFETY: the control buffer has room for one header and one descriptor,
    // so CMSG_FIRSTHDR names a header inside it.
    unsafe {
        let message = libc::CMSG_FIRSTHDR(&header);
        (*message).cmsg_level = libc::SOL_SOCKET;
        (*message).cmsg_type = libc::SCM_RIGHTS;
        (*message).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
        std::ptr::write_unaligned(libc::CMSG_DATA(message).cast::<RawFd>(), fd.as_raw_fd());
    }
    // SAFETY: header and the buffers it names live until the call returns.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
    match sent {
        1 => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        sent => Err(io::Error::other(format!(
            "sendmsg sent {sent} bytes, not 1"
        ))),
    }
}

/// The `msghdr` of a one-byte receive: one `iovec` at guest address `iov`
/// and a control buffer of `control_len` bytes at guest address `control`.
fn receive_header(iov: usize, control: usize, control_len: usize) -> libc::msghdr {
    // SAFETY: all-zero is a valid `msghdr`.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = iov as *mut libc::iovec;
    header.msg_iovlen = 1;
    header.msg_control = control as *mut libc::c_void;
    header.msg_controllen = control_len;
    header
}

/// The one descriptor a receive delivered, from the bytes of its `msghdr`
/// and its control buffer after the call, or why there is none.
fn received_descriptor(header: &[u8], control: &[u8]) -> Result<RawFd, String> {
    assert_eq!(header.len(), size_of::<libc::msghdr>());
    // SAFETY: the bytes are a `msghdr`, read without alignment; its pointers
    // are guest addresses and are not followed.
    let header: libc::msghdr = unsafe { std::ptr::read_unaligned(header.as_ptr().cast()) };
    if header.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err("the descriptor did not fit the receiver's table (MSG_CTRUNC)".into());
    }
    // SAFETY: CMSG_LEN only computes a size.
    let one = unsafe { libc::CMSG_LEN(size_of::<RawFd>() as u32) } as usize;
    // SAFETY: as above.
    let data = unsafe { libc::CMSG_LEN(0) } as usize;
    if header.msg_controllen < one || control.len() < one {
        return Err(format!(
            "{} control bytes name no descriptor",
            header.msg_controllen
        ));
    }
    // SAFETY: the buffer holds at least one `cmsghdr`, read without alignment.
    let message: libc::cmsghdr = unsafe { std::ptr::read_unaligned(control.as_ptr().cast()) };
    if message.cmsg_level != libc::SOL_SOCKET
        || message.cmsg_type != libc::SCM_RIGHTS
        || message.cmsg_len != one
    {
        return Err(format!("unexpected control message {message:?}"));
    }
    Ok(RawFd::from_ne_bytes(
        control[data..data + size_of::<RawFd>()]
            .try_into()
            .expect("a descriptor is four bytes"),
    ))
}

/// The guest's own descriptor of a backing, made by
/// [`Replayer::push_descriptor`], and the descriptor limit to put back once
/// it is closed, if the push had to raise it.
struct GuestDescriptor {
    fd: RawFd,
    restore: Option<libc::rlimit64>,
}

impl<H: RecordHost> ReplayerWithHost<H> {
    pub(super) async fn handle_mmap<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Mmap,
    ) -> Result<i64, Errno> {
        let flags = syscall.flags();

        // Let anonymous mappings through. This should already be deterministic
        // because ASLR is disabled.
        if flags.contains(MapFlags::MAP_ANONYMOUS) {
            return guest.inject_with_retry(syscall).await;
        }

        // Get the event. We need to know what pointer to use for the map.
        let event = replay_mmap_event(next_event!(guest, Mmap), flags)?;

        // This is safe since we only record non-NULL pointers.
        let addr = unsafe { AddrMut::<u8>::from_raw_unchecked(event.addr) };

        let len = syscall.len();
        let prot = syscall.prot();

        if let Some(shared) = event.shared
            && flags.contains(MapFlags::MAP_SHARED)
        {
            return Ok(self
                .map_shared_view(guest, syscall, event.addr, &event.buf, shared)
                .await);
        }

        // On replay, we can't actually map the original file because it may not
        // exist. Instead, change this to be an anonymous mapping and write the
        // bytes that we recorded to it. This has the same effect, but without
        // requiring to map a real file.
        //
        // Write permission is also needed to be able to write the recorded
        // bytes to the mapping. After the data has been written, it can be
        // reset to the original protection value with a call to `mprotect`.
        let mapped = guest
            .inject_with_retry(
                syscall
                    .with_addr(Some(addr.cast::<libc::c_void>().into()))
                    .with_prot(prot | ProtFlags::PROT_WRITE)
                    .with_flags(at_recorded_address(flags | MapFlags::MAP_ANONYMOUS))
                    .with_fd(-1)
                    .with_offset(0),
            )
            .await;
        let ptr = placed_at(mapped, event.addr, len)?;

        // Fill in the memory map.
        guest.memory().write_exact(addr.cast(), &event.buf).unwrap();

        // Reset the page protection to the original value (if it didn't already
        // have PROT_WRITE) so that we still correctly mimic the page protection
        // of the original mapping.
        if !prot.contains(ProtFlags::PROT_WRITE) {
            guest
                .inject_with_retry(
                    Mprotect::new()
                        .with_addr(Some(addr.cast()))
                        .with_len(len)
                        .with_protection(prot),
                )
                .await?;
        }

        Ok(ptr)
    }

    /// Replays a `MAP_SHARED` mapping of a recorded file as a view of the
    /// file's backing at the recorded offset, at the recorded address.
    ///
    /// The recorded bytes are what the mapping showed when it was made, which
    /// Linux showed through every other mapping of those pages then, so they
    /// are written to the backing first. That also brings the file's older
    /// mappings up to date with a write replay could not apply to the backing.
    /// Bytes past the recorded ones are left as the backing holds them: they
    /// are past the file's end, or pages the recording could not read, and a
    /// new backing holds zeros there, as a replay copy did.
    async fn map_shared_view<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Mmap,
        address: usize,
        recorded: &[u8],
        shared: SharedMapping,
    ) -> i64 {
        let (pid, tid) = (guest.pid(), guest.tid());
        assert_eq!(
            u64::try_from(syscall.offset()).ok(),
            Some(shared.offset),
            "Replayed shared mmap offset differs from the recording"
        );
        // Before any call replay adds to the guest.
        if let Err(reason) = tracer_admits_injected_calls() {
            refuse("admit the calls that make the view", reason);
        }
        let recorded_file = FileId {
            device: shared.device,
            inode: shared.inode,
        };
        let end = u64::try_from(syscall.len().next_multiple_of(PAGE_SIZE))
            .ok()
            .and_then(|len| shared.offset.checked_add(len))
            .unwrap_or_else(|| refuse("size the backing", "offset and length overflow"));
        let (file, backing, opening) =
            backing_of(pid, recorded_file, end, !self.write_output_files)
                .unwrap_or_else(|error| refuse("make the backing", error));
        backing
            .write_all_at(recorded, shared.offset)
            .unwrap_or_else(|error| refuse("write the recorded bytes", error));
        pin_shared_object(|| {
            link_object::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, tid),
                file,
                pid,
                tid,
                syscall.fd(),
            )
        });

        let opened = match &opening {
            Opening::Name(name) => Some(self.open_view(guest, name, shared.access).await),
            Opening::Link { real_root, name } => {
                self.open_linked_view(guest, real_root.as_fd(), name, shared.access)
                    .await
            }
            Opening::Receive => None,
        };
        let view = match opened {
            Some(view) => view,
            None => {
                let handed = handed_descriptor(&backing, shared.access)
                    .unwrap_or_else(|error| refuse("reopen the backing read-only", error));
                self.push_descriptor(guest, handed.as_fd()).await
            }
        };
        // This is safe since we only record non-NULL pointers.
        let addr = unsafe { AddrMut::<libc::c_void>::from_raw_unchecked(address) };
        let mapped = guest
            .inject_with_retry(
                syscall
                    .with_addr(Some(addr.into()))
                    .with_flags(at_recorded_address(syscall.flags()))
                    .with_fd(view.fd),
            )
            .await;
        self.close_guest_descriptor(guest, view.fd).await;
        if let Some(limit) = view.restore {
            self.set_descriptor_limit(guest, limit)
                .await
                .unwrap_or_else(|errno| refuse("restore the descriptor limit", errno));
        }
        let ptr = placed_at(mapped, address, syscall.len())
            .unwrap_or_else(|errno| refuse("map the backing", errno));
        note_view(file, tid, address);
        ptr
    }

    /// Gives the guest a descriptor of its own for the backing named `name`
    /// beneath the replay root, using only calls a guest that maps a file
    /// makes itself: the guest opens `/<name>` with the mapped descriptor's
    /// recorded access mode (`access`), before it runs again. The caller maps
    /// and closes the descriptor. A table the guest has filled up to its
    /// descriptor limit gets one more slot for the duration
    /// (`GuestDescriptor::restore`).
    async fn open_view<G: Guest<Self>>(
        &self,
        guest: &mut G,
        name: &str,
        access: i32,
    ) -> GuestDescriptor {
        let path = format!("/{name}");
        let mut bytes = [0_u8; 128];
        assert!(
            path.len() < bytes.len(),
            "a backing's name fits the guest's path buffer"
        );
        bytes[..path.len()].copy_from_slice(path.as_bytes());
        let flags = OFlag::from_bits_truncate((access & libc::O_ACCMODE) | libc::O_CLOEXEC);
        let mut restore = None;
        let opened = match self.inject_open(guest, bytes, flags).await {
            Err(Errno::EMFILE) => {
                restore = Some(self.raise_descriptor_limit(guest, 1).await);
                self.inject_open(guest, bytes, flags).await
            }
            opened => opened,
        };
        let fd = opened.unwrap_or_else(|errno| refuse("open the backing", errno));
        GuestDescriptor { fd, restore }
    }

    /// As `open_view`, for a guest process that chrooted away from the replay
    /// root `real_root`: the backing's `name` there is linked into the
    /// process's own root under a fresh name for the open, and unlinked again
    /// before the guest runs. `None` when the link cannot be made (another
    /// file system, `EXDEV`); nothing was injected then.
    async fn open_linked_view<G: Guest<Self>>(
        &self,
        guest: &mut G,
        real_root: BorrowedFd<'_>,
        name: &str,
        access: i32,
    ) -> Option<GuestDescriptor> {
        let alias = crate::record_replay_path::open_process_root(guest.pid())
            .and_then(|root| BackingAlias::link(real_root, name, root))
            .map_err(|error| {
                tracing::debug!(%error, "cannot link a backing into a chrooted guest's root")
            })
            .ok()?;
        let view = self.open_view(guest, &alias.name, access).await;
        drop(alias);
        Some(view)
    }

    async fn inject_open<G: Guest<Self>>(
        &self,
        guest: &mut G,
        path: [u8; 128],
        flags: OFlag,
    ) -> Result<RawFd, Errno> {
        let mut stack = guest.stack().await;
        let path = stack.push(path);
        // SAFETY: the stack address is non-null and holds the NUL-terminated path.
        let path = PathPtr::from_ptr(unsafe { path.cast::<u8>().as_ptr().cast::<libc::c_char>() })
            .expect("guest stack address is non-null");
        let guard = stack.commit()?;
        let opened = guest
            .inject_with_retry(
                Openat::new()
                    .with_dirfd(libc::AT_FDCWD)
                    .with_path(Some(path))
                    .with_flags(flags),
            )
            .await;
        drop(guard);
        Ok(opened? as RawFd)
    }

    /// Gives the guest a descriptor of its own for `backing` where the replay
    /// root cannot name it: it injects a socketpair, takes one end, sends
    /// `backing` through it and has the guest receive it. The socketpair is
    /// closed again, so the guest's table gains only the returned descriptor,
    /// which the caller closes before the guest runs. A table the guest has
    /// filled up to its descriptor limit gets two more slots for the duration
    /// (`GuestDescriptor::restore`). The caller has checked that no seccomp
    /// filter but Reverie's own and the tracer's sees these calls.
    async fn push_descriptor<G: Guest<Self>>(
        &self,
        guest: &mut G,
        backing: BorrowedFd<'_>,
    ) -> GuestDescriptor {
        let (pid, tid) = (guest.pid(), guest.tid());
        let mut restore = None;
        let pair = match self.inject_socketpair(guest).await {
            Ok(pair) => pair,
            Err(Errno::EMFILE) => {
                restore = Some(self.raise_descriptor_limit(guest, 2).await);
                self.inject_socketpair(guest).await.unwrap_or_else(|errno| {
                    refuse("make a socketpair at the raised descriptor limit", errno)
                })
            }
            Err(errno) => refuse("make a socketpair", errno),
        };
        let sender = H::duplicate_guest_thread_fd(
            &DescriptorAccess::guest_bound(&self.init, &mut *guest, tid),
            pid,
            tid,
            pair[0],
        )
        .unwrap_or_else(|error| refuse("take the socketpair's sending end", error));
        self.close_guest_descriptor(guest, pair[0]).await;
        send_descriptor(sender.as_fd(), backing)
            .unwrap_or_else(|error| refuse("send the backing", error));
        drop(sender);
        let received = self.inject_receive(guest, pair[1]).await;
        self.close_guest_descriptor(guest, pair[1]).await;
        let fd = received.unwrap_or_else(|error| refuse("receive the backing", error));
        GuestDescriptor { fd, restore }
    }

    async fn inject_socketpair<G: Guest<Self>>(&self, guest: &mut G) -> Result<[RawFd; 2], Errno> {
        let mut stack = guest.stack().await;
        let pair = stack.reserve::<[RawFd; 2]>();
        let guard = stack.commit()?;
        guest
            .inject_with_retry(
                Socketpair::new()
                    .with_family(libc::AF_UNIX)
                    .with_type(libc::SOCK_DGRAM | libc::SOCK_CLOEXEC)
                    .with_protocol(0)
                    .with_usockvec(Some(pair)),
            )
            .await?;
        let fds = guest.memory().read_value(pair)?;
        drop(guard);
        Ok(fds)
    }

    /// Receives one descriptor on the guest's datagram socket `socket`, into
    /// the guest's table, close-on-exec.
    async fn inject_receive<G: Guest<Self>>(
        &self,
        guest: &mut G,
        socket: RawFd,
    ) -> Result<RawFd, String> {
        const CONTROL: usize = 64;
        const IOVEC: usize = size_of::<libc::iovec>();
        const HEADER: usize = size_of::<libc::msghdr>();
        // `msghdr` and `iovec` hold raw pointers and are not `Send`, so
        // neither a value of them nor an address typed by them may live
        // across an `.await` here: the slots are named by their bytes.
        let mut stack = guest.stack().await;
        let byte = stack.reserve::<[u8; 8]>();
        let iov = stack.reserve::<[u8; IOVEC]>();
        let control = stack.reserve::<[u8; CONTROL]>();
        let header = stack.reserve::<[u8; HEADER]>();
        let guard = stack.commit().map_err(|errno| errno.to_string())?;
        // SAFETY: `iovec` is a pointer and a usize, 16 bytes, no padding, so every byte of the
        // value is initialized. TODO(zerocopy-mirror): use a derived zerocopy mirror instead.
        unsafe {
            guest.memory().write_value_unchecked(
                iov.cast::<libc::iovec>(),
                &libc::iovec {
                    iov_base: byte.as_raw() as *mut libc::c_void,
                    iov_len: 1,
                },
            )
        }
        .map_err(|errno| errno.to_string())?;
        guest
            .memory()
            .write_value(
                header.cast::<detcore::guest_abi::GuestMsghdr>(),
                &detcore::guest_abi::GuestMsghdr::from(&receive_header(
                    iov.as_raw(),
                    control.as_raw(),
                    CONTROL,
                )),
            )
            .map_err(|errno| errno.to_string())?;
        let received = guest
            .inject_with_retry(
                Recvmsg::new()
                    .with_sockfd(socket)
                    .with_msg(Some(header.cast()))
                    .with_flags(libc::MSG_CMSG_CLOEXEC),
            )
            .await;
        let header_bytes = guest
            .memory()
            .read_value(header)
            .map_err(|errno| errno.to_string())?;
        let control_bytes = guest
            .memory()
            .read_value(control)
            .map_err(|errno| errno.to_string())?;
        drop(guard);
        match received {
            Ok(1) => received_descriptor(&header_bytes, &control_bytes),
            Ok(count) => Err(format!("received {count} bytes, not 1")),
            Err(errno) => Err(errno.to_string()),
        }
    }

    async fn close_guest_descriptor<G: Guest<Self>>(&self, guest: &mut G, fd: RawFd) {
        if let Err(errno) = guest.inject_with_retry(Close::new().with_fd(fd)).await {
            refuse("close a descriptor replay made", errno);
        }
    }

    /// Raises the guest's soft descriptor limit by `extra`, within its hard
    /// limit, and returns the limit to restore.
    async fn raise_descriptor_limit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        extra: u64,
    ) -> libc::rlimit64 {
        let mut stack = guest.stack().await;
        let old = stack.reserve::<libc::rlimit64>();
        let guard = stack
            .commit()
            .unwrap_or_else(|errno| refuse("read the descriptor limit", errno));
        guest
            .inject_with_retry(
                Prlimit64::new()
                    .with_pid(0)
                    .with_resource(libc::RLIMIT_NOFILE)
                    .with_old_rlim(Some(old)),
            )
            .await
            .unwrap_or_else(|errno| refuse("read the descriptor limit", errno));
        // SAFETY: `rlimit64` holds only two integers, so every bit pattern is a valid value.
        // TODO(zerocopy-mirror): use a derived zerocopy mirror instead.
        let limit = unsafe { guest.memory().read_value_unchecked(old) }
            .unwrap_or_else(|errno| refuse("read the descriptor limit", errno));
        drop(guard);
        let raised = limit
            .rlim_cur
            .checked_add(extra)
            .filter(|raised| *raised <= limit.rlim_max)
            .unwrap_or_else(|| {
                refuse(
                    "raise the descriptor limit",
                    format!(
                        "the guest's descriptor table is full at its hard limit {}",
                        limit.rlim_max
                    ),
                )
            });
        self.set_descriptor_limit(
            guest,
            libc::rlimit64 {
                rlim_cur: raised,
                rlim_max: limit.rlim_max,
            },
        )
        .await
        .unwrap_or_else(|errno| refuse("raise the descriptor limit", errno));
        limit
    }

    async fn set_descriptor_limit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        limit: libc::rlimit64,
    ) -> Result<(), Errno> {
        let mut stack = guest.stack().await;
        let new = stack.push(limit);
        let guard = stack.commit()?;
        guest
            .inject_with_retry(
                Prlimit64::new()
                    .with_pid(0)
                    .with_resource(libc::RLIMIT_NOFILE)
                    .with_new_rlim(Some(new)),
            )
            .await?;
        drop(guard);
        Ok(())
    }

    /// Replays a guest-semantic `madvise` recorded by the recorder's
    /// `handle_madvise`: applies the advice live to the recorded prefix, then
    /// restores the file-backed contents the recording observed.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(https://github.com/rrnewton/hermit/pull/3589): Audit the madvise refill and WIPEONFORK prefix.
    pub(super) async fn handle_madvise<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Madvise,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Madvise)?;
        let len = syscall.len();
        assert!(
            event.live_len <= len,
            "Recorded madvise prefix {} exceeds the guest length {}",
            event.live_len,
            len
        );

        if event.live_len == len {
            // Some recorded outcomes depend on the mapping type, which replay's
            // anonymous stand-ins do not preserve: MADV_GUARD_INSTALL on a
            // private file mapping fails with EINVAL before Linux 6.15, and
            // advice on device or hugetlbfs mappings can fail where anonymous
            // memory accepts it. Those fail the assertion below loudly.
            let result = guest.inject_with_retry(syscall).await;
            assert_eq!(
                result,
                event.result,
                "Replayed madvise({:?}, {}, {}) diverged from the recording; replay \
                 cannot reproduce this outcome",
                syscall.addr(),
                len,
                syscall.advice()
            );
        } else if event.live_len > 0 {
            // The recording failed at a file mapping after this prefix, so the
            // recorded error is the result. Before reaching it, Linux may have
            // passed holes (ENOMEM) or a shared mapping (EINVAL); anything else
            // means the prefix was not advised as it was when recording.
            let result = guest
                .inject_with_retry(syscall.with_len(event.live_len))
                .await;
            assert!(
                matches!(result, Ok(0) | Err(Errno::ENOMEM) | Err(Errno::EINVAL)),
                "Replayed madvise prefix ({:?}, {}, {}) returned {:?}; replay cannot \
                 reproduce the recorded {:?}",
                syscall.addr(),
                event.live_len,
                syscall.advice(),
                result,
                event.result
            );
        }

        if !event.refills.is_empty() {
            let mem_path = format!("/proc/{}/mem", guest.tid().as_raw());
            let mem = std::fs::File::open(&mem_path)
                .unwrap_or_else(|error| panic!("Cannot replay madvise: {mem_path}: {error}"));
            for refill in &event.refills {
                // Only write pages that differ: the range may include mappings
                // replay maps from the real file, such as executables, where a
                // write would create private copies the recording did not have.
                let mut current = vec![0u8; refill.bytes.len()];
                let readable = read_prefix(&mem, refill.addr, &mut current);
                for (offset, run) in differing_pages(&current[..readable], &refill.bytes) {
                    self.write_refill(guest, refill, offset, run).await;
                }
            }
        }

        event.result
    }
}

impl<H: RecordHost> ReplayerWithHost<H> {
    /// Writes `refill.bytes[offset..offset + len]`. Shared file views use the
    /// owned writable backing without changing guest permissions. Private
    /// stand-ins and positively identified anonymous shmem retain the original
    /// guest-memory route, temporarily lifting write protection as before.
    ///
    /// The advice has already been applied, so a failure here panics rather
    /// than return an error the recording never saw.
    async fn write_refill<G: Guest<Self>>(
        &self,
        guest: &mut G,
        refill: &MadviseRefill,
        offset: usize,
        len: usize,
    ) {
        let start = refill
            .addr
            .checked_add(offset)
            .unwrap_or_else(|| refuse("locate madvise refill", "recorded address overflow"));
        let bytes = offset
            .checked_add(len)
            .and_then(|end| refill.bytes.get(offset..end))
            .unwrap_or_else(|| refuse("read madvise refill", "recorded byte range overflow"));
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", guest.tid().as_raw()))
            .unwrap_or_else(|error| refuse("read mappings for madvise refill", error));
        let plan = {
            let backings = shared_backings();
            plan_refill(&maps, &backings, start, len)
        }
        .unwrap_or_else(|error| refuse("locate madvise refill backings", error));
        let guest_memory = apply_shared_refill(plan, bytes)
            .unwrap_or_else(|error| refuse("write madvise refill to its backing", error));
        let prot = ProtFlags::from_bits_truncate(refill.prot);
        for range in guest_memory {
            self.write_memory_refill(guest, start + range.start, &bytes[range], prot)
                .await;
        }
    }

    async fn write_memory_refill<G: Guest<Self>>(
        &self,
        guest: &mut G,
        start: usize,
        bytes: &[u8],
        prot: ProtFlags,
    ) {
        if !prot.contains(ProtFlags::PROT_WRITE) {
            guest
                .inject_with_retry(protection(start, bytes.len(), prot | ProtFlags::PROT_WRITE))
                .await
                .unwrap_or_else(|err| {
                    panic!("Cannot unprotect madvise refill at {start:#x}: {err}")
                });
        }
        // This is safe since the recorder only records mapped addresses.
        let addr = unsafe { AddrMut::<u8>::from_raw_unchecked(start) };
        guest.memory().write_exact(addr, bytes).unwrap();
        if !prot.contains(ProtFlags::PROT_WRITE) {
            guest
                .inject_with_retry(protection(start, bytes.len(), prot))
                .await
                .unwrap_or_else(|err| {
                    panic!("Cannot reprotect madvise refill at {start:#x}: {err}")
                });
        }
    }
}

struct RefillPart {
    bytes: std::ops::Range<usize>,
    backing: Option<(File, u64)>,
}

/// Anonymous shared mappings and System V segments use the kernel's internal
/// shmem mount, as memfds do. A user-created file with the same pathname lives
/// on a different mount, so its name alone cannot admit the anonymous route.
fn kernel_shmem_device() -> io::Result<u64> {
    // SAFETY: the name is a valid C string; the new descriptor is checked and owned.
    let fd =
        unsafe { libc::memfd_create(c"hermit-replay-shmem-device".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a fresh descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    Ok(file.metadata()?.dev())
}

/// Resolve the complete interval against current VMAs. A recording's one VMA
/// can be several replay VMAs because each view was opened separately, and
/// mprotect/munmap/mremap can split or move them. The observed maps identity,
/// never the opaque recorded file key, identifies an owned shared backing.
fn plan_refill(
    maps: &str,
    backings: &SharedBackings,
    start: usize,
    len: usize,
) -> io::Result<Vec<RefillPart>> {
    let invalid = || io::Error::other("invalid or incomplete live mapping for madvise refill");
    let end = start.checked_add(len).ok_or_else(invalid)?;
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut cursor = start;
    let mut previous_end = 0;
    let mut parts = Vec::new();
    let mut shmem_device = None;
    for line in maps.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (lo, hi) = fields
            .next()
            .and_then(|range| range.split_once('-'))
            .ok_or_else(invalid)?;
        let lo = usize::from_str_radix(lo, 16).map_err(|_| invalid())?;
        let hi = usize::from_str_radix(hi, 16).map_err(|_| invalid())?;
        let permissions = fields.next().ok_or_else(invalid)?.as_bytes();
        let offset =
            u64::from_str_radix(fields.next().ok_or_else(invalid)?, 16).map_err(|_| invalid())?;
        let (major, minor) = fields
            .next()
            .and_then(|dev| dev.split_once(':'))
            .ok_or_else(invalid)?;
        let major = u32::from_str_radix(major, 16).map_err(|_| invalid())?;
        let minor = u32::from_str_radix(minor, 16).map_err(|_| invalid())?;
        let inode = fields
            .next()
            .ok_or_else(invalid)?
            .parse::<u64>()
            .map_err(|_| invalid())?;
        let path = fields.collect::<Vec<_>>().join(" ");
        if lo >= hi
            || lo < previous_end
            || permissions.len() != 4
            || !matches!(permissions[3], b'p' | b's')
        {
            return Err(invalid());
        }
        previous_end = hi;
        if hi <= cursor || lo >= end {
            continue;
        }
        if lo > cursor {
            return Err(invalid());
        }
        let stop = hi.min(end);
        let backing = if permissions[3] == b's' {
            let view = FileId {
                device: libc::makedev(major, minor),
                inode,
            };
            let mut matches = backings
                .values()
                .filter(|backing| backing.view == Some(view) || backing.file_id == view);
            if let Some(backing) = matches.next() {
                if matches.next().is_some() {
                    return Err(io::Error::other(
                        "shared madvise refill names multiple backings",
                    ));
                }
                let offset = offset
                    .checked_add(u64::try_from(cursor - lo).map_err(|_| invalid())?)
                    .ok_or_else(invalid)?;
                offset
                    .checked_add(u64::try_from(stop - cursor).map_err(|_| invalid())?)
                    .ok_or_else(invalid)?;
                Some((File::from(backing.file.try_clone()?), offset))
            } else {
                // The recorder conservatively includes anonymous shmem if its
                // device probe failed. MAP_SHARED | MAP_ANONYMOUS mappings run
                // live during replay and retain the existing guest-memory
                // refill route; a /dev/zero mapping is a view of an owned
                // backing in replay and is matched above.
                let anonymous_name = path == "/dev/zero (deleted)" || path.starts_with("/SYSV");
                if !anonymous_name {
                    return Err(io::Error::other(
                        "shared madvise refill has no identified owned backing",
                    ));
                }
                let device = match shmem_device {
                    Some(device) => device,
                    None => {
                        let device = kernel_shmem_device()?;
                        shmem_device = Some(device);
                        device
                    }
                };
                if view.device != device {
                    return Err(io::Error::other(
                        "shared madvise refill name does not identify kernel anonymous shmem",
                    ));
                }
                None
            }
        } else {
            None
        };
        parts.push(RefillPart {
            bytes: cursor - start..stop - start,
            backing,
        });
        cursor = stop;
    }
    if cursor != end {
        return Err(invalid());
    }
    Ok(parts)
}

/// Fill owned shared file pages and return spans needing guest-memory writes:
/// private stand-ins or positively identified anonymous shmem. In particular
/// an O_RDONLY shared file view never reaches the guest mprotect route.
fn apply_shared_refill(
    plan: Vec<RefillPart>,
    bytes: &[u8],
) -> io::Result<Vec<std::ops::Range<usize>>> {
    let mut guest_memory = Vec::new();
    for part in plan {
        if let Some((backing, offset)) = part.backing {
            backing.write_all_at(&bytes[part.bytes], offset)?;
        } else {
            guest_memory.push(part.bytes);
        }
    }
    Ok(guest_memory)
}

fn protection(start: usize, len: usize, protection: ProtFlags) -> Mprotect {
    // This is safe since the recorder only records mapped addresses.
    let addr = unsafe { AddrMut::<libc::c_void>::from_raw_unchecked(start) };
    Mprotect::new()
        .with_addr(Some(addr))
        .with_len(len)
        .with_protection(protection)
}

/// Reads guest memory at `addr` through `/proc/<tid>/mem`, which also reads
/// mappings without `PROT_READ`, and returns how many leading bytes it read.
fn read_prefix(mem: &std::fs::File, addr: usize, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        match mem.read_at(&mut buf[done..], (addr + done) as u64) {
            Ok(n) if n > 0 => done += n,
            _ => break,
        }
    }
    done
}

/// Page-aligned `(offset, len)` runs where `recorded` differs from `current`.
/// Bytes past the end of `current` (unreadable in replay) always differ.
fn differing_pages(current: &[u8], recorded: &[u8]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for offset in (0..recorded.len()).step_by(PAGE_SIZE) {
        let end = (offset + PAGE_SIZE).min(recorded.len());
        if current.get(offset..end) == Some(&recorded[offset..end]) {
            continue;
        }
        match runs.last_mut() {
            Some((start, len)) if *start + *len == offset => *len = end - *start,
            _ => runs.push((offset, end - offset)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::OpenOptionsExt;

    use super::*;

    /// A guest's own fixed placement is kept; every other replayed mapping
    /// is fixed at its recorded address without replacing a live mapping.
    #[test]
    fn a_replayed_mapping_is_fixed_at_its_recorded_address() {
        for flags in [
            MapFlags::MAP_PRIVATE,
            MapFlags::MAP_SHARED,
            MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS,
        ] {
            assert_eq!(
                at_recorded_address(flags),
                flags | MapFlags::MAP_FIXED_NOREPLACE
            );
        }
        for flags in [
            MapFlags::MAP_PRIVATE | MapFlags::MAP_FIXED,
            MapFlags::MAP_SHARED | MapFlags::MAP_FIXED,
            MapFlags::MAP_SHARED | MapFlags::MAP_FIXED_NOREPLACE,
        ] {
            assert_eq!(at_recorded_address(flags), flags);
        }
        // A guest's own MAP_FIXED is kept, but its MAP_SHARED_VALIDATE and
        // MAP_SYNC are not: the replay backing is not the recorded DAX file.
        for flags in [
            libc::MAP_SHARED_VALIDATE | libc::MAP_FIXED,
            libc::MAP_SHARED_VALIDATE | libc::MAP_FIXED | libc::MAP_SYNC,
            libc::MAP_SHARED_VALIDATE | libc::MAP_FIXED | libc::MAP_SYNC | libc::MAP_POPULATE,
        ] {
            assert_eq!(
                at_recorded_address(MapFlags::from_bits_retain(flags)).bits(),
                (flags & libc::MAP_POPULATE) | libc::MAP_SHARED | libc::MAP_FIXED,
                "{flags:#x}"
            );
        }
        // MAP_SHARED_VALIDATE becomes MAP_SHARED, and MAP_SYNC, which only
        // MAP_SHARED_VALIDATE admits, is dropped rather than left for plain
        // MAP_SHARED to ignore.
        for flags in [
            libc::MAP_SHARED_VALIDATE,
            libc::MAP_SHARED_VALIDATE | libc::MAP_SYNC,
            libc::MAP_SHARED_VALIDATE | libc::MAP_SYNC | libc::MAP_POPULATE,
        ] {
            assert_eq!(
                at_recorded_address(MapFlags::from_bits_retain(flags)).bits(),
                (flags & libc::MAP_POPULATE) | libc::MAP_SHARED | libc::MAP_FIXED_NOREPLACE,
                "{flags:#x}"
            );
        }
    }

    #[test]
    fn an_occupied_or_moved_placement_is_refused_by_name() {
        let refusal = |result| {
            let refusal = std::panic::catch_unwind(|| placed_at(result, 0x20_0000, 0x40_0000))
                .expect_err("a misplaced mapping must refuse replay");
            refusal.downcast_ref::<String>().unwrap().clone()
        };
        let occupied = refusal(Err(Errno::EEXIST));
        assert!(
            occupied.starts_with(MAPPING_PLACEMENT_REFUSAL),
            "{occupied}"
        );
        assert!(occupied.contains("[0x200000, 0x600000)"), "{occupied}");
        assert!(occupied.contains("EEXIST"), "{occupied}");
        let moved = refusal(Ok(0x80_0000));
        assert!(moved.starts_with(MAPPING_PLACEMENT_REFUSAL), "{moved}");
        assert!(moved.contains("at 0x800000 instead"), "{moved}");

        assert_eq!(placed_at(Ok(0x20_0000), 0x20_0000, 0x1000), Ok(0x20_0000));
        assert_eq!(
            placed_at(Err(Errno::ENOMEM), 0x20_0000, 0x1000),
            Err(Errno::ENOMEM)
        );
    }

    #[test]
    fn a_successful_shared_mmap_requires_a_recorded_identity() {
        for flags in [
            MapFlags::MAP_SHARED,
            MapFlags::from_bits_retain(libc::MAP_SHARED_VALIDATE),
        ] {
            let refusal = std::panic::catch_unwind(|| {
                replay_mmap_event(
                    Ok(MmapEvent {
                        addr: 0x1000,
                        buf: vec![7],
                        shared: None,
                    }),
                    flags,
                )
            })
            .expect_err("a successful shared mmap without identity must refuse replay");
            let message = refusal.downcast_ref::<String>().unwrap();
            assert!(message.starts_with(SHARED_MAPPING_REFUSAL), "{message}");
            assert!(
                message.contains("read recorded sharing identity"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_failed_mmap_keeps_its_recorded_errno_before_identity_validation() {
        for flags in [
            MapFlags::MAP_PRIVATE,
            MapFlags::MAP_SHARED,
            MapFlags::from_bits_retain(libc::MAP_SHARED_VALIDATE),
        ] {
            for errno in [Errno::EINVAL, Errno::EBADF, Errno::EACCES] {
                assert_eq!(replay_mmap_event(Err(errno), flags).unwrap_err(), errno);
            }
        }
    }

    #[test]
    fn private_and_identified_shared_mmap_events_keep_their_recorded_data() {
        let identity = SharedMapping {
            device: 1,
            inode: 42,
            offset: 4096,
            access: libc::O_RDONLY,
        };
        for (flags, shared) in [
            (MapFlags::MAP_PRIVATE, None),
            (MapFlags::MAP_SHARED, Some(identity)),
            (
                MapFlags::from_bits_retain(libc::MAP_SHARED_VALIDATE),
                Some(identity),
            ),
        ] {
            let event = replay_mmap_event(
                Ok(MmapEvent {
                    addr: 0x1000,
                    buf: vec![7, 8, 9],
                    shared,
                }),
                flags,
            )
            .unwrap();
            assert_eq!(event.addr, 0x1000);
            assert_eq!(event.buf, [7, 8, 9]);
            assert_eq!(event.shared, shared);
        }
    }

    /// `/proc/<pid>/maps` names a file by its device, in hexadecimal
    /// `major:minor`, and its inode; anonymous memory has inode 0.
    #[test]
    fn mapped_files_are_read_by_device_and_inode() {
        let maps = "7f0000000000-7f0000002000 rw-s 00000000 00:01 4242 /memfd:x (deleted)\n\
                    7f0000002000-7f0000003000 rw-p 00000000 00:00 0\n\
                    7f0000003000-7f0000004000 r--p 00001000 fd:1a 77 /usr/lib/libc.so.6\n";
        let mut mapped = HashSet::new();
        add_mapped_files(maps, &mut mapped);
        assert_eq!(
            mapped,
            HashSet::from([
                FileId {
                    device: libc::makedev(0, 1),
                    inode: 4242
                },
                FileId {
                    device: libc::makedev(0xfd, 0x1a),
                    inode: 77
                },
            ])
        );
    }

    /// The descriptor a backing is pushed with crosses a datagram socketpair
    /// as one `SCM_RIGHTS` message, and the receiver's header and control
    /// bytes name it: here sent and received within this process, through
    /// the same header layout the guest receives with.
    /// A directory as the path descriptor a replay root is held by.
    fn path_descriptor(directory: &std::path::Path) -> OwnedFd {
        std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(directory)
            .unwrap()
            .into()
    }

    /// The mapping a listing shows at an address is found by its start, with
    /// the device and inode the listing gives it.
    #[test]
    fn the_mapping_at_an_address_is_read_from_the_listing() {
        let maps = "7f0000000000-7f0000002000 rw-s 00000000 00:1e 4242 /r/#4242 (deleted)\n\
                    7f0000002000-7f0000003000 rw-p 00000000 00:00 0\n";
        assert_eq!(
            mapping_at(maps, 0x7f0000000000),
            Some(FileId {
                device: libc::makedev(0, 0x1e),
                inode: 4242
            })
        );
        assert_eq!(mapping_at(maps, 0x7f0000001000), None);
        assert_eq!(mapping_at(maps, 0x7f0000002000), None);
    }

    /// Only a complete listing of the tracked tasks' mappings drops a
    /// backing: a task whose listing is gone (ENOENT, ESRCH) has exited and
    /// is forgotten, but any other read error (here EMFILE, as a tracer
    /// holding many descriptors can get) makes the listing incomplete, and
    /// then every backing is kept.
    #[test]
    fn an_incomplete_mapping_listing_keeps_every_backing() {
        let maps = "7f0000000000-7f0000002000 rw-s 00000000 00:01 4242 /x (deleted)\n";
        let read = |failing: Option<i32>| {
            move |tid: i32| match tid {
                1 => Err(io::Error::from_raw_os_error(libc::ENOENT)),
                2 => Err(io::Error::from_raw_os_error(libc::ESRCH)),
                tid if Some(tid) == failing => Err(io::Error::from_raw_os_error(libc::EMFILE)),
                _ => Ok(maps.to_owned()),
            }
        };
        let mapped = FileId {
            device: libc::makedev(0, 1),
            inode: 4242,
        };
        assert_eq!(
            mapped_files([1, 2, 3, 4], read(None)),
            (Some(HashSet::from([mapped])), vec![1, 2])
        );
        assert_eq!(mapped_files([1, 2, 3, 4], read(Some(3))).0, None);

        let directory = tempfile::tempdir().unwrap();
        let backing = || SharedBacking::new(path_descriptor(directory.path()), false).unwrap();
        let key = |inode| SharedFile {
            root: mapped,
            recorded: FileId { device: 1, inode },
        };
        let mut backings = SharedBackings::from([(key(1), backing()), (key(2), backing())]);
        retain_mapped(&mut backings, None);
        assert_eq!(backings.len(), 2, "an incomplete listing dropped a backing");
        // A backing whose listed identity is not known yet is kept by any
        // listing: here one that shows its `stat` identity, which a btrfs
        // listing would not.
        let stat = backings[&key(1)].file_id;
        retain_mapped(&mut backings, Some(&HashSet::from([stat])));
        assert_eq!(
            backings.len(),
            2,
            "a backing with no listed identity was dropped"
        );
        let listed = |inode| FileId {
            device: libc::makedev(0, 0x1e),
            inode,
        };
        backings.get_mut(&key(1)).unwrap().view = Some(listed(1));
        backings.get_mut(&key(2)).unwrap().view = Some(listed(2));
        retain_mapped(&mut backings, Some(&HashSet::from([listed(1), stat])));
        assert_eq!(backings.keys().collect::<Vec<_>>(), vec![&key(1)]);
        retain_mapped(&mut backings, Some(&HashSet::new()));
        assert!(backings.is_empty());
    }

    /// A backing is a file of a fresh name beneath the replay root, which
    /// opens as the backing itself, and is unlinked when the backing is
    /// dropped.
    #[test]
    fn a_backing_opens_by_its_name_and_is_unlinked_when_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let backing = SharedBacking::new(path_descriptor(directory.path()), false).unwrap();
        let other = SharedBacking::new(path_descriptor(directory.path()), false).unwrap();
        let name = backing
            .name
            .clone()
            .expect("a file is made in the directory");
        assert_ne!(
            Some(&name),
            other.name.as_ref(),
            "two backings were given one name"
        );
        let opened = File::open(directory.path().join(&name)).unwrap();
        assert_eq!(FileId::of(&opened.metadata().unwrap()), backing.file_id);
        drop((backing, other));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    /// A read-only mapping's hand-off by receive is a read-only descriptor of
    /// the backing, through which no mapping can be made writable; a
    /// read-write one's is the backing's own.
    #[test]
    fn a_preferred_memfd_backing_leaves_the_root_empty() {
        let directory = tempfile::tempdir().unwrap();
        let memfd = SharedBacking::new(path_descriptor(directory.path()), true).unwrap();
        assert_eq!(memfd.name, None, "a preferred memfd backing took a name");
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            0,
            "a preferred memfd backing left a file in the retained root"
        );
        let named = SharedBacking::new(path_descriptor(directory.path()), false).unwrap();
        assert!(named.name.is_some(), "a named backing lost its name");
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "a named backing made no file in the retained root"
        );
    }

    #[test]
    fn a_read_only_hand_off_cannot_be_made_writable() {
        // A root no file can be made in (procfs) forces the memfd fallback.
        let fallback =
            SharedBacking::new(path_descriptor(std::path::Path::new("/proc")), false).unwrap();
        assert_eq!(fallback.name, None, "a file was made in /proc");
        let backing = File::from(fallback.file.try_clone().unwrap());
        backing.set_len(PAGE_SIZE as u64).unwrap();
        let access = |fd: &OwnedFd| {
            // SAFETY: fcntl F_GETFL only reads the descriptor's flags.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            flags & libc::O_ACCMODE
        };
        let read_write = handed_descriptor(&backing, libc::O_RDWR).unwrap();
        assert_eq!(access(&read_write), libc::O_RDWR);
        let read_only = handed_descriptor(&backing, libc::O_RDONLY).unwrap();
        assert_eq!(access(&read_only), libc::O_RDONLY);
        assert_eq!(
            FileId::of(
                &File::from(read_only.try_clone().unwrap())
                    .metadata()
                    .unwrap()
            ),
            FileId::of(&backing.metadata().unwrap())
        );
        // SAFETY: a fresh shared read-only mapping of the descriptor, unmapped below.
        let view = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE_SIZE,
                libc::PROT_READ,
                libc::MAP_SHARED,
                read_only.as_raw_fd(),
                0,
            )
        };
        assert_ne!(view, libc::MAP_FAILED);
        // SAFETY: `view` is the mapping made above.
        let made_writable =
            unsafe { libc::mprotect(view, PAGE_SIZE, libc::PROT_READ | libc::PROT_WRITE) };
        let error = io::Error::last_os_error();
        // SAFETY: as above.
        unsafe { libc::munmap(view, PAGE_SIZE) };
        assert_eq!(
            (made_writable, error.raw_os_error()),
            (-1, Some(libc::EACCES))
        );
    }

    /// A chrooted guest's root gets a link of the backing's name for one open:
    /// the link opens the backing itself and is gone once dropped.
    #[test]
    fn a_backing_is_linked_into_a_chrooted_root_for_one_open() {
        let real = tempfile::tempdir().unwrap();
        let chrooted = real.path().join("chrooted");
        std::fs::create_dir(&chrooted).unwrap();
        let backing = SharedBacking::new(path_descriptor(real.path()), false).unwrap();
        let name = backing
            .name
            .clone()
            .expect("a file is made beneath the root");
        let alias =
            BackingAlias::link(backing.root.as_fd(), &name, path_descriptor(&chrooted)).unwrap();
        let opened = File::open(chrooted.join(&alias.name)).unwrap();
        assert_eq!(FileId::of(&opened.metadata().unwrap()), backing.file_id);
        drop(alias);
        assert_eq!(std::fs::read_dir(&chrooted).unwrap().count(), 0);
    }

    /// The calls replay adds are admitted only when the tracer runs under no
    /// seccomp filter: any inherited one, whatever its count, refuses.
    #[test]
    fn only_a_tracer_under_no_seccomp_filter_admits_injected_calls() {
        assert_eq!(
            injected_calls_admitted("Name:\tx\nSeccomp:\t0\nSeccomp_filters:\t0\n"),
            Ok(())
        );
        // A kernel without seccomp reports neither field.
        assert_eq!(injected_calls_admitted("Name:\tx\n"), Ok(()));
        let error = injected_calls_admitted("Seccomp:\t2\nSeccomp_filters:\t1\n").unwrap_err();
        assert!(error.contains("Seccomp: 2, Seccomp_filters: 1"), "{error}");
        assert!(injected_calls_admitted("Seccomp:\t2\n").is_err());
        assert!(injected_calls_admitted("Seccomp:\t1\n").is_err());
    }

    #[test]
    fn a_pushed_backing_arrives_as_the_same_file() {
        let directory = tempfile::tempdir().unwrap();
        let backing = SharedBacking::new(path_descriptor(directory.path()), false).unwrap();
        let mut pair = [0; 2];
        // SAFETY: pair has room for the two descriptors.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            },
            0
        );
        // SAFETY: socketpair returned two new descriptors nothing else owns.
        let (sender, receiver) =
            unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        send_descriptor(sender.as_fd(), backing.file.as_fd()).unwrap();

        let mut byte = [0u8; 8];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut control = [0u8; 64];
        let mut header = receive_header(
            (&raw mut iov) as usize,
            control.as_mut_ptr() as usize,
            control.len(),
        );
        // SAFETY: header names live buffers of the lengths it states.
        let received =
            unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
        assert_eq!(received, 1);
        // SAFETY: header is a plain `msghdr`; its bytes are read as such.
        let header_bytes = unsafe {
            std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<libc::msghdr>())
        };
        let fd = received_descriptor(header_bytes, &control).unwrap();
        // SAFETY: the receive installed this descriptor, which nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        assert_eq!(
            FileId::of(&File::from(fd).metadata().unwrap()),
            backing.file_id
        );
    }

    /// A receive that dropped the descriptor (MSG_CTRUNC), or delivered a
    /// control message of another kind, names none.
    #[test]
    fn a_receive_without_one_descriptor_names_none() {
        // SAFETY: CMSG_LEN only computes a size.
        let one = unsafe { libc::CMSG_LEN(size_of::<RawFd>() as u32) } as usize;
        let message = |level: i32, kind: i32| {
            let mut control = vec![0u8; 64];
            // SAFETY: all-zero is a valid `cmsghdr`.
            let mut header: libc::cmsghdr = unsafe { std::mem::zeroed() };
            header.cmsg_len = one;
            header.cmsg_level = level;
            header.cmsg_type = kind;
            // SAFETY: the buffer holds a `cmsghdr`, written without alignment.
            unsafe { std::ptr::write_unaligned(control.as_mut_ptr().cast(), header) };
            // SAFETY: as above, for the descriptor after the header.
            let data = unsafe { libc::CMSG_LEN(0) } as usize;
            control[data..data + 4].copy_from_slice(&7i32.to_ne_bytes());
            control
        };
        let header = |flags: i32, length: usize| {
            let mut header = receive_header(0, 0, length);
            header.msg_flags = flags;
            // SAFETY: header is a plain `msghdr`; its bytes are copied out.
            unsafe {
                std::slice::from_raw_parts(
                    (&raw const header).cast::<u8>(),
                    size_of::<libc::msghdr>(),
                )
            }
            .to_vec()
        };
        let rights = message(libc::SOL_SOCKET, libc::SCM_RIGHTS);
        assert_eq!(received_descriptor(&header(0, one), &rights), Ok(7));
        assert!(received_descriptor(&header(libc::MSG_CTRUNC, one), &rights).is_err());
        assert!(received_descriptor(&header(0, 0), &rights).is_err());
        let credentials = message(libc::SOL_SOCKET, libc::SCM_CREDENTIALS);
        assert!(received_descriptor(&header(0, one), &credentials).is_err());
    }

    #[test]
    fn differing_pages_merges_adjacent_changed_pages() {
        let recorded = vec![1u8; 4 * PAGE_SIZE];
        let mut current = recorded.clone();
        current[PAGE_SIZE + 7] = 0;
        current[2 * PAGE_SIZE] = 0;
        assert_eq!(
            differing_pages(&current, &recorded),
            vec![(PAGE_SIZE, 2 * PAGE_SIZE)]
        );
        assert!(differing_pages(&recorded, &recorded).is_empty());
    }

    #[test]
    fn differing_pages_treats_unread_bytes_as_changed() {
        let recorded = vec![1u8; 3 * PAGE_SIZE + 10];
        let current = recorded[..PAGE_SIZE].to_vec();
        assert_eq!(
            differing_pages(&current, &recorded),
            vec![(PAGE_SIZE, 2 * PAGE_SIZE + 10)]
        );
    }
    fn local_backing(directory: &std::path::Path, inode: u64) -> (SharedFile, SharedBacking, File) {
        let backing = SharedBacking::new(path_descriptor(directory), false).unwrap();
        let file = File::from(backing.file.try_clone().unwrap());
        let key = SharedFile {
            root: FileId::of(&std::fs::metadata(directory).unwrap()),
            recorded: FileId {
                device: u64::MAX,
                inode,
            },
        };
        (key, backing, file)
    }

    #[test]
    fn a_placeholder_id_links_and_resolves_its_backing() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, _file) = local_backing(directory.path(), 1);
        let (other_key, other, _other_file) = local_backing(directory.path(), 2);
        let mut backings = SharedBackings::from([(key, backing), (other_key, other)]);
        link_placeholder_in(&mut backings, key, "41".to_owned()).unwrap();
        // Idempotent for the same file, refused for another.
        link_placeholder_in(&mut backings, key, "41".to_owned()).unwrap();
        assert!(
            link_placeholder_in(&mut backings, other_key, "41".to_owned()).is_err(),
            "one placeholder id linked two shared files"
        );
        assert_eq!(
            backings[&key].placeholders.len(),
            1,
            "relinking one placeholder linked it twice"
        );
        let resolved = placeholder_backing_in(
            &backings,
            key,
            || Ok(Some("41".to_owned())),
            |fd| fd.try_clone(),
        )
        .unwrap();
        assert!(resolved.is_some(), "linked placeholder did not resolve");
        let missing = placeholder_backing_in(
            &backings,
            key,
            || Ok(Some("99".to_owned())),
            |fd| fd.try_clone(),
        )
        .unwrap();
        assert!(missing.is_none(), "unlinked placeholder id resolved");
        // A failed required identity lookup is an error, not "no
        // backing" (Astra B5).
        assert!(
            placeholder_backing_in(
                &backings,
                key,
                || Err(io::Error::other("fdinfo read failed")),
                |fd| fd.try_clone(),
            )
            .is_err(),
            "a failed placeholder lookup resolved as no backing"
        );
    }

    #[test]
    fn a_bound_placeholder_resolves_by_recorded_identity() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, _file) = local_backing(directory.path(), 7);
        let mut backings = SharedBackings::from([(key, backing)]);
        let tid = Pid::from_raw(990_701);
        let thread = table_init(tid, None, reverie::DescriptorTableInit::Fresh);
        bind_placeholder(
            tid,
            9,
            "bound-43".to_owned(),
            std::fs::File::open(directory.path()).unwrap().into(),
            (key.recorded.device, key.recorded.inode),
            (key.root.device, key.root.inode),
            false,
        );
        // An independent open bound to the same recorded file
        // resolves the backing a mapping of it made (Astra B2).
        let state = replay_file_state();
        let found = resolve_placeholder(&state, tid, 9, "bound-43").unwrap();
        assert_eq!(found, Some((key.root, key.recorded)));
        assert!(backings.contains_key(&key));
        let unbound = resolve_placeholder(&state, tid, 9, "bound-44").unwrap();
        assert!(unbound.is_none(), "unbound placeholder id resolved");
        drop(state);

        // Rebinding the *same* descriptor number replaces its one
        // row, retires the old description (and pin), and counts
        // exactly the new identity (the assertions an earlier
        // rewrite dropped; Astra round-3 N3).
        let replacement = FileId {
            device: key.recorded.device,
            inode: 99,
        };
        bind_placeholder(
            tid,
            9,
            "bound-44".to_owned(),
            std::fs::File::open(directory.path()).unwrap().into(),
            (replacement.device, replacement.inode),
            (key.root.device, key.root.inode),
            false,
        );
        {
            let state = replay_file_state();
            assert!(
                !state.descriptions.contains_key("bound-43"),
                "the replaced descriptor kept its old description"
            );
            assert_eq!(
                state
                    .descriptions
                    .get("bound-44")
                    .map(|description| description.aliases),
                Some(1),
                "the replacement description must have exactly one alias"
            );
            let table = state.table_of(tid).expect("bound thread has a table");
            let aliases = &state.tables[&table].aliases;
            assert_eq!(aliases.len(), 1, "same-fd rebind kept two rows");
            assert_eq!(aliases[&9].id, "bound-44");
            assert_eq!(
                resolve_placeholder(&state, tid, 9, "bound-44").unwrap(),
                Some((key.root, replacement))
            );
            assert_eq!(
                resolve_placeholder(&state, tid, 9, "bound-43").unwrap(),
                None,
                "the retired identity still resolves"
            );
        }

        // The production resolution path refuses both a link and
        // an alias row that disagree with the live description.
        link_placeholder_in(&mut backings, key, "bound-44".to_owned()).unwrap();
        {
            let state = replay_file_state();
            assert!(
                placeholder_backing_for(&state, &backings, tid, 9, "bound-44", OwnedFd::try_clone)
                    .is_err(),
                "a link naming another recorded file resolved through object backing"
            );
        }
        bind_placeholder(
            tid,
            10,
            "bound-45".to_owned(),
            std::fs::File::open(directory.path()).unwrap().into(),
            (replacement.device, replacement.inode),
            (key.root.device, key.root.inode),
            false,
        );
        {
            let state = replay_file_state();
            assert!(
                resolve_placeholder(&state, tid, 10, "bound-44").is_err(),
                "an alias/identity mismatch resolved instead of refusing"
            );
            assert!(
                placeholder_backing_for(&state, &backings, tid, 10, "bound-44", OwnedFd::try_clone)
                    .is_err(),
                "the production backing path bypassed the alias cross-check"
            );
        }
        // Once the description is gone, its stale mapped link in
        // this local registry resolves nothing.
        retire_placeholder_binding(tid, 9);
        {
            let state = replay_file_state();
            assert!(
                placeholder_backing_for(&state, &backings, tid, 9, "bound-44", OwnedFd::try_clone)
                    .unwrap()
                    .is_none(),
                "a stale placeholder link resolved after its description dropped"
            );
        }
        release_table_thread(thread);
    }

    fn bind_test_placeholder(
        directory: &std::path::Path,
        tid: Pid,
        fd: RawFd,
        id: &str,
        cloexec: bool,
    ) {
        bind_placeholder(
            tid,
            fd,
            id.to_owned(),
            std::fs::File::open(directory).unwrap().into(),
            (44, 55),
            (66, 77),
            cloexec,
        );
    }

    #[test]
    fn copied_and_shared_tables_follow_the_delivered_relation() {
        let directory = tempfile::tempdir().unwrap();
        let parent = Pid::from_raw(990_720);
        let copied = Pid::from_raw(990_721);
        let shared = Pid::from_raw(990_722);
        let parent_thread = table_init(parent, None, reverie::DescriptorTableInit::Fresh);
        bind_test_placeholder(directory.path(), parent, 3, "copy-shared-1", false);

        let copied_thread = table_init(
            copied,
            Some(parent),
            reverie::DescriptorTableInit::CopiedFromParent,
        );
        {
            let state = replay_file_state();
            assert_ne!(state.table_of(parent), state.table_of(copied));
            assert_eq!(
                state
                    .descriptions
                    .get("copy-shared-1")
                    .map(|description| description.aliases),
                Some(2)
            );
        }
        retire_placeholder_binding(copied, 3);
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("copy-shared-1")
                    .map(|description| description.aliases),
                Some(1),
                "a copied table's close ended the parent's alias"
            );
            assert!(
                resolve_placeholder(&state, parent, 3, "copy-shared-1")
                    .unwrap()
                    .is_some()
            );
        }

        let shared_thread = table_init(
            shared,
            Some(parent),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        bind_test_placeholder(directory.path(), shared, 4, "copy-shared-2", false);
        {
            let state = replay_file_state();
            assert_eq!(state.table_of(parent), state.table_of(shared));
            assert!(
                resolve_placeholder(&state, parent, 4, "copy-shared-2")
                    .unwrap()
                    .is_some(),
                "a shared table's new row is not in the parent's table"
            );
        }
        release_table_thread(shared_thread);
        {
            let state = replay_file_state();
            assert!(
                state.table_of(parent).is_some(),
                "one shared user dropped the table"
            );
        }
        release_table_thread(copied_thread);
        release_table_thread(parent_thread);
    }

    #[test]
    fn exec_preserves_survivor_references_and_shared_old_table() {
        let directory = tempfile::tempdir().unwrap();
        let leader = Pid::from_raw(990_730);
        let worker = Pid::from_raw(990_731);
        let sharer = Pid::from_raw(990_732);
        let leader_thread = table_init(leader, None, reverie::DescriptorTableInit::Fresh);
        let worker_thread = table_init(
            worker,
            Some(leader),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        let sharer_thread = table_init(
            sharer,
            Some(leader),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        bind_test_placeholder(directory.path(), leader, 3, "exec-shared-a", false);
        bind_test_placeholder(directory.path(), leader, 4, "exec-shared-b", true);
        bind_test_placeholder(directory.path(), leader, 5, "exec-shared-c", true);
        // F_SETFD clearing close-on-exec is reflected in the row
        // Detcore's survivor set below retains.
        set_placeholder_cloexec(leader, 5, false);
        follow_binding_through_dup(leader, 3, 6, false);

        exec_detach_table(worker, &[3, 5, 6], false);
        {
            let state = replay_file_state();
            assert_ne!(state.table_of(leader), state.table_of(worker));
            assert_eq!(state.table_of(leader), state.table_of(sharer));
            assert_eq!(
                state
                    .descriptions
                    .get("exec-shared-a")
                    .map(|description| description.aliases),
                Some(4),
                "old and survivor tables each hold both aliases"
            );
            assert_eq!(
                state
                    .descriptions
                    .get("exec-shared-b")
                    .map(|description| description.aliases),
                Some(1),
                "the shared old table lost a row it still holds"
            );
            assert_eq!(
                state
                    .descriptions
                    .get("exec-shared-c")
                    .map(|description| description.aliases),
                Some(2)
            );
            let worker_table = state.table_of(worker).unwrap();
            assert_eq!(
                state.tables[&worker_table]
                    .aliases
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![3, 5, 6]
            );
        }
        release_table_thread(leader_thread);
        release_table_thread(sharer_thread);
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("exec-shared-a")
                    .map(|description| description.aliases),
                Some(2),
                "dropping the old shared table must leave only survivor aliases"
            );
            assert!(!state.descriptions.contains_key("exec-shared-b"));
            assert!(
                resolve_placeholder(&state, worker, 3, "exec-shared-a")
                    .unwrap()
                    .is_some()
            );
        }
        release_table_thread(worker_thread);
    }

    #[test]
    fn prepared_exec_snapshot_survives_a_sharers_close_and_rebind() {
        let directory = tempfile::tempdir().unwrap();
        let leader = Pid::from_raw(990_780);
        let worker = Pid::from_raw(990_781);
        let sharer = Pid::from_raw(990_782);
        let leader_thread = table_init(leader, None, reverie::DescriptorTableInit::Fresh);
        let worker_thread = table_init(
            worker,
            Some(leader),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        let sharer_thread = table_init(
            sharer,
            Some(leader),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        bind_test_placeholder(directory.path(), leader, 3, "exec-race-a", false);

        prepare_exec_table(worker, &[3], false);
        // Another holder of the old shared table runs first and
        // closes, then rebinds, the survivor's number.
        retire_placeholder_binding(sharer, 3);
        bind_test_placeholder(directory.path(), sharer, 3, "exec-race-c", false);
        exec_detach_table(worker, &[3], false);
        {
            let state = replay_file_state();
            assert!(
                resolve_placeholder(&state, worker, 3, "exec-race-a")
                    .unwrap()
                    .is_some(),
                "the prepared snapshot lost the survivor's association"
            );
            assert!(
                resolve_placeholder(&state, leader, 3, "exec-race-c")
                    .unwrap()
                    .is_some(),
                "the sharer's rebind should stay in the old table"
            );
            assert_eq!(
                state
                    .descriptions
                    .get("exec-race-a")
                    .map(|description| description.aliases),
                Some(1)
            );
        }
        // A failed exec abandons its snapshot and un-counts it.
        prepare_exec_table(leader, &[3], false);
        assert_eq!(
            replay_file_state()
                .descriptions
                .get("exec-race-c")
                .map(|description| description.aliases),
            Some(2)
        );
        abandon_exec_table(leader);
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("exec-race-c")
                    .map(|description| description.aliases),
                Some(1),
                "abandoning a failed exec kept its snapshot reference"
            );
            assert!(
                resolve_placeholder(&state, leader, 3, "exec-race-c")
                    .unwrap()
                    .is_some()
            );
        }
        release_table_thread(worker_thread);
        release_table_thread(sharer_thread);
        release_table_thread(leader_thread);
    }

    #[test]
    fn sole_owner_exec_keeps_non_cloexec_and_dup2_self_keeps_flag() {
        let directory = tempfile::tempdir().unwrap();
        let tid = Pid::from_raw(990_740);
        let thread = table_init(tid, None, reverie::DescriptorTableInit::Fresh);
        bind_test_placeholder(directory.path(), tid, 3, "exec-sole-a", false);
        bind_test_placeholder(directory.path(), tid, 4, "exec-sole-b", true);
        bind_test_placeholder(directory.path(), tid, 5, "exec-sole-c", true);
        // dup2(fd, fd) must not clear the flag it is handed.
        follow_binding_through_dup(tid, 5, 5, false);
        {
            let state = replay_file_state();
            let table = state.table_of(tid).unwrap();
            assert!(state.tables[&table].aliases[&5].cloexec);
        }
        exec_detach_table(tid, &[3], false);
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("exec-sole-a")
                    .map(|description| description.aliases),
                Some(1)
            );
            assert!(!state.descriptions.contains_key("exec-sole-b"));
            assert!(!state.descriptions.contains_key("exec-sole-c"));
        }
        release_table_thread(thread);
    }

    #[test]
    fn non_leader_exec_handoff_rebinds_the_transferred_state_token() {
        let directory = tempfile::tempdir().unwrap();
        let leader = Pid::from_raw(990_750);
        let worker = Pid::from_raw(990_751);
        let leader_thread = table_init(leader, None, reverie::DescriptorTableInit::Fresh);
        let worker_thread = table_init(
            worker,
            Some(leader),
            reverie::DescriptorTableInit::SharedWithParent,
        );
        exec_detach_table(worker, &[], false);
        // The displaced leader's exit callback names the leader
        // TID but carries the leader's state token.
        release_table_thread(leader_thread);
        exec_thread_handoff(Some(worker_thread), leader);
        bind_test_placeholder(directory.path(), leader, 3, "exec-handoff-a", false);
        {
            let state = replay_file_state();
            assert_eq!(state.thread_for(leader), Some(worker_thread));
            assert!(
                resolve_placeholder(&state, leader, 3, "exec-handoff-a")
                    .unwrap()
                    .is_some()
            );
        }
        release_table_thread(worker_thread);
        assert!(replay_file_state().table_of(leader).is_none());
    }

    #[test]
    fn pidfd_getfd_alias_keeps_the_description_after_source_close() {
        let directory = tempfile::tempdir().unwrap();
        let tid = Pid::from_raw(990_760);
        let thread = table_init(tid, None, reverie::DescriptorTableInit::Fresh);
        bind_test_placeholder(directory.path(), tid, 3, "pidfd-alias-a", false);
        follow_binding_through_pidfd_getfd(tid, 4, Some("pidfd-alias-a".to_owned()));
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("pidfd-alias-a")
                    .map(|description| description.aliases),
                Some(2)
            );
            let table = state.table_of(tid).unwrap();
            assert!(state.tables[&table].aliases[&4].cloexec);
        }
        retire_placeholder_binding(tid, 3);
        {
            let state = replay_file_state();
            assert_eq!(
                state
                    .descriptions
                    .get("pidfd-alias-a")
                    .map(|description| description.aliases),
                Some(1),
                "the imported alias did not keep its description"
            );
            assert!(
                resolve_placeholder(&state, tid, 4, "pidfd-alias-a")
                    .unwrap()
                    .is_some()
            );
        }
        release_table_thread(thread);
    }

    #[test]
    fn a_bind_refusal_does_not_poison_the_file_state() {
        let directory = tempfile::tempdir().unwrap();
        let tid = Pid::from_raw(990_770);
        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            bind_test_placeholder(directory.path(), tid, 3, "poison-a", false)
        }));
        assert!(refusal.is_err(), "binding with no table must refuse");
        // The state remains usable: the refusal is the failure,
        // not a later poisoned-lock panic.
        let thread = table_init(tid, None, reverie::DescriptorTableInit::Fresh);
        bind_test_placeholder(directory.path(), tid, 3, "poison-a", false);
        release_table_thread(thread);
    }

    fn assert_shared_refusal(action: impl FnOnce(), step: &str) {
        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action))
            .expect_err("a required shared operation must refuse, not become a no-op");
        let message = refusal.downcast_ref::<String>().unwrap();
        assert!(message.starts_with(SHARED_MAPPING_REFUSAL), "{message}");
        assert!(message.contains(step), "{message}");
    }

    #[test]
    fn a_shared_backing_clone_failure_refuses_instead_of_omitting_writes() {
        let directory = tempfile::tempdir().unwrap();
        let (key, mut backing, file) = local_backing(directory.path(), 1);
        file.write_all_at(b"unchanged", 0).unwrap();
        let object = tempfile::tempfile().unwrap();
        let identity = FileId::of(&object.metadata().unwrap());
        backing
            .objects
            .push((identity, object.try_clone().unwrap().into()));
        let registry = Mutex::new(SharedBackings::from([(key, backing)]));
        let calls = std::cell::Cell::new(0);
        assert_shared_refusal(
            || {
                shared_write_target(|| {
                    object_backing_in(
                        &registry.lock().unwrap(),
                        || Ok(Some(identity)),
                        |_| {
                            calls.set(calls.get() + 1);
                            Err(io::Error::from_raw_os_error(libc::EMFILE))
                        },
                    )
                });
            },
            "look up the shared file's backing",
        );
        assert_eq!(
            calls.get(),
            1,
            "the actual descriptor clone seam was reached"
        );
        let backings = registry
            .lock()
            .expect("named refusal must not poison the registry");
        assert_eq!(backings[&key].objects.len(), 1);
        let mut bytes = [0; 9];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"unchanged");
        let resolved = shared_write_target(|| {
            object_backing_in(&backings, || Ok(Some(identity)), OwnedFd::try_clone)
        })
        .expect("a successful clone resolves the associated backing");
        assert_eq!(
            FileId::of(&resolved.metadata().unwrap()),
            backings[&key].file_id
        );
    }

    #[test]
    fn a_failed_unassociated_descriptor_inspection_is_not_a_successful_noop() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, file) = local_backing(directory.path(), 2);
        file.write_all_at(b"unchanged", 0).unwrap();
        let registry = Mutex::new(SharedBackings::from([(key, backing)]));
        let unrelated = tempfile::tempfile().unwrap();
        let calls = std::cell::Cell::new(0);
        assert_shared_refusal(
            || {
                shared_write_target(|| {
                    object_backing_in(
                        &registry.lock().unwrap(),
                        || {
                            replay_object_with(unrelated.metadata(), || {
                                calls.set(calls.get() + 1);
                                Err(io::Error::from_raw_os_error(libc::EMFILE))
                            })
                        },
                        |_| panic!("failed inspection must not duplicate a backing"),
                    )
                });
            },
            "look up the shared file's backing",
        );
        assert_eq!(
            calls.get(),
            1,
            "valid metadata reached the failing readlink seam"
        );
        let backings = registry
            .lock()
            .expect("named refusal must not poison the registry");
        assert!(backings[&key].objects.is_empty());
        let mut bytes = [0; 9];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"unchanged");
        assert!(
            shared_write_target(|| {
                object_backing_in(
                    &backings,
                    || {
                        replay_object_with(unrelated.metadata(), || {
                            std::fs::read_link(format!("/proc/self/fd/{}", unrelated.as_raw_fd()))
                        })
                    },
                    |_| panic!("a proved unassociated descriptor must not duplicate a backing"),
                )
            })
            .is_none()
        );
        assert_shared_refusal(
            || {
                shared_write_target(|| {
                    object_backing_in(
                        &backings,
                        || {
                            replay_object_with(
                                Err(io::Error::from_raw_os_error(libc::ENOENT)),
                                || panic!("failed metadata must not read the link"),
                            )
                        },
                        |_| panic!("failed metadata must not duplicate a backing"),
                    )
                });
            },
            "look up the shared file's backing",
        );
    }

    #[test]
    fn a_shared_object_pin_failure_refuses_before_losing_its_association() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, file) = local_backing(directory.path(), 3);
        file.write_all_at(b"unchanged", 0).unwrap();
        let registry = Mutex::new(SharedBackings::from([(key, backing)]));
        let object = tempfile::tempfile().unwrap();
        let identity = FileId::of(&object.metadata().unwrap());
        let calls = std::cell::Cell::new(0);
        assert_shared_refusal(
            || {
                pin_shared_object(|| {
                    link_object_in(&mut registry.lock().unwrap(), key, Some(identity), || {
                        calls.set(calls.get() + 1);
                        Err(io::Error::from_raw_os_error(libc::EMFILE))
                    })
                });
            },
            "pin the shared file's replay object",
        );
        assert_eq!(calls.get(), 1, "the actual pin seam was reached");
        assert!(
            registry
                .lock()
                .expect("named refusal must not poison the registry")[&key]
                .objects
                .is_empty()
        );
        let mut bytes = [0; 9];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"unchanged");
        pin_shared_object(|| {
            link_object_in(&mut registry.lock().unwrap(), key, Some(identity), || {
                Ok(object.try_clone()?.into())
            })
        });
        assert_eq!(registry.lock().unwrap()[&key].objects.len(), 1);
        pin_shared_object(|| {
            link_object_in(&mut registry.lock().unwrap(), key, Some(identity), || {
                panic!("an already pinned object needs no second pin")
            })
        });
        assert_eq!(registry.lock().unwrap()[&key].objects.len(), 1);
    }

    #[test]
    fn shared_object_association_conflicts_and_missing_backings_refuse() {
        let directory = tempfile::tempdir().unwrap();
        let (first, mut backing, _) = local_backing(directory.path(), 4);
        let (second, other, _) = local_backing(directory.path(), 5);
        let object = tempfile::tempfile().unwrap();
        let identity = FileId::of(&object.metadata().unwrap());
        backing
            .objects
            .push((identity, object.try_clone().unwrap().into()));
        let registry = Mutex::new(SharedBackings::from([(first, backing), (second, other)]));
        assert_shared_refusal(
            || {
                pin_shared_object(|| {
                    link_object_in(
                        &mut registry.lock().unwrap(),
                        second,
                        Some(identity),
                        || panic!("a conflicting object must not be pinned again"),
                    )
                });
            },
            "replay object already backs another shared file",
        );
        assert_eq!(registry.lock().unwrap()[&first].objects.len(), 1);
        assert!(registry.lock().unwrap()[&second].objects.is_empty());
        let missing = SharedFile {
            recorded: FileId {
                device: 0,
                inode: 0,
            },
            ..first
        };
        assert_shared_refusal(
            || {
                pin_shared_object(|| {
                    link_object_in(
                        &mut registry.lock().unwrap(),
                        missing,
                        Some(FileId {
                            device: 0,
                            inode: 1,
                        }),
                        || panic!("an absent backing must not acquire a pin"),
                    )
                });
            },
            "shared file backing disappeared before object pinning",
        );
        assert_eq!(registry.lock().unwrap().len(), 2);
    }

    #[test]
    fn descriptors_without_shared_associations_remain_successful_noops() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, _) = local_backing(directory.path(), 6);
        let mut backings = SharedBackings::from([(key, backing)]);
        assert!(
            shared_write_target(|| {
                object_backing_in(
                    &backings,
                    || {
                        replay_object_with(std::fs::metadata(directory.path()), || {
                            panic!("a proved nonregular descriptor needs no link inspection")
                        })
                    },
                    |_| panic!("a proved nonregular descriptor needs no duplication"),
                )
            })
            .is_none()
        );
        pin_shared_object(|| {
            link_object_in(&mut backings, key, None, || {
                panic!("an anonymous stand-in has no object to pin")
            })
        });
        assert!(backings[&key].objects.is_empty());
        assert!(
            shared_write_target(|| {
                object_backing_in(
                    &SharedBackings::new(),
                    || {
                        panic!(
                            "an empty registry proves no association without descriptor inspection"
                        )
                    },
                    |_| panic!("an empty registry has no backing to duplicate"),
                )
            })
            .is_none()
        );
    }

    struct TestMapping {
        address: *mut libc::c_void,
        len: usize,
    }

    impl Drop for TestMapping {
        fn drop(&mut self) {
            // SAFETY: each test owns this complete reservation, including replacements.
            assert_eq!(unsafe { libc::munmap(self.address, self.len) }, 0);
        }
    }

    #[test]
    fn a_read_only_shared_refill_updates_split_views_without_permission_elevation() {
        let directory = tempfile::tempdir().unwrap();
        let (key, mut backing, file) = local_backing(directory.path(), 7);
        file.write_all_at(&vec![b'A'; 4 * PAGE_SIZE], 0).unwrap();
        let (other_key, mut other, sentinel) = local_backing(directory.path(), 8);
        sentinel.write_all_at(&vec![b'Z'; PAGE_SIZE], 0).unwrap();
        // SAFETY: reserve a fresh range; MAP_FIXED below replaces only our reservation.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                3 * PAGE_SIZE,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        let reservation = TestMapping {
            address,
            len: 3 * PAGE_SIZE,
        };
        for (page, source, offset) in [
            (0, &file, PAGE_SIZE),
            (1, &file, 2 * PAGE_SIZE),
            (2, &sentinel, 0),
        ] {
            // A separate open file description per view reproduces replay's split VMAs.
            let read_only = handed_descriptor(source, libc::O_RDONLY).unwrap();
            let at = (address as usize + page * PAGE_SIZE) as *mut libc::c_void;
            // SAFETY: at is within our reserved range and this valid descriptor is read-only.
            assert_eq!(
                unsafe {
                    libc::mmap(
                        at,
                        PAGE_SIZE,
                        libc::PROT_READ,
                        libc::MAP_SHARED | libc::MAP_FIXED,
                        read_only.as_raw_fd(),
                        offset as libc::off_t,
                    )
                },
                at
            );
        }
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        backing.view = Some(mapping_at(&maps, address as usize).unwrap());
        other.view = Some(mapping_at(&maps, address as usize + 2 * PAGE_SIZE).unwrap());
        // The opaque recorded identities deliberately do not name their live views.
        assert_ne!(key.recorded, backing.view.unwrap());
        let backings = SharedBackings::from([(key, backing), (other_key, other)]);
        let plan = plan_refill(&maps, &backings, address as usize, 2 * PAGE_SIZE).unwrap();
        assert_eq!(
            plan.len(),
            2,
            "each separately opened view has its own live VMA"
        );
        assert_eq!(plan[0].bytes, 0..PAGE_SIZE);
        assert_eq!(plan[1].bytes, PAGE_SIZE..2 * PAGE_SIZE);
        let mut refill = vec![b'B'; 2 * PAGE_SIZE];
        refill[PAGE_SIZE..].fill(b'C');
        let private = apply_shared_refill(plan, &refill).unwrap();
        assert!(
            private.is_empty(),
            "no shared span may reach the guest mprotect/write route"
        );
        // SAFETY: these mappings remain readable and live for the reservation's scope.
        let observed = unsafe { std::slice::from_raw_parts(address.cast::<u8>(), 3 * PAGE_SIZE) };
        assert_eq!(&observed[..2 * PAGE_SIZE], refill.as_slice());
        assert_eq!(&observed[2 * PAGE_SIZE..], vec![b'Z'; PAGE_SIZE]);
        let mut all = vec![0; 4 * PAGE_SIZE];
        file.read_exact_at(&mut all, 0).unwrap();
        assert_eq!(&all[..PAGE_SIZE], vec![b'A'; PAGE_SIZE]);
        assert_eq!(&all[PAGE_SIZE..3 * PAGE_SIZE], refill.as_slice());
        assert_eq!(&all[3 * PAGE_SIZE..], vec![b'A'; PAGE_SIZE]);
        // SAFETY: the first two pages are our live read-only shared mappings.
        let result =
            unsafe { libc::mprotect(address, 2 * PAGE_SIZE, libc::PROT_READ | libc::PROT_WRITE) };
        assert_eq!(
            (result, io::Error::last_os_error().raw_os_error()),
            (-1, Some(libc::EACCES))
        );
        drop(reservation);
    }

    #[test]
    fn refill_planning_keeps_private_spans_and_checks_complete_shared_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let (key, backing, file) = local_backing(directory.path(), 9);
        file.write_all_at(&vec![b'A'; 3 * PAGE_SIZE], 0).unwrap();
        let id = backing.file_id;
        let backings = SharedBackings::from([(key, backing)]);
        let shared = format!(
            "2000-3000 r--s 00001000 {:x}:{:x} {} /backing\n",
            libc::major(id.device),
            libc::minor(id.device),
            id.inode
        );
        let maps = format!("1000-2000 r--p 00000000 00:00 0\n{shared}");
        let plan = plan_refill(&maps, &backings, 0x1800, 0x1000).unwrap();
        let private = apply_shared_refill(plan, &vec![b'B'; 0x1000]).unwrap();
        assert_eq!(private, vec![0..0x800]);
        let mut bytes = vec![0; 3 * PAGE_SIZE];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes[..PAGE_SIZE], vec![b'A'; PAGE_SIZE]);
        assert_eq!(&bytes[PAGE_SIZE..PAGE_SIZE + 0x800], vec![b'B'; 0x800]);
        assert_eq!(&bytes[PAGE_SIZE + 0x800..], vec![b'A'; PAGE_SIZE + 0x800]);
        assert!(
            plan_refill(&shared, &backings, 0x1000, 0x2000).is_err(),
            "a hole is not a private span"
        );
        assert!(
            plan_refill(&maps, &SharedBackings::new(), 0x2000, PAGE_SIZE).is_err(),
            "an unresolved shared view is not a private span"
        );
        assert!(plan_refill(&maps, &backings, usize::MAX, 1).is_err());
        let overflow = shared.replace("00001000", "ffffffffffffffff");
        assert!(plan_refill(&overflow, &backings, 0x2001, 1).is_err());
        assert!(plan_refill("malformed", &backings, 0x1000, 1).is_err());
        assert!(plan_refill("", &backings, 0x1000, 0).unwrap().is_empty());
    }

    #[test]
    fn conservative_anonymous_shmem_refills_keep_the_live_memory_route() {
        // A recorder whose device probe failed can include this otherwise
        // excluded shared-anonymous VMA in its conservative refill list.
        // SAFETY: create a fresh anonymous mapping, owned until the guard drops.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE_SIZE,
                libc::PROT_READ,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        let mapping = TestMapping {
            address,
            len: PAGE_SIZE,
        };
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let plan = plan_refill(&maps, &SharedBackings::new(), address as usize, PAGE_SIZE).unwrap();
        assert_eq!(plan.len(), 1);
        let refill = vec![b'R'; PAGE_SIZE];
        assert_eq!(
            apply_shared_refill(plan, &refill).unwrap(),
            vec![0..PAGE_SIZE]
        );
        // Unlike an O_RDONLY file view, this live anonymous mapping permits
        // the temporary write protection used by the preserved memory route.
        // SAFETY: the range is our own live mapping.
        assert_eq!(
            unsafe { libc::mprotect(address, PAGE_SIZE, libc::PROT_READ | libc::PROT_WRITE) },
            0
        );
        // SAFETY: that complete live range is now writable and does not overlap refill.
        unsafe { std::ptr::copy_nonoverlapping(refill.as_ptr(), address.cast::<u8>(), PAGE_SIZE) };
        // SAFETY: restore the protection on the same live range.
        assert_eq!(
            unsafe { libc::mprotect(address, PAGE_SIZE, libc::PROT_READ) },
            0
        );
        // SAFETY: our live mapping is readable for its complete length.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(address.cast::<u8>(), PAGE_SIZE) },
            refill
        );
        let device = kernel_shmem_device().unwrap();
        assert_ne!(device, 0, "the internal shmem mount has a device identity");
        let wrong_device = "1000-2000 r--s 00000000 00:00 42 /dev/zero (deleted)\n";
        assert!(plan_refill(wrong_device, &SharedBackings::new(), 0x1000, PAGE_SIZE).is_err());
        let same_device_wrong_name = format!(
            "1000-2000 r--s 00000000 {:x}:{:x} 42 /other\n",
            libc::major(device),
            libc::minor(device)
        );
        assert!(
            plan_refill(
                &same_device_wrong_name,
                &SharedBackings::new(),
                0x1000,
                PAGE_SIZE
            )
            .is_err()
        );
        let sysv = format!(
            "1000-2000 r--s 00000000 {:x}:{:x} 42 /SYSV00000000 (deleted)\n",
            libc::major(device),
            libc::minor(device)
        );
        assert_eq!(
            apply_shared_refill(
                plan_refill(&sysv, &SharedBackings::new(), 0x1000, PAGE_SIZE).unwrap(),
                &refill
            )
            .unwrap(),
            vec![0..PAGE_SIZE]
        );
        drop(mapping);
    }
}
