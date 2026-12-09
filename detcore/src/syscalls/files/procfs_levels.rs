/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The `/proc` names outside the run's `--proc` level do not exist, on every
//! backend (see [`crate::procfs::levels`]).
//!
//! A call that looks one up is answered by the kernel for a name procfs does
//! not have: Detcore issues the same call with the path replaced by an
//! absolute one that ends where the omitted name is, with that name replaced
//! by as many dashes, a name no procfs directory holds. Every argument the
//! kernel checks first, the order in which it looks names up, and how it
//! compares mounts are then Linux's own, and the call fails as Linux fails it
//! where the name is missing. The directory the substituted name is in is
//! checked to be procfs, which creates nothing, so such a call cannot
//! succeed or change anything.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::PathPtr;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::ReadAddr;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use super::rendered_procfs;
use crate::procfs::levels::ProcfsName;
use crate::procfs::levels::procfs_name;
use crate::record_or_replay::RecordOrReplay;
use crate::tool_local::Detcore;

/// The longest path the kernel accepts, with its NUL (`PATH_MAX`).
const PATH_MAX: usize = libc::PATH_MAX as usize;
/// The longest name a path component may have (`NAME_MAX`).
const NAME_MAX: usize = 255;
/// The most symbolic links one resolution follows (`MAXSYMLINKS`).
const MAXSYMLINKS: usize = 40;
/// The size of `struct msghdr`, whose first two fields are `msg_name` and
/// `msg_namelen`.
const MSGHDR_SIZE: usize = std::mem::size_of::<reverie::syscalls::linux_abi::Msghdr>();
/// The longest pathname an `AF_UNIX` address holds, with its NUL.
const SUN_PATH_MAX: usize = 108;

/// What a call names that a lookup may find, by argument position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Lookups {
    /// Paths: each the position of its directory descriptor (`None` for
    /// `AT_FDCWD`) and of its path pointer.
    Paths(Vec<(Option<usize>, usize)>),
    /// A socket address and its length, at these positions, for the socket
    /// in argument 0. A pathname `AF_UNIX` address is looked up. Only a
    /// datagram socket looks up the address a send gives (a stream socket
    /// refuses it, a sequenced-packet socket ignores it).
    SocketAddress {
        address: usize,
        length: usize,
        send: bool,
    },
    /// The address in the `msghdr` in argument 1, for `sendmsg`.
    MessageAddress,
}

/// What `sysno` looks up.
///
/// Calls Detcore refuses whatever their path names (`mount` and its family,
/// `pivot_root`, `swapon`, `quotactl`, `acct`, `uselib`, `fanotify_mark`,
/// `name_to_handle_at`; see `classify_syscall`) keep that refusal. Calls
/// newer than the pinned `syscalls` crate (`setxattrat` and its siblings,
/// `file_getattr`, `open_tree_attr`) are unknown to Detcore and refused as
/// such.
pub(super) fn looked_up(sysno: Sysno) -> Option<Lookups> {
    if let Some(paths) = path_operands(sysno) {
        return Some(Lookups::Paths(paths.to_vec()));
    }
    socket_lookups(sysno)
}

/// What a socket call numbered `sysno` looks up: the address it binds,
/// connects or sends to ([`looked_up`] for a call with no path operands).
fn socket_lookups(sysno: Sysno) -> Option<Lookups> {
    match sysno {
        Sysno::bind | Sysno::connect => Some(Lookups::SocketAddress {
            address: 1,
            length: 2,
            send: false,
        }),
        Sysno::sendto => Some(Lookups::SocketAddress {
            address: 4,
            length: 5,
            send: true,
        }),
        Sysno::sendmsg => Some(Lookups::MessageAddress),
        _ => None,
    }
}

/// Whether a call numbered `sysno` looks anything up ([`looked_up`] is
/// `Some`), without allocating: the calls
/// `Detcore::refuse_procfs_name_outside_level` can act on. Part of
/// `may_name_file_or_descriptor`.
pub(crate) fn looks_up_names(sysno: Sysno) -> bool {
    path_operands(sysno).is_some() || socket_lookups(sysno).is_some()
}

/// Take the device of the guest's procfs mount now, if it was not taken
/// yet, as `Detcore::refuse_procfs_name_outside_level` does first for every
/// call: it must be taken before the guest's first call can change its root,
/// so a call that skips the check takes it here.
pub(crate) fn take_proc_device() {
    let _ = rendered_procfs::proc_device();
}

/// Whether `sysno` opens a new descriptor for its path.
fn creates_descriptor(sysno: Sysno) -> bool {
    match sysno {
        Sysno::openat => true,
        #[cfg(target_arch = "x86_64")]
        Sysno::open | Sysno::creat => true,
        _ => false,
    }
}

/// The path operands of a call that looks up paths ([`Lookups::Paths`] of
/// [`looked_up`]), without allocating; `None` for every other call.
pub(super) fn path_operands(sysno: Sysno) -> Option<&'static [(Option<usize>, usize)]> {
    let paths: &'static [(Option<usize>, usize)] = match sysno {
        Sysno::execve
        | Sysno::chdir
        | Sysno::chroot
        | Sysno::truncate
        | Sysno::getxattr
        | Sysno::lgetxattr
        | Sysno::setxattr
        | Sysno::lsetxattr
        | Sysno::listxattr
        | Sysno::llistxattr
        | Sysno::removexattr
        | Sysno::lremovexattr
        | Sysno::statfs => &[(None, 0)],
        #[cfg(target_arch = "x86_64")]
        Sysno::open
        | Sysno::creat
        | Sysno::stat
        | Sysno::lstat
        | Sysno::access
        | Sysno::readlink
        | Sysno::mkdir
        | Sysno::mknod
        | Sysno::rmdir
        | Sysno::unlink
        | Sysno::chmod
        | Sysno::chown
        | Sysno::lchown
        | Sysno::utime
        | Sysno::utimes => &[(None, 0)],
        Sysno::openat
        | Sysno::statx
        | Sysno::faccessat
        | Sysno::faccessat2
        | Sysno::readlinkat
        | Sysno::execveat
        | Sysno::mkdirat
        | Sysno::mknodat
        | Sysno::unlinkat
        | Sysno::fchmodat
        | Sysno::fchmodat2
        | Sysno::fchownat
        | Sysno::utimensat => &[(Some(0), 1)],
        #[cfg(target_arch = "x86_64")]
        Sysno::newfstatat | Sysno::futimesat => &[(Some(0), 1)],
        #[cfg(target_arch = "aarch64")]
        Sysno::fstatat => &[(Some(0), 1)],
        #[cfg(target_arch = "x86_64")]
        Sysno::symlink => &[(None, 1)],
        Sysno::symlinkat => &[(Some(1), 2)],
        Sysno::inotify_add_watch => &[(None, 1)],
        #[cfg(target_arch = "x86_64")]
        Sysno::rename | Sysno::link => &[(None, 0), (None, 1)],
        Sysno::renameat | Sysno::renameat2 | Sysno::linkat => &[(Some(0), 1), (Some(2), 3)],
        _ => return None,
    };
    Some(paths)
}

/// The prefix of the absolute `path` that ends at the first component the
/// lookup finds absent at `level`, walking its normal components from the
/// left, or `None` where it finds none absent. A component the table leaves
/// undecided (a process's or a thread's directory, an entry of `fd`) decides
/// nothing but does not stop the walk: the names in a process's directory
/// are decided whichever link (`self`, `thread-self`) reached it, and below
/// a link out of `/proc` (`fd/N`, `cwd`, `root`, `exe`) every name stays
/// undecided. The walk stops, deciding nothing, at a `..` (the kernel's to
/// resolve, through any link before it), and where a component it reaches,
/// the absent one included, is longer than `NAME_MAX` (the kernel's
/// ENAMETOOLONG comes first).
pub(super) fn absent_prefix(
    path: &Path,
    level: detcore_model::config::ProcLevel,
) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    let mut prefix = PathBuf::from("/");
    for component in components {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => return None,
        };
        if name.len() > NAME_MAX {
            return None;
        }
        prefix.push(name);
        if procfs_name(&prefix).is_some_and(|name| name.absent_at(level)) {
            return Some(prefix);
        }
    }
    None
}

/// The spelling the kernel is given in place of `named`, whose component
/// ending `prefix` names nothing: `parent` (`prefix`'s directory, in the
/// guest's view), then that component replaced by as many dashes, then the
/// rest of `named`. What follows the omitted name stays: the kernel's walk
/// ends at it, before them, but which name is the last decides how a call
/// treats it (rename looks up the last one's directory first). So does a
/// trailing slash in the guest's spelling `bytes` (O_CREAT then fails with
/// EISDIR).
pub(super) fn dashed_spelling(
    parent: &Path,
    prefix: &Path,
    named: &Path,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    let name_length = prefix.file_name()?.len();
    let mut substituted = parent.as_os_str().as_bytes().to_vec();
    if !substituted.ends_with(b"/") {
        substituted.push(b'/');
    }
    substituted.resize(substituted.len() + name_length, b'-');
    let rest = named.strip_prefix(prefix).ok()?;
    if !rest.as_os_str().is_empty() {
        substituted.push(b'/');
        substituted.extend_from_slice(rest.as_os_str().as_bytes());
    }
    if bytes.ends_with(b"/") {
        substituted.push(b'/');
    }
    Some(substituted)
}

/// Whether the directory `path`, in the tool's view, is on sysfs: not a
/// user bind or another file system mounted over part of `/sys`, whose
/// `cpuN` and `nodeN` names are the guest's own.
pub(super) fn is_on_sysfs(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buffer = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `buffer` has room for a `statfs`,
    // which the call fills when it returns 0.
    if unsafe { libc::statfs(path.as_ptr(), buffer.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: filled by the successful call above.
    let buffer = unsafe { buffer.assume_init() };
    buffer.f_type as u64 == libc::SYSFS_MAGIC as u64
}

/// The pathname in an `AF_UNIX` socket address, as its bytes; `None` for
/// any other address: another family, an unnamed or abstract address, or one
/// the kernel refuses before it looks anything up (too short or too long).
fn unix_address_path(address: &[u8]) -> Option<&[u8]> {
    let family_length = std::mem::size_of::<libc::sa_family_t>();
    if address.len() <= family_length
        || address.len() > std::mem::size_of::<libc::sockaddr_un>()
        || libc::sa_family_t::from_ne_bytes(address[..family_length].try_into().ok()?)
            != libc::AF_UNIX as libc::sa_family_t
    {
        return None;
    }
    let path = &address[family_length..];
    if path[0] == 0 {
        return None;
    }
    let end = path
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(path.len());
    Some(&path[..end])
}

/// An `AF_UNIX` address holding `path`, NUL-terminated, or `None` if it does
/// not fit.
fn unix_address(path: &[u8]) -> Option<Vec<u8>> {
    if path.len() + 1 > SUN_PATH_MAX {
        return None;
    }
    let mut address = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes().to_vec();
    address.extend_from_slice(path);
    address.push(0);
    Some(address)
}

/// `path`, absolute in the tool's view, with its symbolic links resolved as
/// the kernel resolves them, and `.` and `..` folded in. Inside `/proc` only
/// the links into a process's directory are followed (`self`,
/// `thread-self`, `net`, `mounts`), to the directory of an arbitrary
/// process: the table decides nothing below one. Every other procfs link is
/// per-process and left unresolved, so the result there decides nothing
/// either. `None` after `MAXSYMLINKS` links.
fn resolve_links(path: &Path) -> Option<PathBuf> {
    let mut pending = path.components().map(owned).collect::<VecDeque<_>>();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(component) = pending.pop_front() {
        match component {
            Owned::Root => resolved = PathBuf::from("/"),
            Owned::Current => {}
            Owned::Parent => {
                resolved.pop();
            }
            Owned::Name(name) => {
                let next = resolved.join(&name);
                if next.starts_with("/proc") {
                    resolved = match next.to_str() {
                        Some("/proc/self") => PathBuf::from("/proc/1"),
                        Some("/proc/thread-self") => PathBuf::from("/proc/1/task/1"),
                        Some("/proc/net") => PathBuf::from("/proc/1/net"),
                        Some("/proc/mounts") => PathBuf::from("/proc/1/mounts"),
                        _ => next,
                    };
                    continue;
                }
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        links += 1;
                        if links > MAXSYMLINKS {
                            return None;
                        }
                        for component in target.components().rev() {
                            pending.push_front(owned(component));
                        }
                    }
                    Err(_) => resolved = next,
                }
            }
        }
    }
    Some(resolved)
}

/// Whether a lookup of `spelling` follows a symbolic link that its last name
/// names, whatever the call's flags: a spelling that ends in `/`, or whose
/// last name is `.` or `..`, which Linux resolves through what comes before.
fn follows_last_name(spelling: &Path) -> bool {
    let bytes = spelling.as_os_str().as_bytes();
    bytes.ends_with(b"/")
        || bytes.rsplit(|byte| *byte == b'/').next() == Some(b".")
        || bytes.rsplit(|byte| *byte == b'/').next() == Some(b"..")
}

/// Whether the call `sysno`, its arguments `values`, follows a symbolic link
/// that the last name of its path operand number `operand` names (in
/// [`path_operands`]' order), as Linux's lookup of it does
/// (`LOOKUP_FOLLOW`, fs/namei.c): not for the calls that act on the name
/// itself (`lstat`, `readlink`, `lchown`, the `l*xattr` calls, and every
/// call that makes, removes or renames a name), nor where the call's flags
/// say not to (`AT_SYMLINK_NOFOLLOW`, `O_NOFOLLOW`, `O_CREAT` with
/// `O_EXCL`, `IN_DONT_FOLLOW`); `linkat` follows its old name only with
/// `AT_SYMLINK_FOLLOW`. Every other call follows it.
fn follows_last_link(sysno: Sysno, operand: usize, values: &[usize; 6]) -> bool {
    // Linux declares the flags `int`.
    let flags = |position: usize| values[position] as i32;
    let opens_last = |flags: i32| {
        flags & libc::O_NOFOLLOW == 0
            && flags & (libc::O_CREAT | libc::O_EXCL) != libc::O_CREAT | libc::O_EXCL
    };
    match sysno {
        #[cfg(target_arch = "x86_64")]
        Sysno::lstat
        | Sysno::lchown
        | Sysno::readlink
        | Sysno::mkdir
        | Sysno::mknod
        | Sysno::rmdir
        | Sysno::unlink
        | Sysno::symlink
        | Sysno::rename
        | Sysno::link => false,
        Sysno::lgetxattr
        | Sysno::lsetxattr
        | Sysno::llistxattr
        | Sysno::lremovexattr
        | Sysno::readlinkat
        | Sysno::mkdirat
        | Sysno::mknodat
        | Sysno::unlinkat
        | Sysno::symlinkat
        | Sysno::renameat
        | Sysno::renameat2 => false,
        Sysno::linkat => operand == 0 && flags(4) & libc::AT_SYMLINK_FOLLOW != 0,
        #[cfg(target_arch = "x86_64")]
        Sysno::open => opens_last(flags(1)),
        Sysno::openat => opens_last(flags(2)),
        Sysno::statx => flags(2) & libc::AT_SYMLINK_NOFOLLOW == 0,
        #[cfg(target_arch = "x86_64")]
        Sysno::newfstatat => flags(3) & libc::AT_SYMLINK_NOFOLLOW == 0,
        #[cfg(target_arch = "aarch64")]
        Sysno::fstatat => flags(3) & libc::AT_SYMLINK_NOFOLLOW == 0,
        Sysno::faccessat2 | Sysno::fchmodat2 | Sysno::utimensat => {
            flags(3) & libc::AT_SYMLINK_NOFOLLOW == 0
        }
        Sysno::fchownat | Sysno::execveat => flags(4) & libc::AT_SYMLINK_NOFOLLOW == 0,
        // The mask is `u32`.
        Sysno::inotify_add_watch => values[2] as u32 & libc::IN_DONT_FOLLOW == 0,
        _ => true,
    }
}

/// The first object that `is_absent` finds absent on Linux's walk of
/// `named`, an absolute path in the tool's view, as the entry `name` of the
/// directory the walk has reached (`is_absent(directory, name)`), with the
/// names the walk had still to look up after it. The walk looks up each
/// name in turn in the directory it has reached, follows the symbolic link
/// that name is (the last name's only where `follow`), and takes a `..` in
/// the directory it has reached, as `link_path_walk` does (fs/namei.c at
/// v7.1). It ends, finding nothing, where Linux's walk fails without the
/// absent object: in a directory it may not search, before any name, `..`
/// included ([`searchable`]; `may_lookup`, 2600), at a name that is missing,
/// below a name that is no directory, `..` included (`d_can_lookup`,
/// ENOTDIR, 2662-2668), and past `MAXSYMLINKS` links (ELOOP). `self` and
/// `thread-self` in `/proc` are the caller's: where `own_entries` holds the
/// caller's process and thread directories, those, which the tool's lookup
/// would take for its own; otherwise as the tool's lookup takes them.
///
/// Without `read_links` it looks nothing up and takes every name but the
/// last for a directory: right for a path that Linux's walk resolves
/// without following a symbolic link ([`restricted_walk`] with
/// `RESOLVE_NO_SYMLINKS`).
fn absent_on_walk(
    named: &Path,
    follow: bool,
    read_links: bool,
    own_entries: Option<&(PathBuf, PathBuf)>,
    is_absent: impl Fn(&Path, &[u8]) -> bool,
) -> Option<(PathBuf, PathBuf)> {
    let mut pending = named.components().map(owned).collect::<VecDeque<_>>();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(component) = pending.pop_front() {
        let name = match component {
            Owned::Root => {
                resolved = PathBuf::from("/");
                continue;
            }
            Owned::Current => continue,
            _ if read_links && !searchable(&resolved) => return None,
            Owned::Parent => {
                resolved.pop();
                continue;
            }
            Owned::Name(name) => name,
        };
        if let Some((process, thread)) = own_entries.filter(|_| resolved == Path::new("/proc")) {
            let caller = match name.as_bytes() {
                b"self" => Some(process),
                b"thread-self" => Some(thread),
                _ => None,
            };
            if let Some(caller) = caller {
                if pending.is_empty() && !follow {
                    return None;
                }
                links += 1;
                if links > MAXSYMLINKS {
                    return None;
                }
                for component in caller.components().rev() {
                    pending.push_front(owned(component));
                }
                continue;
            }
        }
        let next = resolved.join(&name);
        if is_absent(&resolved, name.as_bytes()) {
            let mut rest = PathBuf::new();
            for component in pending {
                match component {
                    Owned::Name(name) => rest.push(name),
                    Owned::Parent => rest.push(".."),
                    Owned::Root | Owned::Current => {}
                }
            }
            return Some((next, rest));
        }
        let last = pending.is_empty();
        if !read_links {
            resolved = next;
            continue;
        }
        let metadata = std::fs::symlink_metadata(&next).ok()?;
        if metadata.file_type().is_symlink() {
            if last && !follow {
                return None;
            }
            links += 1;
            if links > MAXSYMLINKS {
                return None;
            }
            let target = std::fs::read_link(&next).ok()?;
            for component in target.components().rev() {
                pending.push_front(owned(component));
            }
        } else if metadata.is_dir() || last {
            resolved = next;
        } else {
            return None;
        }
    }
    None
}

/// How Linux's walk of `named`, an absolute path in the tool's view, ends
/// under the `openat2` restriction `resolve` (`RESOLVE_NO_SYMLINKS`, say),
/// following a symbolic link the last name names where `follow`: `Ok` where
/// it reaches an object, which an `O_PATH` descriptor opened and this closed
/// again, and the error it fails with otherwise. Issued without the C
/// library, which under in-guest LiteInst is the guest's
/// ([`crate::util::raw_syscall`]).
fn restricted_walk(named: &Path, follow: bool, resolve: u64) -> Result<(), Errno> {
    /// `struct open_how` (`OPEN_HOW_SIZE_VER0`).
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let path = std::ffi::CString::new(named.as_os_str().as_bytes()).map_err(|_| Errno::EINVAL)?;
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_CLOEXEC | nofollow) as u64,
        mode: 0,
        resolve,
    };
    // SAFETY: a NUL-terminated path and an `open_how` of the size passed,
    // both alive for the call.
    let fd = unsafe {
        crate::util::raw_syscall(
            libc::SYS_openat2,
            [
                libc::AT_FDCWD as u64,
                path.as_ptr() as u64,
                &how as *const OpenHow as u64,
                std::mem::size_of::<OpenHow>() as u64,
                0,
                0,
            ],
        )
    };
    if fd < 0 {
        return Err(Errno::new(-fd as i32));
    }
    // SAFETY: the descriptor openat2 just returned, which nothing else owns.
    unsafe {
        crate::util::raw_syscall(libc::SYS_close, [fd as u64, 0, 0, 0, 0, 0]);
    }
    Ok(())
}

/// Whether the walk may look a name up in `directory`, a directory in the
/// tool's view (`may_lookup`, fs/namei.c:2600 at v7.1), by the kernel's own
/// check of the tool's credentials (`faccessat2` with `X_OK` and
/// `AT_EACCESS`), which are the ones the guest starts with: in Hermit's
/// container both are the namespace's root, with the same capabilities.
fn searchable(directory: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(directory.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path, alive for the call.
    let result = unsafe {
        crate::util::raw_syscall(
            libc::SYS_faccessat2,
            [
                libc::AT_FDCWD as u64,
                path.as_ptr() as u64,
                libc::X_OK as u64,
                libc::AT_EACCESS as u64,
                0,
                0,
            ],
        )
    };
    result == 0
}

/// A path component, owned.
enum Owned {
    Root,
    Current,
    Parent,
    Name(std::ffi::OsString),
}

fn owned(component: Component<'_>) -> Owned {
    match component {
        Component::RootDir | Component::Prefix(_) => Owned::Root,
        Component::CurDir => Owned::Current,
        Component::ParentDir => Owned::Parent,
        Component::Normal(name) => Owned::Name(name.to_owned()),
    }
}

/// A replacement for one argument: bytes for a transient page, and the
/// argument that takes their address (`None` for the name a copied
/// `msghdr`, the replacement before it, points to).
struct Replacement {
    argument: Option<usize>,
    bytes: Vec<u8>,
}

/// A transient anonymous page of at least `length` bytes in the guest, or
/// `None` if the guest's address space has no room.
pub(crate) async fn map_transient<T: RecordOrReplay, G: Guest<Detcore<T>>>(
    guest: &mut G,
    length: usize,
) -> Option<AddrMut<'static, u8>> {
    guest
        .inject_with_retry(Syscall::Mmap(
            syscalls::Mmap::new()
                .with_addr(None)
                .with_len(length)
                .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                .with_fd(-1)
                .with_offset(0),
        ))
        .await
        .ok()
        .and_then(|mapped| usize::try_from(mapped).ok())
        .and_then(AddrMut::<u8>::from_raw)
}

/// Unmap a page from [`map_transient`]: a mapping left behind would be
/// visible to the guest.
pub(crate) async fn unmap_transient<T: RecordOrReplay, G: Guest<Detcore<T>>>(
    guest: &mut G,
    page: AddrMut<'_, u8>,
    length: usize,
) {
    let unmapped = guest
        .inject_with_retry(Syscall::Munmap(
            syscalls::Munmap::new()
                .with_addr(Some(page.cast::<libc::c_void>().into()))
                .with_len(length),
        ))
        .await;
    if let Err(errno) = unmapped {
        tracing::warn!("[detcore] could not unmap the transient procfs page: {errno}");
    }
}

/// Raw syscall arguments from six values.
pub(super) fn raw_args(values: [usize; 6]) -> syscalls::SyscallArgs {
    syscalls::SyscallArgs::new(
        values[0], values[1], values[2], values[3], values[4], values[5],
    )
}

/// What Detcore decided about one path a call looks up.
#[derive(Debug, Default)]
struct Decision {
    /// The absolute path, in the guest's view, to give the kernel instead:
    /// up to the omitted name, which is replaced by dashes.
    substituted: Option<Vec<u8>>,
    /// The path is a procfs name the table decides (not one it leaves to the
    /// kernel, such as a process's directory or an entry of `fd`).
    decided: bool,
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Whether a path operand of `call` reaches the run's own procfs through
    /// a bind of it the guest made, as Detcore decides about it
    /// (`procfs_inode::respelled_below_procfs_bind`). A lookup the provider
    /// refused there is one Detcore did not serve through the bind, which
    /// `claims_backend_refusal` names rather than handing the guest the
    /// provider's EACCES.
    pub(crate) fn call_reaches_procfs_bind<G: Guest<Self>>(
        &self,
        guest: &G,
        call: &Syscall,
    ) -> bool {
        if !self.renders_procfs(guest) {
            return false;
        }
        let (sysno, args) = call.into_parts();
        let Some(Lookups::Paths(operands)) = looked_up(sysno) else {
            return false;
        };
        let values = [
            args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
        ];
        operands.iter().any(|(dirfd, path)| {
            let Some(spelling) = PathPtr::from_ptr(values[*path] as *const libc::c_char)
                .and_then(|address| address.read(&guest.memory()).ok())
            else {
                return false;
            };
            let dirfd = dirfd.map_or(libc::AT_FDCWD, |position| values[position] as i32);
            Self::observed_path(guest, dirfd, &spelling)
                .ok()
                .filter(|observed| observed.is_absolute())
                .is_some_and(|observed| Self::procfs_bind_spelling(guest, &observed).is_some())
        })
    }

    /// The kernel's answer for a call that looks up a `/proc` name outside
    /// the run's level (see the module documentation), as the guest spelled
    /// it: absolute, relative to its working directory, or relative to a
    /// directory descriptor Detcore knows the path of. A spelling Detcore
    /// cannot place, or one with `..` or a link out of `/proc` before the
    /// omitted one, is the kernel's to resolve; an open that so reaches such
    /// a name is refused once the kernel names what it opened, or, if it
    /// refused the open, once Detcore resolves the spelling (see
    /// `handle_openat`).
    pub(crate) async fn refuse_procfs_name_outside_level<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
    ) -> Result<Option<i64>, Error> {
        // Taken before the guest's first call can change its root.
        take_proc_device();
        let (sysno, args) = call.into_parts();
        let Some(lookups) = looked_up(sysno) else {
            return Ok(None);
        };
        let Some(root) = self.guest_root_in_view(guest) else {
            return Ok(None);
        };
        let mut values = [
            args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
        ];
        // A relative spelling below a descriptor Detcore has no recorded path
        // for (one received over `SCM_RIGHTS`) is judged as the name the kernel will
        // look up: the directory the descriptor is open on, joined with it
        // (`Detcore::unrecorded_procfs_directory`). Otherwise a received
        // `/proc` descriptor would reach a name the level omits. Recovered
        // first, so that the task numbers the recovered directory names are
        // translated with the rest (DBT, `parent_numbers`): a received
        // `/proc/self` directory names its task by the guest's number.
        let mut recovered = Vec::new();
        if let Lookups::Paths(operands) = &lookups {
            for (dirfd, path) in operands {
                let spelling = PathPtr::from_ptr(values[*path] as *const libc::c_char)
                    .and_then(|address| address.read(&guest.memory()).ok());
                let directory = match (dirfd, &spelling) {
                    (Some(position), Some(spelling)) if !spelling.is_absolute() => {
                        self.unrecorded_procfs_directory(guest, values[*position] as i32)
                            .await
                    }
                    _ => None,
                };
                recovered.push(directory);
            }
        }
        let recovered_paths = match &lookups {
            Lookups::Paths(operands) => operands
                .iter()
                .zip(&recovered)
                .filter_map(|((_, path), directory)| {
                    let spelling = PathPtr::from_ptr(values[*path] as *const libc::c_char)
                        .and_then(|address| address.read(&guest.memory()).ok())?;
                    Some(directory.as_ref()?.join(spelling))
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let numbers = self
            .parent_numbers(guest, &lookups, &values, &recovered_paths)
            .await;
        // A spelling relative to the working directory is decided from the
        // guest's working directory, which the tool may first have to read
        // from the guest (`Detcore::prepare_guest_cwd`: KVM), here, before
        // the decisions, which do not await.
        if !crate::procfs_inode::tool_can_read_guest_cwd(&self.cfg.backend) {
            for (dirfd, spelling) in Self::looked_up_spellings(guest, &lookups, &values) {
                Self::prepare_guest_cwd(guest, dirfd, &spelling).await;
            }
        }
        // Whether a refusal for permission can only be the KVM executor's.
        let mut confined = true;
        let replacements = match lookups {
            Lookups::Paths(operands) => {
                let mut replacements = Vec::new();
                for (index, (dirfd, path)) in operands.into_iter().enumerate() {
                    let follow = follows_last_link(sysno, index, &values);
                    let decision = match PathPtr::from_ptr(values[path] as *const libc::c_char)
                        .and_then(|address| address.read(&guest.memory()).ok())
                    {
                        Some(spelling) => match recovered.get(index).cloned().flatten() {
                            Some(directory) => self.decide(
                                guest,
                                None,
                                &directory.join(&spelling),
                                &root,
                                numbers.as_ref(),
                                follow,
                            ),
                            None => self.decide(
                                guest,
                                dirfd.map(|p| values[p] as i32),
                                &spelling,
                                &root,
                                numbers.as_ref(),
                                follow,
                            ),
                        },
                        None => Decision::default(),
                    };
                    confined &= decision.decided;
                    if let Some(bytes) = decision.substituted {
                        replacements.push(Replacement {
                            argument: Some(path),
                            bytes,
                        });
                    }
                }
                replacements
            }
            Lookups::SocketAddress {
                address,
                length,
                send,
            } => {
                // The length is an int.
                let Ok(length_value) = usize::try_from(values[length] as u32 as i32) else {
                    return Ok(None);
                };
                let Some(bytes) = self.substituted_socket_address(
                    guest,
                    sysno,
                    values[address] as u64,
                    length_value,
                    &root,
                    numbers.as_ref(),
                ) else {
                    return Ok(None);
                };
                if send {
                    match self.socket_is_datagram(guest, values[0] as RawFd).await {
                        Some(false) => return Ok(None),
                        Some(true) => {}
                        // No room for the question: refused without asking.
                        None => return Err(syscalls::Errno::ENOENT.into()),
                    }
                }
                values[length] = bytes.len();
                confined = false;
                vec![Replacement {
                    argument: Some(address),
                    bytes,
                }]
            }
            Lookups::MessageAddress => {
                // `msg_name` and `msg_namelen` begin `struct msghdr`.
                let mut header = vec![0u8; MSGHDR_SIZE];
                let Some(start) = Addr::<u8>::from_raw(values[1]) else {
                    return Ok(None);
                };
                if guest.memory().read_exact(start, &mut header).is_err() {
                    return Ok(None);
                }
                let name = u64::from_ne_bytes(header[..8].try_into().expect("8 bytes"));
                let length = u32::from_ne_bytes(header[8..12].try_into().expect("4 bytes"));
                let bytes = (name != 0)
                    .then(|| {
                        self.substituted_socket_address(
                            guest,
                            sysno,
                            name,
                            length as usize,
                            &root,
                            numbers.as_ref(),
                        )
                    })
                    .flatten();
                let Some(bytes) = bytes else {
                    return Ok(None);
                };
                match self.socket_is_datagram(guest, values[0] as RawFd).await {
                    Some(false) => return Ok(None),
                    Some(true) => {}
                    None => return Err(syscalls::Errno::ENOENT.into()),
                }
                header[8..12].copy_from_slice(&(bytes.len() as u32).to_ne_bytes());
                confined = false;
                // The header is copied; its `msg_name` takes the address of
                // the substituted name after it.
                vec![
                    Replacement {
                        argument: Some(1),
                        bytes: header,
                    },
                    Replacement {
                        argument: None,
                        bytes,
                    },
                ]
            }
        };
        if replacements.is_empty() {
            return Ok(None);
        }
        self.issue_substituted(guest, sysno, values, replacements, confined)
            .await
            .map(Some)
    }

    /// The kernel's number for each guest process or thread number in the
    /// paths `lookups` names, as [`Self::decide`] places them (DBT;
    /// `procfs_numbers`), and in `recovered`, the absolute spellings of
    /// relative names below received procfs directories
    /// (`Detcore::unrecorded_procfs_directory`): the tool looks at an omitted
    /// name's directory by them ([`Self::parent_in_tool_view`]). `None` where
    /// numbers are not translated.
    async fn parent_numbers<G: Guest<Self>>(
        &self,
        guest: &mut G,
        lookups: &Lookups,
        values: &[usize; 6],
        recovered: &[PathBuf],
    ) -> Option<BTreeMap<i32, Option<i32>>> {
        if !Self::translates_procfs_numbers(guest) {
            return None;
        }
        let mut spellings = recovered
            .iter()
            .map(|path| (libc::AT_FDCWD, path.clone()))
            .collect::<Vec<_>>();
        spellings.extend(Self::looked_up_spellings(guest, lookups, values));
        let named = spellings
            .iter()
            .filter_map(|(dirfd, spelling)| Self::observed_path(guest, *dirfd, spelling).ok())
            .flat_map(|path| crate::procfs::ids::named_ids(&path))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if named.is_empty() {
            return Some(BTreeMap::new());
        }
        let kernel = crate::tool_global::procfs_ids(guest, true, named.clone()).await;
        Some(named.into_iter().zip(kernel).collect())
    }

    /// The spellings `lookups` names in a call's argument `values`, each with
    /// the directory descriptor it is looked up from (`AT_FDCWD` for the
    /// working directory): the path operands, or the pathname a socket
    /// address names.
    fn looked_up_spellings<G: Guest<Self>>(
        guest: &G,
        lookups: &Lookups,
        values: &[usize; 6],
    ) -> Vec<(i32, PathBuf)> {
        let mut spellings = Vec::new();
        match lookups {
            Lookups::Paths(operands) => {
                for (dirfd, path) in operands {
                    if let Some(spelling) = PathPtr::from_ptr(values[*path] as *const libc::c_char)
                        .and_then(|address| address.read(&guest.memory()).ok())
                    {
                        let dirfd =
                            dirfd.map_or(libc::AT_FDCWD, |position| values[position] as i32);
                        spellings.push((dirfd, spelling));
                    }
                }
            }
            Lookups::SocketAddress {
                address, length, ..
            } => {
                spellings.extend(
                    socket_address_path(guest, values[*address], values[*length] as u32 as usize)
                        .map(|path| (libc::AT_FDCWD, path)),
                );
            }
            Lookups::MessageAddress => {
                // `msg_name` and `msg_namelen` begin `struct msghdr`.
                let mut header = [0u8; 12];
                if let Some(start) = Addr::<u8>::from_raw(values[1])
                    && guest.memory().read_exact(start, &mut header).is_ok()
                {
                    let name = u64::from_ne_bytes(header[..8].try_into().expect("8 bytes"));
                    let length = u32::from_ne_bytes(header[8..12].try_into().expect("4 bytes"));
                    spellings.extend(
                        socket_address_path(guest, name as usize, length as usize)
                            .map(|path| (libc::AT_FDCWD, path)),
                    );
                }
            }
        }
        spellings
    }

    /// What Detcore decides about `spelling`, relative to `dirfd` (`None`
    /// for the working directory), which the call looks up following the
    /// symbolic link its last name names where `follow`
    /// ([`follows_last_link`]). It decides nothing for an empty or overlong
    /// spelling, one it cannot place (a working directory outside the root, a
    /// directory descriptor whose path it does not know, or, after a
    /// `chroot`, any directory descriptor: its recorded path may be in the
    /// old root's view), and one whose omitted name is not in a procfs
    /// directory (a user bind over part of /proc).
    fn decide<G: Guest<Self>>(
        &self,
        guest: &G,
        dirfd: Option<i32>,
        spelling: &Path,
        root: &Option<PathBuf>,
        numbers: Option<&BTreeMap<i32, Option<i32>>>,
        follow: bool,
    ) -> Decision {
        let bytes = spelling.as_os_str().as_bytes();
        if bytes.is_empty() || bytes.len() >= PATH_MAX {
            return Decision::default();
        }
        let dirfd = dirfd.unwrap_or(libc::AT_FDCWD);
        if root.is_some() && dirfd != libc::AT_FDCWD && !spelling.is_absolute() {
            return Decision::default();
        }
        let Some(observed) = Self::observed_path(guest, dirfd, spelling)
            .ok()
            .filter(|observed| observed.is_absolute())
        else {
            return Decision::default();
        };
        // A path through a bind of the run's procfs the guest made is judged
        // as its `/proc` spelling, and an omitted name there is dashed in that
        // spelling, which the kernel answers as it answers at `/proc`.
        // So is a path below a procfs instance a task in a nested PID
        // namespace mounted, whose names the level omits as `/proc`'s
        // (`syscalls::files::procfs_instance`).
        let observed = match root {
            None => Self::procfs_bind_spelling(guest, &observed)
                .or_else(|| Self::instance_level_spelling(guest, &observed))
                .unwrap_or(observed),
            Some(_) => observed,
        };
        // The path Linux's walk reaches: through the caller's descriptor
        // links to the `/proc` directories Detcore serves on placeholders,
        // and back through `..` over the directories every procfs has, so
        // that no spelling a placeholder's respelling or a `..` makes of an
        // omitted name reaches it (`descriptor_directory`). Not from a
        // descriptor whose recorded path is a descriptor link's spelling,
        // which need not name the file it is open on
        // (`Detcore::starts_at_a_recorded_link`).
        let observed = if Self::starts_at_a_recorded_link(guest, dirfd, spelling) {
            observed
        } else {
            let observed = match Self::decided_path(guest, &observed) {
                Ok((decided, _)) => decided,
                Err(_) => observed,
            };
            // A task the spelling names on the way that does not exist ends
            // the kernel's walk with ENOENT, as every name this refuses does.
            super::descriptor_directory::resolved_procfs_dotdot(&observed)
                .map_or(observed, |(resolved, _)| resolved)
        };
        let in_view = match root {
            None => observed.clone(),
            Some(root) => root.join(observed.strip_prefix("/").unwrap_or(&observed)),
        };
        // The path the table judges, with procfs at `/proc`: the tool's view
        // of the guest's path (also after a `chroot` into `/proc`), or, after
        // a `chroot` into another root, the guest's own path, whose `/proc` is
        // that root's (checked below to be procfs).
        let guest_view = root.is_some() && procfs_name(&in_view).is_none();
        let named = if guest_view { &observed } else { &in_view };
        let to_tool = |path: &Path| match root {
            Some(root) if guest_view => root.join(path.strip_prefix("/").unwrap_or(path)),
            _ => path.to_path_buf(),
        };
        let decided = procfs_name(named).is_some_and(|name| name != ProcfsName::Undecided);
        let substituted = absent_prefix(named, self.cfg.proc_level).and_then(|prefix| {
            let parent = prefix.parent()?;
            let checked = self.parent_in_tool_view(guest, &to_tool(parent), root, numbers);
            // The run's procfs, or a recorded procfs instance where Detcore
            // decides the names below one (a guest's `/proc` after its
            // `pivot_root` into a root that mounted one).
            let on_procfs = std::fs::metadata(&checked).ok().is_some_and(|metadata| {
                Some(metadata.dev()) == rendered_procfs::proc_device()
                    || (Self::decides_instance_names(guest)
                        && crate::procfs_inode::noted_procfs_instance(metadata.dev()))
            });
            if !on_procfs {
                return None;
            }
            // Back in the guest's view.
            let parent = match root {
                Some(root) if !guest_view => Path::new("/").join(parent.strip_prefix(root).ok()?),
                _ => parent.to_path_buf(),
            };
            dashed_spelling(&parent, &prefix, named, bytes)
        });
        // A CPU or node that the virtual CPUs and single node leave out, below
        // the sysfs directories that list them
        // (`crate::procfs::absent_cpu_entry_prefix`), as the guest named it
        // before any `chroot`: the listings leave it out, so a lookup finds
        // nothing either. With native metadata or under record and replay,
        // the listings keep every entry (`Detcore::drop_absent_entries`).
        let substituted = substituted.or_else(|| {
            if !self.cfg.virtualize_metadata || root.is_some() || self.cfg.recordreplay_modes {
                return None;
            }
            let prefix = crate::procfs::absent_cpu_entry_prefix(&observed, self.sysfs_cpus(guest))?;
            let parent = prefix.parent()?;
            if !is_on_sysfs(parent) {
                return None;
            }
            dashed_spelling(parent, &prefix, &observed, bytes)
        });
        // A device's `numa_node` that the kernel without NUMA does not
        // register (`crate::procfs::is_absent_device_attribute`), by whatever
        // spelling reaches the device: the listings leave it out too, under
        // the same conditions.
        let substituted = substituted.or_else(|| {
            if !self.cfg.virtualize_metadata || root.is_some() || self.cfg.recordreplay_modes {
                return None;
            }
            let prefix = crate::procfs::absent_device_attribute_prefix(&observed)?;
            let parent = prefix.parent()?;
            if !is_on_sysfs(parent) {
                return None;
            }
            dashed_spelling(parent, &prefix, &observed, bytes)
        });
        // Either, reached however the lookup reaches it: through a symbolic
        // link to it or to a directory above it, a `..`, or the guest's own
        // `/proc/self/fd/<n>`, as Linux's walk of the path in the tool's view
        // does, for every call that looks a path up, following the link the
        // last name names as the call does
        // (`Detcore::absent_sysfs_object_on_walk`). The kernel is given the
        // object's own path, dashed, and the names the walk had still to look
        // up, so the call fails as one naming the object does.
        let substituted = substituted.or_else(|| {
            if !self.cfg.virtualize_metadata || root.is_some() || self.cfg.recordreplay_modes {
                return None;
            }
            let (absent, rest) =
                self.absent_sysfs_object_on_walk(guest, dirfd, spelling, follow)?;
            dashed_spelling(absent.parent()?, &absent, &absent.join(rest), bytes)
        });
        Decision {
            substituted,
            decided,
        }
    }

    /// The directory the tool looks at to tell whether `parent`, the
    /// directory of an omitted name in the tool's view of the guest's path,
    /// is procfs (and not, say, a user bind over part of `/proc`). A process's
    /// or a thread's directory is named for the guest: the tool's own `self`
    /// is not the guest's, so `self` and `thread-self` become the calling
    /// guest thread's pid and tid where those name host tasks the tool can
    /// see. Where the tool runs on the guest's own thread (DBT), its view is
    /// the guest's. Where the guest's threads are no host tasks (KVM), the
    /// guest's process directory has no name in the tool's view, and the
    /// guest's `/proc` itself is looked at. After a guest `chroot` to `root`,
    /// the guest's `/proc` is `root`'s.
    fn parent_in_tool_view<G: Guest<Self>>(
        &self,
        guest: &G,
        parent: &Path,
        root: &Option<PathBuf>,
        numbers: Option<&BTreeMap<i32, Option<i32>>>,
    ) -> PathBuf {
        let proc_root = match root {
            None => PathBuf::from("/proc"),
            Some(root) => root.join("proc"),
        };
        let Ok(below) = parent.strip_prefix(&proc_root) else {
            return parent.to_path_buf();
        };
        let mut components = below.components();
        let Some(first) = components.next() else {
            return parent.to_path_buf();
        };
        let first = first.as_os_str().as_bytes();
        let is_process =
            first == b"self" || first == b"thread-self" || first.iter().all(u8::is_ascii_digit);
        if !is_process {
            return parent.to_path_buf();
        }
        // The tool on the guest's own thread (DBT) sees the guest's /proc,
        // by the kernel's numbers where they differ (`procfs_numbers`).
        if self.cfg.backend.tool_shares_guest_descriptor_table {
            return numbers
                .and_then(|numbers| {
                    crate::procfs::ids::translate(parent, |id| numbers.get(&id).copied().flatten())
                })
                .unwrap_or_else(|| parent.to_path_buf());
        }
        if !crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend) {
            return proc_root;
        }
        let process = match first {
            b"self" => proc_root.join(guest.pid().as_raw().to_string()),
            b"thread-self" => proc_root.join(format!(
                "{}/task/{}",
                guest.pid().as_raw(),
                guest.tid().as_raw()
            )),
            _ => proc_root.join(OsStr::from_bytes(first)),
        };
        process.join(components.as_path())
    }

    /// An `AF_UNIX` address naming the substituted path, if the address at
    /// `address`, `length` bytes long, that the socket call `sysno` gives is
    /// a pathname address that reaches a `/proc` name outside the level, or a
    /// sysfs object the machine Detcore presents does not have. A send's
    /// address is looked up only by a datagram socket, whose type the caller
    /// asks the socket for, so a send is checked only outside record and
    /// replay (whose replayed descriptor is not the socket); the caller
    /// refuses one whose substituted address does not fit. A bind makes its
    /// name, and a connect or a send looks it up, following a symbolic link
    /// it names (`unix_find_bsd`, net/unix/af_unix.c).
    fn substituted_socket_address<G: Guest<Self>>(
        &self,
        guest: &G,
        sysno: Sysno,
        address: u64,
        length: usize,
        root: &Option<PathBuf>,
        numbers: Option<&BTreeMap<i32, Option<i32>>>,
    ) -> Option<Vec<u8>> {
        let send = matches!(sysno, Sysno::sendto | Sysno::sendmsg);
        if length > std::mem::size_of::<libc::sockaddr_un>()
            || (send && self.cfg.recordreplay_modes)
        {
            return None;
        }
        let mut bytes = vec![0; length];
        guest
            .memory()
            .read_exact(Addr::<u8>::from_raw(address as usize)?, &mut bytes)
            .ok()?;
        let path = PathBuf::from(OsStr::from_bytes(unix_address_path(&bytes)?));
        let substituted = self
            .decide(guest, None, &path, root, numbers, sysno != Sysno::bind)
            .substituted?;
        unix_address(&substituted)
    }

    /// Issue `sysno` with `values`, each replacement's bytes on a transient
    /// page in the guest and its argument their address, through the
    /// recording, and return what the kernel answered. The call names a
    /// missing name in a procfs directory, so it fails; were it to succeed,
    /// it would be refused with ENOENT (a descriptor it made closed), as
    /// nothing it did is Detcore's. With no room for the page, the call is
    /// refused with ENOENT unasked.
    ///
    /// Where every path the call looks up is a procfs name the table decides
    /// (`confined`), a refusal for permission is ENOENT: Linux's procfs
    /// directories are searchable, and its procfs lookup of a missing name
    /// fails with ENOENT before any permission is checked, so the refusal is
    /// the KVM executor's, which refuses what reaches procfs.
    async fn issue_substituted<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        mut values: [usize; 6],
        mut replacements: Vec<Replacement>,
        confined: bool,
    ) -> Result<i64, Error> {
        let length: usize = replacements
            .iter()
            .map(|replacement| replacement.bytes.len() + 1)
            .sum();
        let Some(page) = map_transient(guest, length).await else {
            return Err(syscalls::Errno::ENOENT.into());
        };
        let base = page.as_raw();
        // Lay the replacements out, NUL-terminated, and point their
        // arguments (or the copied header's `msg_name`) at them.
        let mut offsets = Vec::with_capacity(replacements.len());
        let mut offset = 0;
        for replacement in &replacements {
            offsets.push(offset);
            offset += replacement.bytes.len() + 1;
        }
        for index in 1..replacements.len() {
            if replacements[index].argument.is_none() {
                let name = (base + offsets[index]) as u64;
                replacements[index - 1].bytes[..8].copy_from_slice(&name.to_ne_bytes());
            }
        }
        let mut contents = Vec::with_capacity(length);
        for (replacement, offset) in replacements.iter().zip(&offsets) {
            contents.extend_from_slice(&replacement.bytes);
            contents.push(0);
            if let Some(argument) = replacement.argument {
                values[argument] = base + offset;
            }
        }
        let result = match guest.memory().write_exact(page, &contents) {
            Ok(()) => {
                self.record_or_replay(guest, Syscall::from_raw(sysno, raw_args(values)))
                    .await
            }
            Err(_) => Err(syscalls::Errno::ENOENT),
        };
        unmap_transient(guest, page, length).await;
        match result {
            Ok(value) => {
                if creates_descriptor(sysno) {
                    let _ = self
                        .record_or_replay(guest, syscalls::Close::new().with_fd(value as RawFd))
                        .await;
                }
                Err(syscalls::Errno::ENOENT.into())
            }
            Err(syscalls::Errno::EACCES | syscalls::Errno::EPERM) if confined => {
                Err(syscalls::Errno::ENOENT.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The answer to the call `sysno`, its argument `values` but for the path
    /// at argument `path`, which is `spelling`, a name procfs does not have
    /// ([`dashed_spelling`]): the kernel's refusal of the call's other
    /// arguments, which Linux checks before its walk, if it makes one, and
    /// otherwise ENOENT, where the walk ends ([`Self::issue_substituted`]).
    pub(super) async fn answer_for_absent_name<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        values: [usize; 6],
        path: usize,
        spelling: Vec<u8>,
    ) -> Result<i64, Error> {
        let replacement = Replacement {
            argument: Some(path),
            bytes: spelling,
        };
        self.issue_substituted(guest, sysno, values, vec![replacement], true)
            .await
    }

    /// Whether the socket `fd` is a datagram socket, as the socket says
    /// (`getsockopt(SO_TYPE)`, into a transient page): only such a socket
    /// looks up the address a send gives. `None` where there is no room for
    /// the question. Asked only for a send whose address reaches an omitted
    /// name, or leads below a `/proc` directory Detcore serves on a
    /// placeholder (`Detcore::refuse_lookup_below_placeholder`), outside
    /// record and replay.
    pub(super) async fn socket_is_datagram<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Option<bool> {
        const LENGTH: usize = 8;
        let page = map_transient(guest, LENGTH).await?;
        let base = page.as_raw();
        // The type, an int, then its length, a socklen_t.
        let mut contents = [0u8; LENGTH];
        contents[4..].copy_from_slice(&4u32.to_ne_bytes());
        let answered = guest.memory().write_exact(page, &contents).is_ok()
            && guest
                .inject(Syscall::from_raw(
                    Sysno::getsockopt,
                    raw_args([
                        fd as usize,
                        libc::SOL_SOCKET as usize,
                        libc::SO_TYPE as usize,
                        base,
                        base + 4,
                        0,
                    ]),
                ))
                .await
                .is_ok()
            && guest.memory().read_exact(page, &mut contents).is_ok();
        unmap_transient(guest, page, LENGTH).await;
        Some(
            answered
                && i32::from_ne_bytes(contents[..4].try_into().expect("4 bytes"))
                    == libc::SOCK_DGRAM,
        )
    }

    /// Whether the socket `fd` can pass descriptors over `SCM_RIGHTS`: an
    /// `AF_UNIX` socket, as the socket says (`getsockopt(SO_DOMAIN)`, into a
    /// transient page). `false` where the socket does not answer because `fd`
    /// is no socket or no descriptor, where Linux's send fails before it reads
    /// the control data (`sockfd_lookup_light`); `true` where Detcore cannot
    /// ask (no room for the question, or another failure).
    pub(super) async fn socket_carries_descriptors<G: Guest<Self>>(
        guest: &mut G,
        fd: RawFd,
    ) -> bool {
        const LENGTH: usize = 8;
        let Some(page) = map_transient(guest, LENGTH).await else {
            return true;
        };
        let base = page.as_raw();
        // The domain, an int, then its length, a socklen_t.
        let mut contents = [0u8; LENGTH];
        contents[4..].copy_from_slice(&4u32.to_ne_bytes());
        let carries = if guest.memory().write_exact(page, &contents).is_err() {
            true
        } else {
            match guest
                .inject(Syscall::from_raw(
                    Sysno::getsockopt,
                    raw_args([
                        fd as usize,
                        libc::SOL_SOCKET as usize,
                        libc::SO_DOMAIN as usize,
                        base,
                        base + 4,
                        0,
                    ]),
                ))
                .await
            {
                Ok(_) if guest.memory().read_exact(page, &mut contents).is_ok() => {
                    i32::from_ne_bytes(contents[..4].try_into().expect("4 bytes")) == libc::AF_UNIX
                }
                Err(syscalls::Errno::ENOTSOCK | syscalls::Errno::EBADF) => false,
                _ => true,
            }
        };
        unmap_transient(guest, page, LENGTH).await;
        carries
    }

    /// The guest's root in the tool's view: `Some(None)` where they are the
    /// same (no `chroot`), `Some(Some(root))` after a `chroot`, and `None`
    /// where it cannot be known alike in record and replay (a `chroot` under
    /// record or replay, whose replay root is the replayer's own), or at all
    /// (the tool's `/proc` unreadable from inside the new root).
    ///
    /// Where guest thread IDs name no host task (KVM,
    /// `procfs_inode::tool_can_read_guest_cwd`), the root is the backend's
    /// `link_path` fact for the thread's root link, in the tool's view: the
    /// tool runs on the guest task's own host thread, whose root a
    /// `pivot_root` moved with the guest's, so `/` there is the same root.
    pub(crate) fn guest_root_in_view<G: Guest<Self>>(&self, guest: &G) -> Option<Option<PathBuf>> {
        if !guest
            .thread_state()
            .changed_root
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Some(None);
        }
        if self.cfg.recordreplay_modes {
            return None;
        }
        Self::root_in_tool_view(guest)
    }

    /// The calling thread's root in the tool's view, outside record and
    /// replay, read as [`Self::guest_root_in_view`] reads a changed root:
    /// `/` as `Some(None)`.
    pub(crate) fn root_in_tool_view<G: Guest<Self>>(guest: &G) -> Option<Option<PathBuf>> {
        let config = guest.config();
        let root = if crate::procfs_inode::tool_can_read_guest_cwd(&config.backend) {
            let directory = Self::proc_directory_of(guest);
            crate::host_fs::read_link(format!("{directory}/root")).ok()?
        } else {
            let text = guest.link_path(guest.tid(), reverie::PathLink::Root).ok()?;
            PathBuf::from(std::ffi::OsStr::from_bytes(text.as_bytes()))
        };
        if !root.is_absolute() {
            return None;
        }
        Some((root != Path::new("/")).then_some(root))
    }

    /// Whether the calling thread's `/proc` is the run's own procfs: the root
    /// of a mount of it (`procfs_inode::run_procfs_device`, procfs's root
    /// inode). Asked where Detcore cannot assume it:
    /// - after `chroot` or `pivot_root` changed the thread's root (an rbind of
    ///   `/` keeps it, and so does a `pivot_root` into a root that holds a
    ///   bind of `/proc`);
    /// - in a nested PID namespace, which can mount a procfs of its own on
    ///   `/proc` (crun's container process opens `/proc` before it does).
    ///
    /// The run's procfs numbers every task in the run's PID namespace, whatever
    /// namespace the reader is in (`proc_self_get_link` takes the reader's
    /// number in the superblock's namespace, fs/proc/self.c), and those are
    /// Detcore's numbers. So Detcore serves its `/proc` spellings as at the
    /// run's root ([`Self::renders_procfs`],
    /// [`Self::descriptor_directory_caller`], [`Self::procfs_caller_ids`]).
    /// `false` where its `/proc` is anything else (no `/proc`, another procfs
    /// instance a `mount -t proc` made, a bind of a directory below `/proc`),
    /// and where Detcore cannot tell, outside record and replay.
    ///
    /// The object is looked up where the tool sees the guest's root: through
    /// the thread's `root` link (`/proc/<tid>/root/proc`, a host path into
    /// the guest's root and mount namespace) where guest thread IDs name host
    /// tasks; else below the root the backend's `link_path` fact names, from
    /// the calling thread, which is the guest task's own host thread
    /// ([`Self::guest_root_in_view`]).
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-procfs-identity): Detcore serves
    // the guest's /proc after a chroot or pivot_root, and in a nested PID
    // namespace, where it is the run's own procfs, decided by the object,
    // not by the spelling.
    pub(crate) fn proc_is_run_procfs<G: Guest<Self>>(guest: &G) -> bool {
        let config = guest.config();
        if config.recordreplay_modes {
            return false;
        }
        // The current call serves a name below a recorded procfs instance,
        // respelled to the same name below the run's `/proc`
        // (`syscalls::files::procfs_instance`): served as at the run's root.
        if guest.thread_state().procfs_instance_call.active() {
            return true;
        }
        let Some(run_procfs) = crate::procfs_inode::run_procfs_device() else {
            return false;
        };
        let stat = if crate::procfs_inode::tool_can_read_guest_cwd(&config.backend) {
            let directory = Self::proc_directory_of(guest);
            crate::host_fs::metadata(format!("{directory}/root/proc"))
                .ok()
                .map(|metadata| (metadata.dev(), metadata.ino()))
        } else {
            let Some(root) = Self::root_in_tool_view(guest) else {
                return false;
            };
            let proc = root.unwrap_or_else(|| PathBuf::from("/")).join("proc");
            crate::procfs_inode::kernel_stat_followed(&proc)
                .ok()
                .map(|stat| (stat.st_dev, stat.st_ino))
        };
        stat.is_some_and(|(device, inode)| {
            device == run_procfs && inode == crate::procfs_inode::PROC_ROOT_INO
        })
    }

    /// The `/proc` spelling, with the instance's own numbers, of the absolute
    /// guest path `path` where it is below a recorded procfs instance's mount
    /// (`procfs_inode::below_procfs_instance`), for the `--proc` level's
    /// decision of the names it omits, which are the same in every procfs
    /// instance: where Detcore decides the names below an instance
    /// (`Detcore::decides_instance_names`), and only while the caller's root
    /// is the tool's, as for [`Self::procfs_bind_spelling`].
    fn instance_level_spelling<G: Guest<Self>>(guest: &G, path: &Path) -> Option<PathBuf> {
        if !Self::decides_instance_names(guest)
            || guest
                .thread_state()
                .changed_root
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        let (_, within) = crate::procfs_inode::below_procfs_instance(path)?;
        Some(Path::new("/proc").join(within.strip_prefix("/").unwrap_or(&within)))
    }

    /// [`crate::procfs_inode::respelled_below_procfs_bind`] for the calling
    /// thread, only while its root is the tool's, where its absolute paths
    /// name what the tool's name: none after `chroot` or `pivot_root`
    /// changed it.
    pub(crate) fn procfs_bind_spelling<G: Guest<Self>>(guest: &G, path: &Path) -> Option<PathBuf> {
        if guest
            .thread_state()
            .changed_root
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        crate::procfs_inode::respelled_below_procfs_bind(path)
    }

    /// The tool's `/proc` directory for the calling guest thread, whose
    /// `fd` holds its descriptors (its table may be its own: a clone without
    /// `CLONE_FILES`) and whose `root` is its root. Where the tool runs on
    /// the guest's own thread (DBT, which knows the thread by Detcore's
    /// identities rather than the kernel's), `/proc/thread-self`.
    pub(crate) fn caller_proc_directory<G: Guest<Self>>(&self, guest: &G) -> String {
        Self::proc_directory_of(guest)
    }

    /// [`Self::caller_proc_directory`], from the guest's configuration.
    fn proc_directory_of<G: Guest<Self>>(guest: &G) -> String {
        if guest.config().backend.tool_shares_guest_descriptor_table {
            String::from("/proc/thread-self")
        } else {
            format!("/proc/{}", guest.tid().as_raw())
        }
    }

    /// Whether the descriptor `fd` the kernel just opened is a `/proc` name
    /// outside the run's level. It is one if it is on procfs and its kernel
    /// path is outside the level, or cannot be read at all (after a `chroot`
    /// into a root without `/proc`, where the tool runs inside the guest): a
    /// procfs file Detcore cannot name is not one it serves.
    ///
    /// Whether it is on procfs: by its device, `identity`'s (the caller's
    /// stat, with its inode) or the tool's own stat of it, against the
    /// guest's proc device; where neither is known, by asking the descriptor
    /// (`fstatfs`). A tool-side entry whose identity is not the descriptor's
    /// (the KVM executor's guest has no host task) decides nothing. Not under
    /// record and replay, whose replayed descriptor is not the file (see
    /// `handle_openat`'s recorded path).
    pub(crate) async fn opened_procfs_name_outside_level<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
        identity: Option<(u64, u64)>,
    ) -> bool {
        if self.cfg.recordreplay_modes {
            return false;
        }
        let link = format!("{}/fd/{fd}", self.caller_proc_directory(guest));
        // Under KVM the link is an unrelated host task's, if any: neither look
        // at it, and leave the answer to the caller's identity, as when the
        // link is unreadable. DBT and SaBRe read their own `thread-self`.
        let visible = crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend);
        let entry = visible
            .then(|| crate::host_fs::metadata(&link).ok())
            .flatten()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        if let (Some(identity), Some(entry)) = (identity, entry)
            && identity != entry
        {
            return false;
        }
        let device = identity.or(entry).map(|(dev, _)| dev);
        let on_procfs = match (device, rendered_procfs::proc_device()) {
            (Some(device), Some(proc_device)) => device == proc_device,
            _ => self
                .descriptor_is_on_filesystem(guest, fd, libc::PROC_SUPER_MAGIC)
                .await
                .unwrap_or(false),
        };
        if !on_procfs {
            return false;
        }
        match visible.then(|| crate::host_fs::read_link(&link)) {
            Some(Ok(path)) if path.is_absolute() => {
                let absent = |path: &Path| {
                    procfs_name(path).is_some_and(|name| name.absent_at(self.cfg.proc_level))
                };
                // After a `chroot` into another root, the kernel names the
                // file in the tool's view, below that root.
                absent(&path)
                    || matches!(self.guest_root_in_view(guest), Some(Some(root))
                    if path.strip_prefix(&root).is_ok_and(|below| {
                        absent(&Path::new("/").join(below))
                    }))
            }
            _ => true,
        }
    }

    /// Whether Detcore checks the sysfs object an open reached
    /// ([`Self::is_absent_sysfs_object`]) once the open has run: where the
    /// lookup check leaves the same objects out ([`Self::decide`]) and the
    /// listings drop them (`Detcore::drop_absent_entries`), in run mode with
    /// virtualized metadata, where the guest's `/sys` is a sysfs mount
    /// ([`rendered_procfs::sys_device`]), and, as there, only before any
    /// `chroot`, as the tool reads the object's path in its own root.
    fn checks_reached_sysfs_objects<G: Guest<Self>>(&self, guest: &G) -> bool {
        self.cfg.virtualize_metadata
            && !self.cfg.recordreplay_modes
            && rendered_procfs::sys_device().is_some()
            && self.guest_root_in_view(guest) == Some(None)
    }

    /// Whether the sysfs object at `path`, the kernel's path for it in the
    /// tool's view, is one the machine Detcore presents does not have, or is
    /// below one: a CPU, node or CPU cache entry of the directories that list
    /// them ([`crate::procfs::absent_cpu_entry_prefix`]), or a device's NUMA
    /// attribute that a kernel without NUMA does not register
    /// ([`crate::procfs::absent_device_attribute_prefix`]).
    pub(crate) fn is_absent_sysfs_object<G: Guest<Self>>(&self, guest: &G, path: &Path) -> bool {
        self.absent_sysfs_prefix(guest, path).is_some()
    }

    /// The prefix of `path` that ends at the object
    /// [`Self::is_absent_sysfs_object`] finds absent.
    fn absent_sysfs_prefix<G: Guest<Self>>(&self, guest: &G, path: &Path) -> Option<PathBuf> {
        crate::procfs::absent_cpu_entry_prefix(path, self.sysfs_cpus(guest))
            .or_else(|| crate::procfs::absent_device_attribute_prefix(path))
    }

    /// The kernel's path for the calling thread's descriptor `fd`, in the
    /// tool's view: its link in the tool's `/proc` entry for the caller where
    /// that entry is the caller's
    /// ([`crate::procfs_inode::tool_can_name_guest_descriptors`]), and
    /// elsewhere (KVM) the backend's `link_path` fact
    /// (`Detcore::own_descriptor_link_from_fact`). `None` where neither names
    /// an absolute path.
    pub(crate) fn descriptor_path_in_tool_view<G: Guest<Self>>(
        &self,
        guest: &G,
        fd: RawFd,
    ) -> Option<PathBuf> {
        let path = if crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend) {
            crate::host_fs::read_link(format!("{}/fd/{fd}", self.caller_proc_directory(guest)))
                .ok()?
        } else {
            PathBuf::from(
                <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
                    Self::own_descriptor_link_from_fact(guest, fd)??,
                ),
            )
        };
        path.is_absolute().then_some(path)
    }

    /// The kernel's path, in the tool's view, for the sysfs object that the
    /// descriptor `fd` an open just returned is open on, where Detcore checks
    /// such objects ([`Self::checks_reached_sysfs_objects`]) and the open's
    /// `identity` (the descriptor's stat) is on the guest's sysfs mount.
    /// `None` for every other descriptor.
    pub(crate) fn opened_sysfs_object<G: Guest<Self>>(
        &self,
        guest: &G,
        fd: RawFd,
        identity: Option<&libc::stat>,
    ) -> Option<PathBuf> {
        if !self.checks_reached_sysfs_objects(guest)
            || identity.map(|stat| stat.st_dev) != rendered_procfs::sys_device()
        {
            return None;
        }
        self.descriptor_path_in_tool_view(guest, fd)
    }

    /// `spelling`, which a call looks up relative to `dirfd`, as an absolute
    /// path in the tool's view that leads where the guest's lookup does:
    /// below the guest's working directory or the descriptor's directory as
    /// Detcore knows them ([`Self::observed_path`]), or, for a descriptor
    /// whose recorded path is a descriptor link's spelling or that has none,
    /// by the kernel's path for it ([`Self::descriptor_path_in_tool_view`]),
    /// placed as [`Self::placed_in_tool_view`] places it. `None` where it
    /// cannot be placed.
    fn named_in_tool_view<G: Guest<Self>>(
        &self,
        guest: &G,
        dirfd: i32,
        spelling: &Path,
    ) -> Option<PathBuf> {
        let named = match Self::observed_path(guest, dirfd, spelling) {
            Ok(observed)
                if observed.is_absolute()
                    && !Self::starts_at_a_recorded_link(guest, dirfd, spelling) =>
            {
                observed
            }
            _ if dirfd != libc::AT_FDCWD && !spelling.is_absolute() => self
                .descriptor_path_in_tool_view(guest, dirfd)?
                .join(spelling),
            _ => return None,
        };
        self.placed_in_tool_view(guest, named)
    }

    /// `named`, an absolute path in the guest's view, as a path in the
    /// tool's view that leads where the guest's lookup does. Through the
    /// guest's own `/proc/self` or `/proc/thread-self`: its descriptor's path
    /// for `fd/<n>`, and `/` for its `root`; anything else there by the
    /// caller's numbers where the tool's `/proc` entry for the caller is the
    /// caller's ([`Self::own_procfs_entries`]), and not placed where it is
    /// not (KVM). A `..` straight after `/proc` or `self` leaves the caller's
    /// entries (`self` is an entry of `/proc` for every caller), and one after
    /// `thread-self` is the caller's `task` directory. Any other path as it
    /// is; `None` where it cannot be placed.
    fn placed_in_tool_view<G: Guest<Self>>(&self, guest: &G, named: PathBuf) -> Option<PathBuf> {
        let Ok(below) = named.strip_prefix("/proc") else {
            return Some(named);
        };
        let names = below
            .components()
            .map(|component| component.as_os_str().as_bytes())
            .collect::<Vec<_>>();
        let rest = |skip: usize| below.components().skip(skip).collect::<PathBuf>();
        match names.as_slice() {
            [] | [b"..", ..] => return Some(named),
            [b"self", b"..", ..] => {
                return self.placed_in_tool_view(guest, Path::new("/proc").join(rest(2)));
            }
            [b"thread-self", b"..", ..] => {
                return self.placed_in_tool_view(guest, Path::new("/proc/self/task").join(rest(2)));
            }
            _ => {}
        }
        let own = matches!(names.first(), Some(&(b"self" | b"thread-self")));
        let visible = crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend);
        match names.as_slice() {
            [_, b"fd", number, ..] if own => {
                let fd = std::str::from_utf8(number).ok()?.parse::<RawFd>().ok()?;
                return Some(self.descriptor_path_in_tool_view(guest, fd)?.join(rest(3)));
            }
            [_, b"root", ..] if own => return Some(Path::new("/").join(rest(2))),
            _ if !visible => return None,
            _ if !own => return Some(named),
            _ => {}
        }
        // The tool on the guest's own thread (DBT) has the guest's `self`.
        let Some((process, thread)) = self.own_procfs_entries(guest) else {
            return Some(named);
        };
        let caller = if names.first() == Some(&b"self".as_slice()) {
            process
        } else {
            thread
        };
        Some(caller.join(rest(1)))
    }

    /// The caller's process and thread directories in `/proc`, by its
    /// numbers, where the tool's `self` and `thread-self` are another task's:
    /// where the tool names guest descriptors through host procfs
    /// ([`crate::procfs_inode::tool_can_name_guest_descriptors`]) from
    /// another task than the guest's (ptrace). `None` where the tool's are
    /// the guest's (DBT, on the guest's own thread) or where the guest's
    /// numbers name no host task of its own (KVM).
    fn own_procfs_entries<G: Guest<Self>>(&self, guest: &G) -> Option<(PathBuf, PathBuf)> {
        if !crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend)
            || self.cfg.backend.tool_shares_guest_descriptor_table
        {
            return None;
        }
        let pid = guest.pid().as_raw();
        Some((
            PathBuf::from(format!("/proc/{pid}")),
            PathBuf::from(format!("/proc/{pid}/task/{}", guest.tid().as_raw())),
        ))
    }

    /// The first sysfs object the machine Detcore presents does not have
    /// that Linux's walk of `spelling`, relative to `dirfd`, reaches
    /// ([`absent_on_walk`]), following the symbolic link its last name names
    /// where `follow` (or where the spelling itself does:
    /// [`follows_last_name`]), as a path in the tool's view, with the names
    /// the walk had still to look up after it: a CPU or node entry of the
    /// directories that list them, or a device's NUMA attribute that a
    /// kernel without NUMA does not register
    /// ([`crate::procfs::is_absent_cpu_entry`],
    /// [`crate::procfs::is_absent_device_attribute`]), in a directory on the
    /// guest's sysfs mount ([`rendered_procfs::sys_device`]). So a symbolic
    /// link to such an object or to a directory above it, a `..`, and the
    /// guest's own `/proc/self/fd/<n>` reach it as its own path does
    /// ([`Self::named_in_tool_view`]), the last also from a link's target
    /// ([`Self::own_procfs_entries`]).
    ///
    /// Which walk a lookup needs, Linux's own walk of the path says, under
    /// `openat2`'s restrictions ([`restricted_walk`]), wherever the walk
    /// ends and whatever the call does there (a call that makes a name
    /// included): where it reaches its object without following a symbolic
    /// link, the names it went through are the path's own, `..` taken where
    /// it is, so none is read; otherwise, where it crosses into no other
    /// mount than the root's, it never reached sysfs, and nothing is walked;
    /// otherwise each name is looked at and each link read. A lookup that
    /// reaches no sysfs object costs one or two such opens.
    fn absent_sysfs_object_on_walk<G: Guest<Self>>(
        &self,
        guest: &G,
        dirfd: i32,
        spelling: &Path,
        follow: bool,
    ) -> Option<(PathBuf, PathBuf)> {
        let sysfs = rendered_procfs::sys_device()?;
        let named = self.named_in_tool_view(guest, dirfd, spelling)?;
        let follow = follow || follows_last_name(spelling);
        let read_links = match restricted_walk(&named, follow, libc::RESOLVE_NO_SYMLINKS) {
            Ok(()) => false,
            // A failure before any mount crossing (`RESOLVE_NO_XDEV` fails
            // the crossing itself with EXDEV) went through no sysfs object.
            Err(_) => match restricted_walk(&named, follow, libc::RESOLVE_NO_XDEV) {
                Ok(())
                | Err(Errno::ENOENT | Errno::ENOTDIR | Errno::EACCES | Errno::ENAMETOOLONG) => {
                    return None;
                }
                Err(_) => true,
            },
        };
        let cpus = self.sysfs_cpus(guest);
        let own_entries = self.own_procfs_entries(guest);
        absent_on_walk(
            &named,
            follow,
            read_links,
            own_entries.as_ref(),
            |directory, name| {
                (crate::procfs::is_absent_cpu_entry(directory, name, cpus)
                    || crate::procfs::is_absent_device_attribute(directory, name))
                    && std::fs::metadata(directory).is_ok_and(|metadata| metadata.dev() == sysfs)
            },
        )
    }

    /// The answer to the open `call` where the kernel opened `object`, a
    /// sysfs object the machine Detcore presents does not have
    /// ([`Self::is_absent_sysfs_object`]), which the lookup check
    /// ([`Self::decide`]) did not find on the walk it made before the open (a
    /// link the guest changed in between, say): that of an open of the
    /// object's own path, with the absent name dashed as the lookup check
    /// dashes it ([`dashed_spelling`]), which is ENOENT, except that with
    /// `O_CREAT` the kernel says whether the name could be made in that sysfs
    /// directory (it refuses, as a read-only mount or for permission), so it
    /// is asked ([`Self::issue_substituted`]).
    pub(crate) async fn answer_open_of_absent_sysfs_object<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &syscalls::Openat,
        object: &Path,
    ) -> Error {
        let dashed = self.absent_sysfs_prefix(guest, object).and_then(|prefix| {
            dashed_spelling(
                prefix.parent()?,
                &prefix,
                object,
                object.as_os_str().as_bytes(),
            )
        });
        match dashed {
            Some(bytes) if call.flags().contains(nix::fcntl::OFlag::O_CREAT) => {
                let values = [
                    libc::AT_FDCWD as usize,
                    0,
                    call.flags().bits() as usize,
                    call.mode().map_or(0, |mode| mode.bits() as usize),
                    0,
                    0,
                ];
                let replacement = Replacement {
                    argument: Some(1),
                    bytes,
                };
                match self
                    .issue_substituted(guest, Sysno::openat, values, vec![replacement], false)
                    .await
                {
                    Err(error) => error,
                    Ok(_) => Errno::ENOENT.into(),
                }
            }
            _ => Errno::ENOENT.into(),
        }
    }

    /// Whether the descriptor `fd` is on procfs, as the descriptor said in
    /// the recording (`fstatfs` through the recording, into a transient
    /// page), so record and replay decide alike. Where there is no page for
    /// the question, `true`: the caller asks only about a descriptor whose
    /// link names a `/proc` name outside the level, which is then refused
    /// rather than admitted unasked (as a substituted call is).
    /// Under record and replay, where the descriptor's link alone does not
    /// show that it is procfs (a user bind over part of `/proc`).
    pub(crate) async fn recorded_descriptor_is_on_procfs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> bool {
        self.recorded_descriptor_on_procfs(guest, fd)
            .await
            .unwrap_or(true)
    }

    /// [`Self::recorded_descriptor_is_on_procfs`] without its fail-closed
    /// default: `None` where there is no page for the question.
    pub(super) async fn recorded_descriptor_on_procfs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Option<bool> {
        const LENGTH: usize = std::mem::size_of::<libc::statfs>();
        let page = map_transient(guest, LENGTH).await?;
        let mut contents = [0u8; LENGTH];
        let answered = self
            .record_or_replay(
                guest,
                Syscall::from_raw(
                    Sysno::fstatfs,
                    raw_args([fd as usize, page.as_raw(), 0, 0, 0, 0]),
                ),
            )
            .await
            .is_ok()
            && guest.memory().read_exact(page, &mut contents).is_ok();
        unmap_transient(guest, page, LENGTH).await;
        // `f_type` is the first field.
        Some(
            answered
                && i64::from_ne_bytes(contents[..8].try_into().expect("8 bytes"))
                    == libc::PROC_SUPER_MAGIC,
        )
    }

    /// The mount `fd` was reached through, its filesystem's device and
    /// the descriptor's mode, as the descriptor said in the recording
    /// (`statx(fd, "", AT_EMPTY_PATH)` through the recording, into a
    /// transient page: the empty path is the fresh page's first, zero,
    /// byte, and the result buffer follows it), so record and replay
    /// decide alike. `None` where there is no page for the question, the
    /// call failed, or it reported no mount ID or type. Under record and
    /// replay, where the descriptor's link names a bind mount at an
    /// ordinary path instead of the object it reaches.
    pub(super) async fn recorded_descriptor_mount_identity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Option<(u64, u64, u32)> {
        // `struct statx` (256 bytes) at the page's second half.
        const STATX_SIZE: usize = 256;
        const LENGTH: usize = 2 * STATX_SIZE;
        const MASK_OFFSET: usize = 0;
        const MODE_OFFSET: usize = 28;
        const DEV_MAJOR_OFFSET: usize = 136;
        const DEV_MINOR_OFFSET: usize = 140;
        const MNT_ID_OFFSET: usize = 144;
        let page = map_transient(guest, LENGTH).await?;
        let buffer = page.as_raw() + STATX_SIZE;
        let mut contents = [0u8; STATX_SIZE];
        let answered = self
            .record_or_replay(
                guest,
                Syscall::from_raw(
                    Sysno::statx,
                    raw_args([
                        fd as usize,
                        page.as_raw(),
                        libc::AT_EMPTY_PATH as usize,
                        (libc::STATX_BASIC_STATS | reverie::syscalls::linux_abi::STATX_MNT_ID)
                            as usize,
                        buffer,
                        0,
                    ]),
                ),
            )
            .await
            .is_ok()
            && AddrMut::<u8>::from_raw(buffer)
                .is_some_and(|buffer| guest.memory().read_exact(buffer, &mut contents).is_ok());
        unmap_transient(guest, page, LENGTH).await;
        if !answered {
            return None;
        }
        let field_u32 = |offset: usize| {
            u32::from_ne_bytes(contents[offset..offset + 4].try_into().expect("4 bytes"))
        };
        let field_u64 = |offset: usize| {
            u64::from_ne_bytes(contents[offset..offset + 8].try_into().expect("8 bytes"))
        };
        let field_u16 = |offset: usize| {
            u16::from_ne_bytes(contents[offset..offset + 2].try_into().expect("2 bytes"))
        };
        let mask = field_u32(MASK_OFFSET);
        (mask & reverie::syscalls::linux_abi::STATX_MNT_ID != 0 && mask & libc::STATX_TYPE != 0)
            .then(|| {
                (
                    field_u64(MNT_ID_OFFSET),
                    libc::makedev(field_u32(DEV_MAJOR_OFFSET), field_u32(DEV_MINOR_OFFSET)),
                    u32::from(field_u16(MODE_OFFSET)),
                )
            })
    }

    /// Whether the directory `fd` holds procfs's `root` link, as the
    /// descriptor said in the recording (`statx(fd, "root",
    /// AT_SYMLINK_NOFOLLOW)` through the recording, into a transient
    /// page, consuming no descriptor of the guest's), so record and
    /// replay decide alike. A process's and a thread's directory are
    /// the only procfs directories that hold that link, and `lstat`
    /// answers for it where a `readlink` would want ptrace access, so
    /// on a descriptor already shown to be a procfs directory this
    /// authenticates a task directory reached by any name — in
    /// particular a bind of one that took the guest's last free
    /// descriptor, where reading the mount table, which must open it,
    /// fails `EMFILE` in the recording and names nothing. `None` where
    /// there is no page for the question or it reported no type.
    pub(super) async fn recorded_descriptor_has_root_link<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Option<bool> {
        // The name `root` in the page's first half, the `struct statx`
        // (256 bytes) in the second, as in
        // [`Self::recorded_descriptor_mount_identity`].
        const STATX_SIZE: usize = 256;
        const LENGTH: usize = 2 * STATX_SIZE;
        const MASK_OFFSET: usize = 0;
        const MODE_OFFSET: usize = 28;
        let page = map_transient(guest, LENGTH).await?;
        let buffer = page.as_raw() + STATX_SIZE;
        let mut contents = [0u8; STATX_SIZE];
        let answered = guest.memory().write_exact(page, b"root\0").is_ok()
            && self
                .record_or_replay(
                    guest,
                    Syscall::from_raw(
                        Sysno::statx,
                        raw_args([
                            fd as usize,
                            page.as_raw(),
                            libc::AT_SYMLINK_NOFOLLOW as usize,
                            libc::STATX_TYPE as usize,
                            buffer,
                            0,
                        ]),
                    ),
                )
                .await
                .is_ok()
            && AddrMut::<u8>::from_raw(buffer)
                .is_some_and(|buffer| guest.memory().read_exact(buffer, &mut contents).is_ok());
        unmap_transient(guest, page, LENGTH).await;
        if !answered {
            return Some(false);
        }
        let mask = u32::from_ne_bytes(
            contents[MASK_OFFSET..MASK_OFFSET + 4]
                .try_into()
                .expect("4 bytes"),
        );
        let mode = u32::from(u16::from_ne_bytes(
            contents[MODE_OFFSET..MODE_OFFSET + 2]
                .try_into()
                .expect("2 bytes"),
        ));
        (mask & libc::STATX_TYPE != 0).then_some(mode & libc::S_IFMT == libc::S_IFLNK)
    }

    /// Whether `fd` was authenticated at its open as a real procfs task
    /// directory under record and replay: a placeholder bound to a process
    /// or thread directory is one by construction, and a real descriptor
    /// carries the authentication its open recorded
    /// (`OpenFileDescription::recordreplay_task_directory`, from the
    /// recorded descriptor link naming a task directory — or, where the
    /// link names a bind of one at an ordinary path, from the
    /// directory's recorded `root` link or its recorded mount identity
    /// taken through the recorded mount table — and the descriptor
    /// itself answering procfs to a recorded `fstatfs`). The identity
    /// comes from the opened object,
    /// not the guest's spelling, so an ordinary symlink or a bind mount
    /// of the directory carries it and a user bind over a task spelling
    /// does not. A link itself and a missing descriptor are not one.
    pub(crate) fn recordreplay_task_directory<G: Guest<Self>>(&self, guest: &G, fd: RawFd) -> bool {
        if !self.cfg.recordreplay_modes {
            return false;
        }
        let Ok((placeholder, link_itself, authenticated)) =
            guest.thread_state().with_detfd(fd, |detfd| {
                (
                    detfd.placeholder(),
                    detfd.procfs_link_itself(),
                    detfd.recordreplay_task_directory(),
                )
            })
        else {
            return false;
        };
        if link_itself {
            return false;
        }
        match placeholder {
            Some(state) => matches!(
                state.directory,
                crate::procfs::fd_directory::PlaceholderDirectory::Task(binding)
                    if matches!(
                        binding.kind,
                        crate::procfs::fd_directory::TaskDirectoryKind::Process
                            | crate::procfs::fd_directory::TaskDirectoryKind::Thread
                    )
            ),
            None => authenticated,
        }
    }

    /// Whether the descriptor `fd` is on the named filesystem, as the
    /// descriptor says (`fstatfs`, into a transient page). A failed probe
    /// remains an error, not evidence of another filesystem. The descriptor
    /// identifies the opened object even when a user mount covers a
    /// conventional procfs or sysfs pathname.
    pub(super) async fn descriptor_is_on_filesystem<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
        magic: i64,
    ) -> Result<bool, Errno> {
        const LENGTH: usize = std::mem::size_of::<libc::statfs>();
        let page = map_transient(guest, LENGTH).await.ok_or(Errno::ENOMEM)?;
        let mut contents = [0u8; LENGTH];
        let answered = guest
            .inject_with_retry(Syscall::from_raw(
                Sysno::fstatfs,
                raw_args([fd as usize, page.as_raw(), 0, 0, 0, 0]),
            ))
            .await
            .and_then(|_| guest.memory().read_exact(page, &mut contents));
        unmap_transient(guest, page, LENGTH).await;
        answered?;
        // `f_type` is the first field.
        Ok(i64::from_ne_bytes(contents[..8].try_into().expect("8 bytes")) == magic)
    }

    /// Whether the open `call`, which the kernel refused for permission,
    /// reaches a `/proc` name outside the run's level.
    ///
    /// First an `O_PATH` open of the spelling, which needs no permission on
    /// the file, names what it reaches. Where that is refused too, the
    /// refusal is either Linux's, for a directory on the way the guest
    /// cannot search, or the KVM executor's, which refuses what reaches
    /// procfs. Detcore then resolves the spelling's links itself, and opens
    /// what they reach directly with `O_PATH`: where that is refused as well,
    /// it is the backend that refuses procfs, and an omitted name is refused
    /// with ENOENT; where it opens, the guest's spelling is what is refused,
    /// as Linux refuses it. The tool reads links in its own root, so the
    /// resolution runs only where that is the guest's (no `chroot`).
    pub(crate) async fn refused_open_reaches_procfs_name_outside_level<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &syscalls::Openat,
    ) -> bool {
        if self.cfg.recordreplay_modes {
            return false;
        }
        let o_path = nix::fcntl::OFlag::O_PATH
            | nix::fcntl::OFlag::O_CLOEXEC
            | (call.flags() & nix::fcntl::OFlag::O_NOFOLLOW);
        let probe = syscalls::Openat::new()
            .with_dirfd(call.dirfd())
            .with_path(call.path())
            .with_flags(o_path);
        // With the guest's numbers translated, as its own open is (DBT).
        match Self::inject_translated(guest, Syscall::from(probe)).await {
            Ok(fd) => {
                let fd = fd as RawFd;
                let refused = self.opened_procfs_name_outside_level(guest, fd, None).await;
                let _ = guest.inject(syscalls::Close::new().with_fd(fd)).await;
                return refused;
            }
            Err(syscalls::Errno::EACCES | syscalls::Errno::EPERM) => {}
            Err(_) => return false,
        }
        let level = self.cfg.proc_level;
        let Some(resolved) = (match self.guest_root_in_view(guest) {
            Some(None) => {
                let spelling: Option<PathBuf> =
                    call.path().and_then(|path| path.read(&guest.memory()).ok());
                match spelling {
                    Some(path) => {
                        Self::prepare_guest_cwd(guest, call.dirfd(), &path).await;
                        Self::observed_path(guest, call.dirfd(), &path)
                            .ok()
                            .filter(|observed| observed.is_absolute())
                            .and_then(|observed| resolve_links(&observed))
                    }
                    None => None,
                }
            }
            _ => None,
        }) else {
            return false;
        };
        if !procfs_name(&resolved)
            .is_some_and(|name| name != ProcfsName::Undecided && name.absent_at(level))
        {
            return false;
        }
        let path = resolved.as_os_str().as_bytes();
        let Some(page) = map_transient(guest, path.len() + 1).await else {
            return false;
        };
        let mut contents = path.to_vec();
        contents.push(0);
        let direct = if guest.memory().write_exact(page, &contents).is_ok() {
            Self::inject_translated(
                guest,
                Syscall::from(
                    syscalls::Openat::new()
                        .with_dirfd(libc::AT_FDCWD)
                        .with_path(PathPtr::from_ptr(page.as_raw() as *const libc::c_char))
                        .with_flags(o_path),
                ),
            )
            .await
        } else {
            Err(syscalls::Errno::EFAULT)
        };
        unmap_transient(guest, page, path.len() + 1).await;
        match direct {
            Ok(fd) => {
                let _ = guest
                    .inject(syscalls::Close::new().with_fd(fd as RawFd))
                    .await;
                false
            }
            Err(error) => matches!(error, syscalls::Errno::EACCES | syscalls::Errno::EPERM),
        }
    }
}

/// The path of the `AF_UNIX` address of `length` bytes at `address` in the
/// guest's memory, if it is one with a path.
fn socket_address_path<G: Guest<Detcore<T>>, T: RecordOrReplay>(
    guest: &G,
    address: usize,
    length: usize,
) -> Option<PathBuf> {
    if length > std::mem::size_of::<libc::sockaddr_un>() {
        return None;
    }
    let mut bytes = vec![0; length];
    guest
        .memory()
        .read_exact(Addr::<u8>::from_raw(address)?, &mut bytes)
        .ok()?;
    Some(PathBuf::from(OsStr::from_bytes(unix_address_path(&bytes)?)))
}

#[cfg(test)]
mod tests {
    use detcore_model::config::ProcLevel;

    use super::*;

    #[test]
    fn every_path_operand_is_found() {
        // x86_64 only: aarch64 has openat alone.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            looked_up(Sysno::open),
            Some(Lookups::Paths(vec![(None, 0)]))
        );
        assert_eq!(
            looked_up(Sysno::openat),
            Some(Lookups::Paths(vec![(Some(0), 1)]))
        );
        assert_eq!(
            looked_up(Sysno::symlinkat),
            Some(Lookups::Paths(vec![(Some(1), 2)]))
        );
        assert_eq!(
            looked_up(Sysno::renameat2),
            Some(Lookups::Paths(vec![(Some(0), 1), (Some(2), 3)]))
        );
        assert_eq!(
            looked_up(Sysno::sendto),
            Some(Lookups::SocketAddress {
                address: 4,
                length: 5,
                send: true
            })
        );
        assert_eq!(looked_up(Sysno::sendmsg), Some(Lookups::MessageAddress));
        assert!(looked_up(Sysno::read).is_none());
        // The allocation-free form answers the same paths, and only paths.
        assert_eq!(path_operands(Sysno::openat), Some(&[(Some(0), 1)][..]));
        assert_eq!(
            path_operands(Sysno::renameat2),
            Some(&[(Some(0), 1), (Some(2), 3)][..])
        );
        for other in [Sysno::sendto, Sysno::sendmsg, Sysno::bind, Sysno::read] {
            assert!(path_operands(other).is_none(), "{other}");
        }
        // Detcore refuses these whatever their path names.
        for refused in [
            Sysno::mount,
            Sysno::pivot_root,
            Sysno::acct,
            Sysno::fanotify_mark,
        ] {
            assert!(looked_up(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn a_lookup_fails_at_its_first_absent_component() {
        let level = ProcLevel::Standard;
        let at = |path: &str| {
            absent_prefix(Path::new(path), level).map(|prefix| prefix.display().to_string())
        };
        assert_eq!(at("/proc/version"), None);
        assert_eq!(at("/proc/kallsyms").as_deref(), Some("/proc/kallsyms"));
        assert_eq!(at("/proc/./kallsyms").as_deref(), Some("/proc/kallsyms"));
        assert_eq!(
            at("/proc/sys/crypto/fips_enabled").as_deref(),
            Some("/proc/sys/crypto")
        );
        // Passing through an omitted name is caught where it is reached.
        assert_eq!(at("/proc/sysvipc/shm").as_deref(), Some("/proc/sysvipc"));
        assert_eq!(at("/proc/kallsyms/..").as_deref(), Some("/proc/kallsyms"));
        assert_eq!(
            at("/proc/sysvipc/../version").as_deref(),
            Some("/proc/sysvipc")
        );
        // A `..` first decides nothing.
        assert_eq!(at("/proc/version/../kallsyms"), None);
        assert_eq!(at("/proc/self/../kallsyms"), None);
        assert_eq!(at("/proc/net/../status"), None);
        // The names in a process's or a thread's directory are decided,
        // whichever spelling reaches it; below a link out of /proc, none is.
        assert_eq!(
            at("/proc/self/personality").as_deref(),
            Some("/proc/self/personality")
        );
        assert_eq!(
            at("/proc/thread-self/attr/current").as_deref(),
            Some("/proc/thread-self/attr")
        );
        assert_eq!(
            at("/proc/1/task/1/personality").as_deref(),
            Some("/proc/1/task/1/personality")
        );
        // A name still left to the kernel is not substituted.
        assert_eq!(at("/proc/self/mem"), None);
        assert_eq!(at("/proc/1/task/1/uid_map"), None);
        assert_eq!(
            at("/proc/1/task/1/wchan").as_deref(),
            Some("/proc/1/task/1/wchan")
        );
        assert_eq!(at("/proc/self/status"), None);
        assert_eq!(at("/proc/self/task/1/status"), None);
        assert_eq!(at("/proc/self/fd/3/x"), None);
        assert_eq!(at("/proc/self/root/proc/kallsyms"), None);
        assert_eq!(at("/proc/self/cwd/personality"), None);
        assert_eq!(
            absent_prefix(Path::new("/proc/self/io"), ProcLevel::Minimal),
            Some(PathBuf::from("/proc/self/io"))
        );
        assert_eq!(at("/tmp/x"), None);
        assert_eq!(at("proc/kallsyms"), None);
        // A name longer than NAME_MAX that the lookup reaches first, or the
        // absent one itself, is the kernel's ENAMETOOLONG.
        assert_eq!(at(&format!("/proc/{}", "x".repeat(NAME_MAX + 1))), None);
        // One below an absent directory is never reached.
        assert_eq!(
            at(&format!("/proc/sysvipc/{}", "x".repeat(NAME_MAX + 1))).as_deref(),
            Some("/proc/sysvipc")
        );
        assert_eq!(
            absent_prefix(Path::new("/proc/interrupts"), ProcLevel::Minimal),
            Some(PathBuf::from("/proc/interrupts"))
        );
    }

    #[test]
    fn only_a_pathname_unix_address_names_a_file() {
        let mut address = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes().to_vec();
        address.extend_from_slice(b"/proc/kallsyms\0");
        assert_eq!(unix_address_path(&address), Some(&b"/proc/kallsyms"[..]));
        // Without the NUL, the length ends it.
        assert_eq!(
            unix_address_path(&address[..address.len() - 1]),
            Some(&b"/proc/kallsyms"[..])
        );
        let mut abstract_address = address.clone();
        abstract_address[2] = 0;
        assert_eq!(unix_address_path(&abstract_address), None);
        assert_eq!(unix_address_path(&address[..2]), None);
        let mut inet = address.clone();
        inet[..2].copy_from_slice(&(libc::AF_INET as libc::sa_family_t).to_ne_bytes());
        assert_eq!(unix_address_path(&inet), None);
        // The substituted address round-trips, and one too long is refused.
        assert_eq!(
            unix_address(b"/proc/--------")
                .as_deref()
                .and_then(unix_address_path),
            Some(&b"/proc/--------"[..])
        );
        assert_eq!(unix_address(&[b'-'; SUN_PATH_MAX]), None);
    }

    #[test]
    fn links_resolve_as_the_kernel_resolves_them() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("/proc/kallsyms", &link).unwrap();
        assert_eq!(resolve_links(&link), Some(PathBuf::from("/proc/kallsyms")));
        let relative = directory.path().join("relative");
        std::os::unix::fs::symlink("link", &relative).unwrap();
        assert_eq!(
            resolve_links(&relative),
            Some(PathBuf::from("/proc/kallsyms"))
        );
        assert_eq!(
            resolve_links(Path::new("/proc/self/../kallsyms")),
            Some(PathBuf::from("/proc/kallsyms"))
        );
        assert_eq!(
            resolve_links(Path::new("/proc/thread-self/../../../sysvipc")),
            Some(PathBuf::from("/proc/sysvipc"))
        );
        // `net` is a link into the process's directory.
        assert_eq!(
            resolve_links(Path::new("/proc/net/../../kallsyms")),
            Some(PathBuf::from("/proc/kallsyms"))
        );
        assert_eq!(
            resolve_links(Path::new("/proc/net/../limits")),
            Some(PathBuf::from("/proc/1/limits"))
        );
        let looped = directory.path().join("loop");
        std::os::unix::fs::symlink("loop", &looped).unwrap();
        assert_eq!(resolve_links(&looped), None);
    }

    /// A lookup follows a link its last name names where the spelling ends
    /// in `/`, `.` or `..`, whatever the call's flags.
    #[test]
    fn a_spelling_that_ends_in_a_slash_or_a_dot_follows_its_last_link() {
        for (spelling, follows) in [
            ("link", false),
            ("dir/link", false),
            ("/abs/link", false),
            ("link.", false),
            ("link..", false),
            ("link/", true),
            ("link/.", true),
            ("link/..", true),
            (".", true),
            ("..", true),
            ("dir/./link", false),
        ] {
            assert_eq!(
                follows_last_name(Path::new(spelling)),
                follows,
                "{spelling:?}"
            );
        }
    }

    /// Each call follows the symbolic link its last name names as Linux's
    /// lookup does: not where the call acts on the name itself, nor where its
    /// flags say not to; `linkat` follows its old name only with
    /// `AT_SYMLINK_FOLLOW`, and never its new one.
    #[test]
    fn each_call_follows_its_last_link_as_linux_does() {
        let none = [0usize; 6];
        let with = |position: usize, value: i32| {
            let mut values = [0usize; 6];
            values[position] = value as usize;
            values
        };
        for sysno in [
            Sysno::chdir,
            Sysno::chroot,
            Sysno::statfs,
            Sysno::getxattr,
            Sysno::listxattr,
            Sysno::truncate,
            Sysno::execve,
            Sysno::faccessat,
            Sysno::fchmodat,
            Sysno::utimensat,
            Sysno::inotify_add_watch,
        ] {
            assert!(follows_last_link(sysno, 0, &none), "{sysno:?}");
        }
        for sysno in [
            Sysno::readlinkat,
            Sysno::lgetxattr,
            Sysno::llistxattr,
            Sysno::mkdirat,
            Sysno::mknodat,
            Sysno::unlinkat,
            Sysno::renameat2,
            Sysno::symlinkat,
        ] {
            assert!(!follows_last_link(sysno, 0, &none), "{sysno:?}");
        }
        #[cfg(target_arch = "x86_64")]
        {
            assert!(follows_last_link(Sysno::stat, 0, &none));
            assert!(!follows_last_link(Sysno::lstat, 0, &none));
            assert!(!follows_last_link(Sysno::readlink, 0, &none));
            assert!(follows_last_link(Sysno::open, 0, &with(1, libc::O_RDONLY)));
            assert!(!follows_last_link(
                Sysno::open,
                0,
                &with(1, libc::O_NOFOLLOW)
            ));
            assert!(follows_last_link(Sysno::newfstatat, 0, &none));
            assert!(!follows_last_link(
                Sysno::newfstatat,
                0,
                &with(3, libc::AT_SYMLINK_NOFOLLOW)
            ));
            assert!(!follows_last_link(Sysno::link, 0, &none));
        }
        let create = libc::O_CREAT | libc::O_WRONLY;
        assert!(follows_last_link(Sysno::openat, 0, &with(2, create)));
        assert!(!follows_last_link(
            Sysno::openat,
            0,
            &with(2, create | libc::O_EXCL)
        ));
        assert!(!follows_last_link(
            Sysno::openat,
            0,
            &with(2, libc::O_PATH | libc::O_NOFOLLOW)
        ));
        let nofollow = libc::AT_SYMLINK_NOFOLLOW;
        assert!(!follows_last_link(Sysno::statx, 0, &with(2, nofollow)));
        assert!(!follows_last_link(Sysno::faccessat2, 0, &with(3, nofollow)));
        assert!(!follows_last_link(Sysno::fchownat, 0, &with(4, nofollow)));
        assert!(!follows_last_link(Sysno::execveat, 0, &with(4, nofollow)));
        assert!(!follows_last_link(
            Sysno::inotify_add_watch,
            0,
            &with(2, libc::IN_DONT_FOLLOW as i32)
        ));
        let follow = with(4, libc::AT_SYMLINK_FOLLOW);
        assert!(follows_last_link(Sysno::linkat, 0, &follow));
        assert!(!follows_last_link(Sysno::linkat, 1, &follow));
        assert!(!follows_last_link(Sysno::linkat, 0, &none));
    }

    /// Linux's walk of a path, as `absent_on_walk` takes it: each name in the
    /// directory the walk has reached, the links on the way followed (the
    /// last one only where the call follows it), and a `..` taken where the
    /// walk is. It ends at the first absent entry, with the names after it;
    /// it finds nothing at a missing name, below a file, or in a link loop.
    #[test]
    fn a_walk_ends_at_the_first_absent_entry() {
        let directory = tempfile::tempdir().unwrap();
        let root = crate::util::canonicalize(directory.path()).unwrap();
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("cpu0")).unwrap();
        std::fs::create_dir_all(tree.join("node/node0")).unwrap();
        std::fs::write(tree.join("cpu0/core_id"), "0\n").unwrap();
        std::fs::write(tree.join("node/node0/cpulist"), "0\n").unwrap();
        std::os::unix::fs::symlink("../node/node0", tree.join("cpu0/node0")).unwrap();
        let links = root.join("links");
        std::fs::create_dir(&links).unwrap();
        std::os::unix::fs::symlink(tree.join("cpu0"), links.join("cpu")).unwrap();
        std::os::unix::fs::symlink(tree.join("node"), links.join("nodes")).unwrap();
        std::os::unix::fs::symlink("cpu", links.join("again")).unwrap();
        std::os::unix::fs::symlink("loop", links.join("loop")).unwrap();
        // The `node` directory and every CPU's link to a node are absent.
        let cpu0 = tree.join("cpu0");
        let absent = |directory: &Path, name: &[u8]| {
            (directory == tree && name == b"node")
                || (directory == cpu0 && name.starts_with(b"node"))
        };
        let walk = |path: &Path, follow: bool| absent_on_walk(path, follow, true, None, absent);
        // By its own path, below it, and through a link to it.
        assert_eq!(
            walk(&tree.join("node"), true),
            Some((tree.join("node"), PathBuf::new()))
        );
        assert_eq!(
            walk(&tree.join("node/node0/cpulist"), true),
            Some((tree.join("node"), PathBuf::from("node0/cpulist")))
        );
        assert_eq!(
            walk(&links.join("nodes"), true),
            Some((tree.join("node"), PathBuf::new()))
        );
        // The link itself, not followed, is the guest's own.
        assert_eq!(walk(&links.join("nodes"), false), None);
        // A CPU's node link, not followed, through links to its directory.
        assert_eq!(
            walk(&links.join("cpu/node0"), false),
            Some((cpu0.join("node0"), PathBuf::new()))
        );
        assert_eq!(
            walk(&links.join("again/node0"), true),
            Some((cpu0.join("node0"), PathBuf::new()))
        );
        // A `..` after the absent object still went through it.
        assert_eq!(
            walk(&links.join("nodes/.."), true),
            Some((tree.join("node"), PathBuf::from("..")))
        );
        // A neighbour stays, as do a missing name and a name below a file.
        assert_eq!(walk(&links.join("cpu/core_id"), true), None);
        assert_eq!(walk(&links.join("cpu/missing/node0"), true), None);
        assert_eq!(walk(&links.join("cpu/core_id/node0"), true), None);
        // A link loop ends the walk, as ELOOP ends Linux's.
        assert_eq!(walk(&links.join("loop/x"), true), None);
        // A `..` below a file ends the walk too, as ENOTDIR ends Linux's,
        // before it reaches the absent directory.
        std::fs::write(links.join("file"), "").unwrap();
        assert_eq!(walk(&links.join("file/../nodes"), true), None);
        assert_eq!(walk(&links.join("file/../nodes/node0"), false), None);
        // So does one below a file reached through a link, or in a link's
        // target.
        assert_eq!(walk(&links.join("cpu/core_id/../node0"), true), None);
        std::os::unix::fs::symlink("file/../nodes", links.join("via-file")).unwrap();
        assert_eq!(walk(&links.join("via-file/node0"), true), None);
        // A directory the walk may not search ends it before any name, `..`
        // included, as EACCES ends Linux's (one with CAP_DAC_READ_SEARCH
        // searches it).
        use std::os::unix::fs::PermissionsExt;
        let blocked = links.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let expected = match std::fs::metadata(blocked.join("..")) {
            Ok(_) => Some((tree.join("node"), PathBuf::new())),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EACCES));
                None
            }
        };
        assert_eq!(walk(&blocked.join("../nodes"), true), expected);
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `self` in `/proc` is the caller's own process directory, given,
        // here a test directory; the tool's own is not the caller's.
        std::os::unix::fs::symlink("/proc/self/node0", links.join("own")).unwrap();
        let own = (cpu0.clone(), tree.join("thread"));
        assert_eq!(
            absent_on_walk(&links.join("own"), true, true, Some(&own), absent),
            Some((cpu0.join("node0"), PathBuf::new()))
        );
        assert_eq!(walk(&links.join("own"), true), None);
        assert_eq!(
            absent_on_walk(Path::new("/proc/self"), false, true, Some(&own), absent),
            None
        );
        // A `..` that leaves sysfs after the absent object still went
        // through it.
        assert_eq!(
            walk(&links.join("nodes/../../.."), true),
            Some((tree.join("node"), PathBuf::from("../../..")))
        );
        // Without reading links, every name is taken as it is spelled.
        assert_eq!(
            absent_on_walk(&tree.join("cpu0/../node/node0"), true, false, None, absent),
            Some((tree.join("node"), PathBuf::from("node0")))
        );
        assert_eq!(
            absent_on_walk(&links.join("cpu/node0"), true, false, None, absent),
            None
        );
    }

    /// Linux's walk under `openat2`'s restrictions: a path without a
    /// symbolic link resolves under `RESOLVE_NO_SYMLINKS`, the last link only
    /// where it is not followed, and one through a link does not (ELOOP);
    /// under `RESOLVE_NO_XDEV`, a walk from `/` into another mount fails
    /// with EXDEV, and one that fails first reports its own failure.
    #[test]
    fn a_restricted_walk_reports_what_the_kernel_met() {
        let directory = tempfile::tempdir().unwrap();
        let root = crate::util::canonicalize(directory.path()).unwrap();
        std::fs::create_dir(root.join("directory")).unwrap();
        std::os::unix::fs::symlink("directory", root.join("link")).unwrap();
        let symlinks = libc::RESOLVE_NO_SYMLINKS;
        assert_eq!(
            restricted_walk(&root.join("directory"), true, symlinks),
            Ok(())
        );
        assert_eq!(
            restricted_walk(&root.join("directory/../directory"), true, symlinks),
            Ok(())
        );
        assert_eq!(restricted_walk(&root.join("link"), false, symlinks), Ok(()));
        assert_eq!(
            restricted_walk(&root.join("link"), true, symlinks),
            Err(Errno::ELOOP)
        );
        assert_eq!(
            restricted_walk(&root.join("link/x"), false, symlinks),
            Err(Errno::ELOOP)
        );
        assert_eq!(
            restricted_walk(&root.join("missing/x"), true, symlinks),
            Err(Errno::ENOENT)
        );
        let mounts = libc::RESOLVE_NO_XDEV;
        assert_eq!(restricted_walk(Path::new("/"), true, mounts), Ok(()));
        assert_eq!(
            restricted_walk(Path::new("/proc/self"), true, mounts),
            Err(Errno::EXDEV)
        );
    }
}
