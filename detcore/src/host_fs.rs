/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Host paths are looked up from the host's root directory and working
//! directory as Detcore found them when it started, never from the calling
//! thread's.
//!
//! Where Detcore runs on the guest task's own host thread (KVM), or in the
//! guest's own process (SaBRe, in-guest LiteInst), the calling thread's root
//! directory, working directory and mount namespace follow the guest's: a
//! guest's `unshare(CLONE_NEWNS)` moves the thread to a new mount namespace,
//! and its `pivot_root` moves the thread's root. Some paths Detcore reads or
//! writes name the host, not the guest:
//! - a kernel setting or fact under `/proc/sys`, `/proc` or `/sys`;
//! - Detcore's own process under `/proc/self`;
//! - a traced task under `/proc/<tid>`;
//! - a file the run's configuration names.
//!
//! A lookup from the calling thread would then reach the guest's tree. It
//! could fail where the guest's root has no `/proc`, or read the guest's
//! file in place of the host's.
//!
//! Every such path goes through this module:
//! - an absolute path is looked up from a handle on the host root, and a
//!   relative path from a handle on the host working directory;
//! - [`init`] opens both handles (`O_PATH`) before any guest code runs;
//! - a lookup that starts from a handle walks the mount tree the handle was
//!   opened in, whichever namespace the calling thread has moved to since;
//! - procfs's own links (`self`, `thread-self`, and the magic links below a
//!   task) still name the caller's own process and objects;
//! - an absolute symbolic link on the way is resolved from the calling
//!   thread's root, as the kernel resolves it. procfs and sysfs hold none.
//!
//! The guest's own view is not a host path, and is looked up from the calling
//! thread as before (`std::fs` and `crate::util`'s helpers). Such a path is
//! one a guest names, or one Detcore reads as the guest sees it where it
//! shares the guest's mount namespace and root: `GuestProcfs`, the procfs
//! levels, and exec records below the caller's root. The test
//! `every_file_access_is_classified` holds the list of those.
//!
//! Raw system calls throughout, never libc's wrappers, as in `crate::util`:
//! where Detcore shares the guest's process, the C library is the guest's.

use std::ffi::CString;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::util::RawFd;
use crate::util::raw_result;
use crate::util::raw_syscall;
use crate::util::raw_zero_result;

/// The host's root directory and working directory, opened `O_PATH` by
/// [`init`]; `None` where an open failed, and lookups then start from the
/// calling thread as before.
struct Handles {
    root: Option<RawFd>,
    cwd: Option<RawFd>,
}

static HANDLES: OnceLock<Handles> = OnceLock::new();

/// Open the handles on the host root and working directory, once per process,
/// from the calling thread, which must not yet run guest code.
/// [`crate::Detcore`]'s and the global state's constructors call it: both run
/// before the first guest instruction. A later call changes nothing.
pub fn init() {
    HANDLES.get_or_init(|| {
        let open = |path: &str| RawFd::open(Path::new(path), libc::O_PATH | libc::O_DIRECTORY).ok();
        Handles {
            root: open("/"),
            cwd: open("."),
        }
    });
}

/// The host root handle's descriptor number, for a caller that must not
/// allocate: it looks up a NUL-terminated path relative to it, the absolute
/// path without its leading `/`. `None` before [`init`] ran or where its open
/// failed.
pub fn root_fd() -> Option<i32> {
    HANDLES.get()?.root.as_ref().map(|root| root.raw() as i32)
}

/// The descriptor a lookup of `path` starts from, and the name to look up from
/// it: the host root handle and `path` without its leading `/` for an
/// absolute path, the host working-directory handle and `path` for a relative
/// one; `AT_FDCWD` and `path` itself before [`init`] ran or where its open
/// failed.
fn start(path: &Path) -> io::Result<(u64, CString)> {
    let bytes = path.as_os_str().as_bytes();
    let handles = HANDLES.get();
    let (handle, name) = match bytes.strip_prefix(b"/") {
        Some(below) => (handles.and_then(|handles| handles.root.as_ref()), below),
        None => (handles.and_then(|handles| handles.cwd.as_ref()), bytes),
    };
    let (dirfd, name) = match handle {
        // The root itself, or a path of slashes alone, is the handle's ".".
        Some(handle) if name.iter().all(|&byte| byte == b'/') => (handle.raw(), &b"."[..]),
        Some(handle) => (handle.raw(), name),
        None => (libc::AT_FDCWD as u64, bytes),
    };
    let name = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok((dirfd, name))
}

/// The descriptor and the name a `*at` system call takes to look up the
/// host path `path`, for a lookup none of the helpers here makes (a `statx`
/// with its own flags, say). The descriptor is a handle that stays open for
/// the process's life; the caller must not close it.
pub fn at(path: impl AsRef<Path>) -> io::Result<(libc::c_int, CString)> {
    start(path.as_ref()).map(|(dirfd, name)| (dirfd as libc::c_int, name))
}

/// `path` opened with `flags` (`O_CLOEXEC` added) and `mode`, as a raw
/// descriptor number the caller owns.
fn open_raw(path: &Path, flags: libc::c_int, mode: libc::mode_t) -> io::Result<u64> {
    let (dirfd, name) = start(path)?;
    // SAFETY: a NUL-terminated name; the kernel validates the descriptor.
    raw_result(unsafe {
        raw_syscall(
            libc::SYS_openat,
            [
                dirfd,
                name.as_ptr() as u64,
                (flags | libc::O_CLOEXEC) as u64,
                u64::from(mode),
                0,
                0,
            ],
        )
    })
}

/// The host path `path` opened with `flags` (`O_CLOEXEC` added).
pub fn open(path: impl AsRef<Path>, flags: libc::c_int) -> io::Result<RawFd> {
    // SAFETY: a descriptor the open just made, owned from here on.
    open_raw(path.as_ref(), flags, 0).map(|fd| unsafe { RawFd::from_owned(fd) })
}

/// The host path `path` opened as a [`File`] with `flags` (`O_CLOEXEC` added)
/// and, where `flags` creates it, `mode`.
pub fn open_file(
    path: impl AsRef<Path>,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    let fd = open_raw(path.as_ref(), flags, mode)?;
    // SAFETY: a descriptor the open just made, owned by the file from here on.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

/// The host path `path` opened for reading, as [`File::open`] opens it.
pub fn open_read(path: impl AsRef<Path>) -> io::Result<File> {
    open_file(path, libc::O_RDONLY, 0)
}

/// The host path `path` created, or truncated, for writing, as
/// [`File::create`] makes it.
pub fn create(path: impl AsRef<Path>) -> io::Result<File> {
    open_file(path, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o666)
}

/// `contents` written to the host path `path`, created or truncated first, as
/// [`std::fs::write`] writes it.
pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    use std::io::Write;
    create(path)?.write_all(contents.as_ref())
}

/// The host file `path` removed, as [`std::fs::remove_file`] removes it.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let (dirfd, name) = start(path.as_ref())?;
    // SAFETY: a NUL-terminated name.
    raw_zero_result(unsafe {
        raw_syscall(
            libc::SYS_unlinkat,
            [dirfd, name.as_ptr() as u64, 0, 0, 0, 0],
        )
    })
}

/// The host path `from` renamed to `to`, as [`std::fs::rename`] renames it.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from_dirfd, from) = start(from.as_ref())?;
    let (to_dirfd, to) = start(to.as_ref())?;
    // SAFETY: NUL-terminated names.
    raw_zero_result(unsafe {
        raw_syscall(
            libc::SYS_renameat,
            [
                from_dirfd,
                from.as_ptr() as u64,
                to_dirfd,
                to.as_ptr() as u64,
                0,
                0,
            ],
        )
    })
}

/// The host directory `path` and every missing parent made, as
/// [`std::fs::create_dir_all`] makes them (mode `0o777`, less the umask).
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let made = {
        let (dirfd, name) = start(path)?;
        // SAFETY: a NUL-terminated name.
        raw_zero_result(unsafe {
            raw_syscall(
                libc::SYS_mkdirat,
                [dirfd, name.as_ptr() as u64, 0o777, 0, 0, 0],
            )
        })
    };
    match made {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => match metadata(path) {
            Ok(found) if found.is_dir() => Ok(()),
            _ => Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => match path.parent() {
            Some(parent) if parent != path && !parent.as_os_str().is_empty() => {
                create_dir_all(parent)?;
                create_dir_all(path)
            }
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// Whether the host path `path` exists, following a final link, as
/// [`Path::try_exists`] answers: `Ok(false)` only for a path that is not
/// there. A raw `newfstatat` answers, which opens nothing ([`Metadata`]).
pub fn try_exists(path: impl AsRef<Path>) -> io::Result<bool> {
    match stat(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The whole contents of the host file `path`.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let file = open(path, libc::O_RDONLY)?;
    let mut contents = Vec::new();
    let mut chunk = vec![0_u8; 4096];
    loop {
        // SAFETY: the buffer is writable for its length.
        let read = raw_result(unsafe {
            raw_syscall(
                libc::SYS_read,
                [
                    file.raw(),
                    chunk.as_mut_ptr() as u64,
                    chunk.len() as u64,
                    0,
                    0,
                    0,
                ],
            )
        })? as usize;
        if read == 0 {
            return Ok(contents);
        }
        contents.extend_from_slice(&chunk[..read]);
    }
}

/// The whole contents of the host file `path`, as UTF-8.
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The target of the host symbolic link `path`, magic links included, by a
/// raw `readlinkat`, which opens nothing.
pub fn read_link(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let (dirfd, name) = start(path.as_ref())?;
    let mut target = vec![0_u8; libc::PATH_MAX as usize];
    // SAFETY: a NUL-terminated name and a buffer writable for its length.
    let read = raw_result(unsafe {
        raw_syscall(
            libc::SYS_readlinkat,
            [
                dirfd,
                name.as_ptr() as u64,
                target.as_mut_ptr() as u64,
                target.len() as u64,
                0,
                0,
            ],
        )
    })? as usize;
    target.truncate(read);
    Ok(PathBuf::from(OsStr::from_bytes(&target)))
}

/// The status of the host path `path` by a raw `newfstatat` with `flags`,
/// which opens nothing.
fn stat_with(path: &Path, flags: libc::c_int) -> io::Result<libc::stat> {
    let (dirfd, name) = start(path)?;
    // SAFETY: an all-zero `stat` is a valid value, and the kernel writes at
    // most its size; the name is NUL-terminated.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    raw_zero_result(unsafe {
        raw_syscall(
            libc::SYS_newfstatat,
            [
                dirfd,
                name.as_ptr() as u64,
                &mut stat as *mut libc::stat as u64,
                flags as u64,
                0,
                0,
            ],
        )
    })?;
    Ok(stat)
}

/// The status of the host path `path`, following a final link, as
/// [`crate::util::raw_stat`] takes it: no file is opened.
pub fn stat(path: impl AsRef<Path>) -> io::Result<libc::stat> {
    stat_with(path.as_ref(), 0)
}

/// The status of the host path `path`, not following a final link, as
/// [`crate::util::raw_lstat`] takes it: no file is opened.
pub fn lstat(path: impl AsRef<Path>) -> io::Result<libc::stat> {
    stat_with(path.as_ref(), libc::AT_SYMLINK_NOFOLLOW)
}

/// A host file's status, as [`std::fs::Metadata`] and
/// [`std::os::unix::fs::MetadataExt`] answer it, from a raw `newfstatat`
/// that opens nothing ([`metadata`], [`symlink_metadata`]). Opening the file
/// to read it would cost a descriptor, and where Detcore runs in the guest's
/// own process (SaBRe, in-guest LiteInst) it shares the guest's descriptor
/// table, which a guest at its descriptor limit has filled: every such read
/// would fail with `EMFILE`.
#[derive(Clone, Copy)]
pub struct Metadata(libc::stat);

impl Metadata {
    /// The file's size in bytes (`st_size`).
    pub fn len(&self) -> u64 {
        self.0.st_size as u64
    }

    /// Whether the file is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The file's type.
    pub fn file_type(&self) -> FileType {
        FileType(self.0.st_mode & libc::S_IFMT)
    }

    /// Whether the file is a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }

    /// Whether the file is a regular file.
    pub fn is_file(&self) -> bool {
        self.file_type().is_file()
    }

    /// The file's last modification time (`st_mtime`, `st_mtime_nsec`), as
    /// [`std::fs::Metadata::modified`] gives it.
    pub fn modified(&self) -> io::Result<std::time::SystemTime> {
        let nanos = u32::try_from(self.0.st_mtime_nsec)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let since = std::time::Duration::new(self.0.st_mtime.unsigned_abs(), 0);
        let whole = if self.0.st_mtime >= 0 {
            std::time::UNIX_EPOCH.checked_add(since)
        } else {
            std::time::UNIX_EPOCH.checked_sub(since)
        };
        whole
            .and_then(|time| time.checked_add(std::time::Duration::new(0, nanos)))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
    }
}

impl std::os::unix::fs::MetadataExt for Metadata {
    fn dev(&self) -> u64 {
        self.0.st_dev
    }
    fn ino(&self) -> u64 {
        self.0.st_ino
    }
    fn mode(&self) -> u32 {
        self.0.st_mode
    }
    fn nlink(&self) -> u64 {
        self.0.st_nlink
    }
    fn uid(&self) -> u32 {
        self.0.st_uid
    }
    fn gid(&self) -> u32 {
        self.0.st_gid
    }
    fn rdev(&self) -> u64 {
        self.0.st_rdev
    }
    fn size(&self) -> u64 {
        self.0.st_size as u64
    }
    fn atime(&self) -> i64 {
        self.0.st_atime
    }
    fn atime_nsec(&self) -> i64 {
        self.0.st_atime_nsec
    }
    fn mtime(&self) -> i64 {
        self.0.st_mtime
    }
    fn mtime_nsec(&self) -> i64 {
        self.0.st_mtime_nsec
    }
    fn ctime(&self) -> i64 {
        self.0.st_ctime
    }
    fn ctime_nsec(&self) -> i64 {
        self.0.st_ctime_nsec
    }
    fn blksize(&self) -> u64 {
        self.0.st_blksize as u64
    }
    fn blocks(&self) -> u64 {
        self.0.st_blocks as u64
    }
}

/// A [`Metadata`]'s file type, as [`std::fs::FileType`] and
/// [`std::os::unix::fs::FileTypeExt`] answer it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileType(libc::mode_t);

impl FileType {
    /// A directory.
    pub fn is_dir(&self) -> bool {
        self.0 == libc::S_IFDIR
    }

    /// A regular file.
    pub fn is_file(&self) -> bool {
        self.0 == libc::S_IFREG
    }

    /// A symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.0 == libc::S_IFLNK
    }
}

impl std::os::unix::fs::FileTypeExt for FileType {
    fn is_block_device(&self) -> bool {
        self.0 == libc::S_IFBLK
    }
    fn is_char_device(&self) -> bool {
        self.0 == libc::S_IFCHR
    }
    fn is_fifo(&self) -> bool {
        self.0 == libc::S_IFIFO
    }
    fn is_socket(&self) -> bool {
        self.0 == libc::S_IFSOCK
    }
}

/// [`std::fs::metadata`] of the host path `path`, following a final link,
/// read by a raw `newfstatat`: no file is opened ([`Metadata`]).
pub fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    stat(path).map(Metadata)
}

/// [`std::fs::symlink_metadata`] of the host path `path`, not following a
/// final link, read by a raw `newfstatat`: no file is opened
/// ([`Metadata`]).
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    lstat(path).map(Metadata)
}

/// The `statfs` of the file system holding the host path `path`, following
/// a final link.
pub fn statfs(path: impl AsRef<Path>) -> io::Result<libc::statfs> {
    let file = open(path, libc::O_PATH)?;
    // SAFETY: an all-zero `statfs` is a valid value, and the kernel writes at
    // most its size.
    let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
    raw_zero_result(unsafe {
        raw_syscall(
            libc::SYS_fstatfs,
            [
                file.raw(),
                &mut filesystem as *mut libc::statfs as u64,
                0,
                0,
                0,
                0,
            ],
        )
    })?;
    Ok(filesystem)
}

/// [`crate::util::canonicalize`] of the absolute host path `path`: every
/// link on the way followed, and every `.` and `..` resolved, from the host
/// root. A relative path is refused (`EINVAL`): the host working directory's
/// name could only be read through the calling thread's root.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    if !path.is_absolute() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    crate::util::canonicalize_with(path, &start)
}

/// [`crate::util::find_in_directory`] of the host directory `path`.
pub fn find_in_directory<T>(
    path: impl AsRef<Path>,
    visit: impl FnMut(&OsStr) -> Option<T>,
) -> io::Result<Option<T>> {
    let directory = open(path, libc::O_RDONLY | libc::O_DIRECTORY)?;
    crate::util::find_in_open_directory(&directory, visit)
}

/// [`crate::util::raw_read_listing`] of the host procfs listing `path`.
pub fn read_listing(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    crate::util::read_listing_opened(|| open(path, libc::O_RDONLY))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relative host path is looked up from the working directory the
    /// process had at `init`, not from the calling thread's, which a thread
    /// with its own `fs_struct` has moved; an absolute one from the root.
    #[test]
    fn host_paths_do_not_follow_the_calling_threads_working_directory() {
        init();
        let directory = tempfile::tempdir().unwrap();
        let here = std::env::current_dir().unwrap();
        let name = format!("host-fs-probe-{}", std::process::id());
        std::fs::write(here.join(&name), b"from the host").unwrap();
        let moved = directory.path().to_path_buf();
        let name_in_thread = name.clone();
        let read = std::thread::spawn(move || {
            // SAFETY: unshare takes no pointers; CLONE_FS gives this thread
            // a working directory of its own, so the chdir moves no other.
            assert_eq!(unsafe { libc::unshare(libc::CLONE_FS) }, 0);
            std::env::set_current_dir(&moved).unwrap();
            std::fs::write(moved.join(&name_in_thread), b"from the thread").unwrap();
            (
                read(Path::new(&name_in_thread)).unwrap(),
                std::fs::read(&name_in_thread).unwrap(),
                read_to_string(Path::new("/proc/self/comm")).is_ok(),
            )
        })
        .join()
        .unwrap();
        std::fs::remove_file(here.join(&name)).unwrap();
        assert_eq!(read.0, b"from the host");
        assert_eq!(read.1, b"from the thread", "the thread did move");
        assert!(read.2);
    }

    /// The calls in Detcore's own code (outside tests) that look a path up,
    /// by function, that are not host paths: each looks up a path in the
    /// guest's view from the calling thread, or a name from a descriptor this
    /// module or the code itself opened. Every other path lookup goes through
    /// this module. Keyed by file and enclosing function, with the reason.
    const NOT_HOST_PATHS: &[(&str, &str, &str)] = &[
        (
            "exec_record.rs",
            "directory_chain",
            "the image's directories below the caller's root",
        ),
        (
            "exec_record.rs",
            "resolve_from",
            "the exec's path below the caller's root",
        ),
        ("exec_record.rs", "at", "the image below the caller's root"),
        (
            "exec_record.rs",
            "is_present",
            "the image below the caller's root",
        ),
        (
            "exec_record.rs",
            "read",
            "an image path below the caller's root",
        ),
        (
            "exec_record.rs",
            "read_path",
            "an image path below the caller's root",
        ),
        (
            "exec_record.rs",
            "read_path_strict",
            "an image path below the caller's root",
        ),
        (
            "exec_record.rs",
            "program_interpreter_of",
            "an interpreter below the caller's root",
        ),
        (
            "exec_record.rs",
            "script_interpreter",
            "a script below the caller's root",
        ),
        (
            "nonwaiting_write.rs",
            "reopen_own",
            "from the host root handle, without allocating",
        ),
        (
            "procfs.rs",
            "device_subsystem",
            "the sysfs a guest reads, in the tool's view",
        ),
        (
            "procfs.rs",
            "dax_target_node",
            "the sysfs a guest reads, in the tool's view",
        ),
        (
            "procfs_inode.rs",
            "mount_root_in",
            "below a task's root, from its host link",
        ),
        (
            "procfs_inode.rs",
            "read_checking_close",
            "from the descriptor host_fs::at gives",
        ),
        (
            "procfs_inode.rs",
            "mount_root",
            "a mount point as the calling thread resolves it",
        ),
        (
            "procfs_inode.rs",
            "kernel_stat_followed",
            "GuestProcfs: a guest path in the guest's view",
        ),
        (
            "syscalls/guest_mounts.rs",
            "procfs_object_in_tool_view",
            "GuestProcfs: a mount operand in the guest's view",
        ),
        (
            "secure_exec.rs",
            "set_id_image",
            "the image in the tool's view",
        ),
        (
            "secure_exec.rs",
            "mount_flags",
            "the image's mount in the tool's view",
        ),
        (
            "store_exclusive.rs",
            "open_in_root",
            "below a task's root, from its host link",
        ),
        (
            "tool_global.rs",
            "capture_brk_mappings",
            "below the host /proc handle",
        ),
        (
            "tool_global/mapping_capture.rs",
            "open_at",
            "below the host /proc handle",
        ),
        (
            "syscalls/files.rs",
            "resolved_property_area_name",
            "the property area the guest names",
        ),
        (
            "syscalls/files.rs",
            "live_area_name_by_identity",
            "the property area the guest names",
        ),
        (
            "syscalls/files.rs",
            "area_parent_name",
            "a guest path and its property area",
        ),
        (
            "syscalls/files.rs",
            "resolved_parent_area",
            "the property area the guest names",
        ),
        (
            "syscalls/namespace.rs",
            "resolve_exe_subject",
            "the guest's spelling below its root",
        ),
        (
            "syscalls/namespace.rs",
            "recorded_image_layout",
            "the image below the caller's root",
        ),
        (
            "syscalls/threads.rs",
            "exec_image_without_procfs",
            "the exec's path below the root",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "is_on_sysfs",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "resolve_links",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "absent_on_walk",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "decide",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "restricted_walk",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "searchable",
            "a guest directory in the tool's view",
        ),
        (
            "syscalls/files/procfs_levels.rs",
            "absent_sysfs_object_on_walk",
            "a guest path in the tool's view",
        ),
        (
            "syscalls/files/procfs_numbers.rs",
            "open_path",
            "from the caller's own descriptor",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "walk_open",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "walk_readlink",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "lacks",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "on_read_only_mount",
            "a guest path's mount",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "kernel_stat",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "procfs_mount_flags_at",
            "GuestProcfs: a guest path's mount",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "stat",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "statfs",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "mount_id",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "read_small",
            "GuestProcfs: the guest's procfs",
        ),
        (
            "syscalls/files/rendered_procfs.rs",
            "protected_symlinks",
            "from host_fs::at",
        ),
        ("tool_global.rs", "cached_file_type", "from host_fs::at"),
        ("tool_local.rs", "own_fd_link", "from host_fs::at"),
        ("tool_local.rs", "placeholder_behind", "from host_fs::at"),
    ];

    /// Files that hold no Tool code: definitions of the lookups themselves,
    /// and the command line's offline log comparison.
    const SKIPPED_FILES: &[&str] = &["host_fs.rs", "util.rs", "logdiff.rs"];

    /// `source` with comments, string and character literals blanked out,
    /// line breaks kept.
    fn blank_literals(source: &str) -> String {
        let bytes = source.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        let blank = |out: &mut Vec<u8>, slice: &[u8]| {
            out.extend(slice.iter().map(|&b| if b == b'\n' { b'\n' } else { b' ' }));
        };
        while i < bytes.len() {
            let rest = &bytes[i..];
            if rest.starts_with(b"//") {
                let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
                blank(&mut out, &rest[..end]);
                i += end;
            } else if rest.starts_with(b"/*") {
                let mut depth = 0;
                let mut j = 0;
                while j < rest.len() {
                    if rest[j..].starts_with(b"/*") {
                        depth += 1;
                        j += 2;
                    } else if rest[j..].starts_with(b"*/") {
                        depth -= 1;
                        j += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                blank(&mut out, &rest[..j]);
                i += j;
            } else if let Some(prefix) = [&b"br"[..], b"r"].into_iter().find(|prefix| {
                rest.starts_with(prefix)
                    && matches!(rest.get(prefix.len()), Some(b'#') | Some(b'"'))
                    && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            }) {
                let hashes = rest[prefix.len()..]
                    .iter()
                    .take_while(|&&b| b == b'#')
                    .count();
                let open = prefix.len() + hashes;
                if rest.get(open) != Some(&b'"') {
                    out.push(rest[0]);
                    i += 1;
                    continue;
                }
                let mut close = vec![b'"'];
                close.extend(std::iter::repeat_n(b'#', hashes));
                let end = rest[open + 1..]
                    .windows(close.len())
                    .position(|window| window == close.as_slice())
                    .map_or(rest.len(), |at| open + 1 + at + close.len());
                blank(&mut out, &rest[..end]);
                i += end;
            } else if rest[0] == b'"' {
                let mut j = 1;
                while j < rest.len() && rest[j] != b'"' {
                    j += if rest[j] == b'\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(rest.len());
                blank(&mut out, &rest[..end]);
                i += end;
            } else if rest[0] == b'\'' {
                // A character literal, not a lifetime: a closing quote soon.
                let end = if rest.get(1) == Some(&b'\\') {
                    rest[2..]
                        .iter()
                        .take(10)
                        .position(|&b| b == b'\'')
                        .map(|at| at + 3)
                } else if rest.get(2) == Some(&b'\'') {
                    Some(3)
                } else {
                    None
                };
                match end {
                    Some(end) => {
                        blank(&mut out, &rest[..end]);
                        i += end;
                    }
                    None => {
                        out.push(b'\'');
                        i += 1;
                    }
                }
            } else {
                out.push(rest[0]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    /// The lines (0-based) of the `#[cfg(test)]` items in `blanked`.
    fn test_lines(blanked: &str) -> std::collections::HashSet<usize> {
        let lines: Vec<&str> = blanked.split('\n').collect();
        let mut offsets = Vec::with_capacity(lines.len());
        let mut at = 0;
        for line in &lines {
            offsets.push(at);
            at += line.len() + 1;
        }
        let bytes = blanked.as_bytes();
        let mut tests = std::collections::HashSet::new();
        let mut line = 0;
        while line < lines.len() {
            let text = lines[line].trim_start();
            if !(text.starts_with("#[cfg(test)") || text.starts_with("#[cfg(all(test")) {
                line += 1;
                continue;
            }
            let mut item = line + 1;
            while item < lines.len()
                && (lines[item].trim_start().starts_with("#[") || lines[item].trim().is_empty())
            {
                item += 1;
            }
            let mut depth = 0;
            let mut opened = false;
            let mut end = item.min(lines.len().saturating_sub(1));
            let mut k = offsets.get(item).copied().unwrap_or(bytes.len());
            while k < bytes.len() {
                match bytes[k] {
                    b';' if !opened => break,
                    b'{' => {
                        depth += 1;
                        opened = true;
                    }
                    b'}' => {
                        depth -= 1;
                        if opened && depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
            if k < bytes.len() {
                end = blanked[..k].matches('\n').count();
            }
            tests.extend(line..=end);
            line = end + 1;
        }
        tests
    }

    /// Every file-system lookup outside tests is a host path, through this
    /// module, or listed in [`NOT_HOST_PATHS`] with why it is not; and each
    /// listed function still makes one. A new `std::fs` call, `crate::util`
    /// path helper or raw path system call fails this test until it moves
    /// here or is listed.
    #[test]
    fn every_file_access_is_classified() {
        let lookup = regex::Regex::new(concat!(
            r"std::fs::(read|read_to_string|read_link|read_dir|metadata|symlink_metadata",
            r"|canonicalize|write|remove_file|rename|create_dir|create_dir_all|copy)\b",
            r"|\bfs::(read|read_to_string|read_link|metadata|symlink_metadata|write",
            r"|remove_file|rename|create_dir_all)\(",
            r"|\bFile::(open|create|options)\(|OpenOptions::new\(\)",
            r"|libc::(open|openat|statfs|stat|lstat|statx|readlink|access|faccessat)\(",
            r"|\butil::(raw_read_file|raw_read_link|raw_stat|raw_lstat|raw_read_listing",
            r"|find_in_directory|canonicalize)\(|RawFd::open\(",
            r"|libc::SYS_(open|openat|openat2|newfstatat|statx|readlinkat|statfs|faccessat2",
            r"|unlinkat|mkdirat|renameat)\b|\.try_exists\(\)|\.exists\(\)",
        ))
        .unwrap();
        let function = regex::Regex::new(
            r"^\s*(pub(\([a-z:]+\))?\s+)?(const\s+)?(async\s+)?(unsafe\s+)?fn\s+(\w+)",
        )
        .unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut pending = vec![source.clone()];
        let mut unlisted = Vec::new();
        let mut used = std::collections::HashSet::new();
        while let Some(directory) = pending.pop() {
            let mut names = Vec::new();
            crate::util::find_in_directory(&directory, |name| {
                names.push(name.to_os_string());
                None::<()>
            })
            .unwrap();
            for name in names {
                let path = directory.join(&name);
                let name = name.to_string_lossy().into_owned();
                if path.is_dir() {
                    if name != "tests" && !name.ends_with("_tests") {
                        pending.push(path);
                    }
                    continue;
                }
                if !name.ends_with(".rs")
                    || name.ends_with("_tests.rs")
                    || name == "tests.rs"
                    || SKIPPED_FILES.contains(&name.as_str())
                {
                    continue;
                }
                let relative = path
                    .strip_prefix(&source)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let blanked = blank_literals(&std::fs::read_to_string(&path).unwrap());
                let tests = test_lines(&blanked);
                let mut enclosing = String::from("?");
                for (number, line) in blanked.split('\n').enumerate() {
                    if let Some(found) = function.captures(line) {
                        enclosing = found[6].to_owned();
                    }
                    if tests.contains(&number) || !lookup.is_match(line) {
                        continue;
                    }
                    match NOT_HOST_PATHS.iter().find(|(file, name, _)| {
                        *file == relative.as_str() && *name == enclosing.as_str()
                    }) {
                        Some(listed) => {
                            used.insert((listed.0, listed.1));
                        }
                        None => unlisted.push(format!(
                            "src/{relative}:{} in {enclosing}: {}",
                            number + 1,
                            line.trim()
                        )),
                    }
                }
            }
        }
        let stale: Vec<_> = NOT_HOST_PATHS
            .iter()
            .filter(|(file, name, _)| !used.contains(&(*file, *name)))
            .collect();
        assert!(
            unlisted.is_empty(),
            "path lookups that neither go through crate::host_fs nor are listed in \
             NOT_HOST_PATHS:\n{}",
            unlisted.join("\n")
        );
        assert!(
            stale.is_empty(),
            "listed functions that make no lookup now: {stale:?}"
        );
    }

    /// The helpers answer as their `std::fs` and `crate::util` namesakes do
    /// for the same host path.
    #[test]
    fn helpers_answer_as_their_namesakes() {
        init();
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        write(&file, b"contents").unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("file", &link).unwrap();
        assert_eq!(read(&file).unwrap(), b"contents");
        assert_eq!(read_link(&link).unwrap(), Path::new("file"));
        assert_eq!(stat(&link).unwrap().st_ino, lstat(&file).unwrap().st_ino);
        assert_ne!(lstat(&link).unwrap().st_ino, lstat(&file).unwrap().st_ino);
        assert!(metadata(&link).unwrap().is_file());
        assert!(symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(
            statfs(Path::new("/proc")).unwrap().f_type,
            libc::PROC_SUPER_MAGIC
        );
        assert_eq!(
            find_in_directory(directory.path(), |name| (name == "link").then_some(())).unwrap(),
            Some(())
        );
        assert_eq!(
            read(Path::new("/")).unwrap_err().raw_os_error(),
            Some(libc::EISDIR)
        );
        let own = read_link(Path::new("/proc/self")).unwrap();
        assert_eq!(own, Path::new(&std::process::id().to_string()));
    }
}
