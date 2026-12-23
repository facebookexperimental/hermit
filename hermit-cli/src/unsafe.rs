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
