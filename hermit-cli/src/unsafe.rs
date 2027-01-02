/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Safe wrappers for unsafe calls. New unsafe code in this crate goes here,
//! each block behind a safe function with the argument that it is sound, and
//! callers elsewhere in the crate use the safe function.

use std::ffi::CStr;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::fd::RawFd;

/// `llistxattr(2)`: writes into `buffer` the NUL-separated names of the
/// extended attributes of the entry at `path`, never following a symlink, and
/// returns the size the call answers. An empty `buffer` only asks for the
/// size, as a call with size 0 does.
pub(crate) fn llistxattr(path: &CStr, buffer: &mut [u8]) -> std::io::Result<usize> {
    let size = buffer.len();
    let buffer = buffer_ptr(buffer);
    // SAFETY: `path` is NUL-terminated. `buffer` is null with `size` 0, or
    // points to `size` writable bytes, and the call writes at most `size`.
    answer_size(unsafe { libc::llistxattr(path.as_ptr(), buffer.cast(), size) })
}

/// `lgetxattr(2)`: writes into `buffer` the value of extended attribute
/// `name` of the entry at `path`, never following a symlink, and returns the
/// size the call answers. An empty `buffer` only asks for the size, as a call
/// with size 0 does.
pub(crate) fn lgetxattr(path: &CStr, name: &CStr, buffer: &mut [u8]) -> std::io::Result<usize> {
    let size = buffer.len();
    let buffer = buffer_ptr(buffer);
    // SAFETY: `path` and `name` are NUL-terminated. `buffer` is null with
    // `size` 0, or points to `size` writable bytes, and the call writes at
    // most `size`.
    answer_size(unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), buffer.cast(), size) })
}

/// `lremovexattr(2)`: removes the extended attribute `name` of the entry at
/// `path`, never following a symlink. An attribute the entry doesn't carry
/// answers `ENODATA`, which the caller decides about.
pub(crate) fn lremovexattr(path: &CStr, name: &CStr) -> std::io::Result<()> {
    // SAFETY: both strings are NUL-terminated and the call only reads them.
    if unsafe { libc::lremovexattr(path.as_ptr(), name.as_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The pointer a size-probing call takes: null for an empty buffer, as a
/// call that only asks for the size has always been made.
fn buffer_ptr(buffer: &mut [u8]) -> *mut u8 {
    if buffer.is_empty() {
        std::ptr::null_mut()
    } else {
        buffer.as_mut_ptr()
    }
}

/// The size a call answered, or the error it set when it answered -1.
fn answer_size(answer: libc::ssize_t) -> std::io::Result<usize> {
    usize::try_from(answer).map_err(|_| std::io::Error::last_os_error())
}

/// `pipe2(2)` with `O_CLOEXEC | O_NONBLOCK`: a pipe whose ends no exec'd
/// guest holds, and whose reader finds nothing rather than waiting where
/// the writer queued nothing.
pub(crate) fn nonblocking_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut pair = [-1; 2];
    // SAFETY: pipe2 writes two descriptors into `pair`, which holds two.
    if unsafe { libc::pipe2(pair.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just opened, they are distinct, and
    // ownership of each is transferred once.
    Ok(unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) })
}

/// One `read(2)` of at most `buffer`'s length from `fd`, answering the
/// bytes it queued. A caller that cares about `EINTR` retries, since only
/// it knows whether waiting again is right.
pub(crate) fn read_once(fd: RawFd, buffer: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: `buffer` points to its length in writable bytes, and the
    // call writes at most that many.
    let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    usize::try_from(read).map_err(|_| std::io::Error::last_os_error())
}

/// The filesystem and status flags of descriptor `fd`'s open file
/// description, as `fstatfs(2)` (`f_type`) and `F_GETFL` answer for the
/// descriptor itself, whatever spelling or bind mount reached it. `None`
/// where the descriptor is closed or won't answer, so the caller treats it
/// as unproved rather than ordinary.
pub(crate) fn descriptor_filesystem_and_status_flags(fd: RawFd) -> Option<(i64, i32)> {
    // SAFETY: fstatfs only reads the descriptor's filesystem into a buffer
    // this call owns, which starts zeroed, and F_GETFL only reads its
    // status flags. Neither call keeps a pointer.
    unsafe {
        let mut statfs: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(fd, &mut statfs) != 0 {
            return None;
        }
        let status_flags = libc::fcntl(fd, libc::F_GETFL);
        if status_flags < 0 {
            return None;
        }
        Some((statfs.f_type, status_flags))
    }
}
