/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A guest's `siginfo_t`, in a form a syscall handler can hold across
//! `.await`s.
//!
//! Since libc 0.2.190 the Linux `siginfo_t` holds raw pointers
//! (`si_addr`, `si_ptr`, `si_call_addr`, ...) and is neither `Send` nor
//! `Sync`. Neither is an `AddrMut<siginfo_t>` naming one, because Reverie's
//! address types are `Send` only when their pointee is. A handler that keeps
//! either alive across an `.await` makes its future non-`Send`, which the
//! tool's `handle_syscall_event` must be. Detcore copies these values between
//! guest memory and the kernel and never dereferences their pointer fields, so
//! the value is plain data. Read and write it as [`GuestSiginfo`], casting the
//! guest address with `AddrMut::cast`.

use reverie::syscalls::AddrMut;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

const SIZE: usize = std::mem::size_of::<libc::siginfo_t>();

/// A guest `siginfo_t`, held as its bytes; see the module documentation.
///
/// Bytes rather than `libc::siginfo_t`: libc's `siginfo_t` has a
/// `MaybeUninit` pad word and a union, so a copy of one written to the guest
/// could carry uninitialized bytes. These bytes are always initialized: they
/// are zero or were read from guest memory, and only the integer fields below
/// are ever changed.
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable)]
#[repr(C, align(8))]
pub(crate) struct GuestSiginfo([u8; SIZE]);

/// Linux's `siginfo_t` head and the SIGCHLD member of its union, used only
/// for field offsets: three `c_int`s, then a pointer-aligned union whose
/// SIGCHLD member is pid, uid, status, utime and stime.
#[repr(C)]
#[derive(Clone, Copy)]
struct SigchldFields {
    pid: libc::pid_t,
    uid: libc::uid_t,
    status: libc::c_int,
    utime: libc::c_long,
    stime: libc::c_long,
}

#[repr(C)]
union SiginfoFields {
    _alignment: *mut libc::c_void,
    _sigchld: SigchldFields,
}

#[repr(C)]
struct SiginfoHead {
    _base: [libc::c_int; 3],
    fields: SiginfoFields,
}

const SIGNO: usize = std::mem::offset_of!(libc::siginfo_t, si_signo);
const ERRNO: usize = std::mem::offset_of!(libc::siginfo_t, si_errno);
const CODE: usize = std::mem::offset_of!(libc::siginfo_t, si_code);
const FIELDS: usize = std::mem::offset_of!(SiginfoHead, fields);
const PID: usize = FIELDS + std::mem::offset_of!(SigchldFields, pid);
const UID: usize = FIELDS + std::mem::offset_of!(SigchldFields, uid);
const STATUS: usize = FIELDS + std::mem::offset_of!(SigchldFields, status);
const UTIME: usize = FIELDS + std::mem::offset_of!(SigchldFields, utime);
const STIME: usize = FIELDS + std::mem::offset_of!(SigchldFields, stime);

impl GuestSiginfo {
    /// The all-zero value: siginfo_t has no portable initializer, and waitid
    /// leaves all-zero in `infop` when WNOHANG finds no child (POSIX and
    /// Linux).
    pub(crate) fn zeroed() -> Self {
        Self([0; SIZE])
    }

    fn c_int_at(&self, at: usize) -> libc::c_int {
        libc::c_int::from_ne_bytes(self.0[at..at + 4].try_into().expect("four bytes"))
    }

    /// `si_signo`.
    pub(crate) fn signo(&self) -> libc::c_int {
        self.c_int_at(SIGNO)
    }

    /// `si_pid`, as a waitid or SIGCHLD record carries it.
    pub(crate) fn pid(&self) -> libc::pid_t {
        self.c_int_at(PID)
    }

    /// `si_errno`.
    pub(crate) fn errno(&self) -> libc::c_int {
        self.c_int_at(ERRNO)
    }

    /// `si_uid`, as a waitid or SIGCHLD record carries it.
    pub(crate) fn uid(&self) -> libc::uid_t {
        self.c_int_at(UID) as libc::uid_t
    }

    /// `si_status`, as a waitid or SIGCHLD record carries it.
    pub(crate) fn status(&self) -> libc::c_int {
        self.c_int_at(STATUS)
    }

    /// `si_code`.
    pub(crate) fn code(&self) -> libc::c_int {
        self.c_int_at(CODE)
    }

    /// Zeroes `si_utime` and `si_stime`, the host's CPU accounting, and keeps
    /// the rest of the kernel-populated SIGCHLD event.
    pub(crate) fn clear_cpu_accounting(&mut self) {
        let width = std::mem::size_of::<libc::c_long>();
        self.0[UTIME..UTIME + width].fill(0);
        self.0[STIME..STIME + width].fill(0);
    }

    /// Reads a guest `siginfo_t` from `info`.
    pub(crate) fn read<M: MemoryAccess>(
        memory: &M,
        info: AddrMut<'_, GuestSiginfo>,
    ) -> Result<GuestSiginfo, Errno> {
        memory.read_value(info)
    }

    /// Writes this `siginfo_t` to `info`.
    pub(crate) fn write<M: MemoryAccess>(
        &self,
        memory: &mut M,
        info: AddrMut<'_, GuestSiginfo>,
    ) -> Result<(), Errno> {
        memory.write_value(info, self)
    }

    /// Writes an all-zero `siginfo_t` to `info`.
    pub(crate) fn write_zeroed<M: MemoryAccess>(
        memory: &mut M,
        info: AddrMut<'_, GuestSiginfo>,
    ) -> Result<(), Errno> {
        Self::zeroed().write(memory, info)
    }

    /// Builds a SIGCHLD record, for tests.
    #[cfg(test)]
    pub(crate) fn sigchld_for_test(
        code: libc::c_int,
        pid: libc::pid_t,
        uid: libc::uid_t,
        status: libc::c_int,
        [utime, stime]: [libc::c_long; 2],
    ) -> Self {
        let mut info = Self::zeroed();
        info.0[SIGNO..SIGNO + 4].copy_from_slice(&libc::SIGCHLD.to_ne_bytes());
        info.0[CODE..CODE + 4].copy_from_slice(&code.to_ne_bytes());
        info.0[PID..PID + 4].copy_from_slice(&pid.to_ne_bytes());
        info.0[UID..UID + 4].copy_from_slice(&uid.to_ne_bytes());
        info.0[STATUS..STATUS + 4].copy_from_slice(&status.to_ne_bytes());
        info.0[UTIME..UTIME + 8].copy_from_slice(&utime.to_ne_bytes());
        info.0[STIME..STIME + 8].copy_from_slice(&stime.to_ne_bytes());
        info
    }

    /// The raw bytes, for tests.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> &[u8; SIZE] {
        &self.0
    }
}

// The wrapper keeps a handler future `Send` on every libc only if it is
// `Send` and `Sync` even where `libc::siginfo_t` is not, an address typed by
// it is `Send`, and it has `siginfo_t`'s layout so a guest address can be
// cast to it. Checked at compile time.
const _: () = {
    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<GuestSiginfo>;
    let _ = assert_send::<reverie::syscalls::AddrMut<'static, GuestSiginfo>>;
    assert!(std::mem::size_of::<GuestSiginfo>() == std::mem::size_of::<libc::siginfo_t>());
    assert!(std::mem::align_of::<GuestSiginfo>() == std::mem::align_of::<libc::siginfo_t>());
    // `clear_cpu_accounting` clears a `c_long` at each of these offsets.
    assert!(UTIME + std::mem::size_of::<libc::c_long>() <= SIZE);
    assert!(STIME + std::mem::size_of::<libc::c_long>() <= SIZE);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigchld_accessors_match_libc_and_clearing_keeps_the_event() {
        let mut info = GuestSiginfo::sigchld_for_test(libc::CLD_EXITED, 123, 456, 7, [8, 9]);
        // SAFETY: test-only; the bytes are fully initialized and every bit
        // pattern is a valid `siginfo_t` (integers, a pad word and a union).
        let libc_view: libc::siginfo_t = unsafe { std::mem::transmute(*info.bytes()) };
        assert_eq!(libc_view.si_signo, libc::SIGCHLD);
        assert_eq!(libc_view.si_code, libc::CLD_EXITED);
        // SAFETY: a SIGCHLD record, for which libc exposes these union members.
        unsafe {
            assert_eq!(libc_view.si_pid(), 123);
            assert_eq!(libc_view.si_uid(), 456);
            assert_eq!(libc_view.si_status(), 7);
            assert_eq!(libc_view.si_utime(), 8);
            assert_eq!(libc_view.si_stime(), 9);
        }
        assert_eq!(
            (info.signo(), info.code(), info.pid()),
            (libc::SIGCHLD, libc::CLD_EXITED, 123)
        );

        info.clear_cpu_accounting();
        // SAFETY: as above.
        let libc_view: libc::siginfo_t = unsafe { std::mem::transmute(*info.bytes()) };
        // SAFETY: as above.
        unsafe {
            assert_eq!(libc_view.si_pid(), 123, "the event is kept");
            assert_eq!(libc_view.si_status(), 7, "the event is kept");
            assert_eq!(libc_view.si_utime(), 0, "host CPU time is cleared");
            assert_eq!(libc_view.si_stime(), 0, "host CPU time is cleared");
        }
    }
}
