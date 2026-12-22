/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Linux ABI records Detcore writes into guest memory, with every padding
//! byte spelled out as a field.
//!
//! libc's `stat`, `statx` and `statfs` declare their padding and reserved
//! words as `MaybeUninit` fields, and `timex` leaves implicit padding between
//! fields. Copying one of those values into the guest could therefore copy
//! uninitialized bytes. Each mirror here derives `IntoBytes`, so `zerocopy`
//! proves at compile time that it has no padding, and its conversion sets
//! every padding field to zero. The assertions below pin each mirror's size,
//! alignment and the offset of every field it mirrors to the libc type it
//! replaces. (`GuestStatx` does not mirror libc's newest `statx` fields; see
//! its documentation.)
#![expect(
    missing_docs,
    reason = "every public field is the Linux ABI field of the same name in the libc type it mirrors"
)]

use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

/// Asserts that `$mirror` has `$libc`'s size and the same offset for every
/// listed field.
macro_rules! same_layout {
    ($mirror:ty, $libc:ty, [$($field:ident),* $(,)?]) => {
        const _: () = {
            assert!(core::mem::size_of::<$mirror>() == core::mem::size_of::<$libc>());
            assert!(core::mem::align_of::<$mirror>() == core::mem::align_of::<$libc>());
            $(
                assert!(
                    core::mem::offset_of!($mirror, $field) == core::mem::offset_of!($libc, $field)
                );
            )*
        };
    };
}

/// The kernel's `struct stat` on x86-64, with its padding as fields.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestStat {
    pub st_dev: libc::dev_t,
    pub st_ino: libc::ino_t,
    pub st_nlink: libc::nlink_t,
    pub st_mode: libc::mode_t,
    pub st_uid: libc::uid_t,
    pub st_gid: libc::gid_t,
    pad0: i32,
    pub st_rdev: libc::dev_t,
    pub st_size: libc::off_t,
    pub st_blksize: libc::blksize_t,
    pub st_blocks: libc::blkcnt_t,
    pub st_atime: libc::time_t,
    pub st_atime_nsec: i64,
    pub st_mtime: libc::time_t,
    pub st_mtime_nsec: i64,
    pub st_ctime: libc::time_t,
    pub st_ctime_nsec: i64,
    unused: [i64; 3],
}

/// The kernel's `struct stat` on aarch64 (the asm-generic layout), with its
/// padding as fields.
#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestStat {
    pub st_dev: libc::dev_t,
    pub st_ino: libc::ino_t,
    pub st_mode: libc::mode_t,
    pub st_nlink: libc::nlink_t,
    pub st_uid: libc::uid_t,
    pub st_gid: libc::gid_t,
    pub st_rdev: libc::dev_t,
    pad1: libc::dev_t,
    pub st_size: libc::off_t,
    pub st_blksize: libc::blksize_t,
    pad2: i32,
    pub st_blocks: libc::blkcnt_t,
    pub st_atime: libc::time_t,
    pub st_atime_nsec: libc::c_long,
    pub st_mtime: libc::time_t,
    pub st_mtime_nsec: libc::c_long,
    pub st_ctime: libc::time_t,
    pub st_ctime_nsec: libc::c_long,
    unused: [i32; 2],
}

same_layout!(
    GuestStat,
    libc::stat,
    [
        st_dev,
        st_ino,
        st_nlink,
        st_mode,
        st_uid,
        st_gid,
        st_rdev,
        st_size,
        st_blksize,
        st_blocks,
        st_atime,
        st_atime_nsec,
        st_mtime,
        st_mtime_nsec,
        st_ctime,
        st_ctime_nsec,
    ]
);

impl From<&libc::stat> for GuestStat {
    /// Copies every named field; the padding fields are zero.
    fn from(st: &libc::stat) -> Self {
        Self {
            st_dev: st.st_dev,
            st_ino: st.st_ino,
            st_nlink: st.st_nlink,
            st_mode: st.st_mode,
            st_uid: st.st_uid,
            st_gid: st.st_gid,
            st_rdev: st.st_rdev,
            st_size: st.st_size,
            st_blksize: st.st_blksize,
            st_blocks: st.st_blocks,
            st_atime: st.st_atime,
            st_atime_nsec: st.st_atime_nsec,
            st_mtime: st.st_mtime,
            st_mtime_nsec: st.st_mtime_nsec,
            st_ctime: st.st_ctime,
            st_ctime_nsec: st.st_ctime_nsec,
            ..Self::default()
        }
    }
}

/// `struct statx_timestamp`, with its padding as a field.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestStatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    pad: i32,
}

same_layout!(
    GuestStatxTimestamp,
    libc::statx_timestamp,
    [tv_sec, tv_nsec]
);

/// `struct statx`, with its padding and reserved words as fields.
///
/// Only the fields up to `stx_dio_offset_align` are mirrored. `reserved`
/// covers the rest of the record, which is written as zero: the fields libc
/// 0.2.191 names after `stx_dio_offset_align` (`stx_subvol`,
/// `stx_atomic_write_unit_min`, `stx_atomic_write_unit_max`,
/// `stx_atomic_write_segments_max`, `stx_dio_read_offset_align` and
/// `stx_atomic_write_unit_max_opt`) and the spare words after them. Detcore
/// models none of them, so `From<&libc::statx>` drops them. Its callers
/// convert values whose tail is already zero: a `DetStat` conversion, or a
/// replayed `StatxBuf`, which never recorded that tail.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestStatx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    pad1: u16,
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: GuestStatxTimestamp,
    pub stx_btime: GuestStatxTimestamp,
    pub stx_ctime: GuestStatxTimestamp,
    pub stx_mtime: GuestStatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
    /// Fields after `stx_dio_offset_align` that Detcore does not model; zero.
    reserved: [u64; 12],
}

same_layout!(
    GuestStatx,
    libc::statx,
    [
        stx_mask,
        stx_blksize,
        stx_attributes,
        stx_nlink,
        stx_uid,
        stx_gid,
        stx_mode,
        stx_ino,
        stx_size,
        stx_blocks,
        stx_attributes_mask,
        stx_atime,
        stx_btime,
        stx_ctime,
        stx_mtime,
        stx_rdev_major,
        stx_rdev_minor,
        stx_dev_major,
        stx_dev_minor,
        stx_mnt_id,
        stx_dio_mem_align,
        stx_dio_offset_align,
    ]
);

impl From<&libc::statx_timestamp> for GuestStatxTimestamp {
    fn from(ts: &libc::statx_timestamp) -> Self {
        Self {
            tv_sec: ts.tv_sec,
            tv_nsec: ts.tv_nsec,
            pad: 0,
        }
    }
}

impl From<&libc::statx> for GuestStatx {
    /// Copies every field through `stx_dio_offset_align`; padding and the
    /// newer fields Detcore does not model are zero.
    fn from(st: &libc::statx) -> Self {
        Self {
            stx_mask: st.stx_mask,
            stx_blksize: st.stx_blksize,
            stx_attributes: st.stx_attributes,
            stx_nlink: st.stx_nlink,
            stx_uid: st.stx_uid,
            stx_gid: st.stx_gid,
            stx_mode: st.stx_mode,
            stx_ino: st.stx_ino,
            stx_size: st.stx_size,
            stx_blocks: st.stx_blocks,
            stx_attributes_mask: st.stx_attributes_mask,
            stx_atime: (&st.stx_atime).into(),
            stx_btime: (&st.stx_btime).into(),
            stx_ctime: (&st.stx_ctime).into(),
            stx_mtime: (&st.stx_mtime).into(),
            stx_rdev_major: st.stx_rdev_major,
            stx_rdev_minor: st.stx_rdev_minor,
            stx_dev_major: st.stx_dev_major,
            stx_dev_minor: st.stx_dev_minor,
            stx_mnt_id: st.stx_mnt_id,
            stx_dio_mem_align: st.stx_dio_mem_align,
            stx_dio_offset_align: st.stx_dio_offset_align,
            ..Self::default()
        }
    }
}

// On musl, Reverie's `linux_abi::Statx` and `linux_abi::StatxTimestamp` are
// its own `StatxBuf` and `StatxTimestamp`, not libc's (on glibc they are
// libc's `statx` and `statx_timestamp`, converted above), so the statx paths
// convert those.

#[cfg(target_env = "musl")]
impl From<&reverie::syscalls::linux_abi::StatxTimestamp> for GuestStatxTimestamp {
    fn from(ts: &reverie::syscalls::linux_abi::StatxTimestamp) -> Self {
        Self {
            tv_sec: ts.tv_sec,
            tv_nsec: ts.tv_nsec,
            pad: 0,
        }
    }
}

#[cfg(target_env = "musl")]
impl From<&reverie::syscalls::linux_abi::Statx> for GuestStatx {
    /// Copies every field `StatxBuf` names, through `stx_mnt_id`. It names
    /// no `stx_dio_mem_align` or `stx_dio_offset_align`, so they are zero, as
    /// the `DetStat` conversion leaves them on glibc; padding and the newer
    /// fields Detcore does not model are zero too.
    fn from(st: &reverie::syscalls::linux_abi::Statx) -> Self {
        Self {
            stx_mask: st.stx_mask,
            stx_blksize: st.stx_blksize,
            stx_attributes: st.stx_attributes,
            stx_nlink: st.stx_nlink,
            stx_uid: st.stx_uid,
            stx_gid: st.stx_gid,
            stx_mode: st.stx_mode,
            stx_ino: st.stx_ino,
            stx_size: st.stx_size,
            stx_blocks: st.stx_blocks,
            stx_attributes_mask: st.stx_attributes_mask,
            stx_atime: (&st.stx_atime).into(),
            stx_btime: (&st.stx_btime).into(),
            stx_ctime: (&st.stx_ctime).into(),
            stx_mtime: (&st.stx_mtime).into(),
            stx_rdev_major: st.stx_rdev_major,
            stx_rdev_minor: st.stx_rdev_minor,
            stx_dev_major: st.stx_dev_major,
            stx_dev_minor: st.stx_dev_minor,
            stx_mnt_id: st.stx_mnt_id,
            ..Self::default()
        }
    }
}

/// The type of `libc::statfs`'s word fields (`f_type`, `f_bsize`,
/// `f_namelen`, `f_frsize`, `f_flags` and the spare words) on this target.
/// glibc names it `__fsword_t`, an `i64` on 64-bit targets; musl's libc has
/// no `__fsword_t` and declares those fields `c_ulong`. Either way it is the
/// kernel's 8-byte `__statfs_word`, so `GuestStatfs`'s bytes are the same on
/// both; `files.rs` names `f_type` the same way.
#[cfg(not(target_env = "musl"))]
pub type FsWord = libc::__fsword_t;
/// The type of `libc::statfs`'s word fields on this target (see above).
#[cfg(target_env = "musl")]
pub type FsWord = libc::c_ulong;

/// `w`, the kernel's word as an `i64`, as this target's `FsWord`: the same 8
/// bytes.
#[cfg(not(target_env = "musl"))]
const fn fs_word(w: i64) -> FsWord {
    w
}
/// `w`, the kernel's word as an `i64`, as this target's `FsWord`: the same 8
/// bytes.
#[cfg(target_env = "musl")]
const fn fs_word(w: i64) -> FsWord {
    w.cast_unsigned()
}

/// The kernel's `struct statfs` on 64-bit Linux (include/uapi/asm-generic/
/// statfs.h): `f_flags` and the four spare words after it are fields. libc's
/// `statfs` folds all five words into one private `MaybeUninit` field; its
/// `statfs64`, the same record on 64-bit targets, names them.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestStatfs {
    pub f_type: FsWord,
    pub f_bsize: FsWord,
    pub f_blocks: libc::fsblkcnt_t,
    pub f_bfree: libc::fsblkcnt_t,
    pub f_bavail: libc::fsblkcnt_t,
    pub f_files: libc::fsfilcnt_t,
    pub f_ffree: libc::fsfilcnt_t,
    /// The two `int`s of `fsid_t`.
    pub f_fsid: [i32; 2],
    pub f_namelen: FsWord,
    pub f_frsize: FsWord,
    /// Mount flags (`ST_*`). Linux sets `ST_VALID` in every value it reports.
    pub f_flags: FsWord,
    spare: [FsWord; 4],
}

same_layout!(
    GuestStatfs,
    libc::statfs,
    [
        f_type, f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree, f_fsid, f_namelen,
        f_frsize,
    ]
);
same_layout!(
    GuestStatfs,
    libc::statfs64,
    [
        f_type, f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree, f_fsid, f_namelen,
        f_frsize, f_flags,
    ]
);

impl GuestStatfs {
    /// Copies every named field of `sf` except `f_fsid`, whose words libc
    /// keeps private, and takes `f_flags`, which libc's `statfs` also keeps
    /// private, from the caller (word 10 of the kernel's record, as an `i64`
    /// on every target). `f_fsid` and the spare words are zero.
    pub fn from_libc_without_fsid(sf: &libc::statfs, f_flags: i64) -> Self {
        Self {
            f_type: sf.f_type,
            f_bsize: sf.f_bsize,
            f_blocks: sf.f_blocks,
            f_bfree: sf.f_bfree,
            f_bavail: sf.f_bavail,
            f_files: sf.f_files,
            f_ffree: sf.f_ffree,
            f_namelen: sf.f_namelen,
            f_frsize: sf.f_frsize,
            f_flags: fs_word(f_flags),
            ..Self::default()
        }
    }
}

/// `struct timeval` on 64-bit Linux.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestTimeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

same_layout!(GuestTimeval, libc::timeval, [tv_sec, tv_usec]);

impl From<GuestTimeval> for libc::timeval {
    fn from(tv: GuestTimeval) -> Self {
        libc::timeval {
            tv_sec: tv.tv_sec,
            tv_usec: tv.tv_usec,
        }
    }
}

/// `struct timespec` on 64-bit Linux.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

same_layout!(GuestTimespec, libc::timespec, [tv_sec, tv_nsec]);

impl From<GuestTimespec> for libc::timespec {
    fn from(ts: GuestTimespec) -> Self {
        libc::timespec {
            tv_sec: ts.tv_sec,
            tv_nsec: ts.tv_nsec,
        }
    }
}

/// The kernel's `struct user_msghdr` on 64-bit Linux, with the padding after
/// `msg_namelen` and `msg_flags` as fields. Pointers are guest addresses.
/// `msg_iovlen` and `msg_controllen` are the kernel's 8-byte `size_t` words;
/// see `msghdr_lengths` for libc's declarations of them.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestMsghdr {
    pub msg_name: usize,
    pub msg_namelen: libc::socklen_t,
    pad0: u32,
    pub msg_iov: usize,
    pub msg_iovlen: usize,
    pub msg_control: usize,
    pub msg_controllen: usize,
    pub msg_flags: libc::c_int,
    pad1: u32,
}

same_layout!(
    GuestMsghdr,
    libc::msghdr,
    [
        msg_name,
        msg_namelen,
        msg_iov,
        msg_iovlen,
        msg_control,
        msg_controllen,
        msg_flags,
    ]
);

/// `msg`'s `msg_iovlen` and `msg_controllen` as the kernel's `size_t` words.
/// glibc declares both `size_t`.
#[cfg(not(target_env = "musl"))]
fn msghdr_lengths(msg: &libc::msghdr) -> (usize, usize) {
    (msg.msg_iovlen, msg.msg_controllen)
}
/// `msg`'s `msg_iovlen` and `msg_controllen` as the kernel's `size_t` words.
/// musl declares them `int` and `socklen_t`, each followed by a padding word
/// that its own `sendmsg` and `recvmsg` zero, so on little-endian targets the
/// kernel's word is the 32-bit value zero-extended.
#[cfg(target_env = "musl")]
fn msghdr_lengths(msg: &libc::msghdr) -> (usize, usize) {
    (
        msg.msg_iovlen.cast_unsigned() as usize,
        msg.msg_controllen as usize,
    )
}

impl From<&libc::msghdr> for GuestMsghdr {
    /// Copies every named field (pointers as addresses); padding is zero.
    fn from(msg: &libc::msghdr) -> Self {
        let (msg_iovlen, msg_controllen) = msghdr_lengths(msg);
        Self {
            msg_name: msg.msg_name as usize,
            msg_namelen: msg.msg_namelen,
            msg_iov: msg.msg_iov as usize,
            msg_iovlen,
            msg_control: msg.msg_control as usize,
            msg_controllen,
            msg_flags: msg.msg_flags,
            ..Self::default()
        }
    }
}

/// `struct sockaddr_nl`, with libc's `MaybeUninit` pad word as a field.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestSockaddrNl {
    pub nl_family: libc::sa_family_t,
    pub nl_pad: u16,
    pub nl_pid: u32,
    pub nl_groups: u32,
}

same_layout!(
    GuestSockaddrNl,
    libc::sockaddr_nl,
    [nl_family, nl_pid, nl_groups]
);

/// `struct ucred`, the `SO_PEERCRED` value.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestUcred {
    pub pid: libc::pid_t,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
}

same_layout!(GuestUcred, libc::ucred, [pid, uid, gid]);

impl From<GuestUcred> for libc::ucred {
    fn from(cred: GuestUcred) -> Self {
        libc::ucred {
            pid: cred.pid,
            uid: cred.uid,
            gid: cred.gid,
        }
    }
}

/// The kernel's `struct __kernel_timex` on 64-bit Linux, with the padding
/// after `modes`, `status` and `shift` as fields.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable
)]
pub struct GuestTimex {
    pub modes: u32,
    pad0: i32,
    pub offset: i64,
    pub freq: i64,
    pub maxerror: i64,
    pub esterror: i64,
    pub status: i32,
    pad1: i32,
    pub constant: i64,
    pub precision: i64,
    pub tolerance: i64,
    pub time: GuestTimeval,
    pub tick: i64,
    pub ppsfreq: i64,
    pub jitter: i64,
    pub shift: i32,
    pad2: i32,
    pub stabil: i64,
    pub jitcnt: i64,
    pub calcnt: i64,
    pub errcnt: i64,
    pub stbcnt: i64,
    pub tai: i32,
    unused: [i32; 11],
}

same_layout!(
    GuestTimex,
    libc::timex,
    [
        modes, offset, freq, maxerror, esterror, status, constant, precision, tolerance, time,
        tick, ppsfreq, jitter, shift, stabil, jitcnt, calcnt, errcnt, stbcnt, tai,
    ]
);

#[cfg(test)]
impl GuestTimex {
    /// Whether the three padding words and the eleven unused words are zero.
    pub fn padding_is_zero(&self) -> bool {
        self.pad0 == 0 && self.pad1 == 0 && self.pad2 == 0 && self.unused == [0; 11]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte ranges of `T` that are padding in the libc type: every byte not
    /// covered by one of the listed `(offset, size)` named fields.
    fn padding_ranges(size: usize, named: &[(usize, usize)]) -> Vec<usize> {
        (0..size)
            .filter(|byte| !named.iter().any(|&(at, len)| (at..at + len).contains(byte)))
            .collect()
    }

    macro_rules! named_fields {
        ($ty:ty, $value:expr, [$($field:ident),* $(,)?]) => {
            vec![$((core::mem::offset_of!($ty, $field), core::mem::size_of_val(&$value.$field))),*]
        };
    }

    /// Whether every byte of every listed `(offset, size)` field is 0xff.
    fn all_ones(bytes: &[u8], named: &[(usize, usize)]) -> bool {
        named
            .iter()
            .all(|&(at, len)| bytes[at..at + len].iter().all(|&b| b == 0xff))
    }

    /// For each libc conversion (stat, statx, statfs, msghdr), from a source
    /// whose bytes are all ones: every named field the mirror models arrives
    /// as all ones, and every other byte, padding in libc, is zero. These are
    /// the bytes the guest receives. `GuestTimex` has no libc conversion: the
    /// test checks that a mirror built from its named fields has zero padding.
    #[test]
    fn mirrors_write_zero_into_every_padding_byte() {
        // SAFETY: libc's stat, statx and statfs are integers, integer arrays
        // and `MaybeUninit` padding words, so the all-0xff pattern is valid.
        let stat: libc::stat =
            unsafe { core::mem::transmute([0xffu8; core::mem::size_of::<libc::stat>()]) };
        let guest = GuestStat::from(&stat);
        let named = named_fields!(
            GuestStat,
            guest,
            [
                st_dev,
                st_ino,
                st_nlink,
                st_mode,
                st_uid,
                st_gid,
                st_rdev,
                st_size,
                st_blksize,
                st_blocks,
                st_atime,
                st_atime_nsec,
                st_mtime,
                st_mtime_nsec,
                st_ctime,
                st_ctime_nsec,
            ]
        );
        let pads = padding_ranges(core::mem::size_of::<GuestStat>(), &named);
        assert!(!pads.is_empty(), "libc::stat has padding words to check");
        assert!(
            pads.iter().all(|&byte| guest.as_bytes()[byte] == 0),
            "stat padding is zero"
        );
        assert!(
            all_ones(guest.as_bytes(), &named),
            "stat named fields are copied"
        );

        // SAFETY: as above.
        let statx: libc::statx =
            unsafe { core::mem::transmute([0xffu8; core::mem::size_of::<libc::statx>()]) };
        let guest = GuestStatx::from(&statx);
        let mut named = named_fields!(
            GuestStatx,
            guest,
            [
                stx_mask,
                stx_blksize,
                stx_attributes,
                stx_nlink,
                stx_uid,
                stx_gid,
                stx_mode,
                stx_ino,
                stx_size,
                stx_blocks,
                stx_attributes_mask,
                stx_rdev_major,
                stx_rdev_minor,
                stx_dev_major,
                stx_dev_minor,
                stx_mnt_id,
                stx_dio_mem_align,
                stx_dio_offset_align,
            ]
        );
        for at in [
            core::mem::offset_of!(GuestStatx, stx_atime),
            core::mem::offset_of!(GuestStatx, stx_btime),
            core::mem::offset_of!(GuestStatx, stx_ctime),
            core::mem::offset_of!(GuestStatx, stx_mtime),
        ] {
            named.push((at + core::mem::offset_of!(GuestStatxTimestamp, tv_sec), 8));
            named.push((at + core::mem::offset_of!(GuestStatxTimestamp, tv_nsec), 4));
        }
        let pads = padding_ranges(core::mem::size_of::<GuestStatx>(), &named);
        assert!(
            pads.iter().all(|&byte| guest.as_bytes()[byte] == 0),
            "statx padding, and the unmodelled tail, are zero"
        );
        assert!(
            all_ones(guest.as_bytes(), &named),
            "statx named fields are copied"
        );

        // SAFETY: as above.
        let statfs: libc::statfs =
            unsafe { core::mem::transmute([0xffu8; core::mem::size_of::<libc::statfs>()]) };
        let guest = GuestStatfs::from_libc_without_fsid(&statfs, -1);
        let named = named_fields!(
            GuestStatfs,
            guest,
            [
                f_type, f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree, f_namelen,
                f_frsize, f_flags,
            ]
        );
        let pads = padding_ranges(core::mem::size_of::<GuestStatfs>(), &named);
        assert_eq!(pads.len(), 8 + 4 * 8, "f_fsid and the four spare words");
        assert!(
            pads.iter().all(|&byte| guest.as_bytes()[byte] == 0),
            "statfs fsid and spare words are zero"
        );
        assert!(
            all_ones(guest.as_bytes(), &named),
            "statfs named fields, f_flags included, are copied"
        );

        // No libc conversion: the mirror is built from its named fields.
        let timex = GuestTimex {
            modes: u32::MAX,
            status: -1,
            shift: -1,
            tai: -1,
            ..GuestTimex::default()
        };
        let named = named_fields!(
            GuestTimex,
            timex,
            [
                modes, offset, freq, maxerror, esterror, status, constant, precision, tolerance,
                time, tick, ppsfreq, jitter, shift, stabil, jitcnt, calcnt, errcnt, stbcnt, tai,
            ]
        );
        let pads = padding_ranges(core::mem::size_of::<GuestTimex>(), &named);
        assert_eq!(
            pads.len(),
            3 * 4 + 11 * 4,
            "timex has three padding words and eleven unused ones"
        );
        assert!(
            pads.iter().all(|&byte| timex.as_bytes()[byte] == 0),
            "timex padding is zero"
        );

        // SAFETY: libc's msghdr is raw pointers and integers, so the all-0xff
        // pattern (pointers included, never dereferenced) is valid.
        let msghdr: libc::msghdr =
            unsafe { core::mem::transmute([0xffu8; core::mem::size_of::<libc::msghdr>()]) };
        let guest = GuestMsghdr::from(&msghdr);
        let named = named_fields!(
            GuestMsghdr,
            guest,
            [
                msg_name,
                msg_namelen,
                msg_iov,
                msg_iovlen,
                msg_control,
                msg_controllen,
                msg_flags,
            ]
        );
        let pads = padding_ranges(core::mem::size_of::<GuestMsghdr>(), &named);
        assert_eq!(pads.len(), 2 * 4, "msghdr has two padding words");
        assert!(
            pads.iter().all(|&byte| guest.as_bytes()[byte] == 0),
            "msghdr padding is zero"
        );
        #[cfg(not(target_env = "musl"))]
        assert!(
            all_ones(guest.as_bytes(), &named),
            "every named msghdr field is copied"
        );
        // musl declares `msg_iovlen` `int` and `msg_controllen` `socklen_t`;
        // `msghdr_lengths` zero-extends each 32-bit value into the kernel's
        // `size_t` word, so from all ones each reads `u32::MAX`.
        #[cfg(target_env = "musl")]
        {
            assert_eq!(
                guest.msg_iovlen,
                u32::MAX as usize,
                "msg_iovlen is zero-extended"
            );
            assert_eq!(
                guest.msg_controllen,
                u32::MAX as usize,
                "msg_controllen is zero-extended"
            );
            let copied = named_fields!(
                GuestMsghdr,
                guest,
                [msg_name, msg_namelen, msg_iov, msg_control, msg_flags]
            );
            assert!(
                all_ones(guest.as_bytes(), &copied),
                "every other named msghdr field is copied"
            );
        }
    }
}
