/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Detcore's typed copies of Linux ABI records between itself and guest
//! memory, behind a safe API.
//!
//! reverie-memory's checked `read_value` / `write_value` need zerocopy's
//! layout traits, which a foreign `libc` type cannot implement. Its unchecked
//! forms (`read_value_unchecked` and friends) are `unsafe` and take the
//! layout contract from the caller. This module makes that contract a type
//! property, checked once per type, so that the rest of Detcore copies these
//! records with safe calls:
//!
//! - [`GuestRead`]: every bit pattern is a valid value. Each impl argues it
//!   from the type's fields on every target Detcore builds for.
//! - [`GuestWrite`]: every byte of every value is initialized: no padding, no
//!   field that can hold uninitialized bytes. Each impl comes from
//!   `padding_free!`, which proves at compile time, on the target being
//!   built, that the type's fields tile it from its first byte to its last
//!   with no gap, and that every field's own type is `GuestWrite`. A type
//!   that has padding on some target does not compile there.
//! - Each trait has its own seal: `GuestRead` requires `sealed::Read` and
//!   `GuestWrite` requires `sealed::Write`, two traits in a private module
//!   that only this module can name. This module grants each seal only in
//!   the same macro arm or impl that implements its trait, so every type that
//!   carries a seal already has the matching trait. A further impl of either
//!   trait anywhere is then refused by the compiler: for a type that has the
//!   seal, as a conflicting impl; for a type that lacks it, because the
//!   supertrait bound fails. In particular no other module can make a
//!   read-only type such as `libc::flock` or `libc::rusage` writable. The
//!   compile-time checks at the end of this file assert this for every type
//!   here.
//!
//! `libc::rusage` is read through [`GuestRead`] but written only by
//! [`write_rusage`], which builds the record zeroed in place: on musl it has a
//! private `MaybeUninit` field, so it is not `GuestWrite` on every target.
//!
//! A guest `sigevent` is read as [`GuestSigevent`], a Detcore-owned mirror of
//! the kernel's record, not as `libc::sigevent`, whose private union storage
//! libc may change.

use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::linux_abi::Mmsghdr;
use reverie::syscalls::linux_abi::Msghdr;
use reverie::syscalls::linux_abi::Statx;

mod sealed {
    /// The supertrait of [`super::GuestRead`]. Only the parent module can
    /// name it, and it implements it only beside a `GuestRead` impl, so only
    /// the parent module can implement `GuestRead`.
    pub trait Read {}

    /// The supertrait of [`super::GuestWrite`]. Only the parent module can
    /// name it, and it implements it only beside a `GuestWrite` impl, so only
    /// the parent module can implement `GuestWrite`.
    pub trait Write {}
}

/// A type every bit pattern of which is a valid and safe value.
///
/// # Safety
///
/// Every sequence of `size_of::<Self>()` bytes must form a valid and safe
/// `Self` on every target Detcore builds for, under Rust's rules for valid
/// values. That excludes, at any depth, `bool`, `char`, enums without a
/// variant for every value, references, function pointers, `NonZero*`,
/// `NonNull`, and any type whose methods or `Drop` rely on its field values.
/// Raw pointers are allowed: any bit pattern is a valid raw pointer, with no
/// provenance. Detcore never dereferences a raw pointer read through this
/// trait; it uses its value only as an address or an integer.
///
/// TODO(zerocopy-mirror): these impls are argued by hand. The plan for reads
/// is Detcore-owned mirrors that derive zerocopy's `FromBytes`, so that the
/// compiler checks them as `padding_free!` checks writes; [`GuestSigevent`]
/// is a first mirror, argued by hand for now.
pub(crate) unsafe trait GuestRead: sealed::Read {}

/// A type every byte of every value of which is initialized.
///
/// # Safety
///
/// `Self` must have no padding (including trailing padding), no field that
/// can hold uninitialized bytes, and no interior mutability, on the target
/// being built. Implemented only by `padding_free!`, which checks the first
/// two at compile time, and for primitive integers, raw pointers and arrays
/// of `GuestWrite` types.
pub(crate) unsafe trait GuestWrite: sealed::Write {}

/// Safe typed copies between Detcore and guest memory, for the types this
/// module has proven.
pub(crate) trait GuestCopies: MemoryAccess {
    /// Reads one `T` from guest memory.
    fn read_plain<'a, A, T>(&self, addr: A) -> Result<T, Errno>
    where
        A: Into<Addr<'a, T>>,
        T: GuestRead + 'a,
    {
        // SAFETY: `read_value_unchecked` requires every sequence of
        // `size_of::<T>()` bytes to be a valid and safe `T`, which is
        // exactly `GuestRead`'s contract.
        unsafe { self.read_value_unchecked(addr) }
    }

    /// Reads `buf.len()` consecutive `T`s from guest memory into `buf`.
    fn read_plain_values<T>(&self, addr: Addr<T>, buf: &mut [T]) -> Result<(), Errno>
    where
        T: GuestRead,
    {
        // SAFETY: `read_values_unchecked` has `read_value_unchecked`'s
        // requirement on `T`, which `GuestRead` guarantees.
        unsafe { self.read_values_unchecked(addr, buf) }
    }

    /// Writes one `T` to guest memory.
    fn write_plain<'a, A, T>(&mut self, addr: A, value: &T) -> Result<(), Errno>
    where
        A: Into<AddrMut<'a, T>>,
        T: GuestWrite + 'a,
    {
        // SAFETY: `write_value_unchecked` requires every byte of `*value` to
        // be initialized, with no interior mutability; `GuestWrite`
        // guarantees both for every value of `T`.
        unsafe { self.write_value_unchecked(addr, value) }
    }

    /// Writes the `T`s of `buf` consecutively to guest memory.
    fn write_plain_values<T>(&mut self, addr: AddrMut<T>, buf: &[T]) -> Result<(), Errno>
    where
        T: GuestWrite,
    {
        // SAFETY: `write_values_unchecked` requires every byte of every
        // element of `buf` to be initialized, which `GuestWrite` guarantees.
        unsafe { self.write_values_unchecked(addr, buf) }
    }
}

impl<M: MemoryAccess> GuestCopies for M {}

/// The resource usage Detcore reports to a guest: CPU times and peak RSS.
/// Every other `rusage` counter is host-dependent, so Detcore reports zero.
pub(crate) struct ReportedUsage {
    /// `ru_utime`.
    pub(crate) user: libc::timeval,
    /// `ru_stime`.
    pub(crate) system: libc::timeval,
    /// `ru_maxrss`, in kilobytes.
    pub(crate) max_rss_kb: libc::c_long,
}

impl ReportedUsage {
    /// No CPU time and no RSS: the whole record is zero.
    pub(crate) const ZERO: Self = Self {
        user: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        system: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        max_rss_kb: 0,
    };
}

/// Writes a `libc::rusage` holding `usage`, with every other byte zero.
///
/// The record is zeroed in place and its three fields are then stored
/// through the pointer, so every byte is initialized when its bytes are
/// handed to guest memory, including the private `MaybeUninit` field musl's
/// `rusage` has. No typed copy of the whole record is made, so no zeroed
/// byte can be lost to one. The guest sees the same three field values and a
/// zero remainder as before; what is stronger is that every byte of the
/// record is now initialized by construction (a `mem::zeroed()` record later
/// copied as a whole did not guarantee that for musl's private field).
pub(crate) fn write_rusage<'a, M, A>(
    memory: &mut M,
    addr: A,
    usage: &ReportedUsage,
) -> Result<(), Errno>
where
    M: MemoryAccess,
    A: Into<AddrMut<'a, libc::rusage>>,
{
    let mut record = core::mem::MaybeUninit::<libc::rusage>::uninit();
    let record_ptr = record.as_mut_ptr();

    // SAFETY: `record_ptr` points to a live local, valid and aligned for
    // writes of one `libc::rusage`.
    unsafe { record_ptr.write_bytes(0, 1) };

    // SAFETY: `record_ptr` points to a live, exclusively owned and fully
    // zeroed `libc::rusage`, so each place below is valid for a write of its
    // field's type. Storing a field writes only that field's bytes; every
    // other byte keeps its zero.
    unsafe {
        (*record_ptr).ru_utime = usage.user;
        (*record_ptr).ru_stime = usage.system;
        (*record_ptr).ru_maxrss = usage.max_rss_kb;
    }

    // SAFETY: `record_ptr` points to `size_of::<libc::rusage>()` bytes of a
    // live local, every one initialized: zeroed above, then partly
    // overwritten by the two `timeval`s (which `padding_free!` below proves
    // have no padding on this target) and a `c_long`. `u8` has alignment 1,
    // and `record` is not touched again while the slice lives.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            record_ptr.cast::<u8>(),
            core::mem::size_of::<libc::rusage>(),
        )
    };
    memory.write_exact(addr.into().cast::<u8>(), bytes)
}

/// The guest's `struct sigevent`, as the kernel copies it in for
/// `timer_create` (`SIGEV_MAX_SIZE` bytes): a `sigval`, three `c_int`s, then
/// the rest of the kernel's union, here as plain `c_int`s.
///
/// Detcore reads this mirror instead of `libc::sigevent`. libc declares the
/// kernel's union as a private `Padding` array; glibc's version of that union
/// holds a function pointer and a `pthread_attr_t *`. A libc release could
/// expose those as typed fields with the same size, and nothing outside libc
/// could see it, so `GuestRead` for `libc::sigevent` would rest on libc's
/// private representation. This mirror's fields are integers and one raw
/// pointer by construction, and the checks below pin each named field's
/// offset and type, and the size, to `libc::sigevent`'s public fields.
#[repr(C)]
pub(crate) struct GuestSigevent {
    /// `sigev_value`: the `sigval` union of an `int` and a `void *`, as the
    /// pointer member (libc declares `sigval` as a struct of one
    /// `sival_ptr: *mut c_void`).
    pub(crate) sigev_value: *mut libc::c_void,
    /// `sigev_signo`.
    pub(crate) sigev_signo: libc::c_int,
    /// `sigev_notify`.
    pub(crate) sigev_notify: libc::c_int,
    /// `sigev_notify_thread_id`: the first `int` of the kernel's union.
    pub(crate) sigev_notify_thread_id: libc::c_int,
    /// The rest of the kernel's union, which Detcore does not read.
    _rest: [libc::c_int; SIGEVENT_REST],
}

/// The `c_int`s of the kernel's union after `sigev_notify_thread_id`, as libc
/// declares them.
#[cfg(target_pointer_width = "64")]
const SIGEVENT_REST: usize = 11;
#[cfg(target_pointer_width = "32")]
const SIGEVENT_REST: usize = 12;

// The mirror has `libc::sigevent`'s size, and each named field the offset of
// `libc::sigevent`'s public field of the same name.
const _: () = {
    assert!(
        core::mem::size_of::<GuestSigevent>() == core::mem::size_of::<libc::sigevent>(),
        "GuestSigevent and libc::sigevent differ in size",
    );
    assert!(
        core::mem::offset_of!(GuestSigevent, sigev_value)
            == core::mem::offset_of!(libc::sigevent, sigev_value),
        "GuestSigevent.sigev_value is not at libc::sigevent's offset",
    );
    assert!(
        core::mem::offset_of!(GuestSigevent, sigev_signo)
            == core::mem::offset_of!(libc::sigevent, sigev_signo),
        "GuestSigevent.sigev_signo is not at libc::sigevent's offset",
    );
    assert!(
        core::mem::offset_of!(GuestSigevent, sigev_notify)
            == core::mem::offset_of!(libc::sigevent, sigev_notify),
        "GuestSigevent.sigev_notify is not at libc::sigevent's offset",
    );
    assert!(
        core::mem::offset_of!(GuestSigevent, sigev_notify_thread_id)
            == core::mem::offset_of!(libc::sigevent, sigev_notify_thread_id),
        "GuestSigevent.sigev_notify_thread_id is not at libc::sigevent's offset",
    );
    assert!(
        core::mem::size_of::<libc::sigval>() == core::mem::size_of::<*mut libc::c_void>(),
        "libc::sigval is not one pointer",
    );
};

// Each named field has the type of `libc::sigevent`'s public field (for
// `sigev_value`, of `sigval`'s one pointer member). Type-checked, never
// called.
const _: fn(&libc::sigevent) -> GuestSigevent = |event| GuestSigevent {
    sigev_value: event.sigev_value.sival_ptr,
    sigev_signo: event.sigev_signo,
    sigev_notify: event.sigev_notify,
    sigev_notify_thread_id: event.sigev_notify_thread_id,
    _rest: [0; SIGEVENT_REST],
};

/// `size_of` of the field a projection selects. Used by `padding_free!` so
/// that every size comes from the field's real type on this target.
const fn field_size<T, F>(_projection: fn(&T) -> &F) -> usize {
    core::mem::size_of::<F>()
}

/// Requires the type of the field a projection selects to be `GuestWrite`.
/// `padding_free!` names it inside a closure that is type-checked but never
/// called.
fn field_is_guest_write<T, F: GuestWrite>(_projection: fn(&T) -> &F) {}

/// Implements [`GuestWrite`], and grants `sealed::Write`, for a struct after
/// proving, at compile time on the target being built, that its listed
/// fields start at offset 0, follow one another with no gap, and end at the
/// struct's size; and that every field's own type is `GuestWrite`. The fields
/// must be listed in order. A field left out (such as a private padding
/// field) leaves a gap, and a gap fails the build, so the list is complete
/// when it compiles. Structs only: on a union, one field that covers the
/// whole size would pass these checks while a value built through a smaller
/// field leaves bytes uninitialized.
macro_rules! padding_free {
    ($ty:ty { $($field:ident),+ $(,)? }) => {
        const _: () = {
            let mut end = 0;
            $(
                assert!(
                    core::mem::offset_of!($ty, $field) == end,
                    concat!(stringify!($ty), ".", stringify!($field), " does not start where the previous field ends"),
                );
                end += field_size(|value: &$ty| &value.$field);
            )+
            assert!(
                end == core::mem::size_of::<$ty>(),
                concat!(stringify!($ty), " has trailing padding"),
            );
        };

        const _: fn() = || {
            $(field_is_guest_write(|value: &$ty| &value.$field);)+
        };

        impl sealed::Write for $ty {}

        // SAFETY: the assertions above prove, on this target, that the
        // fields tile the struct with no padding, and the type check proves
        // that each field's type is itself `GuestWrite`, so every byte of
        // every value is initialized. None of these libc structs has
        // interior mutability.
        unsafe impl GuestWrite for $ty {}
    };
}

/// Implements [`GuestRead`] for a type and grants it `sealed::Read`, in one
/// arm, so that the seal never exists without the trait. The caller writes
/// the whole impl, `unsafe impl GuestRead for T {}`, with its SAFETY argument
/// above it; the macro takes the `unsafe` keyword as a token and emits it
/// back, so each impl stays a visible unsafe site at its call. Any other
/// token in that place fails to compile, since `GuestRead` is an unsafe
/// trait.
macro_rules! guest_read {
    ($unsafety:tt impl GuestRead for $ty:ty {}) => {
        impl sealed::Read for $ty {}

        $unsafety impl GuestRead for $ty {}
    };
}

macro_rules! guest_write_primitive {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl sealed::Write for $ty {}

            // SAFETY: a primitive integer has no padding, and every value of
            // it initializes all of its bytes.
            unsafe impl GuestWrite for $ty {}
        )+
    };
}

guest_write_primitive!(u8, i8, u16, i16, u32, i32, u64, i64, usize, isize);

impl<T> sealed::Write for *mut T {}

// SAFETY: a thin raw pointer is an address with no padding; every value of
// it initializes all of its bytes.
unsafe impl<T> GuestWrite for *mut T {}

impl<T> sealed::Write for *const T {}

// SAFETY: as for `*mut T`.
unsafe impl<T> GuestWrite for *const T {}

impl<T: GuestWrite, const N: usize> sealed::Write for [T; N] {}

// SAFETY: an array has no padding between or after its elements, so every
// byte of it belongs to an element, and each element is `GuestWrite`.
unsafe impl<T: GuestWrite, const N: usize> GuestWrite for [T; N] {}

impl<T: GuestRead, const N: usize> sealed::Read for [T; N] {}

// SAFETY: an array is its elements back to back, and every bit pattern of
// each element is a valid `T`, so every bit pattern of the array is valid.
unsafe impl<T: GuestRead, const N: usize> GuestRead for [T; N] {}

// Writes: each proven free of padding on the target being built.
padding_free!(libc::iovec { iov_base, iov_len });
padding_free!(libc::timeval { tv_sec, tv_usec });
padding_free!(libc::timespec { tv_sec, tv_nsec });
padding_free!(libc::itimerval {
    it_interval,
    it_value
});
padding_free!(libc::itimerspec {
    it_interval,
    it_value
});
padding_free!(libc::pollfd {
    fd,
    events,
    revents
});
padding_free!(libc::utsname {
    sysname,
    nodename,
    release,
    version,
    machine,
    domainname
});
padding_free!(libc::in_addr { s_addr });
padding_free!(libc::in6_addr { s6_addr });
padding_free!(libc::sockaddr_in {
    sin_family,
    sin_port,
    sin_addr,
    sin_zero
});
padding_free!(libc::sockaddr_in6 {
    sin6_family,
    sin6_port,
    sin6_flowinfo,
    sin6_addr,
    sin6_scope_id
});
padding_free!(libc::sockaddr_un {
    sun_family,
    sun_path
});
padding_free!(libc::rlimit { rlim_cur, rlim_max });
padding_free!(libc::rlimit64 { rlim_cur, rlim_max });
padding_free!(libc::tms {
    tms_utime,
    tms_stime,
    tms_cutime,
    tms_cstime
});

// Reads. Each argument covers the layouts on x86-64 and aarch64, glibc and
// musl, in the pinned libc.

guest_read! {
    // SAFETY: `iovec` is a raw pointer (`iov_base`) and a `size_t`; a raw
    // pointer and an integer accept every bit pattern.
    unsafe impl GuestRead for libc::iovec {}
}

guest_read! {
    // SAFETY: `timeval` is two integers (`time_t` and `suseconds_t`).
    unsafe impl GuestRead for libc::timeval {}
}

guest_read! {
    // SAFETY: `timespec` is two integers (`time_t` and `c_long`), plus, on
    // 32-bit targets with a 64-bit `time_t`, a private `Padding<i32>` (a
    // `MaybeUninit`) pad; integers and `MaybeUninit` accept every bit
    // pattern.
    unsafe impl GuestRead for libc::timespec {}
}

guest_read! {
    // SAFETY: `itimerval` is two `timeval`s, which are `GuestRead` (above).
    unsafe impl GuestRead for libc::itimerval {}
}

guest_read! {
    // SAFETY: `itimerspec` is two `timespec`s, which are `GuestRead` (above).
    unsafe impl GuestRead for libc::itimerspec {}
}

guest_read! {
    // SAFETY: `stat` is integers, `time_t`/`c_long` timestamp pairs and
    // integer arrays on every target, plus private padding words that libc
    // declares as integers or `MaybeUninit`; all accept every bit pattern.
    unsafe impl GuestRead for libc::stat {}
}

guest_read! {
    // SAFETY: `statfs` is integers, an `fsid_t` (a struct of two `c_int`s)
    // and its last words (`f_flags` and spare words), which libc declares as
    // integers or one `MaybeUninit` field; all accept every bit pattern.
    unsafe impl GuestRead for libc::statfs {}
}

guest_read! {
    // SAFETY: `Statx` is `libc::statx` on glibc and Reverie's `StatxBuf` on
    // musl. Both are integers, integer arrays and `statx_timestamp`s (an
    // `i64`, a `u32` and an integer pad), plus spare words declared as
    // integers or `MaybeUninit`; all accept every bit pattern.
    unsafe impl GuestRead for Statx {}
}

guest_read! {
    // SAFETY: `flock` is two `c_short`s, two `off_t`s and a `pid_t`, all
    // integers; its padding bytes carry no value, so every bit pattern is a
    // valid value. (`flock` has padding, so it is read-only here: it is not
    // `GuestWrite`, and the checks below assert that it has no
    // `sealed::Write`.)
    unsafe impl GuestRead for libc::flock {}
}

guest_read! {
    // SAFETY: `flock64` has `flock`'s fields with 64-bit offsets, all
    // integers.
    unsafe impl GuestRead for libc::flock64 {}
}

guest_read! {
    // SAFETY: `utimbuf` is two `time_t` integers.
    unsafe impl GuestRead for libc::utimbuf {}
}

guest_read! {
    // SAFETY: `utsname` is six `c_char` arrays.
    unsafe impl GuestRead for libc::utsname {}
}

guest_read! {
    // SAFETY: `Msghdr` is `libc::msghdr` on glibc and Reverie's LP64 struct
    // on musl. Both are raw pointers (`msg_name`, `msg_iov`, `msg_control`)
    // and integers, with padding that libc declares as integer fields or
    // leaves as padding; every bit pattern is a valid value.
    unsafe impl GuestRead for Msghdr {}
}

guest_read! {
    // SAFETY: `Mmsghdr` is a `Msghdr` (`GuestRead`, above) and a `c_uint`,
    // with any tail padding carrying no value.
    unsafe impl GuestRead for Mmsghdr {}
}

guest_read! {
    // SAFETY: `sockaddr_in` is a `sa_family_t`, an `in_port_t`, an `in_addr`
    // (one `u32`) and a `[u8; 8]`, all integers.
    unsafe impl GuestRead for libc::sockaddr_in {}
}

guest_read! {
    // SAFETY: `sockaddr_in6` is a `sa_family_t`, an `in_port_t`, a `u32`, an
    // `in6_addr` (`[u8; 16]`) and a `u32`, all integers.
    unsafe impl GuestRead for libc::sockaddr_in6 {}
}

guest_read! {
    // SAFETY: `GuestSigevent` is `repr(C)`: one raw pointer, three `c_int`s
    // and a `c_int` array, declared here; a raw pointer and integers accept
    // every bit pattern. It holds no function pointer, whatever libc's
    // private representation of the kernel's union becomes.
    unsafe impl GuestRead for GuestSigevent {}
}

guest_read! {
    // SAFETY: `rlimit` is two `rlim_t` integers.
    unsafe impl GuestRead for libc::rlimit {}
}

guest_read! {
    // SAFETY: `rlimit64` is two `rlim64_t` integers.
    unsafe impl GuestRead for libc::rlimit64 {}
}

guest_read! {
    // SAFETY: `pollfd` is a `c_int` and two `c_short`s.
    unsafe impl GuestRead for libc::pollfd {}
}

guest_read! {
    // SAFETY: `siginfo_t` is three `c_int`s, then a private union of integer
    // and raw-pointer structs; on glibc a private `Padding<c_int>` (a
    // `MaybeUninit`) sits before the union, and on musl an implicit
    // alignment gap does. Integers, raw pointers, unions of them,
    // `MaybeUninit` and padding all accept every bit pattern.
    unsafe impl GuestRead for libc::siginfo_t {}
}

guest_read! {
    // SAFETY: `rusage` is two `timeval`s (`GuestRead`, above) and `c_long`
    // counters, plus, on musl, a private `MaybeUninit` reserved array; all
    // accept every bit pattern. (It is written only by `write_rusage`; the
    // checks below assert that it has no `sealed::Write`.)
    unsafe impl GuestRead for libc::rusage {}
}

/// A compile-time view of the seals a type carries.
///
/// `Seals::<T>::READ` is the inherent constant below when `T: sealed::Read`
/// holds, and otherwise `NoSeals::READ`: an inherent associated item takes
/// precedence over a trait's item of the same name, and an inherent impl
/// whose bounds `T` does not meet offers no candidate, so the path falls
/// through to the trait. The same holds for `WRITE`. `sealed` is private to
/// this module and this module grants each seal only beside its trait, so a
/// type that has no seal here can never gain one, nor the trait that
/// requires it, anywhere else: what these constants say for a type is final.
struct Seals<T: ?Sized>(core::marker::PhantomData<T>);

trait NoSeals {
    const READ: bool = false;
    const WRITE: bool = false;
}

impl<T: ?Sized> NoSeals for Seals<T> {}

impl<T: ?Sized + sealed::Read> Seals<T> {
    const READ: bool = true;
}

impl<T: ?Sized + sealed::Write> Seals<T> {
    const WRITE: bool = true;
}

/// Asserts the seals of each listed type: read-only types carry only
/// `sealed::Read`, write-only types only `sealed::Write`, types read and
/// written carry both, and a type with neither carries neither.
macro_rules! assert_seals {
    (read: $($r:ty),* ; write: $($w:ty),* ; both: $($b:ty),* ; neither: $($n:ty),* $(;)?) => {
        const _: () = {
            $(assert!(Seals::<$r>::READ && !Seals::<$r>::WRITE, concat!(stringify!($r), " must be read-only"));)*
            $(assert!(!Seals::<$w>::READ && Seals::<$w>::WRITE, concat!(stringify!($w), " must be write-only"));)*
            $(assert!(Seals::<$b>::READ && Seals::<$b>::WRITE, concat!(stringify!($b), " must be read and written"));)*
            $(assert!(!Seals::<$n>::READ && !Seals::<$n>::WRITE, concat!(stringify!($n), " must have no seal"));)*
        };
    };
}

// Read-only: no module can make these writable. `libc::flock` and its array
// have padding; `libc::rusage` is written only by `write_rusage`. Write-only:
// no module can make these readable through `GuestRead`. `libc::sigevent`
// is read only as `GuestSigevent`.
assert_seals! {
    read: libc::stat, libc::statfs, Statx, libc::flock, [libc::flock; 2], libc::flock64,
        libc::utimbuf, Msghdr, Mmsghdr, GuestSigevent, libc::siginfo_t, libc::rusage;
    write: libc::in_addr, libc::in6_addr, libc::sockaddr_un, libc::tms, u8, i8, u16, i16,
        u32, i32, u64, i64, usize, isize, *mut u8, *const u8, [u8; 4];
    both: libc::iovec, libc::timeval, libc::timespec, libc::itimerval, libc::itimerspec,
        libc::utsname, libc::sockaddr_in, libc::sockaddr_in6, libc::rlimit, libc::rlimit64,
        libc::pollfd, [libc::timeval; 2];
    neither: libc::sigevent, libc::sigval, ReportedUsage, bool;
}

// The traits themselves, for representative types of each kind: the seals
// above are not vacuous, since each sealed type also has its trait.
// Type-checked, never called.
const _: fn() = || {
    fn guest_read<T: GuestRead>() {}
    fn guest_write<T: GuestWrite>() {}
    guest_read::<libc::flock>();
    guest_read::<libc::rusage>();
    guest_read::<GuestSigevent>();
    guest_read::<libc::timeval>();
    guest_read::<[libc::iovec; 2]>();
    guest_write::<libc::timeval>();
    guest_write::<libc::in_addr>();
    guest_write::<u64>();
    guest_write::<*mut u8>();
    guest_write::<[libc::pollfd; 2]>();
    let _ = Seals::<u8>(core::marker::PhantomData);
};
