/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Hash the bytes a syscall moved through a guest buffer, at the syscall
//! boundary.
//!
//! WHAT GAP THIS FILLS. `--detlog-stack` and `--detlog-heap` hash a whole named
//! mapping, so what they can see is decided by where the guest happened to
//! ALLOCATE a buffer rather than by what the syscall did. Measured 2026-08-20,
//! three runs per cell, running the same netlink `RTM_GETLINK` exchange and
//! changing only the receive buffer's home:
//!
//! | buffer home     | `--detlog-stack` | `--detlog-heap` | both   |
//! |-----------------|------------------|-----------------|--------|
//! | `[stack]`       | CAUGHT           | MISSED          | CAUGHT |
//! | `[heap]` (brk)  | MISSED           | CAUGHT          | CAUGHT |
//! | BSS / static    | MISSED           | MISSED          | MISSED |
//! | anonymous mmap  | MISSED           | MISSED          | MISSED |
//!
//! Two of the four are invisible even with both flags on, and anonymous mmap is
//! not a corner case: it is where glibc puts any `malloc` above the 128 KiB
//! `M_MMAP_THRESHOLD`. Taking the address and length from the SYSCALL ARGUMENTS
//! instead makes all four rows irrelevant by construction.
//!
//! WHAT IT CATCHES THAT `--verify` CANNOT. `--verify` compares the INFO record,
//! and a syscall whose output buffer is typed as a bare pointer in Reverie
//! prints the address, not the contents (`reverie-syscalls/src/syscalls.rs`
//! carries standing TODOs saying exactly this for `Read` and `Write`). So a
//! `recvmsg` that returns a stable `Ok(1468)` while four bytes of its payload
//! differ produces a character-identical record and `--verify` reports
//! `bitwise_parity: true`. Measured on one QEMU/Linux boot, 278,824 of 632,228
//! syscalls (44.1%) move bytes through a buffer whose content the log never
//! shows.
//!
//! COST SHAPE, and it differs from the whole-mapping flags in kind rather than
//! degree. `--detlog-heap` is `O(syscalls x region_size)` -- it re-reads the
//! entire heap after every syscall, hashing 10.9 TB per boot to watch a 16.49
//! MiB heap. This is `O(bytes the syscalls actually returned)`: 139.1 MB per
//! boot, measured by summing real return values.

use detcore_model::access_trace::ByteRange;
use detcore_model::access_trace::MemoryOp;
use detcore_model::access_trace::OUT_BYTES_CAP;
use detcore_model::access_trace::ReturnedBytes;
use reverie::Error;
use reverie::Guest;
use reverie::Tool;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::linux_abi::Mmsghdr;
use reverie::syscalls::linux_abi::Msghdr;

use crate::digest::Digest;
use crate::dirents::DirentFormat;
use crate::syscalls::helpers::poll_nfds;
use crate::types::DetTid;

/// One contiguous run of guest bytes a completed syscall moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferExtent {
    /// Guest virtual address of the first byte.
    pub addr: u64,
    /// Number of bytes actually moved, which is bounded by the syscall's return
    /// value and not by the buffer's declared capacity.
    pub len: u64,
}

/// Bind successful RNG output to the very array the synchronous handler used.
/// The return count, not the declared capacity, bounds each observed extent.
/// The imported array holds at most `UIO_MAXIOV` entries, so this is a small
/// allocation like any other, and nothing here can fail the call.
pub(crate) fn rng_readv_extents(
    iovecs: &[crate::iovecs::ImportedIovec],
    written: usize,
) -> Vec<BufferExtent> {
    let mut output = Vec::with_capacity(iovecs.len());
    let mut remaining = written;
    for iov in iovecs {
        let take = remaining.min(iov.len);
        remaining -= take;
        if take > 0 {
            output.push(BufferExtent {
                addr: iov.base as u64,
                len: take as u64,
            });
        }
    }
    output
}

/// A zeroed buffer for the `size` bytes an observer reads back, reserved
/// without aborting: one call can move gigabytes, and an observation, which
/// runs only while its records are read, must never end a run that the same
/// run without logging would continue. `None` when the reservation fails; the
/// observer then records the extent as unobserved. This does not promise to
/// catch physical OOM, or other logging allocations.
fn observation_payload(size: usize) -> Option<Vec<u8>> {
    let mut payload = Vec::new();
    payload.try_reserve_exact(size).ok()?;
    payload.resize(size, 0);
    Some(payload)
}

fn observed_extents(
    memory: &impl MemoryAccess,
    call: &Syscall,
    ret: i64,
    rng_output: Option<&[BufferExtent]>,
) -> Result<Vec<BufferExtent>, Error> {
    if let Some(output) = rng_output {
        if ret <= 0 {
            return Ok(Vec::new());
        }
        let mut observed = Vec::with_capacity(output.len());
        let mut remaining = ret as u64;
        for extent in output {
            let take = remaining.min(extent.len);
            remaining -= take;
            if take > 0 {
                observed.push(BufferExtent {
                    addr: extent.addr,
                    len: take,
                });
            }
        }
        return Ok(observed);
    }
    extents(memory, call, ret)
}

/// What the access trace keeps of the bytes a completed syscall moved
/// through guest buffers (`crate::access_trace`).
pub(crate) struct MovedBytes {
    /// Each buffer, and whether the kernel read it or wrote it.
    pub(crate) buffers: Vec<(MemoryOp, ByteRange)>,
    /// The bytes the kernel wrote into the guest, summarized.
    pub(crate) returned: Option<ReturnedBytes>,
    /// The first bytes a write to fd 1 or 2 carried.
    pub(crate) out_bytes: Option<Vec<u8>>,
}

/// The buffers of a completed call that returned `ret`, found and read as
/// [`detlog_io_buffers`] finds and reads them. A buffer the guest cannot read
/// leaves the summary out; the trace never changes the call's result.
pub(crate) fn access_trace_buffers<M: MemoryAccess>(
    memory: &M,
    call: &Syscall,
    ret: i64,
    rng_output: Option<&[BufferExtent]>,
) -> MovedBytes {
    let Ok(extents) = observed_extents(memory, call, ret, rng_output) else {
        return MovedBytes {
            buffers: Vec::new(),
            returned: None,
            out_bytes: None,
        };
    };
    let mut ranges: Vec<ByteRange> = extents
        .iter()
        .filter(|extent| extent.len > 0)
        .map(|extent| ByteRange {
            start: extent.addr,
            end: extent.addr.saturating_add(extent.len),
        })
        .collect();
    // Clock and timer reads, which the --detlog-io-buffers extents leave
    // out, return the time through their result or small structures.
    let (sysno, args) = call.into_parts();
    let (value, time_buffers) = crate::access_trace::time_outputs(
        sysno,
        [
            args.arg0 as u64,
            args.arg1 as u64,
            args.arg2 as u64,
            args.arg3 as u64,
            args.arg4 as u64,
            args.arg5 as u64,
        ],
        ret,
    );
    ranges.extend(time_buffers);
    let read = |addr: u64, want: usize| -> Result<Vec<u8>, Errno> {
        let mut buf = vec![0u8; want];
        let start = AddrMut::<u8>::from_raw(addr as usize).ok_or(Errno::EFAULT)?;
        read_written(memory, start, &mut buf).map(|()| buf)
    };
    let direction = direction(call);
    let returned = match direction {
        Direction::In => crate::access_trace::summarize_output(value, &ranges, read),
        Direction::Out => None,
    };
    let to_terminal = matches!(crate::syscalls::helpers::get_fd(*call), Some(1 | 2));
    let out_bytes = (direction == Direction::Out && to_terminal && ret > 0)
        .then(|| {
            let mut bytes = Vec::new();
            for range in &ranges {
                let left = OUT_BYTES_CAP - bytes.len();
                if left == 0 {
                    break;
                }
                let want = ((range.end - range.start) as usize).min(left);
                bytes.extend(read(range.start, want).ok()?);
            }
            Some(bytes)
        })
        .flatten();
    let op = match direction {
        Direction::In => MemoryOp::SyscallWrite,
        Direction::Out => MemoryOp::SyscallRead,
    };
    MovedBytes {
        buffers: ranges.into_iter().map(|range| (op, range)).collect(),
        returned,
        out_bytes,
    }
}

/// Direction of travel, recorded so a reader can tell a value the kernel
/// produced from one the guest produced without knowing every syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The kernel filled the buffer: an unvirtualized field here is a leak INTO
    /// the guest, which is the netlink case.
    In,
    /// The guest filled the buffer: a difference here means the guest computed
    /// different bytes, which is how divergence reaches a file or a device.
    Out,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::In => "in",
            Direction::Out => "out",
        }
    }
}

/// Clamp a declared buffer to what the syscall says it actually moved.
///
/// `capacity` is the argument the guest passed; `moved` is the return value.
/// Hashing `capacity` would fold in bytes the syscall never wrote, which are
/// whatever was in the buffer beforehand -- for a stack buffer that is previous
/// frames, so the hash would report divergence for an unrelated reason.
fn clamp(addr: Option<u64>, capacity: usize, moved: i64) -> Vec<BufferExtent> {
    let Some(addr) = addr else { return Vec::new() };
    let moved = u64::try_from(moved).unwrap_or(0);
    let len = moved.min(capacity as u64);
    if len == 0 {
        return Vec::new();
    }
    vec![BufferExtent { addr, len }]
}

/// A buffer written wholly in place, whose size does not depend on the return
/// value (`poll`'s `revents` are rewritten across the whole array regardless of
/// how many descriptors were ready).
fn whole(addr: Option<u64>, len: u64) -> Vec<BufferExtent> {
    match addr {
        Some(addr) if len > 0 => vec![BufferExtent { addr, len }],
        _ => Vec::new(),
    }
}

/// The bytes of the `pollfd` array a call with `nfds` reads, counted as Linux
/// counts its entries (see [`poll_nfds`]). Cannot overflow.
fn pollfd_array_len(nfds: libc::nfds_t) -> u64 {
    u64::from(poll_nfds(nfds)) * std::mem::size_of::<libc::pollfd>() as u64
}

/// Walk an `iovec` array and return the segments the syscall actually filled,
/// bounded by `moved`.
///
/// Mirrors the existing traversal in `crate::syscalls::io`: clamp the count to
/// `UIO_MAXIOV`, skip null/empty segments, and stop once `moved` bytes are
/// accounted for. Under `MSG_TRUNC` the returned count can exceed the buffers'
/// capacity, which is why the running remainder rather than `moved` alone
/// bounds each segment.
fn iovec_extents<M: MemoryAccess>(
    memory: &M,
    iov_addr: usize,
    iov_count: usize,
    moved: i64,
) -> Result<Vec<BufferExtent>, Error> {
    let remaining = u64::try_from(moved).unwrap_or(0);
    if iov_addr == 0 || iov_count == 0 || remaining == 0 {
        return Ok(Vec::new());
    }
    let iov_count = iov_count.min(libc::UIO_MAXIOV as usize);
    let iov_address: AddrMut<'_, libc::iovec> = AddrMut::from_raw(iov_addr).ok_or(Errno::EFAULT)?;
    // SAFETY: `iovec` is a plain C record; an all-zero value is a valid staging
    // value that `read_values` immediately overwrites.
    let mut iovecs: Vec<libc::iovec> = (0..iov_count)
        .map(|_| unsafe { std::mem::zeroed() })
        .collect();
    memory.read_values(iov_address.into(), &mut iovecs)?;
    Ok(iovec_extents_from_slice(&iovecs, moved))
}

/// Apply the return-value bound after the guest `iovec` array has been read.
///
/// This is separate from the memory access so the short-transfer rule can be
/// tested directly for every syscall family that shares it.
fn iovec_extents_from_slice(iovecs: &[libc::iovec], moved: i64) -> Vec<BufferExtent> {
    let mut remaining = u64::try_from(moved).unwrap_or(0);

    let mut out = Vec::new();
    for iov in iovecs {
        if remaining == 0 {
            break;
        }
        if iov.iov_base.is_null() || iov.iov_len == 0 {
            continue;
        }
        let take = (iov.iov_len as u64).min(remaining);
        out.push(BufferExtent {
            addr: iov.iov_base as u64,
            len: take,
        });
        remaining -= take;
    }
    out
}

/// Return the guest `iovec` array described by a vectored I/O syscall.
///
/// Keep the family in one match so adding a syscall variant cannot update the
/// log direction without also making its complete, return-value-bounded iovec
/// prefix available to [`extents`].
fn iovec_extent_arguments(call: &Syscall) -> Option<(usize, usize)> {
    let count = |count: u64| linux_iovec_count(count);
    match call {
        Syscall::Readv(call) => Some((
            call.iov().map_or(0, |p| p.as_raw()),
            count(call.len() as u64),
        )),
        Syscall::Preadv(call) => Some((
            call.iov().map_or(0, |p| p.as_raw()),
            count(call.iov_len() as u64),
        )),
        Syscall::Preadv2(call) => {
            Some((call.iov().map_or(0, |p| p.as_raw()), count(call.iov_len())))
        }
        Syscall::Writev(call) => Some((
            call.iov().map_or(0, |p| p.as_raw()),
            count(call.len() as u64),
        )),
        Syscall::Pwritev(call) => Some((
            call.iov().map_or(0, |p| p.as_raw()),
            count(call.iov_len() as u64),
        )),
        Syscall::Pwritev2(call) => {
            Some((call.iov().map_or(0, |p| p.as_raw()), count(call.iov_len())))
        }
        _ => None,
    }
}

/// The iovec count Linux uses for a vectored read or write: the system calls
/// pass it on to `import_iovec` as an `unsigned int` (`nr_segs`), so only its
/// low 32 bits count (Codex re-check #7 of
/// https://github.com/rrnewton/hermit/pull/4031).
pub(crate) fn linux_iovec_count(count: u64) -> usize {
    count as u32 as usize
}

/// Read a `msghdr` out of the guest and walk the iovecs it points at.
fn msghdr_extents<M: MemoryAccess>(
    memory: &M,
    msg_addr: usize,
    moved: i64,
) -> Result<Vec<BufferExtent>, Error> {
    if msg_addr == 0 {
        return Ok(Vec::new());
    }
    let address: AddrMut<'_, Msghdr> = AddrMut::from_raw(msg_addr).ok_or(Errno::EFAULT)?;
    let message: Msghdr = memory.read_value(address)?;
    iovec_extents(memory, message.msg_iov as usize, message.msg_iovlen, moved)
}

/// Number of completed messages whose per-message lengths are meaningful.
fn completed_mmsghdr_count(vlen: u32, completed: i64) -> usize {
    usize::try_from(completed)
        .unwrap_or(0)
        .min(vlen as usize)
        .min(libc::UIO_MAXIOV as usize)
}

/// Walk the `mmsghdr` array a batch send or receive completed.
///
/// `moved` here is a COUNT OF MESSAGES, not a byte count -- which is why
/// these calls cannot share the `clamp`/`msghdr_extents` path that every other
/// send or receive uses. Each completed message carries its own byte count in
/// `msg_len`, so each is walked separately and bounded by that; treating the
/// batch as one buffer would let one message's length run into the next
/// message's memory.
fn mmsghdr_extents<M: MemoryAccess>(
    memory: &M,
    mmsg_addr: usize,
    vlen: u32,
    delivered: i64,
) -> Result<Vec<BufferExtent>, Error> {
    let count = completed_mmsghdr_count(vlen, delivered);
    if mmsg_addr == 0 || count == 0 {
        return Ok(Vec::new());
    }
    let address: AddrMut<'_, Mmsghdr> = AddrMut::from_raw(mmsg_addr).ok_or(Errno::EFAULT)?;
    // SAFETY: `mmsghdr` is a plain C record; an all-zero value is a valid
    // staging value that `read_values` immediately overwrites.
    let mut headers: Vec<Mmsghdr> = (0..count).map(|_| unsafe { std::mem::zeroed() }).collect();
    memory.read_values(address.into(), &mut headers)?;

    let mut out = Vec::new();
    for header in &headers {
        out.extend(iovec_extents(
            memory,
            header.msg_hdr.msg_iov as usize,
            header.msg_hdr.msg_iovlen,
            i64::from(header.msg_len),
        )?);
    }
    Ok(out)
}

/// Whether this syscall's return value bounds what it wrote.
///
/// True for the ordinary case, where the return IS the byte count, so a return
/// of 0 or less means nothing was written. FALSE for `poll`/`ppoll`, whose
/// return is a COUNT OF READY DESCRIPTORS: the kernel rewrites `revents` on
/// every entry even when it returns 0. Measured -- `poll(timeout=0)` on two
/// never-ready pipe fds returns 0 and still moves `revents` from a poisoned
/// 0x7FFF to 0 on both entries.
///
/// This exists as a predicate consulted BY the single `ret <= 0` guard, rather
/// than as poll arms placed above it, so the guard cannot be reordered back
/// into swallowing the zero-ready case. The original gap was exactly that: the
/// guard sat above the poll arms, and the unit test called `whole` directly, so
/// it could not see the short-circuit above the code it exercised.
/// Every syscall `extents` below returns a non-empty result for.
///
/// KEEP THIS IN STEP WITH THE `extents` MATCH -- it is the same set written
/// twice, once as `Syscall::` arms (which need constructed calls and a `Guest`
/// to exercise) and once as bare `Sysno`s (which a subscription can be asked
/// about). The second spelling exists so the relationship between this check
/// and what Detcore actually intercepts can be ASSERTED rather than assumed;
/// see `passthru_opt_leaves_io_buffer_hashing_blind_only_for_getcwd` in
/// `lib.rs`. Adding an arm to `extents` without adding it here does not break
/// that test, so add both.
#[cfg(test)]
pub(crate) const HASHED_SYSCALLS: &[reverie::syscalls::Sysno] = &[
    // Bytes the kernel produced.
    reverie::syscalls::Sysno::read,
    reverie::syscalls::Sysno::pread64,
    reverie::syscalls::Sysno::recvfrom,
    reverie::syscalls::Sysno::getrandom,
    reverie::syscalls::Sysno::getcwd,
    reverie::syscalls::Sysno::getdents64,
    // x86_64 only: aarch64 has readlinkat alone.
    #[cfg(target_arch = "x86_64")]
    reverie::syscalls::Sysno::readlink,
    reverie::syscalls::Sysno::readlinkat,
    reverie::syscalls::Sysno::recvmsg,
    reverie::syscalls::Sysno::recvmmsg,
    reverie::syscalls::Sysno::readv,
    reverie::syscalls::Sysno::preadv,
    reverie::syscalls::Sysno::preadv2,
    // Bytes the guest produced.
    reverie::syscalls::Sysno::write,
    reverie::syscalls::Sysno::pwrite64,
    reverie::syscalls::Sysno::sendto,
    reverie::syscalls::Sysno::sendmsg,
    reverie::syscalls::Sysno::sendmmsg,
    reverie::syscalls::Sysno::writev,
    reverie::syscalls::Sysno::pwritev,
    reverie::syscalls::Sysno::pwritev2,
    // Rewritten in place across the whole array.
    // x86_64 only: aarch64 has ppoll alone.
    #[cfg(target_arch = "x86_64")]
    reverie::syscalls::Sysno::poll,
    reverie::syscalls::Sysno::ppoll,
    // A structure the kernel (and Detcore) fills whole (`stat_buffer`).
    // x86_64 only: aarch64 has fstat, fstatat and statx alone.
    #[cfg(target_arch = "x86_64")]
    reverie::syscalls::Sysno::stat,
    #[cfg(target_arch = "x86_64")]
    reverie::syscalls::Sysno::lstat,
    reverie::syscalls::Sysno::fstat,
    crate::arch::FSTATAT,
    reverie::syscalls::Sysno::statx,
];

fn ret_gates_output(call: &Syscall) -> bool {
    match call {
        Syscall::Ppoll(_) => false,
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(_) => false,
        _ => true,
    }
}

/// The structure a stat-family call fills: its guest address and size.
///
/// WHY THESE ARE HASHED. The INFO record shows a stat result as
/// `{st_mode=..., st_size=..., ...}`, so two runs whose stat calls returned
/// different devices, inodes, link counts or times produce identical records,
/// and the first divergence a comparison can report is wherever that hidden
/// value later changed the guest's behaviour. Measured 2026-10-21 on a dnf
/// transaction run twice with the Python driver's directory on another
/// subvolume: `hermit log-diff` first reported a heap pointer 32 bytes apart
/// in rpm's `newfstatat("/etc/DIR_COLORS")`, and the run later opened
/// `/sys/dev/block/0:7` instead of `0:6`; no record named the stat call that
/// returned the other device. The structure is what Detcore left in guest
/// memory, after it determinized the result.
fn stat_buffer(call: &Syscall) -> Option<(Option<u64>, u64)> {
    let stat = |p: Option<reverie::syscalls::StatPtr<'_>>| p.map(|p| p.0.as_raw() as u64);
    let stat_len = std::mem::size_of::<libc::stat>() as u64;
    Some(match call {
        #[cfg(target_arch = "x86_64")]
        Syscall::Stat(c) => (stat(c.stat()), stat_len),
        #[cfg(target_arch = "x86_64")]
        Syscall::Lstat(c) => (stat(c.stat()), stat_len),
        Syscall::Fstat(c) => (stat(c.stat()), stat_len),
        #[cfg(target_arch = "x86_64")]
        Syscall::Newfstatat(c) => (stat(c.stat()), stat_len),
        #[cfg(target_arch = "aarch64")]
        Syscall::Fstatat(c) => (stat(c.stat()), stat_len),
        Syscall::Statx(c) => (
            c.statx().map(|p| p.0.as_raw() as u64),
            std::mem::size_of::<reverie::syscalls::linux_abi::Statx>() as u64,
        ),
        _ => return None,
    })
}

/// The fields of a stat-family result, decoded from the structure the guest
/// received, so that a record that differs names the field that differs.
/// `None` for any other call or a failed one.
fn stat_fields<M: MemoryAccess>(memory: &M, call: &Syscall, ret: i64) -> Option<String> {
    if ret != 0 {
        return None;
    }
    let stat: crate::stat::DetStat = match call {
        Syscall::Statx(c) => {
            let addr = c.statx()?.0;
            (&memory.read_value(addr).ok()?).into()
        }
        _ => {
            let (addr, _) = stat_buffer(call)?;
            let addr = AddrMut::<libc::stat>::from_raw(addr? as usize)?;
            (&memory.read_value(addr).ok()?).into()
        }
    };
    let time = |t: &reverie::syscalls::Timespec| format!("{}.{:09}", t.tv_sec, t.tv_nsec);
    Some(format!(
        "mask={:#x} dev={:#x} ino={} mode={:#o} nlink={} uid={} gid={} rdev={:#x} size={} blksize={} blocks={} atime={} mtime={} ctime={} btime={}",
        stat.mask.bits(),
        stat.dev,
        stat.inode,
        stat.mode,
        stat.nlink,
        stat.uid,
        stat.gid,
        stat.rdev,
        stat.size,
        stat.blksize,
        stat.blocks,
        time(&stat.atime),
        time(&stat.mtime),
        time(&stat.ctime),
        time(&stat.btime),
    ))
}

/// The extents a completed syscall moved, or `None` when this syscall has no
/// output buffer worth hashing.
///
/// Only syscalls whose buffer CONTENT the INFO record does not already show are
/// listed. `clock_gettime`, for instance, is absent because Reverie's typed
/// display already dereferences and prints its output. The stat family is
/// listed although its display dereferences the buffer too: that display
/// prints only `st_mode` and `st_size` and then `...`, so a different device,
/// inode, link count, block count or time is invisible in the record (see
/// [`stat_buffer`]).
fn extents<M: MemoryAccess>(
    memory: &M,
    call: &Syscall,
    ret: i64,
) -> Result<Vec<BufferExtent>, Error> {
    // Nothing was written on a failed or empty call -- for every syscall whose
    // return value is a byte count. `ret_gates_output` is what keeps the poll
    // family out of this, and it is a predicate rather than an arm placed above
    // so the exclusion cannot be undone by moving code.
    // A stat-family call returns 0, not a byte count, and fills its whole
    // structure, so the byte-count gate below does not apply to it.
    if let Some((addr, len)) = stat_buffer(call) {
        return Ok(if ret == 0 {
            whole(addr, len)
        } else {
            Vec::new()
        });
    }
    if ret <= 0 && ret_gates_output(call) {
        return Ok(Vec::new());
    }
    if let Some((iov_addr, iov_count)) = iovec_extent_arguments(call) {
        return iovec_extents(memory, iov_addr, iov_count, ret);
    }
    let raw = |a: Option<AddrMut<'_, u8>>| a.map(|p| p.as_raw() as u64);
    Ok(match call {
        // Bytes the kernel produced.
        Syscall::Read(c) => clamp(raw(c.buf()), c.len(), ret),
        Syscall::Pread64(c) => clamp(raw(c.buf()), c.len(), ret),
        Syscall::Recvfrom(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.len(), ret),
        Syscall::Getrandom(c) => clamp(raw(c.buf()), c.buflen(), ret),
        Syscall::Getcwd(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.size(), ret),
        Syscall::Getdents64(c) => clamp(
            c.dirent().map(|p| p.as_raw() as u64),
            c.count() as usize,
            ret,
        ),
        #[cfg(target_arch = "x86_64")]
        Syscall::Readlink(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.bufsize(), ret),
        Syscall::Readlinkat(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.buf_len(), ret),
        Syscall::Recvmsg(c) => msghdr_extents(memory, c.msg().map_or(0, |p| p.as_raw()), ret)?,
        // `ret` is a MESSAGE count here, not a byte count; see
        // `mmsghdr_extents`. recvmmsg is one of the four receive syscalls
        // that could reach a NETLINK_SOCK_DIAG dump without passing the
        // sock_diag sanitizer, so leaving it unhashed left this check blind
        // to exactly the bypass it would otherwise have reported.
        Syscall::Recvmmsg(c) => {
            mmsghdr_extents(memory, c.mmsg().map_or(0, |p| p.as_raw()), c.vlen(), ret)?
        }
        // Bytes the guest produced. These never reach stdout/stderr for a QEMU
        // boot -- measured, all 234,872 writes went to fds 7/12/14/11/13/4/8/19/23
        // and none to fd 1 or 2 -- so `--verify`'s stdout/stderr comparison does
        // not cover them either.
        Syscall::Write(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.len(), ret),
        Syscall::Pwrite64(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.len(), ret),
        Syscall::Sendto(c) => clamp(c.buf().map(|p| p.as_raw() as u64), c.size(), ret),
        Syscall::Sendmsg(c) => msghdr_extents(memory, c.msg().map_or(0, |p| p.as_raw()), ret)?,
        // Like recvmmsg, `ret` counts completed messages and each completed
        // header's `msg_len` bounds the bytes consumed from that message.
        Syscall::Sendmmsg(c) => {
            mmsghdr_extents(memory, c.msgvec().map_or(0, |p| p.as_raw()), c.vlen(), ret)?
        }
        // Rewritten in place across the WHOLE array: `poll` sets `revents` on
        // every entry, not just on the `ret` that were ready, so the extent is
        // the array and not a prefix of it -- and it is reached even when
        // `ret == 0`, via `ret_gates_output`. Linux takes `nfds` as an
        // `unsigned int`, so only its low 32 bits count: a guest that sets the
        // high word gets the low word's array, and the observer must not read
        // more.
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(c) => whole(
            c.fds().map(|p| p.as_raw() as u64),
            pollfd_array_len(c.nfds()),
        ),
        Syscall::Ppoll(c) => whole(
            c.fds().map(|p| p.as_raw() as u64),
            pollfd_array_len(c.nfds()),
        ),

        _ => Vec::new(),
    })
}

/// Which way the bytes travelled, for the record's label.
fn direction(call: &Syscall) -> Direction {
    match call {
        Syscall::Write(_)
        | Syscall::Pwrite64(_)
        | Syscall::Sendto(_)
        | Syscall::Sendmsg(_)
        | Syscall::Sendmmsg(_)
        | Syscall::Writev(_)
        | Syscall::Pwritev(_)
        | Syscall::Pwritev2(_) => Direction::Out,
        _ => Direction::In,
    }
}

/// Emit one deterministic record per buffer a completed syscall moved.
///
/// Digests that LOCATE a divergence instead of only detecting one.
///
/// The whole-extent digest says two buffers differ and nothing else -- not
/// which bytes, not which field. Comparing two logs of per-chunk digests names
/// the FIRST DIFFERING CHUNK, which is the offset and a bounded window around
/// it. That is what a content divergence needs to be classifiable, and it costs
/// no retained bytes: the guest's data never leaves the guest.
///
/// ⚠️ ONE GUEST READ, NOT ONE PER CHUNK. Reading guest memory is the expensive
/// half of this check -- `compute_hash_range` does a `read_values` per call --
/// so the extent is read ONCE and every digest is taken from that local copy.
/// The guest-memory cost is therefore identical to the single-digest version
/// this replaces; only local hashing and log width grow.
///
/// The chunk count is CAPPED so a large buffer cannot produce an unbounded log
/// line: at most [`CHUNK_CAP`] digests always span the whole extent, so the
/// window is `max(CHUNK_MIN, ceil(len / CHUNK_CAP))`. A buffer that fits in one
/// chunk emits no chunk list, because a single chunk repeats what the
/// whole-extent digest already said.
const CHUNK_CAP: usize = 8;
const CHUNK_MIN: usize = 256;

/// The digests of the `len` bytes at `addr`, or why they could not be taken:
/// the reason an `unobserved` record gives. `rng_output` marks output Detcore
/// wrote itself, which is read back whole; other calls' `getdents64` records
/// may end in padding the guest cannot read (`read_extent_into`).
fn extent_digests<G, T>(
    guest: &mut G,
    addr: u64,
    len: u64,
    rng_output: bool,
    records: bool,
) -> Result<(Digest, usize, Vec<String>, usize), &'static str>
where
    G: Guest<T>,
    T: Tool,
{
    let mut buf = observation_payload(len as usize).ok_or("payload-unreservable")?;
    let unread = if rng_output {
        // The read back is `read_written`, as in `read_extent_into`, so a
        // destination that ends just before an unmapped page, or is
        // write-only, is still read.
        if buf.is_empty() {
            0
        } else {
            let start = AddrMut::<u8>::from_raw(addr as usize).ok_or("buffer-unreadable")?;
            read_written(&guest.memory(), start, buf.as_mut_slice())
                .map_err(|_| "buffer-unreadable")?;
            0
        }
    } else {
        read_extent_into(&guest.memory(), addr, &mut buf, records)
            .map_err(|_| "buffer-unreadable")?
    };
    let whole = Digest::new(buf.as_slice());
    let (chunk, chunks) = chunk_digests(buf.as_slice());
    Ok((whole, chunk, chunks, unread))
}

/// Read the `len` bytes at `addr` that a completed syscall moved, and return
/// them with how many bytes at their end were not read (`read_extent_into`).
#[cfg(test)]
fn read_extent<M: MemoryAccess>(
    memory: &M,
    addr: u64,
    len: u64,
    records: bool,
) -> Result<(Vec<u8>, usize), Error> {
    let mut buf = vec![0u8; len as usize];
    let unread = read_extent_into(memory, addr, &mut buf, records)?;
    Ok((buf, unread))
}

/// Fill `buf` with the bytes at `addr` that a completed syscall moved, and
/// return how many bytes at its end were not read.
///
/// An extent that the guest cannot read is an error, which the observer
/// records as unobserved; the syscall keeps its result, as it does when
/// nothing observes it. The one exception is `getdents64` records, when
/// `records` is set: Linux does not write the padding after the last
/// record's name, which may lie in a page the guest cannot access. When every
/// byte before that padding can be read, the padding the guest cannot read is
/// hashed as zeros, and how long it is is reported. Which pages can be read
/// follows the guest's page protection, so it is the same in every run.
fn read_extent_into<M: MemoryAccess>(
    memory: &M,
    addr: u64,
    buf: &mut [u8],
    records: bool,
) -> Result<usize, Error> {
    let size = buf.len();
    if size == 0 {
        return Ok(0);
    }
    let start = AddrMut::<u8>::from_raw(addr as usize).ok_or(Errno::EFAULT)?;
    let Err(error) = read_written(memory, start, buf) else {
        return Ok(0);
    };
    if !records {
        return Err(error.into());
    }
    let readable = crate::syscalls::read_guest_prefix(memory, start, buf)?;
    // Zeroes what was not read, and checks that it is only that padding.
    if DirentFormat::Dirent64.parse_written(buf, readable).is_err() {
        return Err(error.into());
    }
    Ok(size - readable)
}

/// Read the bytes a completed syscall wrote at `start`, filling all of `buf`,
/// or return the first method's error if no method can read them.
///
/// Three methods, because each fails where another works on ptrace:
///
/// 1. `read_values`. Up to eight bytes are one eight-byte `PTRACE_PEEKDATA`,
///    which fails for an extent that ends less than eight bytes before an
///    unmapped page; more are `process_vm_readv`, which cannot read a page
///    without `PROT_READ`.
/// 2. [`read_guest_exact`](crate::syscalls::read_guest_exact): one
///    `process_vm_readv` of exactly the extent, so it reaches no other page,
///    but it too needs `PROT_READ`.
/// 3. Aligned eight-byte words, each one `PTRACE_PEEKDATA`, which reads a
///    write-only page. An aligned word never spans two pages, and every word
///    read holds at least one byte of the extent, so it lies in a page the
///    syscall wrote to. Only the extent's bytes are kept.
///
/// A later method runs only if the earlier ones failed. Which one succeeds
/// depends only on the guest's page protections, so it is the same in every
/// run. The words are a fallback, not the first choice, because they cost one
/// trap per eight bytes.
pub(crate) fn read_written<M: MemoryAccess>(
    memory: &M,
    start: AddrMut<'_, u8>,
    buf: &mut [u8],
) -> Result<(), Errno> {
    let Err(error) = memory.read_values(Addr::from(start), buf) else {
        return Ok(());
    };
    if crate::syscalls::read_guest_exact(memory, start, buf).is_ok()
        || read_words(memory, start.as_raw(), buf).is_ok()
    {
        return Ok(());
    }
    Err(error)
}

/// Method 3 of [`read_written`].
fn read_words<M: MemoryAccess>(memory: &M, addr: usize, buf: &mut [u8]) -> Result<(), Errno> {
    const WORD: usize = std::mem::size_of::<u64>();
    let end = addr.checked_add(buf.len()).ok_or(Errno::EFAULT)?;
    let mut word_addr = addr & !(WORD - 1);
    while word_addr < end {
        let word = memory
            .read_value(Addr::<u64>::from_raw(word_addr).ok_or(Errno::EFAULT)?)?
            .to_ne_bytes();
        let low = addr.max(word_addr);
        let high = end.min(word_addr + WORD);
        buf[low - addr..high - addr].copy_from_slice(&word[low - word_addr..high - word_addr]);
        word_addr += WORD;
    }
    Ok(())
}

/// The locating half, split out from the guest read so it can be bracketed.
///
/// Returns the chunk width and one short digest per chunk, or an empty vector
/// when the extent fits in a single chunk and the list would only repeat the
/// whole-extent digest.
fn chunk_digests(buf: &[u8]) -> (usize, Vec<String>) {
    let size = buf.len();
    let chunk = std::cmp::max(CHUNK_MIN, size.div_ceil(CHUNK_CAP));
    if size <= chunk {
        return (chunk, Vec::new());
    }
    let chunks = buf
        .chunks(chunk)
        // Short prefix per chunk: this locates a window, it does not
        // authenticate one, and eight full SHA-256 digests per buffer would
        // dominate the line without making the location any sharper. Truncated
        // explicitly rather than with a `{:.8}` precision, which `Digest`'s
        // Display does not honour -- it delegates to LowerHex and ignores the
        // formatter's precision, so the specifier silently printed the full
        // digest.
        .map(|c| {
            Digest::new(c)
                .to_string()
                .chars()
                .take(8)
                .collect::<String>()
        })
        .collect();
    (chunk, chunks)
}

/// Match the module target of the I/O-buffer records, including the in-guest
/// forwarder's target policy. Callers in helpers or the top-level syscall
/// dispatcher must not expand the macro under their own module targets.
pub(crate) fn observed() -> bool {
    crate::detlog_observed!()
}

/// ⚠️ THE GUARD IS FIRST AND THAT IS THE POINT. Everything below it touches
/// guest memory: for `recvmsg` the extents cannot even be computed without
/// reading a `msghdr` and an `iovec` array out of the guest. That is
/// preparatory work done BEFORE the `detlog!`, which is exactly the shape that
/// made `--detlog-stack` and `--detlog-heap` cost 4.36x and 4.76x on a boot
/// with logging off, producing 123 bytes of log. `detlog_observed!()` is
/// checked before any of it so the disabled path is genuinely inert, which is
/// the property a default-on check has to have.
pub(crate) fn detlog_io_buffers<G, T>(
    guest: &mut G,
    call: &Syscall,
    ret: i64,
    dettid: DetTid,
    rng_output: Option<&[BufferExtent]>,
) where
    G: Guest<T>,
    T: Tool,
{
    detlog_io_buffers_with_entry_geometry(guest, call, ret, dettid, rng_output, None)
}

/// Locations come from complete captured metadata; payload always comes from
/// actual post-call guest memory. RNG's committed geometry takes precedence.
///
/// NOTHING HERE CAN CHANGE THE CALL'S RESULT. This runs only while its records
/// are read, so anything it decided would differ between a run that logs and
/// one that does not. Geometry or bytes it cannot read, or a payload it cannot
/// reserve, become an explicit, compared `unobserved` record, and the guest
/// keeps the kernel's result -- for RNG output Detcore wrote itself too.
pub(crate) fn detlog_io_buffers_with_entry_geometry<G, T>(
    guest: &mut G,
    call: &Syscall,
    ret: i64,
    dettid: DetTid,
    rng_output: Option<&[BufferExtent]>,
    entry_geometry: Option<&[(usize, usize)]>,
) where
    G: Guest<T>,
    T: Tool,
{
    if !observed() {
        return;
    }
    let dir = direction(call).as_str();
    let name = call.name();
    // NAME THE DESCRIPTOR THE BYTES CAME THROUGH.
    //
    // A content divergence is classified by WHAT the differing bytes are, and
    // the descriptor is the cheapest available answer to that. Without it,
    // identifying one real case cost reading backward five syscalls through a
    // 5.8 MB log to find `socket(16, 524291, 0) = Ok(11)` and recognising
    // AF_NETLINK by hand; with it, "this is a netlink dump" is on the line that
    // diverged.
    //
    // Safe to add to a byte-for-byte compared surface because the value is
    // ALREADY compared and already stable: the `[syscall]` lines carry these
    // same fds, and across two verify pairs measured 2026-08-25 every
    // fd-bearing syscall line matched with zero differing lines. `-` covers the
    // calls with no single fd argument (getrandom, getcwd, readlink), which is
    // a fact about the call rather than a missing lookup.
    let fd = match crate::syscalls::helpers::get_fd(*call) {
        Some(fd) => fd.to_string(),
        None => "-".to_string(),
    };
    // Prefer complete actual-attempt geometry to re-reading a recvmsg header
    // that the output may overwrite. With no certificate, keep the existing
    // post-call observation. Failed geometry/payload reads and incomplete
    // coverage are explicit compared `unobserved` entries, for every call. A
    // readable aliased payload can be hashed without writing metadata over
    // it. The guest keeps the kernel's result.
    let unobserved = |reason: String| {
        crate::detlog!(
            "[iobuf][dtid {}] {} {} fd={} unobserved ret={} reason={}",
            dettid,
            name,
            dir,
            fd,
            ret,
            reason
        );
    };
    let receive = match call {
        Syscall::Recvmsg(receive) => Some(*receive),
        _ => None,
    };
    let moved_extents = {
        let memory = guest.memory();
        let extents = if rng_output.is_none() {
            entry_geometry.map(|geometry| {
                let iovecs: Vec<libc::iovec> = geometry
                    .iter()
                    .map(|&(base, len)| libc::iovec {
                        iov_base: base as *mut libc::c_void,
                        iov_len: len,
                    })
                    .collect();
                Ok(iovec_extents_from_slice(&iovecs, ret))
            })
        } else {
            None
        };
        match extents.unwrap_or_else(|| observed_extents(&memory, call, ret, rng_output)) {
            Ok(extents) => extents,
            Err(_) if receive.is_some() => {
                unobserved("header-or-iovec-unreadable".to_string());
                return;
            }
            Err(_) => {
                unobserved("geometry-unreadable".to_string());
                return;
            }
        }
    };
    // Without MSG_TRUNC, Linux returns at most what the iovec it imported
    // holds, so a re-read iovec that holds less was overwritten; its extents
    // are still hashed below, as before, and the entry follows them. With
    // MSG_TRUNC a datagram returns its full length, so the check cannot be
    // made.
    let covered: u64 = moved_extents.iter().map(|extent| extent.len).sum();
    let short = receive
        .is_some_and(|receive| receive.flags() & libc::MSG_TRUNC == 0 && covered < ret as u64);
    let records = matches!(call, Syscall::Getdents64(_));
    // A stat result's fields go on its record, so a comparison names the field.
    let fields = stat_fields(&guest.memory(), call, ret)
        .map_or_else(String::new, |fields| format!(" {fields}"));
    for extent in moved_extents {
        let digests = extent_digests(
            guest,
            extent.addr,
            extent.len,
            rng_output.is_some(),
            records,
        );
        let (whole, chunk, chunks, unread) = match digests {
            Ok(digests) => digests,
            Err(reason) => {
                unobserved(format!("{reason} at={:#x}+{}", extent.addr, extent.len));
                return;
            }
        };
        let located = if chunks.is_empty() {
            String::new()
        } else {
            format!(" chunks={}:{}", chunk, chunks.join(","))
        };
        let unread = if unread == 0 {
            String::new()
        } else {
            format!(" unread_padding={unread}")
        };
        crate::detlog!(
            "[iobuf][dtid {}] {} {} fd={} {:#x}+{}->{}{}{}{}",
            dettid,
            name,
            dir,
            fd,
            extent.addr,
            extent.len,
            whole,
            located,
            unread,
            fields
        );
    }
    if short {
        unobserved(format!("iovec-short covered={covered}"));
    }
}

#[cfg(test)]
mod event_tests {
    include!("io_buffers/user_access_event_tests.rs");
    use std::io::IoSlice;
    use std::io::IoSliceMut;
    use std::sync::Arc;
    use std::sync::Mutex;

    use detcore_model::happens_before::HappensBeforeProgram;
    use detcore_model::happens_before::HappensBeforeSpec;
    use nix::fcntl::OFlag;
    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Pid;
    use reverie::syscalls::SyscallArgs;
    use tokio::sync::oneshot;
    use tracing::Event;
    use tracing::Id;
    use tracing::Level;
    use tracing::Metadata;
    use tracing::Subscriber;
    use tracing::field::Field;
    use tracing::field::Visit;
    use tracing::span::Attributes;
    use tracing::span::Record;

    use super::*;
    use crate::Config;
    use crate::Detcore;
    use crate::GlobalState;
    use crate::Sysno;
    use crate::ThreadState;
    use crate::fd::DetFd;
    use crate::fd::FdType;
    use crate::resources::Permission;
    use crate::resources::ResourceID;
    use crate::tool_global::GlobalRequest;
    use crate::tool_global::GlobalResponse;
    use crate::tool_global::ResumeStatus;
    use crate::types::DetPid;
    use crate::types::LogicalTime;
    use crate::types::OpenFileId;

    const FD: i32 = 3;
    const IOV: usize = 0x1000;
    const FIRST_DEST: usize = 0x2000;
    const RETRY_DEST: usize = 0x3000;
    const PIPE_BYTES: &[u8; 4] = b"pipe";
    const CANARY: u8 = 0xa5;

    // Numeric guest addresses never become host slices. The fixed arena also
    // makes corrupted descriptors fail promptly rather than allocate by length.
    #[derive(Clone)]
    struct EventMemory(Arc<Mutex<Vec<u8>>>, Arc<Mutex<MemoryReads>>);

    #[derive(Default)]
    struct MemoryReads {
        imported_entries: usize,
        import_error: Option<(usize, Errno)>,
        import_failed: bool,
        after_import_error: Vec<&'static str>,
        observer_reads: Vec<(usize, usize)>,
        digest_error: Option<Errno>,
        /// Spare the digest's aligned eight-byte word reads from
        /// `digest_error`, so that only the wider read at `FIRST_DEST` fails.
        digest_error_spares_words: bool,
        /// Exact (`read_vectored`) reads, which the digest makes only after a
        /// scalar read fails, and the error they return at `FIRST_DEST`.
        exact_reads: Vec<(usize, usize)>,
        exact_error: Option<Errno>,
        user_copy_audit: bool,
        copy_done: bool,
        copy_actions: std::collections::VecDeque<(usize, Result<usize, Errno>)>,
        copy_lengths: Vec<usize>,
        after_copy: Vec<&'static str>,
    }

    impl EventMemory {
        fn new() -> Self {
            Self(
                Arc::new(Mutex::new(vec![CANARY; 0x4000])),
                Arc::new(Mutex::new(MemoryReads::default())),
            )
        }

        fn put_iovec(&self, index: usize, base: usize, len: usize) {
            let start = IOV + index * std::mem::size_of::<libc::iovec>();
            let mut bytes = self.0.lock().unwrap();
            bytes[start..start + 8].copy_from_slice(&base.to_ne_bytes());
            bytes[start + 8..start + 16].copy_from_slice(&len.to_ne_bytes());
        }

        fn iovec(&self, index: usize) -> (usize, usize) {
            let address = IOV + index * std::mem::size_of::<libc::iovec>();
            let iov: libc::iovec = self
                .read_value(Addr::<libc::iovec>::from_raw(address).unwrap())
                .unwrap();
            (iov.iov_base as usize, iov.iov_len)
        }

        fn bytes(&self, address: usize, len: usize) -> Vec<u8> {
            self.0.lock().unwrap()[address..address + len].to_vec()
        }

        fn copy_read(&self, start: usize, buf: &mut [u8]) -> Result<(), Errno> {
            let end = start.checked_add(buf.len()).ok_or(Errno::EFAULT)?;
            let bytes = self.0.lock().unwrap();
            buf.copy_from_slice(bytes.get(start..end).ok_or(Errno::EFAULT)?);
            Ok(())
        }
    }

    impl MemoryAccess for EventMemory {
        fn write_with_user_access(
            &mut self,
            addr: AddrMut<u8>,
            buf: &[u8],
        ) -> Result<usize, Errno> {
            let (written, outcome) = {
                let mut audit = self.1.lock().unwrap();
                audit.copy_lengths.push(buf.len());
                if audit.import_failed {
                    audit.after_import_error.push("user-write");
                }
                audit
                    .copy_actions
                    .pop_front()
                    .unwrap_or((buf.len(), Ok(buf.len())))
            };
            assert!(written <= buf.len());
            let start = addr.as_raw();
            let end = start.checked_add(written).ok_or(Errno::EFAULT)?;
            self.0
                .lock()
                .unwrap()
                .get_mut(start..end)
                .ok_or(Errno::EFAULT)?
                .copy_from_slice(&buf[..written]);
            self.1.lock().unwrap().copy_done = true;
            outcome
        }

        /// Only the digest's exact read of one extent, after its scalar read
        /// failed; any other vectored read is still a fixture violation. It is
        /// audited like a scalar read, so a phase that forbids memory reads
        /// also forbids this one.
        fn read_vectored(
            &self,
            remote: &[IoSlice],
            local: &mut [IoSliceMut],
        ) -> Result<usize, Errno> {
            let ([remote], [local]) = (remote, local) else {
                panic!("event fixture must use its scalar memory override")
            };
            let start = remote.as_ptr() as usize;
            assert_eq!(remote.len(), local.len());
            let mut reads = self.1.lock().unwrap();
            reads.exact_reads.push((start, remote.len()));
            if reads.import_failed {
                reads.after_import_error.push("exact-read");
            }
            if reads.user_copy_audit && reads.copy_done {
                reads.after_copy.push("exact-read");
            }
            if start == FIRST_DEST
                && let Some(error) = reads.exact_error
            {
                return Err(error);
            }
            drop(reads);
            self.copy_read(start, local)?;
            Ok(local.len())
        }

        fn write_vectored(
            &mut self,
            _local: &[IoSlice],
            _remote: &mut [IoSliceMut],
        ) -> Result<usize, Errno> {
            panic!("event fixture must use its scalar memory override")
        }

        fn read<'a, A>(&self, addr: A, buf: &mut [u8]) -> Result<usize, Errno>
        where
            A: Into<Addr<'a, u8>>,
        {
            let start = addr.into().as_raw();
            let mut reads = self.1.lock().unwrap();
            reads.observer_reads.push((start, buf.len()));
            if reads.import_failed {
                reads.after_import_error.push("memory-read");
            }
            if reads.user_copy_audit && reads.copy_done {
                reads.after_copy.push("memory-read");
            }
            if start == FIRST_DEST
                && let Some(error) = reads.digest_error
                && !(reads.digest_error_spares_words && buf.len() == 8)
            {
                return Err(error);
            }
            drop(reads);
            self.copy_read(start, buf)?;
            Ok(buf.len())
        }

        fn read_exact_with_user_access<'a, A>(&self, addr: A, buf: &mut [u8]) -> Result<(), Errno>
        where
            A: Into<Addr<'a, u8>>,
        {
            {
                let mut reads = self.1.lock().unwrap();
                reads.imported_entries += 1;
                if reads.user_copy_audit && reads.copy_done {
                    reads.after_copy.push("user-read");
                }
                if reads.import_failed {
                    reads.after_import_error.push("user-read");
                }
                if let Some((attempt, error)) = reads.import_error
                    && reads.imported_entries == attempt
                {
                    reads.import_failed = true;
                    return Err(error);
                }
            }
            self.copy_read(addr.into().as_raw(), buf)
        }

        fn write(&mut self, addr: AddrMut<u8>, buf: &[u8]) -> Result<usize, Errno> {
            assert!(
                !self.1.lock().unwrap().user_copy_audit,
                "random output used debugger write"
            );
            let start = addr.as_raw();
            let end = start.checked_add(buf.len()).ok_or(Errno::EFAULT)?;
            let mut bytes = self.0.lock().unwrap();
            bytes
                .get_mut(start..end)
                .ok_or(Errno::EFAULT)?
                .copy_from_slice(buf);
            Ok(buf.len())
        }
    }

    type RetryGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

    /// Opt-in syscall scripting for the pairing-to-recorded-probe control.
    /// Other EventGuest scenarios keep refusing these additional injections.
    struct PairingProbe {
        accepted_fd: i32,
        carried_fd: i32,
        calls: Vec<(Sysno, i32)>,
    }

    struct EventGuest {
        config: Config,
        thread: ThreadState<()>,
        memory: EventMemory,
        injected_iovecs: Vec<(usize, usize)>,
        injected_zero_reads: usize,
        // Enabled only by the io_uring refusal control. Count the actual Guest
        // injection boundary while returning the same ENOSYS as the handler:
        // errno alone must not hide a forwarding regression.
        io_uring_injections: Option<usize>,
        polls: Mutex<Vec<u32>>,
        /// `Resources::backend_runtime_bootstrap` of each resource request,
        /// in the order the requests arrive.
        request_marks: Mutex<Vec<bool>>,
        releases: Mutex<usize>,
        retry_gate: Mutex<Option<RetryGate>>,
        /// What this fake backend answers to
        /// `Guest::is_backend_runtime_bootstrap`.
        backend_runtime_bootstrap: bool,
        /// Whether this fake backend's `Guest::user_address_limit` query
        /// fails, and how many times it has been asked.
        user_address_limit_fails: bool,
        user_address_limit_queries: Mutex<usize>,
        /// The happens-before checkpoints requested, in order.
        hb_requests: Mutex<Vec<ResourceID>>,
        /// Report the fixture's memory regions without the user-copy audit.
        report_memory_regions: bool,
        /// The `sendmsg` and `sendmmsg` attempts injected: the first would
        /// block, the second sends.
        send_attempts: usize,
        /// The ancillary input visible at each injected send attempt.
        send_controls: Vec<Vec<u8>>,
        /// Memory visible to a sibling when an export report yields.
        export_wait_controls: Mutex<Vec<Vec<u8>>>,
        /// `Resources::passes_descriptors_out` of each resource request, in
        /// the order the requests arrive, the empty ones included.
        passes_out: Mutex<Vec<bool>>,
        /// What a `connect`'s second attempt returns.
        connect_completes: Result<i64, Errno>,
        pairing_probe: Option<PairingProbe>,
        /// Enabled by an unshare row that is performed: the mask of each
        /// injected `unshare`, which this fake kernel answers with 0, as
        /// Linux's `ksys_unshare` does for a mask it applies.
        unshare_injections: Option<Vec<usize>>,
        /// How many `GlobalRequest::PrivateTable` reports arrived.
        private_tables: Mutex<usize>,
        /// What this fake scheduler answers to `GlobalRequest::UnshareTaskCheck`:
        /// whether another thread of the caller's process is live.
        other_live_thread: bool,
        /// The effective capability set this fake kernel's `capget` reports
        /// for the caller; `None` where no capget is expected.
        effective_capabilities: Option<u64>,
        /// What this fake kernel answers an injected `unshare` with instead
        /// of 0 ([`Self::unshare_injections`]), as a Linux provider that does
        /// not implement it answers `ENOSYS`.
        unshare_errno: Option<Errno>,
        /// Enabled by a close_range row that is performed: the arguments of
        /// each injected `close_range`, which this fake kernel answers with 0.
        close_range_injections: Option<Vec<(usize, usize, usize)>>,
        /// What this fake ledger answers `GlobalRequest::FlockCloseCheck`
        /// with, and how many it was asked.
        flock_close_refusal: Option<String>,
        flock_close_checks: Mutex<usize>,
        /// Each `GlobalRequest::UnshareNamespaces` (flags, `unshares_fs`,
        /// `owner_may_differ`): the namespaces a performed unshare records.
        namespace_records: Mutex<Vec<(u64, bool, bool)>>,
        /// The record-lock changes that arrived
        /// (`GlobalRequest::RecordLockWait`, `record_lock_waits`).
        record_lock_waits: Mutex<Vec<crate::record_lock_waits::RecordLockWaitOp>>,
    }

    impl EventGuest {
        fn audit_call(&self, operation: &'static str) -> bool {
            let mut audit = self.memory.1.lock().unwrap();
            if audit.user_copy_audit && audit.copy_done {
                audit.after_copy.push(operation);
            }
            if audit.import_failed {
                audit.after_import_error.push(operation);
            }
            audit.user_copy_audit
        }
    }

    struct UnusedStackGuard;

    /// Where the fixture's guest stack starts, and where it ends.
    const STACK_BASE: usize = 0x3c00;
    const STACK_END: usize = 0x4000;
    /// The process id the fixture's injected `getpid` and `SO_PEERCRED`
    /// report.
    const EVENT_PID: i32 = 4242;

    /// A guest stack in the fixture's memory, for the injections that need
    /// one (`socket_option`): values are written as they are pushed.
    struct EventStack {
        memory: EventMemory,
        top: usize,
    }

    impl reverie::Stack for EventStack {
        type StackGuard = UnusedStackGuard;

        fn size(&self) -> usize {
            self.top - STACK_BASE
        }

        fn capacity(&self) -> usize {
            STACK_END - STACK_BASE
        }

        fn push<'stack, T>(&mut self, value: T) -> Addr<'stack, T> {
            let at = self.reserve::<T>();
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&value as *const T).cast::<u8>(),
                    std::mem::size_of::<T>(),
                )
            };
            let start = at.as_raw();
            self.memory.0.lock().unwrap()[start..start + bytes.len()].copy_from_slice(bytes);
            Addr::from_raw(start).unwrap()
        }

        fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
            let align = std::mem::align_of::<T>();
            let at = self.top.div_ceil(align) * align;
            self.top = at + std::mem::size_of::<T>();
            assert!(self.top <= STACK_END, "the fixture's stack overflowed");
            AddrMut::from_raw(at).unwrap()
        }

        fn commit(self) -> Result<Self::StackGuard, Errno> {
            Ok(UnusedStackGuard)
        }
    }

    impl Drop for UnusedStackGuard {
        fn drop(&mut self) {}
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for EventGuest {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            let response = match crate::tool_global::without_cpu_publication(message.2) {
                GlobalRequest::RequestResources(request, _)
                    if request.resources.keys().any(|resource| {
                        matches!(
                            resource,
                            ResourceID::HappensBeforeSyscallCheckpoint { .. }
                                | ResourceID::HappensBeforePosthookInterrupted { .. }
                        )
                    }) =>
                {
                    self.hb_requests
                        .lock()
                        .unwrap()
                        .extend(request.resources.keys().cloned());
                    GlobalResponse::RequestResources(ResumeStatus::Normal)
                }
                GlobalRequest::RequestResources(request, _) if request.resources.is_empty() => {
                    // A send's report of a pass-out before an attempt
                    // (`Detcore::passes_descriptors_out_now`).
                    self.export_wait_controls
                        .lock()
                        .unwrap()
                        .push(message_control(&self.memory));
                    self.passes_out
                        .lock()
                        .unwrap()
                        .push(request.passes_descriptors_out);
                    GlobalResponse::RequestResources(ResumeStatus::Normal)
                }
                GlobalRequest::RequestResources(request, _)
                    if !request
                        .resources
                        .contains_key(&ResourceID::InternalIOPolling) =>
                {
                    // A blocking call's requests: the one that leaves the
                    // turn and the one that rejoins it.
                    self.passes_out
                        .lock()
                        .unwrap()
                        .push(request.passes_descriptors_out);
                    GlobalResponse::RequestResources(ResumeStatus::Normal)
                }
                GlobalRequest::RequestResources(request, _) => {
                    self.passes_out
                        .lock()
                        .unwrap()
                        .push(request.passes_descriptors_out);
                    assert_eq!(request.resources.len(), 1);
                    assert_eq!(
                        request.resources.get(&ResourceID::InternalIOPolling),
                        Some(&Permission::W)
                    );
                    self.polls.lock().unwrap().push(request.poll_attempt);
                    self.request_marks
                        .lock()
                        .unwrap()
                        .push(request.backend_runtime_bootstrap);
                    match request.poll_attempt {
                        0 => {}
                        1 => {
                            if self.send_attempts == 0 {
                                assert_eq!(self.injected_iovecs, [(FIRST_DEST, 8)]);
                            }
                            let (parked, resume) = self.retry_gate.lock().unwrap().take().unwrap();
                            parked.send(()).unwrap();
                            resume.await.unwrap();
                        }
                        attempt => panic!("unexpected extra readv poll {attempt}"),
                    }
                    GlobalResponse::RequestResources(ResumeStatus::Normal)
                }
                GlobalRequest::ReleaseAllResources => {
                    self.audit_call("release");
                    *self.releases.lock().unwrap() += 1;
                    GlobalResponse::ReleaseAllResources(())
                }
                GlobalRequest::PrivateTable => {
                    *self.private_tables.lock().unwrap() += 1;
                    GlobalResponse::PrivateTable(())
                }
                GlobalRequest::UnshareTaskCheck(_) => {
                    GlobalResponse::UnshareTaskCheck(if self.other_live_thread {
                        crate::scheduler::other_namespaces::UnshareTaskCheck::Einval
                    } else {
                        crate::scheduler::other_namespaces::UnshareTaskCheck::Admit
                    })
                }
                GlobalRequest::FlockCloseCheck(..) => {
                    *self.flock_close_checks.lock().unwrap() += 1;
                    GlobalResponse::FlockCloseCheck(self.flock_close_refusal.clone())
                }
                GlobalRequest::UnshareNamespaces(flags, unshares_fs, owner_may_differ) => {
                    self.namespace_records.lock().unwrap().push((
                        flags,
                        unshares_fs,
                        owner_may_differ,
                    ));
                    assert_eq!(
                        flags,
                        libc::CLONE_NEWUTS as u64,
                        "this fake scheduler numbers a UTS namespace alone"
                    );
                    GlobalResponse::UnshareNamespaces(vec![(
                        crate::scheduler::other_namespaces::NamespaceKind::Uts,
                        1,
                    )])
                }
                GlobalRequest::RecordLockWait(op) => {
                    self.record_lock_waits.lock().unwrap().push(op);
                    GlobalResponse::RecordLockWait(crate::record_lock_waits::Verdict::Noted)
                }
                request => panic!("unexpected readv event RPC: {request:?}"),
            };
            (None, response)
        }

        fn config(&self) -> &Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for EventGuest {
        type Memory = EventMemory;
        type Stack = EventStack;

        fn tid(&self) -> Pid {
            Pid::from_raw(self.thread.dettid.as_raw())
        }

        fn pid(&self) -> Pid {
            Pid::from_raw(self.thread.detpid.unwrap().as_raw())
        }

        fn ppid(&self) -> Option<Pid> {
            None
        }

        fn is_backend_runtime_bootstrap(&self) -> bool {
            self.backend_runtime_bootstrap
        }

        fn memory(&self) -> Self::Memory {
            self.memory.clone()
        }

        fn thread_state_mut(&mut self) -> &mut ThreadState<()> {
            &mut self.thread
        }

        fn thread_state(&self) -> &ThreadState<()> {
            &self.thread
        }

        async fn regs(&mut self) -> libc::user_regs_struct {
            if self.audit_call("regs") {
                // SAFETY: user_regs_struct is plain integers; all zeroes is valid.
                let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
                crate::arch::set_instruction_pointer(&mut regs, 0x4000);
                // x86_64's reserved flags bit 1, which always reads as one.
                #[cfg(target_arch = "x86_64")]
                {
                    regs.eflags = 2;
                }
                return regs;
            }
            panic!("buffer observation must not request register evidence")
        }

        async fn set_regs(&mut self, _regs: libc::user_regs_struct) -> Result<(), Error> {
            assert!(self.audit_call("set-regs"));
            Ok(())
        }

        fn detlog_memory_regions(&self) -> Option<Vec<reverie::DetlogMemoryRegion>> {
            if !self.audit_call("memory-regions") && !self.report_memory_regions {
                return None;
            }
            Some(vec![
                reverie::DetlogMemoryRegion {
                    kind: reverie::DetlogRegionKind::Stack,
                    start: FIRST_DEST as u64,
                    end: (FIRST_DEST + 8) as u64,
                },
                reverie::DetlogMemoryRegion {
                    kind: reverie::DetlogRegionKind::Heap,
                    start: RETRY_DEST as u64,
                    end: (RETRY_DEST + 8) as u64,
                },
            ])
        }

        async fn stack(&mut self) -> Self::Stack {
            EventStack {
                memory: self.memory.clone(),
                top: STACK_BASE,
            }
        }

        async fn daemonize(&mut self) {
            panic!("readv event must not daemonize")
        }

        async fn inject<S: SyscallInfo>(&mut self, syscall: S) -> Result<i64, Errno> {
            let (number, args) = syscall.into_parts();
            if let Some(probe) = &mut self.pairing_probe {
                probe.calls.push((number, args.arg0 as i32));
                match Syscall::from_raw(number, args) {
                    Syscall::Accept4(_) => return Ok(i64::from(probe.accepted_fd)),
                    Syscall::Fstat(call) => {
                        assert_eq!(call.fd(), probe.carried_fd);
                        // A valid fixed file identity, written into the same
                        // guest stack buffer the production probe reserved.
                        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                        stat.st_dev = 1;
                        stat.st_ino = 123;
                        stat.st_mode = libc::S_IFREG | 0o600;
                        stat.st_nlink = 1;
                        stat.st_size = 8;
                        self.memory.write_value(call.stat().unwrap().0, &stat)?;
                        return Ok(0);
                    }
                    Syscall::Fcntl(call) => {
                        assert_eq!(call.fd(), FD);
                        // R/R makes A's socket nonblocking after classifying
                        // its peer. A began with the fixture's O_RDONLY flags.
                        // The accepted socket already has SOCK_NONBLOCK.
                        let reverie::syscalls::FcntlCmd::F_SETFL(flags) = call.cmd() else {
                            panic!("unexpected peer classification probe");
                        };
                        assert_eq!(flags, OFlag::O_NONBLOCK.bits());
                        return Ok(0);
                    }
                    _ => {}
                }
            }
            if number == Sysno::unshare
                && let Some(injected) = self.unshare_injections.as_mut()
            {
                injected.push(args.arg0);
                return self.unshare_errno.map_or(Ok(0), Err);
            }
            if number == Sysno::close_range
                && let Some(injected) = self.close_range_injections.as_mut()
            {
                injected.push((args.arg0, args.arg1, args.arg2));
                return Ok(0);
            }
            if number == Sysno::capget
                && let Some(effective) = self.effective_capabilities
            {
                // `cap_capget`'s two data words, each `effective`,
                // `permitted`, `inheritable`: the low and the high 32 bits.
                let mut words = [0_u8; 24];
                for (word, half) in [(0, effective as u32), (3, (effective >> 32) as u32)] {
                    for set in [word, word + 1] {
                        words[set * 4..set * 4 + 4].copy_from_slice(&half.to_ne_bytes());
                    }
                }
                let at = args.arg1;
                self.memory.0.lock().unwrap()[at..at + words.len()].copy_from_slice(&words);
                return Ok(0);
            }
            if matches!(
                number,
                Sysno::io_uring_setup | Sysno::io_uring_enter | Sysno::io_uring_register
            ) {
                let calls = self
                    .io_uring_injections
                    .as_mut()
                    .expect("unexpected io_uring injection outside its refusal control");
                *calls += 1;
                // No host syscall: this fake backend records the invocation
                // boundary even when the reported errno remains unchanged.
                return Err(Errno::ENOSYS);
            }
            match Syscall::from_raw(number, args) {
                Syscall::Sendmsg(_) | Syscall::Sendmmsg(_) | Syscall::Connect(_) => {
                    if !matches!(Syscall::from_raw(number, args), Syscall::Connect(_)) {
                        self.send_controls.push(message_control(&self.memory));
                    }
                    self.send_attempts += 1;
                    let connect = matches!(Syscall::from_raw(number, args), Syscall::Connect(_));
                    return match self.send_attempts {
                        1 => Err(Errno::EAGAIN),
                        2 if connect => self.connect_completes,
                        2 => Ok(1),
                        attempt => panic!("unexpected extra send or connect attempt {attempt}"),
                    };
                }
                // A connected stream socket whose peer is this process
                // (`classify_guest_held_peer`).
                Syscall::Getsockopt(call) => {
                    let value: Vec<u8> = match call.optname() {
                        libc::SO_TYPE => libc::SOCK_STREAM.to_ne_bytes().to_vec(),
                        libc::SO_ACCEPTCONN => 0i32.to_ne_bytes().to_vec(),
                        libc::SO_PEERCRED => [EVENT_PID, 0, 0]
                            .iter()
                            .flat_map(|field| field.to_ne_bytes())
                            .collect(),
                        other => panic!("unexpected socket option {other}"),
                    };
                    let mut arena = self.memory.0.lock().unwrap();
                    let at = call.optval().unwrap().as_raw();
                    arena[at..at + value.len()].copy_from_slice(&value);
                    let length = call.optlen().unwrap().as_raw();
                    arena[length..length + 4].copy_from_slice(&(value.len() as u32).to_ne_bytes());
                    return Ok(0);
                }
                Syscall::Getpid(_) => return Ok(EVENT_PID as i64),
                _ => {}
            }
            if let Syscall::Read(call) = Syscall::from_raw(number, args) {
                assert_eq!(call.len(), 0);
                self.injected_zero_reads += 1;
                if call.fd() == -1 {
                    return Err(Errno::EBADF);
                }
                assert_eq!(call.fd(), FD);
                assert_ne!(
                    self.thread.with_detfd(FD, |fd| fd.ty()).unwrap(),
                    FdType::Rng
                );
                return Err(Errno::EINVAL);
            }
            let Syscall::Readv(call) = Syscall::from_raw(number, args) else {
                panic!("unexpected injected syscall {number}");
            };
            assert_eq!(call.fd(), FD);
            assert_eq!(call.iov().unwrap().as_raw(), IOV);
            assert_eq!(call.len(), 1);
            assert_eq!(
                self.thread.with_detfd(FD, |fd| fd.ty()).unwrap(),
                FdType::Pipe,
                "an RNG readv must be emulated without injection"
            );
            // Each actual nonblocking kernel attempt imports its own array.
            // The first attempt moves nothing; only the retry writes bytes.
            let (base, len) = self.memory.iovec(0);
            self.injected_iovecs.push((base, len));
            match self.injected_iovecs.len() {
                1 => Err(Errno::EAGAIN),
                2 => {
                    assert!(len >= PIPE_BYTES.len());
                    self.memory
                        .write_exact(AddrMut::from_raw(base).unwrap(), PIPE_BYTES)?;
                    Ok(PIPE_BYTES.len() as i64)
                }
                attempt => panic!("unexpected extra readv injection {attempt}"),
            }
        }

        async fn tail_inject<S: SyscallInfo>(&mut self, _syscall: S) -> reverie::Never {
            panic!("readv must return through the event observer")
        }

        fn set_timer(&mut self, _schedule: reverie::TimerSchedule) -> Result<(), Error> {
            if self.audit_call("timer") {
                return Ok(());
            }
            panic!("event fixture has no PMU timeslice")
        }

        fn set_timer_precise(&mut self, _schedule: reverie::TimerSchedule) -> Result<(), Error> {
            if self.audit_call("timer") {
                return Ok(());
            }
            panic!("event fixture has no PMU timeslice")
        }

        fn read_clock(&mut self) -> Result<u64, Error> {
            if self.audit_call("clock") {
                return Ok(0);
            }
            panic!("event fixture must not read a host clock")
        }

        fn user_address_limit(&self) -> Result<reverie::UserAddressLimit, Error> {
            *self.user_address_limit_queries.lock().unwrap() += 1;
            if self.user_address_limit_fails {
                // A failure that carries the errno a bad range would get, so
                // a guest result cannot pass for the tool's failure.
                return Err(Errno::EFAULT.into());
            }
            // The KVM guest's report, as the fixture's capabilities describe
            // a KVM backend.
            Ok(reverie::UserAddressLimit {
                max_end: reverie::X86_64_FOUR_LEVEL_USER_ADDRESS_LIMIT,
                caps_single_vector: true,
            })
        }
    }

    fn event_guest(ty: FdType, retry_gate: Option<RetryGate>) -> (Detcore, EventGuest) {
        let config = Config {
            seed: 0,
            rng_seed: Some(0),
            sequentialize_threads: true,
            recordreplay_modes: false,
            replaying: false,
            record_preemptions: false,
            max_timeslice: None,
            detlog_io_buffers: true,
            detlog_heap: false,
            detlog_stack: false,
            detlog_anon: None,
            detlog_regs: false,
            ..Config::default().with_backend(|backend| {
                // The two behaviours the old `backend_is_kvm` identity flag
                // selected that remain capabilities. The third, KVM's user
                // address limit, is the guest's `user_address_limit` answer.
                backend.provides_process_signal_control = true;
                backend.emulates_child_waits = true;
            })
        };
        let pid = DetPid::from_raw(1);
        let mut thread = ThreadState::new(pid, &config, ());
        thread.detpid = Some(pid);
        let fd = DetFd::new(FD, OFlag::O_RDONLY, ty, OpenFileId::new(pid, 99));
        if ty == FdType::Pipe {
            fd.set_physically_nonblocking();
        }
        thread
            .file_metadata
            .lock()
            .unwrap()
            .file_handles
            .insert(FD, fd);
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let guest = EventGuest {
            config,
            thread,
            memory: EventMemory::new(),
            injected_iovecs: Vec::new(),
            injected_zero_reads: 0,
            io_uring_injections: None,
            polls: Mutex::new(Vec::new()),
            request_marks: Mutex::new(Vec::new()),
            releases: Mutex::new(0),
            retry_gate: Mutex::new(retry_gate),
            backend_runtime_bootstrap: false,
            user_address_limit_fails: false,
            user_address_limit_queries: Mutex::new(0),
            hb_requests: Mutex::new(Vec::new()),
            report_memory_regions: false,
            send_attempts: 0,
            send_controls: Vec::new(),
            export_wait_controls: Mutex::new(Vec::new()),
            passes_out: Mutex::new(Vec::new()),
            connect_completes: Ok(0),
            pairing_probe: None,
            unshare_injections: None,
            private_tables: Mutex::new(0),
            other_live_thread: false,
            effective_capabilities: None,
            namespace_records: Mutex::new(Vec::new()),
            unshare_errno: None,
            close_range_injections: None,
            flock_close_refusal: None,
            flock_close_checks: Mutex::new(0),
            record_lock_waits: Mutex::new(Vec::new()),
        };
        (tool, guest)
    }

    /// `unshare` answers as Linux's `ksys_unshare` does before it touches any
    /// namespace: it validates the flags first (`check_unshare_flags`,
    /// kernel/fork.c:3116 in v7.1.3), so a bit no unshare flag uses is
    /// `EINVAL` whatever else the mask asks, and a mask of nothing succeeds.
    /// Of the valid flags, the ones whose unshare is not performed meet a
    /// refusal, `EPERM`, before anything reaches the host: the time
    /// namespace's (refused by name; this fixture allows unsupported
    /// operations, so the refusal is the errno). This fixture panics on an
    /// injected `unshare`, so none of these is performed. The flags that
    /// unshare no namespace are performed with Linux's semantics:
    /// `unshare_files_copies_a_shared_descriptor_table` asserts
    /// `CLONE_FILES`'s outcome with a fixture that answers the injected call. The mount namespace's unshare is performed by the
    /// mount model (`syscalls::guest_mounts`), and the user, UTS, IPC, PID,
    /// cgroup and network namespaces' by `syscalls::unshare_namespaces`;
    /// neither is asked here, except with an invalid bit, which is refused
    /// before anything is injected.
    #[tokio::test(flavor = "current_thread")]
    async fn unshare_validates_its_flags_before_the_namespace_refusal() {
        for (flags, expected) in [
            (0, Ok(0)),
            (0x1, Err(Errno::EINVAL)),         // bit 0, no unshare flag
            (0x8000_0000, Err(Errno::EINVAL)), // CLONE_IO
            (1 << 32, Err(Errno::EINVAL)),     // above every clone flag unshare takes
            (0x1000_0001, Err(Errno::EINVAL)), // CLONE_NEWUSER and bit 0
            // CLONE_NEWNS with bit 0: validated before the mount model is
            // consulted or anything is injected. (CLONE_NEWNS alone is
            // performed by the mount model, which this event guest cannot
            // do. A real guest's unshare(CLONE_NEWNS) and unshare(CLONE_NEWUSER)
            // are covered end to end, at L2 and against Linux's output, by
            // hermit-cli's guest_mount_and_user_namespaces_read_as_on_linux and
            // guest_mount_namespace tests, and the rr_suite test rr_unshare
            // reaches them too; the model's own decisions are covered by
            // detcore's guest_mounts unit tests and linux-ns-model's tests.)
            (0x0002_0001, Err(Errno::EINVAL)),
            (0x0010_0000, Err(Errno::EPERM)), // UNSHARE_EMPTY_MNTNS
            // CLONE_NEWNET with bit 0: validated before anything is injected.
            // (CLONE_NEWNET alone is performed, which this event guest
            // cannot; the network-namespace L2 test covers it.)
            (0x4000_0001, Err(Errno::EINVAL)),
            (0x0000_0080, Err(Errno::EPERM)), // CLONE_NEWTIME
            // CLONE_FILES with bit 0: validated before anything is injected.
            (0x0000_0401, Err(Errno::EINVAL)),
        ] {
            let (_tool, mut guest) = event_guest(FdType::Regular, None);
            let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
            let call = Syscall::from_raw(Sysno::unshare, SyscallArgs::new(flags, 0, 0, 0, 0, 0));
            let result = tool
                .handle_syscall_event(&mut guest, call)
                .await
                .map_err(|error| error.into_errno().expect("an errno"));
            assert_eq!(result, expected, "unshare({flags:#x})");
        }
    }

    /// A capture of the INFO records a test's calls emit.
    #[derive(Clone)]
    struct InfoCapture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for InfoCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for InfoCapture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// `unshare(CLONE_FILES)` is performed, as Linux's `ksys_unshare`
    /// applies it (`unshare_fd`), and Detcore's record follows: this fixture
    /// answers the injected `unshare` with the kernel's 0. Three callers:
    /// - a thread of the process (not its leader) whose table another thread
    ///   holds too gets a copy of its own (`Detcore::unshare_descriptor_table`):
    ///   a new table holding the same descriptors, a new incarnation, which it
    ///   alone holds, while the shared one counts one holder fewer and stays
    ///   its process's table (`process_files`); the lock ledger is told
    ///   (`GlobalRequest::PrivateTable`), and the copy is an INFO event;
    /// - a leader whose table no other task holds keeps it, as Linux keeps
    ///   it, with no report and no event;
    /// - a leader whose table another live thread of its process holds is
    ///   refused by name (`Detcore::leader_table_unshare_refusal`; this
    ///   fixture allows unsupported operations, so the refusal is `EPERM`),
    ///   before anything is performed;
    /// - a leader whose holder count still names a thread whose exit the
    ///   schedule granted (this fixture's scheduler answers that no other
    ///   thread is live) is not refused: its table is copied, and becomes its
    ///   process's.
    /// This restores the coverage of the row that pinned the old bare `EPERM`.
    #[tokio::test(flavor = "current_thread")]
    async fn unshare_files_copies_a_shared_descriptor_table() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Caller {
            SharingThread,
            LoneLeader,
            SharingLeader,
            StaleLeader,
        }
        for caller in [
            Caller::SharingThread,
            Caller::LoneLeader,
            Caller::SharingLeader,
            Caller::StaleLeader,
        ] {
            let (_tool, mut guest) = event_guest(FdType::Regular, None);
            guest.unshare_injections = Some(Vec::new());
            let pid = guest.thread.detpid.unwrap();
            if caller == Caller::SharingThread {
                // A thread of process 1 that is not its leader.
                guest.thread.dettid = DetTid::from_raw(2);
            }
            if caller != Caller::LoneLeader {
                // A second thread of the process holds the table: live, but
                // for the stale leader's, whose holder count names a thread
                // whose exit the schedule granted.
                guest.thread.file_metadata.lock().unwrap().join_holder(pid);
            }
            guest.other_live_thread = caller == Caller::SharingLeader;
            let before = Arc::clone(&guest.thread.file_metadata);
            let old_table = before.lock().unwrap().files_id;
            let old_process_files = guest.thread.process_files;
            let output = InfoCapture(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(output.clone())
                .finish();
            let _subscriber = tracing::subscriber::set_default(subscriber);
            let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
            let call = Syscall::from_raw(
                Sysno::unshare,
                SyscallArgs::new(libc::CLONE_FILES as usize, 0, 0, 0, 0, 0),
            );
            let result = tool
                .handle_syscall_event(&mut guest, call)
                .await
                .map_err(|error| error.into_errno().expect("an errno"));
            let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
            let copied = !Arc::ptr_eq(&before, &guest.thread.file_metadata);
            let copy_event = text.contains("unshared its descriptor table: a copy of its own");
            if caller == Caller::SharingLeader {
                assert_eq!(result, Err(Errno::EPERM), "{caller:?}");
                assert_eq!(
                    guest.unshare_injections.as_deref(),
                    Some(&[][..]),
                    "nothing is performed"
                );
                assert!(!copied && !copy_event, "{caller:?}: {text}");
                assert_eq!(*guest.private_tables.lock().unwrap(), 0);
                continue;
            }
            assert_eq!(result, Ok(0), "{caller:?}");
            assert_eq!(
                guest.unshare_injections.as_deref(),
                Some(&[libc::CLONE_FILES as usize][..]),
                "the call is performed, with the guest's mask"
            );
            // The counted holders decide the copy, the schedule the refusal:
            // the stale leader's table is copied, and becomes its process's.
            let shared = matches!(caller, Caller::SharingThread | Caller::StaleLeader);
            assert_eq!(copied, shared, "a copy exactly where the table was shared");
            assert_eq!(copy_event, shared, "{text}");
            assert_eq!(*guest.private_tables.lock().unwrap(), usize::from(shared));
            if caller == Caller::StaleLeader {
                assert_eq!(
                    guest.thread.process_files,
                    Some(guest.thread.file_metadata.lock().unwrap().files_id)
                );
            } else {
                assert_eq!(guest.thread.process_files, old_process_files, "{caller:?}");
            }
            // A successful unshare of the descriptor table can release the
            // caller's record locks (the old table's last reference closes
            // its files), so the waiting record locks it blocks are stale.
            assert_eq!(
                *guest.record_lock_waits.lock().unwrap(),
                [crate::record_lock_waits::RecordLockWaitOp::Activity {
                    thread: guest.thread.dettid
                }],
                "{caller:?}"
            );
            if shared {
                let table = guest.thread.file_metadata.lock().unwrap();
                assert_ne!(table.files_id, old_table, "a new incarnation");
                assert!(
                    table.file_handles.contains_key(&FD),
                    "the copy keeps the descriptor"
                );
                assert!(!table.may_be_shared(), "the caller alone holds its copy");
                drop(table);
                assert!(
                    !before.lock().unwrap().may_be_shared(),
                    "the shared table counts one holder fewer"
                );
            }
        }
    }

    /// `unshare(CLONE_NEWUTS | CLONE_FILES)` in one call, from a thread whose
    /// descriptor table another thread of its process holds too. Linux
    /// applies the mask atomically (`ksys_unshare`): `unshare_fd` copies the
    /// table, then `unshare_nsproxy_namespaces` makes the UTS namespace if
    /// the caller holds `CAP_SYS_ADMIN` over its user namespace, and
    /// otherwise fails the whole call with `EPERM`, the copy discarded.
    /// Detcore makes the UTS namespace itself, so it checks the capability
    /// itself (`Detcore::require_cap_sys_admin`, from an injected `capget`,
    /// which this fake kernel answers), before anything is performed:
    /// - with `CAP_SYS_ADMIN`, the kernel performs `CLONE_FILES` alone (the
    ///   injected mask), the caller's new UTS namespace is recorded
    ///   (`GlobalRequest::UnshareNamespaces`) and is an INFO event, and the
    ///   table is copied (`Detcore::unshare_descriptor_table`);
    /// - without it, `EPERM`, and nothing is performed, recorded or copied.
    ///
    /// This restores, with its real outcome, the row of this mask that pinned
    /// the old bare `EPERM` refusal of every unshare.
    #[tokio::test(flavor = "current_thread")]
    async fn unshare_of_a_uts_namespace_and_the_descriptor_table_in_one_call() {
        for cap_sys_admin in [true, false] {
            let (_tool, mut guest) = event_guest(FdType::Regular, None);
            guest.unshare_injections = Some(Vec::new());
            const CAP_SYS_ADMIN: u32 = 21;
            guest.effective_capabilities = Some(if cap_sys_admin { 1 << CAP_SYS_ADMIN } else { 0 });
            let pid = guest.thread.detpid.unwrap();
            // A thread of process 1 that is not its leader, whose table a
            // second thread holds too.
            guest.thread.dettid = DetTid::from_raw(2);
            guest.thread.file_metadata.lock().unwrap().join_holder(pid);
            let before = Arc::clone(&guest.thread.file_metadata);
            let output = InfoCapture(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(output.clone())
                .finish();
            let _subscriber = tracing::subscriber::set_default(subscriber);
            // Inside hermit-cli's container, where Detcore's namespace records
            // hold (a namespace-making mask is refused by name outside it).
            guest.config.in_hermit_container = true;
            let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
            let flags = (libc::CLONE_NEWUTS | libc::CLONE_FILES) as usize;
            let call = Syscall::from_raw(Sysno::unshare, SyscallArgs::new(flags, 0, 0, 0, 0, 0));
            let result = tool
                .handle_syscall_event(&mut guest, call)
                .await
                .map_err(|error| error.into_errno().expect("an errno"));
            let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
            let copied = !Arc::ptr_eq(&before, &guest.thread.file_metadata);
            let records = guest.namespace_records.lock().unwrap().clone();
            if !cap_sys_admin {
                assert_eq!(result, Err(Errno::EPERM));
                assert_eq!(
                    guest.unshare_injections.as_deref(),
                    Some(&[][..]),
                    "nothing is performed"
                );
                assert_eq!(records, [], "no namespace is recorded");
                assert!(!copied, "the table is not copied");
                assert!(!guest.thread.namespaces_differ);
                assert!(text.contains("lacks CAP_SYS_ADMIN"), "{text}");
                continue;
            }
            assert_eq!(result, Ok(0), "{text}");
            assert_eq!(
                guest.unshare_injections.as_deref(),
                Some(&[libc::CLONE_FILES as usize][..]),
                "the kernel performs CLONE_FILES alone"
            );
            assert_eq!(
                records,
                [(libc::CLONE_NEWUTS as u64, false, false)],
                "the caller's new UTS namespace is recorded"
            );
            assert!(guest.thread.namespaces_differ);
            assert!(text.contains("unshare made uts namespace 1"), "{text}");
            assert!(copied, "the shared table is copied");
            assert!(
                text.contains("unshared its descriptor table: a copy of its own"),
                "{text}"
            );
            assert_eq!(*guest.private_tables.lock().unwrap(), 1);
            assert!(!guest.thread.file_metadata.lock().unwrap().may_be_shared());
        }
    }

    /// `unshare(CLONE_NEWUSER)` first waits, in the caller's turn, until the
    /// kernel's thread group of its process counts it alone
    /// (`Detcore::await_kernel_thread_group`, reading `Threads:` of the
    /// process's `/proc/<pid>/status`), so that the kernel's own
    /// `thread_group_empty` check follows the schedule's record and not the
    /// host's timing. Where that count cannot be read, the call is refused by
    /// name before anything is performed (this fixture allows unsupported
    /// operations, so the refusal is `EPERM`), not performed on a guess that
    /// the kernel counts the caller alone (seat finding N2). Here the
    /// process's number names no host task: it is above Linux's largest
    /// `pid_max` (`PID_MAX_LIMIT`, 4194304).
    #[tokio::test(flavor = "current_thread")]
    async fn unshare_newuser_refuses_by_name_where_the_kernels_thread_count_cannot_be_read() {
        let (_tool, mut guest) = event_guest(FdType::Regular, None);
        guest.unshare_injections = Some(Vec::new());
        guest.config.in_hermit_container = true;
        // Guest task IDs name host tasks, as under ptrace.
        guest.config.backend.provides_process_signal_control = false;
        guest.thread.detpid = Some(DetPid::from_raw(0x7fff_0000));
        let output = InfoCapture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(output.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
        let call = Syscall::from_raw(
            Sysno::unshare,
            SyscallArgs::new(libc::CLONE_NEWUSER as usize, 0, 0, 0, 0, 0),
        );
        let result = tool
            .handle_syscall_event(&mut guest, call)
            .await
            .map_err(|error| error.into_errno().expect("an errno"));
        let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert_eq!(result, Err(Errno::EPERM), "{text}");
        assert_eq!(
            guest.unshare_injections.as_deref(),
            Some(&[][..]),
            "nothing is performed"
        );
        assert!(
            text.contains(
                "unshare(CLONE_NEWUSER): Detcore cannot read the kernel's thread count of the \
                 caller's process (/proc/2147418112/status: "
            ),
            "{text}"
        );
        assert!(text.contains("named refusal"), "{text}");
    }

    /// A Linux provider that does not implement `unshare` answers the
    /// performed call with `ENOSYS`, which Linux has not given since 2.6.16:
    /// Detcore refuses the call by name (docs/ARCHITECTURE.md principle 6;
    /// this fixture allows unsupported operations, so the guest receives
    /// `ENOSYS`), never as a Linux answer, and its record does not change
    /// (seat findings F5 and F6, whose evidence was a KVM reproduction line):
    /// - `unshare(CLONE_FILES)` from a thread whose table another thread
    ///   holds: the commit's guard (`Detcore::commit_other_namespaces`) comes
    ///   before the record's copy, so the table is not copied;
    /// - `close_range(fd, fd, CLOSE_RANGE_UNSHARE)` from such a thread:
    ///   Detcore splits the table first with the kernel's own
    ///   `unshare(CLONE_FILES)`, and its `ENOSYS` refuses the call before
    ///   anything is closed (no `close_range` reaches this fake kernel, which
    ///   would panic), so the descriptor stays and the table is not copied.
    #[tokio::test(flavor = "current_thread")]
    async fn enosys_from_a_performed_unshare_is_a_named_refusal() {
        for close_range in [false, true] {
            let (_tool, mut guest) = event_guest(FdType::Regular, None);
            guest.unshare_injections = Some(Vec::new());
            guest.unshare_errno = Some(Errno::ENOSYS);
            let pid = guest.thread.detpid.unwrap();
            // A thread of process 1 that is not its leader, whose table a
            // second thread holds too.
            guest.thread.dettid = DetTid::from_raw(2);
            guest.thread.file_metadata.lock().unwrap().join_holder(pid);
            let before = Arc::clone(&guest.thread.file_metadata);
            let output = InfoCapture(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(output.clone())
                .finish();
            let _subscriber = tracing::subscriber::set_default(subscriber);
            let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
            const CLOSE_RANGE_UNSHARE: usize = 1 << 1;
            let call = if close_range {
                Syscall::from_raw(
                    Sysno::close_range,
                    SyscallArgs::new(FD as usize, FD as usize, CLOSE_RANGE_UNSHARE, 0, 0, 0),
                )
            } else {
                Syscall::from_raw(
                    Sysno::unshare,
                    SyscallArgs::new(libc::CLONE_FILES as usize, 0, 0, 0, 0, 0),
                )
            };
            let result = tool
                .handle_syscall_event(&mut guest, call)
                .await
                .map_err(|error| error.into_errno().expect("an errno"));
            let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
            assert_eq!(
                result,
                Err(Errno::ENOSYS),
                "close_range={close_range}: {text}"
            );
            assert_eq!(
                guest.unshare_injections.as_deref(),
                Some(&[libc::CLONE_FILES as usize][..]),
                "close_range={close_range}: the kernel's unshare(CLONE_FILES) was asked"
            );
            assert!(
                text.contains("does not implement")
                    && text.contains("(ENOSYS)")
                    && text.contains("named refusal"),
                "close_range={close_range}: {text}"
            );
            assert!(
                Arc::ptr_eq(&before, &guest.thread.file_metadata),
                "close_range={close_range}: the table is not copied"
            );
            assert!(
                before.lock().unwrap().file_handles.contains_key(&FD),
                "close_range={close_range}: the descriptor stays"
            );
            assert_eq!(*guest.private_tables.lock().unwrap(), 0);
        }
    }

    /// close_range's close refusals on a descriptor table another thread of
    /// the caller's process holds too, from that thread: a close of a
    /// listener a blocking accept waits on (`Detcore::refuse_close_of_waited_listener`),
    /// and, where no host lock decides a file (this fixture is KVM-like), a
    /// close that would drop the last reference of a locked description
    /// (`Detcore::refuse_flock_close`, which asks the lock ledger; this fake
    /// one refuses). Without CLOSE_RANGE_UNSHARE the close acts on the shared
    /// table, and each is refused by name (this fixture allows unsupported
    /// operations, so the refusal is `EOPNOTSUPP`) before anything is
    /// performed. With it, Linux closes in the caller's copy (`dup_fd`), which
    /// drops no reference the shared table keeps: the accept goes on waiting
    /// there, the locked description keeps its reference, and neither
    /// refusal applies. Detcore splits the table (an injected
    /// `unshare(CLONE_FILES)` and the record's copy), then closes in the copy
    /// alone; the shared table keeps the descriptor (and its accept wait).
    #[tokio::test(flavor = "current_thread")]
    async fn close_range_refuses_closes_in_a_shared_table_but_not_in_its_copy() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Held {
            WaitedListener,
            LockedDescription,
        }
        const CLOSE_RANGE_UNSHARE: usize = 1 << 1;
        for held in [Held::WaitedListener, Held::LockedDescription] {
            for unshare in [false, true] {
                let (_tool, mut guest) = event_guest(FdType::Regular, None);
                guest.unshare_injections = Some(Vec::new());
                guest.close_range_injections = Some(Vec::new());
                let pid = guest.thread.detpid.unwrap();
                // A thread of process 1 that is not its leader, whose table a
                // second thread holds too.
                guest.thread.dettid = DetTid::from_raw(2);
                guest.thread.file_metadata.lock().unwrap().join_holder(pid);
                match held {
                    Held::WaitedListener => {
                        guest
                            .thread
                            .file_metadata
                            .lock()
                            .unwrap()
                            .add_accept_wait(FD);
                    }
                    Held::LockedDescription => {
                        // A flock the model decided through this description.
                        guest
                            .thread
                            .with_detfd(FD, |detfd| {
                                detfd.set_flock_identity(crate::fd::FlockIdentity {
                                    dev: 1,
                                    ino: 123,
                                    own_flock: None,
                                    modelled: true,
                                })
                            })
                            .unwrap();
                        guest.flock_close_refusal = Some("the fake ledger's refusal".to_owned());
                    }
                }
                let shared = Arc::clone(&guest.thread.file_metadata);
                let output = InfoCapture(Arc::new(Mutex::new(Vec::new())));
                let subscriber = tracing_subscriber::fmt()
                    .without_time()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::INFO)
                    .with_writer(output.clone())
                    .finish();
                let _subscriber = tracing::subscriber::set_default(subscriber);
                let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
                let flags = if unshare { CLOSE_RANGE_UNSHARE } else { 0 };
                let call = Syscall::from_raw(
                    Sysno::close_range,
                    SyscallArgs::new(FD as usize, FD as usize, flags, 0, 0, 0),
                );
                let result = tool
                    .handle_syscall_event(&mut guest, call)
                    .await
                    .map_err(|error| error.into_errno().expect("an errno"));
                let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
                let case = format!("{held:?}, unshare={unshare}");
                let copied = !Arc::ptr_eq(&shared, &guest.thread.file_metadata);
                assert!(
                    shared.lock().unwrap().file_handles.contains_key(&FD),
                    "{case}: the shared table keeps the descriptor"
                );
                if !unshare {
                    assert_eq!(result, Err(Errno::EOPNOTSUPP), "{case}: {text}");
                    assert_eq!(
                        guest.close_range_injections.as_deref(),
                        Some(&[][..]),
                        "{case}: nothing is performed"
                    );
                    assert!(!copied, "{case}");
                    if held == Held::LockedDescription {
                        assert_eq!(*guest.flock_close_checks.lock().unwrap(), 1, "{case}");
                    }
                    continue;
                }
                assert_eq!(result, Ok(0), "{case}: {text}");
                assert_eq!(
                    guest.unshare_injections.as_deref(),
                    Some(&[libc::CLONE_FILES as usize][..]),
                    "{case}: the table is split first"
                );
                assert_eq!(
                    guest.close_range_injections.as_deref(),
                    Some(&[(FD as usize, FD as usize, 0)][..]),
                    "{case}: then the call is performed on the copy, without UNSHARE"
                );
                assert!(copied, "{case}: the record is copied");
                assert!(
                    !guest
                        .thread
                        .file_metadata
                        .lock()
                        .unwrap()
                        .file_handles
                        .contains_key(&FD),
                    "{case}: the copy no longer holds the descriptor"
                );
                assert_eq!(
                    *guest.flock_close_checks.lock().unwrap(),
                    0,
                    "{case}: the ledger is not asked"
                );
                if held == Held::WaitedListener {
                    assert_eq!(
                        shared.lock().unwrap().waited_listener_in(0..=u32::MAX),
                        Some(FD),
                        "{case}: the accept still waits in the shared table"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn io_uring_refusal_never_reaches_guest_injection() {
        for passthru_opt in [false, true] {
            for call in [
                Syscall::from(reverie::syscalls::IoUringSetup::new()),
                Syscall::from(reverie::syscalls::IoUringEnter::new()),
                Syscall::from(reverie::syscalls::IoUringRegister::new()),
            ] {
                let (_tool, mut guest) = event_guest(FdType::Regular, None);
                guest.config.passthru_opt = passthru_opt;
                guest.io_uring_injections = Some(0);
                let tool = <Detcore as Tool>::new(guest.pid(), &guest.config);
                let number = call.number();
                assert!(
                    <Detcore as Tool>::subscriptions(&guest.config)
                        .iter_syscalls()
                        .any(|subscribed| subscribed == number),
                    "{number}: passthru_opt={passthru_opt} bypassed the handler"
                );
                let result = tool.handle_syscall_event(&mut guest, call).await;
                assert_eq!(
                    guest.io_uring_injections,
                    Some(0),
                    "{number}: passthru_opt={passthru_opt} reached injection"
                );
                assert!(
                    matches!(result, Err(Error::Errno(Errno::ENOSYS))),
                    "{number}: passthru_opt={passthru_opt}: {result:?}"
                );
                // EventGuest::tail_inject already panics unconditionally, so
                // forwarding through that other kernel boundary also fails.
            }
        }
    }

    /// A happens-before program with one posthook anchor, `p`, on the
    /// thread's first `syscall` (https://github.com/rrnewton/hermit/issues/3929).
    fn posthook_program(guest: &EventGuest, syscall: &str) -> HappensBeforeProgram {
        HappensBeforeSpec::from_json(&format!(
            r#"{{"version": 1, "events": {{"p": {{"thread": "{}", "syscall": "{syscall}",
                                                 "phase": "posthook"}}}}}}"#,
            guest.thread.dettid.as_raw()
        ))
        .unwrap()
        .normalize()
        .unwrap()
    }

    /// Collects the INFO messages that contain the second field.
    #[derive(Clone)]
    struct BufferLog(Arc<Mutex<Vec<String>>>, &'static str);

    impl Default for BufferLog {
        fn default() -> Self {
            keep_a_second_dispatcher_registered();
            Self(Arc::default(), "[iobuf]")
        }
    }

    /// These tests capture records through a subscriber that is their own
    /// thread's default, while tracing caches each callsite's interest for
    /// every thread. While at most one dispatcher is registered, tracing-core
    /// (0.1.36, `Dispatchers::rebuilder` in src/callsite.rs) computes a
    /// callsite's interest from the default of the thread that reaches it
    /// first, alone. So when a test's subscriber is the only registered one,
    /// a callsite that a test on another thread, with no subscriber, reaches
    /// first is cached as never, and this thread's subscriber is not asked
    /// there until another dispatcher is registered. With a second dispatcher
    /// registered for the rest of the process, interest is always computed
    /// from every registered dispatcher. It is no thread's default.
    fn keep_a_second_dispatcher_registered() {
        static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    }

    struct MessageVisitor(Option<String>);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl Subscriber for BufferLog {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() == Level::INFO
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let mut visitor = MessageVisitor(None);
            event.record(&mut visitor);
            if let Some(message) = visitor.0
                && message.contains(self.1)
            {
                self.0.lock().unwrap().push(message);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// A target-scoped INFO subscriber. "*" enables every INFO target;
    /// any other value enables only that exact module.
    struct TargetBufferLog {
        messages: BufferLog,
        target: &'static str,
    }

    impl Subscriber for TargetBufferLog {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() == Level::INFO
                && (self.target == "*" || metadata.target() == self.target)
        }

        fn new_span(&self, span: &Attributes<'_>) -> Id {
            self.messages.new_span(span)
        }

        fn record(&self, span: &Id, values: &Record<'_>) {
            self.messages.record(span, values);
        }

        fn record_follows_from(&self, span: &Id, follows: &Id) {
            self.messages.record_follows_from(span, follows);
        }

        fn event(&self, event: &Event<'_>) {
            self.messages.event(event);
        }

        fn enter(&self, span: &Id) {
            self.messages.enter(span);
        }

        fn exit(&self, span: &Id) {
            self.messages.exit(span);
        }
    }

    /// Where a send's message header (an `mmsghdr` for `sendmmsg`) and its
    /// control data sit in the fixture's memory.
    const MESSAGE: usize = 0x1800;
    const CONTROL: usize = 0x1900;
    /// A guest-held pipe end the rewritten message passes.
    const MARKED: i32 = 9;

    /// Writes a message header at `MESSAGE` with one iovec at `IOV` and, when
    /// `control` holds bytes, that control data at `CONTROL`.
    fn put_message(memory: &EventMemory, control: &[u8]) {
        let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
        header.msg_iov = IOV as *mut libc::iovec;
        header.msg_iovlen = 1;
        if !control.is_empty() {
            header.msg_control = CONTROL as *mut libc::c_void;
            header.msg_controllen = control.len();
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&header as *const libc::msghdr).cast::<u8>(),
                std::mem::size_of::<libc::msghdr>(),
            )
        };
        let mut arena = memory.0.lock().unwrap();
        arena[MESSAGE..MESSAGE + bytes.len()].copy_from_slice(bytes);
        arena[CONTROL..CONTROL + control.len()].copy_from_slice(control);
    }

    /// Read the ancillary view the scripted kernel would import, independently
    /// of the export classifier and its descriptor model.
    fn message_control(memory: &EventMemory) -> Vec<u8> {
        let arena = memory.0.lock().unwrap();
        let header: libc::msghdr =
            unsafe { std::ptr::read_unaligned(arena[MESSAGE..].as_ptr().cast()) };
        let start = header.msg_control as usize;
        arena[start..start + header.msg_controllen].to_vec()
    }

    /// `SCM_RIGHTS` control data that passes descriptor `fd`.
    fn rights_passing(fd: i32) -> Vec<u8> {
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) } as usize;
        let mut control = vec![0u8; space];
        let header = libc::cmsghdr {
            cmsg_len: unsafe { libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) } as usize,
            cmsg_level: libc::SOL_SOCKET,
            cmsg_type: libc::SCM_RIGHTS,
        };
        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                (&header as *const libc::cmsghdr).cast::<u8>(),
                std::mem::size_of::<libc::cmsghdr>(),
            )
        };
        control[..header_bytes.len()].copy_from_slice(header_bytes);
        control[header_bytes.len()..header_bytes.len() + 4].copy_from_slice(&fd.to_ne_bytes());
        control
    }

    /// What a send's message carries, and when (`send_rewritten_while_it_waits`).
    #[derive(Clone, Copy)]
    enum Rights {
        /// No descriptor, throughout.
        Never,
        /// A guest-held pipe end, written by a sibling while the send waits.
        Rewritten,
        /// A guest-held pipe end, from the start.
        FromTheStart,
        /// Initially guest-held channel; a sibling replaces its model with an
        /// external channel and changes the control while the send waits.
        ReplacedChannel,
    }

    /// Runs one `sendmsg` (or, `batched`, one `sendmmsg` of one message)
    /// through the real retry loop, on a datagram socketpair end that is not
    /// guest-held, its message carrying descriptors as `rights` says. Returns
    /// each request's `Resources::passes_descriptors_out`.
    async fn send_rewritten_while_it_waits(batched: bool, rights: Rights) -> Vec<bool> {
        let (parked_tx, parked_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let (tool, mut guest) = event_guest(FdType::Socket, Some((parked_tx, resume_rx)));
        guest
            .thread
            .with_detfd(FD, |detfd| {
                detfd.set_socketpair_endpoint();
                detfd.set_physically_nonblocking();
            })
            .unwrap();
        let pid = DetPid::from_raw(1);
        let marked = DetFd::new(
            MARKED,
            OFlag::O_RDONLY,
            FdType::Pipe,
            OpenFileId::new(pid, 98),
        );
        marked.set_guest_held();
        guest
            .thread
            .file_metadata
            .lock()
            .unwrap()
            .file_handles
            .insert(MARKED, marked);
        guest.memory.put_iovec(0, FIRST_DEST, 8);
        if matches!(rights, Rights::ReplacedChannel) {
            assert!(!batched, "this control tests sendmsg's captured entry view");
            guest
                .thread
                .with_detfd(FD, |fd| fd.set_guest_held())
                .unwrap();
        }
        let original = match rights {
            Rights::FromTheStart | Rights::ReplacedChannel => rights_passing(MARKED),
            Rights::Never | Rights::Rewritten => Vec::new(),
        };
        put_message(&guest.memory, &original);
        let memory = guest.memory.clone();
        let fd_table = guest.thread.file_metadata.clone();
        let call: Syscall = if batched {
            reverie::syscalls::Sendmmsg::new()
                .with_sockfd(FD)
                .with_msgvec(Addr::from_raw(MESSAGE))
                .with_vlen(1)
                .into()
        } else {
            reverie::syscalls::Sendmsg::new()
                .with_fd(FD)
                .with_msg(Addr::from_raw(MESSAGE))
                .into()
        };
        let event = tool.handle_syscall_event(&mut guest, call);
        let sibling = async {
            parked_rx.await.unwrap();
            if matches!(rights, Rights::Rewritten) {
                put_message(&memory, &rights_passing(MARKED));
            } else if matches!(rights, Rights::ReplacedChannel) {
                let replacement =
                    DetFd::new(FD, OFlag::O_RDWR, FdType::Socket, OpenFileId::new(pid, 99));
                replacement.set_socketpair_endpoint();
                replacement.set_physically_nonblocking();
                fd_table
                    .lock()
                    .unwrap()
                    .file_handles
                    .insert(FD, replacement);
                put_message(&memory, &rights_passing(MARKED + 1));
            }
            resume_tx.send(()).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(event, sibling)
        })
        .await
        .expect("the send did not cross its retry resource wait");
        assert_eq!(result.unwrap(), 1);
        assert_eq!(guest.send_attempts, 2);
        let after_sibling = match rights {
            Rights::Rewritten => rights_passing(MARKED),
            Rights::ReplacedChannel => rights_passing(MARKED + 1),
            _ => original.clone(),
        };
        // sendmsg imports its original header/control, as Linux did when the
        // call began. sendmmsg's next attempted message is read afresh.
        assert_eq!(
            guest.send_controls,
            [
                original.clone(),
                if batched {
                    after_sibling.clone()
                } else {
                    original
                }
            ],
            "ancillary input actually injected",
        );
        assert_eq!(
            message_control(&guest.memory),
            after_sibling,
            "sibling writes survive the call"
        );
        if matches!(rights, Rights::ReplacedChannel) {
            assert_eq!(
                *guest.export_wait_controls.lock().unwrap(),
                [after_sibling],
                "the export request must not expose reinstated entry bytes to a sibling",
            );
        }
        guest.passes_out.lock().unwrap().clone()
    }

    /// Captured sendmsg control bytes decide export, while a replacement
    /// channel is classified again. A report must yield with the sibling's
    /// rewritten bytes restored, and every attempt must still inject the
    /// original input. The adjacent sendmmsg control keeps its refreshed view.
    #[tokio::test(flavor = "current_thread")]
    async fn a_sendmsg_keeps_its_captured_rights_and_restores_sibling_rewrites() {
        assert_eq!(
            send_rewritten_while_it_waits(false, Rights::Rewritten).await,
            [false, false]
        );
        assert_eq!(
            send_rewritten_while_it_waits(false, Rights::Never).await,
            [false, false]
        );
        assert_eq!(
            send_rewritten_while_it_waits(false, Rights::FromTheStart).await,
            [true, false]
        );
        assert_eq!(
            send_rewritten_while_it_waits(false, Rights::ReplacedChannel).await,
            [false, false, true]
        );
    }

    /// The same for a `sendmmsg` of one message.
    #[tokio::test(flavor = "current_thread")]
    async fn a_sendmmsg_rewritten_to_pass_a_descriptor_while_it_waits_revokes_every_mark() {
        assert_eq!(
            send_rewritten_while_it_waits(true, Rights::Rewritten).await,
            [false, false, true]
        );
        assert_eq!(
            send_rewritten_while_it_waits(true, Rights::Never).await,
            [false, false]
        );
        assert_eq!(
            send_rewritten_while_it_waits(true, Rights::FromTheStart).await,
            [true, false]
        );
    }

    /// A send that leaves the caller's turn counts as passing descriptors out
    /// of the guest whatever its descriptor and messages name, decided where
    /// it leaves (`Detcore::passes_descriptors_out_outside_the_turn`): other
    /// threads run before the kernel imports them, and one may replace the
    /// descriptor with an `AF_UNIX` socket that is not guest-held and rewrite
    /// a message to pass a guest-held pipe. Here the real handler runs on a
    /// guest-held socket that blocks in the kernel too, so the call takes the
    /// external blocking path, and its message carries no descriptor, which
    /// the handler's own reading does not report: the request that takes the
    /// call out of the turn carries the report, whatever came before it
    /// (Codex review of https://github.com/rrnewton/hermit/pull/4862).
    #[tokio::test(flavor = "current_thread")]
    async fn a_send_leaving_the_turn_reports_a_pass_out_with_the_request_that_leaves_it() {
        for batched in [false, true] {
            let (tool, mut guest) = event_guest(FdType::Socket, None);
            guest
                .thread
                .with_detfd(FD, |detfd| detfd.set_guest_held())
                .unwrap();
            // The one attempt sends.
            guest.send_attempts = 1;
            guest.memory.put_iovec(0, FIRST_DEST, 8);
            put_message(&guest.memory, &[]);
            let call: Syscall = if batched {
                reverie::syscalls::Sendmmsg::new()
                    .with_sockfd(FD)
                    .with_msgvec(Addr::from_raw(MESSAGE))
                    .with_vlen(1)
                    .into()
            } else {
                reverie::syscalls::Sendmsg::new()
                    .with_fd(FD)
                    .with_msg(Addr::from_raw(MESSAGE))
                    .into()
            };
            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(result.unwrap(), 1, "batched: {batched}");
            // The request that leaves the turn, then the one that rejoins.
            assert_eq!(
                *guest.passes_out.lock().unwrap(),
                [true, false],
                "batched: {batched}"
            );
        }
    }

    /// Where a connect's address sits in the fixture's memory.
    const ADDRESS: usize = 0x1a00;
    /// Two abstract `AF_UNIX` names of one length, as `unix_address` names
    /// them (the leading NUL included).
    const NAME_A: &[u8] = b"\0hermit-name-a";
    const NAME_B: &[u8] = b"\0hermit-name-b";

    /// Writes an abstract `AF_UNIX` address naming `name` at `ADDRESS`;
    /// returns its length.
    fn put_unix_name(memory: &EventMemory, name: &[u8]) -> usize {
        let family = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes();
        let mut arena = memory.0.lock().unwrap();
        arena[ADDRESS..ADDRESS + family.len()].copy_from_slice(&family);
        let path = ADDRESS + family.len();
        arena[path..path + name.len()].copy_from_slice(name);
        family.len() + name.len()
    }

    /// How a `connect` in [`connect_rewritten_while_it_waits`] runs.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConnectRun {
        /// Polled in the caller's turns; the second attempt connects.
        Polled,
        /// Polled; the second attempt finds the socket already connected
        /// (`EISCONN`), which reads as success.
        PolledFoundConnected,
        /// Outside the turn: the socket blocks in the kernel, and the one
        /// attempt connects.
        OutsideTheTurn,
    }

    /// Runs one `connect` of `FD`, a stream socket a guest made, to
    /// `NAME_A`, both names bound by a guest beforehand, `NAME_B` to a socket
    /// a guest made. Polled, a sibling rewrites the address to `NAME_B`
    /// between the two attempts. Returns how many connections wait on each
    /// name, `None` where their order is unknown, and whether the socket was
    /// marked guest-held.
    async fn connect_rewritten_while_it_waits(
        run: ConnectRun,
    ) -> (Option<usize>, Option<usize>, bool) {
        let (parked_tx, parked_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let (tool, mut guest) = event_guest(FdType::Socket, Some((parked_tx, resume_rx)));
        let polled = run != ConnectRun::OutsideTheTurn;
        guest
            .thread
            .with_detfd(FD, |detfd| {
                detfd.set_unix_type(libc::SOCK_STREAM);
                detfd.set_guest_created();
                if polled {
                    detfd.set_physically_nonblocking();
                }
            })
            .unwrap();
        match run {
            ConnectRun::OutsideTheTurn => guest.send_attempts = 1,
            ConnectRun::PolledFoundConnected => guest.connect_completes = Err(Errno::EISCONN),
            ConnectRun::Polled => {}
        }
        // The second name's listener: a socket a guest made, kept open.
        let listener = DetFd::new(
            9,
            OFlag::O_RDWR,
            FdType::Socket,
            OpenFileId::new(DetPid::from_raw(1), 97),
        );
        listener.set_guest_created();
        {
            let mut connections = guest.thread.unix_connections.lock().unwrap();
            connections.bound(NAME_A, crate::fd::OpenFileHandle::dangling());
            connections.bound(NAME_B, listener.open_file_handle());
        }
        let length = put_unix_name(&guest.memory, NAME_A);
        let memory = guest.memory.clone();
        let call: Syscall = reverie::syscalls::Connect::new()
            .with_fd(FD)
            .with_uservaddr(AddrMut::from_raw(ADDRESS))
            .with_addrlen(length as i32)
            .into();
        let event = tool.handle_syscall_event(&mut guest, call);
        let sibling = async {
            if polled {
                parked_rx.await.unwrap();
                put_unix_name(&memory, NAME_B);
                resume_tx.send(()).unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(event, sibling)
        })
        .await
        .expect("the connect did not finish");
        assert_eq!(result.unwrap(), 0);
        let marked = guest
            .thread
            .with_detfd(FD, |detfd| detfd.is_guest_held())
            .unwrap();
        let connections = guest.thread.unix_connections.lock().unwrap();
        (
            connections.waiting(NAME_A),
            connections.waiting(NAME_B),
            marked,
        )
    }

    /// A connect polled in the caller's turns queues its socket for the
    /// `accept` of the name its connecting attempt read, not the name the
    /// address held when the call began: a sibling that rewrote the address
    /// between attempts sent it to the other listener, whose `accept` takes
    /// it, and the first listener's `accept` cannot take this socket's place
    /// for another connector's connection (Codex review of
    /// https://github.com/rrnewton/hermit/pull/4862).
    /// It is marked guest-held from the listener it reached, both ends being
    /// sockets guests made (`Detcore::classify_guest_held_peer`).
    #[tokio::test(flavor = "current_thread")]
    async fn a_connect_rewritten_between_attempts_queues_for_the_name_it_reached() {
        assert_eq!(
            connect_rewritten_while_it_waits(ConnectRun::Polled).await,
            (Some(0), Some(1), true)
        );
    }

    /// A retried attempt that finds the socket already connected
    /// (`EISCONN`, which the guest sees as success) saw neither where the
    /// socket was connected nor the address now in memory: the connect is
    /// paired with nothing, every name's order becomes unknown, and the socket
    /// is not marked, though the address now names a guest-made listener
    /// (Codex review of https://github.com/rrnewton/hermit/pull/4862).
    #[tokio::test(flavor = "current_thread")]
    async fn a_retried_connect_that_finds_its_socket_connected_pairs_nothing() {
        assert_eq!(
            connect_rewritten_while_it_waits(ConnectRun::PolledFoundConnected).await,
            (None, None, false)
        );
    }

    /// A connect that runs outside the caller's turn read its address at a
    /// host-chosen moment, so it may have reached any name: no name's
    /// queue is trusted afterwards (`Detcore::note_unix_connect`).
    #[tokio::test(flavor = "current_thread")]
    async fn a_connect_outside_the_turn_leaves_every_name_unpaired() {
        assert_eq!(
            connect_rewritten_while_it_waits(ConnectRun::OutsideTheTurn).await,
            (None, None, false)
        );
    }

    /// Actual connect/accept/send handlers decide whether a carried FD's
    /// fstat reaches record_or_replay. NoopTool makes the scripted injection
    /// observable here; this is dispatch coverage, not serialized log bytes.
    #[tokio::test(flavor = "current_thread")]
    async fn binary_modes_lose_unattributed_pairs_before_sent_rights_probes() {
        const LISTENER_A: i32 = 10;
        const LISTENER_B: i32 = 11;
        const CONNECTOR_B: i32 = 12;
        const ACCEPTED: i32 = 14;
        const CARRIED: i32 = 15;
        for (recordreplay_modes, replaying) in [(false, false), (true, false), (true, true)] {
            for invalidate_other_name in [false, true] {
                let (_original_tool, mut guest) = event_guest(FdType::Socket, None);
                guest.config.recordreplay_modes = recordreplay_modes;
                guest.config.replaying = replaying;
                guest.config.virtualize_metadata = false;
                guest.config.virtualize_time = false;
                assert!(guest.config.sequentialize_threads);
                assert!(!guest.config.backend.tool_shares_guest_descriptor_table);
                let tool = <Detcore as Tool>::new(Pid::from_raw(1), &guest.config);
                guest.pairing_probe = Some(PairingProbe {
                    accepted_fd: ACCEPTED,
                    carried_fd: CARRIED,
                    calls: Vec::new(),
                });
                guest
                    .thread
                    .with_detfd(FD, |fd| fd.set_unix_type(libc::SOCK_STREAM))
                    .unwrap();
                for fd in [LISTENER_A, LISTENER_B, CONNECTOR_B, CARRIED] {
                    let ty = if fd == CARRIED {
                        FdType::Regular
                    } else {
                        FdType::Socket
                    };
                    let descriptor = DetFd::new(
                        fd,
                        OFlag::O_RDWR | OFlag::O_NONBLOCK,
                        ty,
                        OpenFileId::new(DetPid::from_raw(1), 200 + fd as u64),
                    );
                    if ty == FdType::Socket {
                        descriptor.set_unix_type(libc::SOCK_STREAM);
                        descriptor.set_physically_nonblocking();
                    }
                    guest
                        .thread
                        .file_metadata
                        .lock()
                        .unwrap()
                        .file_handles
                        .insert(fd, descriptor);
                }
                tool.note_unix_bind(&mut guest, LISTENER_A, NAME_A);
                tool.note_unix_bind(&mut guest, LISTENER_B, NAME_B);
                let length = put_unix_name(&guest.memory, NAME_B);
                guest.send_attempts = 1; // the one scripted connect succeeds
                assert_eq!(
                    tool.handle_connect(
                        &mut guest,
                        reverie::syscalls::Connect::new()
                            .with_fd(CONNECTOR_B)
                            .with_uservaddr(AddrMut::from_raw(ADDRESS))
                            .with_addrlen(length as i32),
                    )
                    .await
                    .unwrap(),
                    0
                );
                if invalidate_other_name {
                    put_unix_name(&guest.memory, NAME_A);
                    guest.send_attempts = 1;
                    assert_eq!(
                        tool.handle_connect(
                            &mut guest,
                            reverie::syscalls::Connect::new()
                                .with_fd(FD)
                                .with_uservaddr(AddrMut::from_raw(ADDRESS))
                                .with_addrlen(length as i32),
                        )
                        .await
                        .unwrap(),
                        0
                    );
                }
                assert_eq!(
                    tool.handle_accept4(
                        &mut guest,
                        reverie::syscalls::Accept4::new()
                            .with_sockfd(LISTENER_B)
                            .with_flags(reverie::syscalls::SockFlag::SOCK_NONBLOCK),
                    )
                    .await
                    .unwrap(),
                    i64::from(ACCEPTED)
                );
                guest.memory.put_iovec(0, FIRST_DEST, 8);
                put_message(&guest.memory, &rights_passing(CARRIED));
                guest.send_attempts = 1;
                assert_eq!(
                    tool.handle_sendmsg(
                        &mut guest,
                        reverie::syscalls::Sendmsg::new()
                            .with_fd(CONNECTOR_B)
                            .with_msg(Addr::from_raw(MESSAGE)),
                    )
                    .await
                    .unwrap(),
                    1
                );
                let calls = &guest.pairing_probe.as_ref().unwrap().calls;
                let fstats: Vec<_> = calls
                    .iter()
                    .filter(|(call, _)| *call == Sysno::fstat)
                    .map(|(_, fd)| *fd)
                    .collect();
                assert_eq!(
                    fstats,
                    if invalidate_other_name {
                        Vec::new()
                    } else {
                        vec![CARRIED]
                    },
                    "carried-FD Stat membership: record={recordreplay_modes}, replay={replaying}, invalidated={invalidate_other_name}"
                );
                let fcntls: Vec<_> = calls
                    .iter()
                    .filter(|(call, _)| *call == Sysno::fcntl)
                    .map(|(_, fd)| *fd)
                    .collect();
                let expected_fcntls = if recordreplay_modes && invalidate_other_name {
                    vec![FD]
                } else {
                    Vec::new()
                };
                assert_eq!(
                    fcntls, expected_fcntls,
                    "peer classification probes: record={recordreplay_modes}, replay={replaying}, invalidated={invalidate_other_name}"
                );
                let observed: Vec<_> = calls
                    .iter()
                    .copied()
                    .filter(|(call, _)| {
                        matches!(
                            call,
                            Sysno::connect | Sysno::accept4 | Sysno::sendmsg | Sysno::fstat
                        )
                    })
                    .collect();
                let mut expected = vec![(Sysno::connect, CONNECTOR_B)];
                if invalidate_other_name {
                    expected.push((Sysno::connect, FD));
                }
                expected.extend([(Sysno::accept4, LISTENER_B), (Sysno::sendmsg, CONNECTOR_B)]);
                if !invalidate_other_name {
                    expected.push((Sysno::fstat, CARRIED));
                }
                assert_eq!(observed, expected, "probe identity and ordering");
                assert_eq!(
                    tool.rights_peer_is_stream(&mut guest, CONNECTOR_B),
                    (!invalidate_other_name).then_some(true)
                );
            }
        }
    }

    fn readv(count: usize) -> Syscall {
        reverie::syscalls::Readv::new()
            .with_fd(FD)
            .with_iov(Addr::from_raw(IOV))
            .with_len(count)
            .into()
    }

    fn assert_extent(message: &str, address: usize, bytes: &[u8]) {
        assert_named_extent(message, "readv", address, bytes);
    }

    fn assert_named_extent(message: &str, name: &str, address: usize, bytes: &[u8]) {
        let expected = format!(
            "[iobuf][dtid 1] {name} in fd={FD} {address:#x}+{}->{}",
            bytes.len(),
            Digest::new(bytes)
        );
        assert!(
            message.contains(&expected),
            "expected {expected}, got {message}"
        );
    }

    fn rng_vector_calls(count: usize) -> [(&'static str, Syscall, bool); 4] {
        let preadv = reverie::syscalls::Preadv::new()
            .with_fd(FD)
            .with_iov(Addr::from_raw(IOV))
            .with_iov_len(count)
            .with_pos_l(19)
            .with_pos_h(u64::MAX);
        let preadv2 = reverie::syscalls::Preadv2::new()
            .with_fd(FD)
            .with_iov(Addr::from_raw(IOV))
            .with_iov_len(count as u64)
            .with_pos_l(19)
            .with_pos_h(u64::MAX)
            .with_flags(0);
        [
            ("readv", readv(count), true),
            ("preadv", preadv.into(), false),
            ("preadv2", preadv2.into(), false),
            ("preadv2", preadv2.with_pos_l(u64::MAX).into(), true),
        ]
    }

    /// A syscall issued while the backend reports its own runtime bootstrap
    /// (https://github.com/rrnewton/hermit/issues/3338) is counted and fully
    /// handled, but charges neither the thread's logical clock nor process CPU
    /// time. The first guest syscall after the window resumes from exactly the
    /// clock value the window started at: it charges one syscall's cost, the
    /// same as a run that never had the window.
    #[tokio::test(flavor = "current_thread")]
    async fn backend_runtime_bootstrap_syscall_is_handled_but_not_charged_to_guest_time() {
        struct Observed {
            result: i64,
            bytes: Vec<u8>,
            syscall_count: u64,
            random_offset: u64,
            clock_before: LogicalTime,
            clock_after: LogicalTime,
            system_before: LogicalTime,
            system_after: LogicalTime,
            process_system_before: LogicalTime,
            process_system_after: LogicalTime,
        }

        async fn one_readv(tool: &Detcore, guest: &mut EventGuest) -> Observed {
            let memory = guest.memory.clone();
            memory.put_iovec(0, FIRST_DEST, 8);
            let clock_before = guest.thread.thread_logical_time.as_nanos();
            let system_before = guest.thread.thread_logical_time.system_cpu_time();
            let process_system_before = guest.thread.process_cpu_time().system;
            let result = tool.handle_syscall_event(guest, readv(1)).await.unwrap();
            Observed {
                result,
                bytes: memory.bytes(FIRST_DEST, 8),
                syscall_count: guest.thread.stats.syscall_count,
                random_offset: guest
                    .thread
                    .with_detfd(FD, |fd| fd.random_device_offset())
                    .unwrap(),
                clock_before,
                clock_after: guest.thread.thread_logical_time.as_nanos(),
                system_before,
                system_after: guest.thread.thread_logical_time.system_cpu_time(),
                process_system_before,
                process_system_after: guest.thread.process_cpu_time().system,
            }
        }

        // Reference: an ordinary guest syscall is charged.
        let (tool, mut plain) = event_guest(FdType::Rng, None);
        let guest_call = one_readv(&tool, &mut plain).await;
        assert!(
            guest_call.clock_after > guest_call.clock_before,
            "a guest syscall must advance logical time"
        );
        assert!(guest_call.system_after > guest_call.system_before);
        assert!(guest_call.process_system_after > guest_call.process_system_before);

        // The same syscall inside the backend's bootstrap window.
        let (tool, mut booting) = event_guest(FdType::Rng, None);
        booting.backend_runtime_bootstrap = true;
        let bootstrap_call = one_readv(&tool, &mut booting).await;
        // Still counted and handled exactly like the guest syscall: same
        // result, same emulated random bytes written, same RNG cursor advance,
        // same resource release.
        assert_eq!(bootstrap_call.result, guest_call.result);
        assert_eq!(bootstrap_call.bytes, guest_call.bytes);
        assert_eq!(bootstrap_call.random_offset, guest_call.random_offset);
        assert_eq!(bootstrap_call.syscall_count, 1);
        assert_eq!(*booting.releases.lock().unwrap(), 1);
        // But not charged to the guest.
        assert_eq!(
            bootstrap_call.clock_after, bootstrap_call.clock_before,
            "a backend-bootstrap syscall must not advance guest logical time"
        );
        assert_eq!(bootstrap_call.system_after, bootstrap_call.system_before);
        assert_eq!(
            bootstrap_call.process_system_after,
            bootstrap_call.process_system_before
        );
        assert_eq!(bootstrap_call.clock_before, guest_call.clock_before);

        // The window closes; the next guest syscall resumes from the same clock
        // value (no reset, no jump) and is charged one syscall's cost, so the
        // clock matches the run that never had the window.
        booting.backend_runtime_bootstrap = false;
        let after_window = one_readv(&tool, &mut booting).await;
        assert_eq!(after_window.syscall_count, 2);
        assert_eq!(after_window.clock_before, bootstrap_call.clock_after);
        assert_eq!(after_window.clock_after, guest_call.clock_after);
        assert_eq!(after_window.system_after, guest_call.system_after);
        assert_eq!(
            after_window.process_system_after,
            guest_call.process_system_after
        );
        assert!(after_window.clock_after > after_window.clock_before);
    }

    /// The bootstrapping thread's clock keeps moving inside a backend-runtime
    /// bootstrap window (finding F1 of
    /// https://github.com/rrnewton/hermit/pull/3430#issuecomment-5928691696).
    /// A syscall that observes virtual time is charged exactly as outside the
    /// window, so two reads in a row see different times. Other syscalls are
    /// left uncharged only up to `MAX_UNCHARGED_BOOTSTRAP_SYSCALLS` per window;
    /// the syscall that reaches the cap logs one info line, the next one is
    /// charged its normal cost, and a new window starts counting from zero. The
    /// harness's clock is syscall-driven (`max_timeslice: None`),
    /// the configuration in which nothing else would advance this thread.
    #[tokio::test(flavor = "current_thread")]
    async fn backend_runtime_bootstrap_window_charges_time_reads_and_caps_uncharged_syscalls() {
        use reverie::syscalls::Sysno;

        use crate::syscall_time::MAX_UNCHARGED_BOOTSTRAP_SYSCALLS;
        use crate::syscall_time::observes_virtual_time;

        const USAGE: usize = RETRY_DEST;

        // getrusage(RUSAGE_THREAD) is the time read this harness can execute:
        // it reports the thread's own CPU time without a global-clock RPC, and
        // every charged syscall adds to that CPU time.
        fn thread_rusage() -> Syscall {
            reverie::syscalls::Getrusage::new()
                .with_who(libc::RUSAGE_THREAD)
                .with_usage(AddrMut::from_raw(USAGE))
                .into()
        }

        /// Runs one syscall and returns how far it advanced the thread's
        /// logical time, in nanoseconds.
        async fn advance(tool: &Detcore, guest: &mut EventGuest, call: Syscall) -> u64 {
            guest.memory.put_iovec(0, FIRST_DEST, 8);
            let before = guest.thread.thread_logical_time.as_nanos().as_nanos();
            tool.handle_syscall_event(guest, call).await.unwrap();
            guest.thread.thread_logical_time.as_nanos().as_nanos() - before
        }

        /// The system CPU time the last getrusage wrote, in nanoseconds.
        fn reported_system_ns(guest: &EventGuest) -> u64 {
            let usage: libc::rusage = guest
                .memory
                .read_value(Addr::<libc::rusage>::from_raw(USAGE).unwrap())
                .unwrap();
            usage.ru_stime.tv_sec as u64 * 1_000_000_000 + usage.ru_stime.tv_usec as u64 * 1_000
        }

        // Every syscall whose main result is a clock or timer value.
        const TIME_READS: &[Sysno] = &[
            Sysno::gettimeofday,
            // x86_64 only: aarch64 has no time syscall.
            #[cfg(target_arch = "x86_64")]
            Sysno::time,
            Sysno::clock_gettime,
            Sysno::sysinfo,
            Sysno::times,
            Sysno::getrusage,
            Sysno::timerfd_gettime,
            Sysno::timer_gettime,
            Sysno::getitimer,
            Sysno::adjtimex,
            Sysno::clock_adjtime,
        ];
        for &sysno in TIME_READS {
            assert!(observes_virtual_time(sysno), "{sysno} reads virtual time");
        }
        assert!(!observes_virtual_time(Sysno::readv));
        assert!(!observes_virtual_time(Sysno::clock_getres));

        // Reference costs outside any window.
        let (tool, mut plain) = event_guest(FdType::Rng, None);
        let time_read_cost = advance(&tool, &mut plain, thread_rusage()).await;
        let first_read_outside = reported_system_ns(&plain);
        let readv_cost = advance(&tool, &mut plain, readv(1)).await;
        assert!(time_read_cost > 0 && readv_cost > 0);

        // (1) Time reads inside the window are charged like time reads outside.
        let (tool, mut booting) = event_guest(FdType::Rng, None);
        booting.backend_runtime_bootstrap = true;
        let first_read_cost = advance(&tool, &mut booting, thread_rusage()).await;
        let first_read = reported_system_ns(&booting);
        let second_read_cost = advance(&tool, &mut booting, thread_rusage()).await;
        let second_read = reported_system_ns(&booting);
        assert_eq!(
            first_read_cost, time_read_cost,
            "a time read inside the window must advance logical time as it does outside"
        );
        assert_eq!(second_read_cost, time_read_cost);
        assert_eq!(first_read, first_read_outside);
        assert_ne!(
            second_read, first_read,
            "two time reads inside the window must observe different times"
        );
        assert_eq!(second_read - first_read, time_read_cost);
        // The other time reads are charged inside the window as well, and
        // none of them counts toward the cap.
        for &sysno in TIME_READS {
            assert!(
                booting.thread.charge_syscall_time(true, sysno),
                "{sysno} inside the window must be charged"
            );
        }
        assert_eq!(booting.thread.uncharged_bootstrap_syscalls, 0);

        // (2) The first MAX_UNCHARGED_BOOTSTRAP_SYSCALLS other syscalls of the
        // window are uncharged; the next one, and every one after it, is charged.
        // The window logs one info line, at the syscall that reaches the cap.
        let cap_logs = BufferLog(Arc::default(), "reached its cap");
        let _subscriber = tracing::subscriber::set_default(cap_logs.clone());
        for index in 0..MAX_UNCHARGED_BOOTSTRAP_SYSCALLS {
            if index == MAX_UNCHARGED_BOOTSTRAP_SYSCALLS - 1 {
                assert!(
                    cap_logs.0.lock().unwrap().is_empty(),
                    "the cap line was logged before the window reached the cap"
                );
            }
            assert_eq!(
                advance(&tool, &mut booting, readv(1)).await,
                0,
                "uncharged syscall {index} of the window advanced logical time"
            );
        }
        assert_eq!(
            booting.thread.uncharged_bootstrap_syscalls,
            MAX_UNCHARGED_BOOTSTRAP_SYSCALLS
        );
        let cap_line = vec![format!(
            "[dtid {}] backend runtime bootstrap window reached its cap of {} uncharged syscalls; every further syscall in this window is charged",
            booting.thread.dettid, MAX_UNCHARGED_BOOTSTRAP_SYSCALLS
        )];
        assert_eq!(
            *cap_logs.0.lock().unwrap(),
            cap_line,
            "reaching the cap must log exactly one info line"
        );
        assert_eq!(
            advance(&tool, &mut booting, readv(1)).await,
            readv_cost,
            "the first syscall past the cap must be charged one syscall cost"
        );
        assert_eq!(advance(&tool, &mut booting, readv(1)).await, readv_cost);
        assert_eq!(
            booting.thread.uncharged_bootstrap_syscalls,
            MAX_UNCHARGED_BOOTSTRAP_SYSCALLS
        );
        assert_eq!(
            *cap_logs.0.lock().unwrap(),
            cap_line,
            "syscalls charged past the cap must not log the cap line again"
        );

        // (3) Closing the window resets the count, so a reopened window (the
        // next exec'd image) starts uncharged again.
        booting.backend_runtime_bootstrap = false;
        assert_eq!(advance(&tool, &mut booting, readv(1)).await, readv_cost);
        assert_eq!(booting.thread.uncharged_bootstrap_syscalls, 0);
        booting.backend_runtime_bootstrap = true;
        assert_eq!(advance(&tool, &mut booting, readv(1)).await, 0);
        assert_eq!(booting.thread.uncharged_bootstrap_syscalls, 1);
        assert_eq!(*cap_logs.0.lock().unwrap(), cap_line);

        // (4) The reopened window has the whole cap again, and reaching it logs
        // the window's own info line: the line is once per window, not once per
        // thread or per process.
        for index in 1..MAX_UNCHARGED_BOOTSTRAP_SYSCALLS {
            if index == MAX_UNCHARGED_BOOTSTRAP_SYSCALLS - 1 {
                assert_eq!(
                    *cap_logs.0.lock().unwrap(),
                    cap_line,
                    "the reopened window logged the cap line before reaching the cap"
                );
            }
            assert_eq!(
                advance(&tool, &mut booting, readv(1)).await,
                0,
                "uncharged syscall {index} of the reopened window advanced logical time"
            );
        }
        assert_eq!(
            booting.thread.uncharged_bootstrap_syscalls,
            MAX_UNCHARGED_BOOTSTRAP_SYSCALLS
        );
        let two_cap_lines = vec![cap_line[0].clone(), cap_line[0].clone()];
        assert_eq!(
            *cap_logs.0.lock().unwrap(),
            two_cap_lines,
            "a reopened window that reaches the cap must log its own info line"
        );
        assert_eq!(
            advance(&tool, &mut booting, readv(1)).await,
            readv_cost,
            "the first syscall past the reopened window's cap must be charged"
        );
        assert_eq!(*cap_logs.0.lock().unwrap(), two_cap_lines);
    }

    /// The resource requests a syscall makes are marked as backend-runtime
    /// bootstrap work exactly when that syscall's cost is withheld, so the
    /// scheduler withholds their turn time as well
    /// (https://github.com/rrnewton/hermit/issues/3517). The same blocking pipe
    /// readv, which makes two IO-polling requests, is unmarked as a guest
    /// syscall, marked inside the window, and unmarked again inside the window
    /// once the window's cap makes it a charged syscall. The mark never outlives
    /// the syscall that set it.
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_syscall_marks_its_resource_requests_only_while_it_is_uncharged() {
        use crate::syscall_time::MAX_UNCHARGED_BOOTSTRAP_SYSCALLS;

        /// Runs one blocking pipe readv (EAGAIN, then four bytes) and returns
        /// the marks of the requests it made, the clock advance, and the guest.
        async fn pipe_readv(
            in_window: bool,
            uncharged_so_far: u32,
        ) -> (Vec<bool>, u64, EventGuest) {
            let (parked_tx, parked_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            let (tool, mut guest) = event_guest(FdType::Pipe, Some((parked_tx, resume_rx)));
            guest.backend_runtime_bootstrap = in_window;
            guest.thread.uncharged_bootstrap_syscalls = uncharged_so_far;
            guest.memory.put_iovec(0, FIRST_DEST, 8);
            let before = guest.thread.thread_logical_time.as_nanos().as_nanos();
            let event = tool.handle_syscall_event(&mut guest, readv(1));
            let resume = async {
                parked_rx.await.unwrap();
                resume_tx.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(event, resume)
            })
            .await
            .expect("readv did not cross its retry resource wait");
            assert_eq!(result.unwrap(), 4);
            assert_eq!(*guest.polls.lock().unwrap(), [0, 1]);
            assert!(
                !guest.thread.in_uncharged_bootstrap_syscall,
                "the mark must be cleared when the syscall finishes"
            );
            let advance = guest.thread.thread_logical_time.as_nanos().as_nanos() - before;
            let marks = guest.request_marks.lock().unwrap().clone();
            (marks, advance, guest)
        }

        let (guest_marks, guest_cost, _) = pipe_readv(false, 0).await;
        assert!(guest_cost > 0, "a guest syscall must advance logical time");
        assert_eq!(
            guest_marks,
            [false, false],
            "a guest syscall's requests must not be marked"
        );

        let (window_marks, window_cost, booting) = pipe_readv(true, 0).await;
        assert_eq!(window_cost, 0, "the window's syscall must be uncharged");
        assert_eq!(booting.thread.uncharged_bootstrap_syscalls, 1);
        assert_eq!(
            window_marks,
            [true, true],
            "every request of an uncharged window syscall must be marked"
        );

        let (capped_marks, capped_cost, _) =
            pipe_readv(true, MAX_UNCHARGED_BOOTSTRAP_SYSCALLS).await;
        assert_eq!(
            capped_cost, guest_cost,
            "a window syscall past the cap must be charged"
        );
        assert_eq!(
            capped_marks,
            [false, false],
            "a charged window syscall's requests must not be marked"
        );
    }

    /// A pipe `readv` whose iovec array another thread rewrites while it
    /// waits moves its bytes through the array it began with, as Linux
    /// imports it once (`EntryImport`): each nonblocking attempt is made with
    /// that array put back, the other thread's array is restored after it,
    /// and the observer hashes the destination the bytes went to.
    #[tokio::test(flavor = "current_thread")]
    async fn pipe_readv_event_observes_the_destination_the_call_began_with_across_a_retry_wait() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (parked_tx, parked_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let (tool, mut guest) = event_guest(FdType::Pipe, Some((parked_tx, resume_rx)));
        let memory = guest.memory.clone();
        memory.put_iovec(0, FIRST_DEST, 8);

        // This is the real Detcore syscall-event dispatch and observation path,
        // including its nonblocking EAGAIN retry. No helper supplies geometry.
        let event = tool.handle_syscall_event(&mut guest, readv(1));
        let mutate_during_retry = async {
            parked_rx.await.unwrap();
            assert_eq!(memory.iovec(0), (FIRST_DEST, 8));
            assert_eq!(memory.bytes(FIRST_DEST, 8), [CANARY; 8]);
            memory.put_iovec(0, RETRY_DEST, 8);
            resume_tx.send(()).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(event, mutate_during_retry)
        })
        .await
        .expect("readv did not cross its retry resource wait");
        assert_eq!(result.unwrap(), 4);
        assert_eq!(guest.injected_iovecs, [(FIRST_DEST, 8), (FIRST_DEST, 8)]);
        assert_eq!(*guest.polls.lock().unwrap(), [0, 1]);
        assert_eq!(*guest.releases.lock().unwrap(), 1);
        assert_eq!(guest.thread.stats.syscall_count, 1);
        assert_eq!(memory.iovec(0), (RETRY_DEST, 8));
        assert_eq!(
            memory.bytes(FIRST_DEST, 4).as_slice(),
            PIPE_BYTES.as_slice()
        );
        assert_eq!(memory.bytes(FIRST_DEST + 4, 4), [CANARY; 4]);
        assert_eq!(memory.bytes(RETRY_DEST, 8), [CANARY; 8]);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_extent(&messages[0], FIRST_DEST, PIPE_BYTES);
    }

    /// The real retry and posthook must use the emitter's target, not the
    /// helper/dispatcher targets. Disabled observers must add no guest reads,
    /// including when another module's INFO records are enabled.
    #[tokio::test(flavor = "current_thread")]
    async fn readv_observer_uses_its_emitter_target_and_disabled_config_adds_no_reads() {
        let mut disabled_reads = None;
        for (enabled, target, emits) in [
            (false, "nothing", false),
            (false, "detcore::io_buffers", false),
            (false, "detcore::syscalls::helpers", false),
            (false, "*", false),
            (true, "nothing", false),
            (true, "detcore::syscalls::helpers", false),
            (true, "detcore::io_buffers", true),
        ] {
            let case = format!("detlog_io_buffers={enabled}, target={target}");
            let logs = BufferLog::default();
            let _subscriber = tracing::subscriber::set_default(TargetBufferLog {
                messages: logs.clone(),
                target,
            });
            let (parked_tx, parked_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            let (mut tool, mut guest) = event_guest(FdType::Pipe, Some((parked_tx, resume_rx)));
            guest.config.detlog_io_buffers = enabled;
            tool.cfg = guest.config.clone();
            let memory = guest.memory.clone();
            memory.put_iovec(0, FIRST_DEST, 8);

            let event = tool.handle_syscall_event(&mut guest, readv(1));
            let mutate_during_retry = async {
                parked_rx.await.unwrap();
                memory.put_iovec(0, RETRY_DEST, 8);
                resume_tx.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(event, mutate_during_retry)
            })
            .await
            .expect("readv did not cross its retry resource wait");
            assert_eq!(result.unwrap(), 4, "{case}");
            assert_eq!(
                guest.injected_iovecs,
                [(FIRST_DEST, 8), (FIRST_DEST, 8)],
                "{case}"
            );
            assert_eq!(*guest.polls.lock().unwrap(), [0, 1], "{case}");
            assert_eq!(*guest.releases.lock().unwrap(), 1, "{case}");
            assert_eq!(guest.thread.stats.syscall_count, 1, "{case}");
            assert_eq!(memory.iovec(0), (RETRY_DEST, 8), "{case}");
            assert_eq!(
                memory.bytes(FIRST_DEST, 4).as_slice(),
                PIPE_BYTES.as_slice(),
                "{case}"
            );
            assert_eq!(memory.bytes(FIRST_DEST + 4, 4), [CANARY; 4], "{case}");
            assert_eq!(memory.bytes(RETRY_DEST, 8), [CANARY; 8], "{case}");
            let messages = logs.0.lock().unwrap();
            if emits {
                assert_eq!(messages.len(), 1, "{case}: {messages:?}");
                assert_extent(&messages[0], FIRST_DEST, PIPE_BYTES);
            } else {
                assert!(messages.is_empty(), "{case}: {messages:?}");
                let reads = memory.1.lock().unwrap();
                let footprint = (
                    reads.imported_entries,
                    reads.observer_reads.clone(),
                    reads.exact_reads.clone(),
                );
                if let Some(expected) = &disabled_reads {
                    assert_eq!(
                        &footprint, expected,
                        "{case}: disabled observation added reads"
                    );
                } else {
                    disabled_reads = Some(footprint);
                }
            }
        }
    }

    /// Whether an observer runs depends on logging, so nothing it finds may
    /// change the call. A readv whose observation cannot read its bytes back
    /// returns what the same readv returns unobserved, fires a posthook anchor
    /// on the call as a success does, and leaves an explicit record of what it
    /// could not read. Before, the observer's errno became the call's result:
    /// the guest saw EFAULT with logging on and 4 bytes with it off. Both
    /// observers are covered: the I/O-buffer digest (an `unobserved` record),
    /// and the memory-map digest (`--detlog-stack`, an `unreadable` record)
    /// that runs before it. Each case runs with the records collected and
    /// without, and the two must agree.
    #[tokio::test(flavor = "current_thread")]
    async fn an_observer_failure_changes_neither_the_result_nor_the_posthook() {
        for memory_maps in [false, true] {
            for fault in [None, Some(Errno::EFAULT)] {
                for logging in [true, false] {
                    let case =
                        format!("fault {fault:?}, memory maps {memory_maps}, logging {logging}");
                    let tag = if memory_maps { "[memory]" } else { "[iobuf]" };
                    let logs = BufferLog(BufferLog::default().0, tag);
                    let _subscriber =
                        logging.then(|| tracing::subscriber::set_default(logs.clone()));
                    let (parked_tx, parked_rx) = oneshot::channel();
                    let (resume_tx, resume_rx) = oneshot::channel();
                    let (mut tool, mut guest) =
                        event_guest(FdType::Pipe, Some((parked_tx, resume_rx)));
                    guest.config.happens_before = Some(posthook_program(&guest, "readv"));
                    if memory_maps {
                        // The stack region is FIRST_DEST..+8, the readv's destination.
                        guest.config.detlog_stack = true;
                        guest.config.detlog_io_buffers = false;
                        guest.report_memory_regions = true;
                        tool.cfg = guest.config.clone();
                    }
                    let memory = guest.memory.clone();
                    memory.put_iovec(0, FIRST_DEST, 8);
                    if let Some(fault) = fault {
                        let mut reads = memory.1.lock().unwrap();
                        reads.digest_error = Some(fault);
                        reads.exact_error = Some(fault);
                    }
                    let event = tool.handle_syscall_event(&mut guest, readv(1));
                    let resume = async {
                        parked_rx.await.unwrap();
                        resume_tx.send(()).unwrap();
                    };
                    let (result, ()) =
                        tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            tokio::join!(event, resume)
                        })
                        .await
                        .expect("readv did not cross its retry resource wait");
                    assert_eq!(result.unwrap(), 4, "{case}");
                    assert_eq!(
                        memory.bytes(FIRST_DEST, 4).as_slice(),
                        PIPE_BYTES.as_slice(),
                        "{case}"
                    );
                    if logging {
                        assert!(
                            !memory.1.lock().unwrap().observer_reads.is_empty(),
                            "{case}: the observer never ran"
                        );
                    }
                    assert_eq!(
                        *guest.hb_requests.lock().unwrap(),
                        [ResourceID::HappensBeforeSyscallCheckpoint {
                            count: 1,
                            anchors: vec!["p".to_owned()],
                        }],
                        "{case}"
                    );
                    let messages = logs.0.lock().unwrap().clone();
                    match (logging, fault, memory_maps) {
                        (false, _, _) => assert!(messages.is_empty(), "{case}: {messages:?}"),
                        (true, None, _) => assert_eq!(messages.len(), 1, "{case}: {messages:?}"),
                        (true, Some(_), false) => {
                            assert_eq!(messages.len(), 1, "{case}: {messages:?}");
                            assert_unobserved_call(
                                &messages[0],
                                "readv",
                                4,
                                &format!("buffer-unreadable at={FIRST_DEST:#x}+4"),
                            );
                        }
                        (true, Some(_), true) => {
                            assert_eq!(messages.len(), 1, "{case}: {messages:?}");
                            assert!(
                                messages[0].contains(&format!(
                                    "[memory][dtid 1] Stack {FIRST_DEST:#x}-{:#x}->unreadable (",
                                    FIRST_DEST + 8
                                )),
                                "{case}: {messages:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_observes_imported_array_after_output_overwrites_it() {
        for (name, call, advances) in rng_vector_calls(2) {
            let logs = BufferLog::default();
            let _subscriber = tracing::subscriber::set_default(logs.clone());
            let (tool, mut guest) = event_guest(FdType::Rng, None);
            let memory = guest.memory.clone();
            let second_iovec = IOV + std::mem::size_of::<libc::iovec>();
            memory.put_iovec(0, second_iovec, 16);
            memory.put_iovec(1, FIRST_DEST, 4);
            let original_second_iovec = memory.bytes(second_iovec, 16);

            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(result.unwrap(), 20);
            let expected = if advances {
                [
                    175, 102, 200, 166, 218, 176, 40, 143, 247, 174, 112, 238, 2, 248, 208, 215,
                    63, 22, 56, 54,
                ]
            } else {
                // The fixture's stream at explicit offset 19, distinct from its cursor at 0.
                [
                    54, 74, 0, 152, 31, 135, 94, 224, 126, 178, 72, 64, 167, 207, 134, 168, 134,
                    250, 144, 8,
                ]
            };
            assert_eq!(memory.bytes(second_iovec, 16), expected[..16]);
            assert_ne!(memory.bytes(second_iovec, 16), original_second_iovec);
            assert_eq!(memory.bytes(FIRST_DEST, 4), expected[16..]);
            assert_eq!(memory.bytes(FIRST_DEST + 4, 4), [CANARY; 4]);
            assert!(guest.injected_iovecs.is_empty());
            assert!(guest.polls.lock().unwrap().is_empty());
            assert_eq!(*guest.releases.lock().unwrap(), 1);
            assert_eq!(guest.thread.stats.syscall_count, 1);
            assert_eq!(
                guest
                    .thread
                    .with_detfd(FD, |fd| fd.random_device_offset())
                    .unwrap(),
                if advances { 20 } else { 0 }
            );
            let messages = logs.0.lock().unwrap();
            assert_eq!(messages.len(), 2, "{messages:?}");
            assert_named_extent(&messages[0], name, second_iovec, &expected[..16]);
            assert_named_extent(&messages[1], name, FIRST_DEST, &expected[16..]);
        }
    }

    /// A digest of RNG output that cannot be read back is recorded as
    /// unobserved after the bytes and the cursor are committed, and the guest
    /// keeps the call's count, as it does when nothing observes the call.
    /// Before, the failure ended the run, but only while the records were
    /// read, so logging decided whether the run continued.
    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_digest_failure_is_unobserved_after_bytes_and_cursor_commit() {
        for (name, call, advances) in rng_vector_calls(2) {
            for fault in [Errno::EFAULT, Errno::EIO] {
                let logs = BufferLog::default();
                let _subscriber = tracing::subscriber::set_default(logs.clone());
                let (tool, mut guest) = event_guest(FdType::Rng, None);
                // A posthook anchor on the call fires, as for a success
                // (https://github.com/rrnewton/hermit/issues/3929).
                guest.config.happens_before = Some(posthook_program(&guest, name));
                let memory = guest.memory.clone();
                memory.put_iovec(0, RETRY_DEST, 3);
                memory.put_iovec(1, FIRST_DEST, 5);
                {
                    let mut reads = memory.1.lock().unwrap();
                    reads.digest_error = Some(fault);
                    reads.exact_error = Some(fault);
                }

                let result = tool.handle_syscall_event(&mut guest, call).await;
                assert_eq!(result.unwrap(), 8, "{name}, {fault:?}");
                let expected = if advances {
                    [175, 102, 200, 166, 218, 176, 40, 143]
                } else {
                    [54, 74, 0, 152, 31, 135, 94, 224]
                };
                assert_eq!(memory.bytes(RETRY_DEST, 3), expected[..3]);
                assert_eq!(memory.bytes(RETRY_DEST + 3, 1), [CANARY]);
                assert_eq!(memory.bytes(FIRST_DEST, 5), expected[3..]);
                assert_eq!(memory.bytes(FIRST_DEST + 5, 1), [CANARY]);
                assert_eq!(
                    guest
                        .thread
                        .with_detfd(FD, |fd| fd.random_device_offset())
                        .unwrap(),
                    if advances { 8 } else { 0 }
                );
                assert_eq!(*guest.releases.lock().unwrap(), 1);
                assert!(guest.injected_iovecs.is_empty());
                let reads = memory.1.lock().unwrap();
                assert_eq!(reads.imported_entries, 2);
                // The wide read, then the aligned word read of the failing
                // extent, both fail with `fault`.
                assert_eq!(
                    reads.observer_reads,
                    [(RETRY_DEST, 3), (FIRST_DEST, 5), (FIRST_DEST, 8)]
                );
                assert_eq!(reads.exact_reads, [(FIRST_DEST, 5)]);
                let messages = logs.0.lock().unwrap();
                assert_eq!(messages.len(), 2, "{messages:?}");
                assert_named_extent(&messages[0], name, RETRY_DEST, &expected[..3]);
                assert_unobserved_call(
                    &messages[1],
                    name,
                    8,
                    &format!("buffer-unreadable at={FIRST_DEST:#x}+5"),
                );
                assert_eq!(
                    *guest.hb_requests.lock().unwrap(),
                    [ResourceID::HappensBeforeSyscallCheckpoint {
                        count: 1,
                        anchors: vec!["p".to_owned()],
                    }],
                    "{name}: an unobserved digest must not hold back the posthook anchor"
                );
            }
        }
    }

    /// Whether an RNG read's observer runs is decided by the observer's own
    /// target (`observed`, in this module), so the geometry the RNG handler
    /// committed must not depend on whether INFO is enabled for the handler's
    /// module. With only this module's records enabled, the observer still
    /// hashes the committed extents rather than re-reading the iovec array
    /// the output overwrote, and a failed digest read is still recorded as
    /// unobserved rather than reaching the guest as an errno after its bytes
    /// and cursor were committed.
    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_observer_needs_only_its_own_target() {
        let observer_only = |logs: &BufferLog| {
            tracing::subscriber::set_default(TargetBufferLog {
                messages: logs.clone(),
                target: "detcore::io_buffers",
            })
        };
        for (name, call, advances) in rng_vector_calls(2) {
            // The output overwrites the second entry of the array it imported.
            let logs = BufferLog::default();
            let subscriber = observer_only(&logs);
            let (tool, mut guest) = event_guest(FdType::Rng, None);
            let memory = guest.memory.clone();
            let second_iovec = IOV + std::mem::size_of::<libc::iovec>();
            memory.put_iovec(0, second_iovec, 16);
            memory.put_iovec(1, FIRST_DEST, 4);
            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(result.unwrap(), 20, "{name}");
            let messages = logs.0.lock().unwrap().clone();
            assert_eq!(messages.len(), 2, "{name}: {messages:?}");
            assert_named_extent(
                &messages[0],
                name,
                second_iovec,
                &memory.bytes(second_iovec, 16),
            );
            assert_named_extent(&messages[1], name, FIRST_DEST, &memory.bytes(FIRST_DEST, 4));
            drop(subscriber);

            for fault in [Errno::EFAULT, Errno::EIO] {
                let logs = BufferLog::default();
                let _subscriber = observer_only(&logs);
                let (tool, mut guest) = event_guest(FdType::Rng, None);
                let memory = guest.memory.clone();
                memory.put_iovec(0, RETRY_DEST, 3);
                memory.put_iovec(1, FIRST_DEST, 5);
                {
                    let mut reads = memory.1.lock().unwrap();
                    reads.digest_error = Some(fault);
                    reads.exact_error = Some(fault);
                }
                let result = tool.handle_syscall_event(&mut guest, call).await;
                assert_eq!(result.unwrap(), 8, "{name}, {fault:?}");
                assert_eq!(
                    guest
                        .thread
                        .with_detfd(FD, |fd| fd.random_device_offset())
                        .unwrap(),
                    if advances { 8 } else { 0 },
                    "{name}"
                );
                let messages = logs.0.lock().unwrap();
                assert_eq!(messages.len(), 2, "{name}: {messages:?}");
                assert_unobserved_call(
                    &messages[1],
                    name,
                    8,
                    &format!("buffer-unreadable at={FIRST_DEST:#x}+5"),
                );
            }
        }
    }

    /// On ptrace a read of up to eight bytes is one eight-byte
    /// `PTRACE_PEEKDATA`, which fails for an extent that ends less than eight
    /// bytes before an unmapped page although every byte of it is readable.
    /// The digest then reads the extent exactly, logs it, and the guest keeps
    /// its result (https://github.com/rrnewton/hermit/issues/3823).
    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_digest_reads_exactly_when_the_wide_read_fails() {
        for (name, call, advances) in rng_vector_calls(2) {
            let logs = BufferLog::default();
            let _subscriber = tracing::subscriber::set_default(logs.clone());
            let (tool, mut guest) = event_guest(FdType::Rng, None);
            // The control for the terminal-observer case: a call whose
            // observers succeed fires its posthook anchor once
            // (https://github.com/rrnewton/hermit/issues/3929).
            guest.config.happens_before = Some(posthook_program(&guest, name));
            let memory = guest.memory.clone();
            memory.put_iovec(0, RETRY_DEST, 3);
            memory.put_iovec(1, FIRST_DEST, 5);
            memory.1.lock().unwrap().digest_error = Some(Errno::EIO);

            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(result.unwrap(), 8, "{name}");
            assert_eq!(
                *guest.hb_requests.lock().unwrap(),
                [ResourceID::HappensBeforeSyscallCheckpoint {
                    count: 1,
                    anchors: vec!["p".to_owned()],
                }],
                "{name}"
            );
            let expected = if advances {
                [175, 102, 200, 166, 218, 176, 40, 143]
            } else {
                [54, 74, 0, 152, 31, 135, 94, 224]
            };
            assert_eq!(memory.bytes(RETRY_DEST, 3), expected[..3]);
            assert_eq!(memory.bytes(FIRST_DEST, 5), expected[3..]);
            assert_eq!(memory.bytes(FIRST_DEST + 5, 1), [CANARY]);
            let reads = memory.1.lock().unwrap();
            assert_eq!(reads.observer_reads, [(RETRY_DEST, 3), (FIRST_DEST, 5)]);
            assert_eq!(reads.exact_reads, [(FIRST_DEST, 5)]);
            let messages = logs.0.lock().unwrap();
            assert_eq!(messages.len(), 2, "{messages:?}");
            assert_named_extent(&messages[0], name, RETRY_DEST, &expected[..3]);
            assert_named_extent(&messages[1], name, FIRST_DEST, &expected[3..]);
        }
    }

    /// A write-only destination defeats both the wide read when it is more
    /// than eight bytes (`process_vm_readv`) and the exact read. The digest
    /// then reads the aligned eight-byte words holding the extent, each one
    /// `PTRACE_PEEKDATA` on ptrace, keeps only the extent's bytes, logs it,
    /// and the guest keeps its result.
    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_digest_reads_words_when_wide_and_exact_reads_fail() {
        for (name, call, advances) in rng_vector_calls(2) {
            let logs = BufferLog::default();
            let _subscriber = tracing::subscriber::set_default(logs.clone());
            let (tool, mut guest) = event_guest(FdType::Rng, None);
            let memory = guest.memory.clone();
            memory.put_iovec(0, RETRY_DEST, 3);
            memory.put_iovec(1, FIRST_DEST, 5);
            {
                let mut reads = memory.1.lock().unwrap();
                reads.digest_error = Some(Errno::EFAULT);
                reads.exact_error = Some(Errno::EFAULT);
                reads.digest_error_spares_words = true;
            }

            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(result.unwrap(), 8, "{name}");
            let expected = if advances {
                [175, 102, 200, 166, 218, 176, 40, 143]
            } else {
                [54, 74, 0, 152, 31, 135, 94, 224]
            };
            assert_eq!(memory.bytes(RETRY_DEST, 3), expected[..3]);
            assert_eq!(memory.bytes(FIRST_DEST, 5), expected[3..]);
            assert_eq!(memory.bytes(FIRST_DEST + 5, 1), [CANARY]);
            let reads = memory.1.lock().unwrap();
            assert_eq!(
                reads.observer_reads,
                [(RETRY_DEST, 3), (FIRST_DEST, 5), (FIRST_DEST, 8)]
            );
            assert_eq!(reads.exact_reads, [(FIRST_DEST, 5)]);
            let messages = logs.0.lock().unwrap();
            assert_eq!(messages.len(), 2, "{messages:?}");
            assert_named_extent(&messages[0], name, RETRY_DEST, &expected[..3]);
            // The word's three bytes after the extent are not hashed.
            assert_named_extent(&messages[1], name, FIRST_DEST, &expected[3..]);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_observer_configuration_and_subscription_are_inert() {
        for (name, call, advances) in rng_vector_calls((1_usize << 32) | 2) {
            for (configured, subscribed) in [(true, true), (false, true), (true, false)] {
                let logs = BufferLog::default();
                let dispatch = if subscribed {
                    tracing::Dispatch::new(logs.clone())
                } else {
                    tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
                };
                let _subscriber = tracing::dispatcher::set_default(&dispatch);
                let (mut tool, mut guest) = event_guest(FdType::Rng, None);
                tool.cfg.detlog_io_buffers = configured;
                guest.config.detlog_io_buffers = configured;
                let memory = guest.memory.clone();
                memory.put_iovec(0, FIRST_DEST, 3);
                memory.put_iovec(1, RETRY_DEST, 5);

                // Import and evidence must narrow the same raw count. In particular,
                // the observer must not fetch 1024 descriptors after a two-entry read.
                let result = tool.handle_syscall_event(&mut guest, call).await;
                assert_eq!(result.unwrap(), 8);
                let expected = if advances {
                    [175, 102, 200, 166, 218, 176, 40, 143]
                } else {
                    [54, 74, 0, 152, 31, 135, 94, 224]
                };
                assert_eq!(memory.bytes(FIRST_DEST, 3), expected[..3]);
                assert_eq!(memory.bytes(FIRST_DEST + 3, 1), [CANARY]);
                assert_eq!(memory.bytes(RETRY_DEST, 5), expected[3..]);
                assert_eq!(memory.bytes(RETRY_DEST + 5, 1), [CANARY]);
                assert_eq!(
                    guest
                        .thread
                        .with_detfd(FD, |fd| fd.random_device_offset())
                        .unwrap(),
                    if advances { 8 } else { 0 }
                );
                assert_eq!(*guest.releases.lock().unwrap(), 1);
                assert!(guest.injected_iovecs.is_empty());
                let reads = memory.1.lock().unwrap();
                assert_eq!(reads.imported_entries, 2);
                let messages = logs.0.lock().unwrap();
                if configured && subscribed {
                    assert_eq!(reads.observer_reads, [(FIRST_DEST, 3), (RETRY_DEST, 5)]);
                    assert_eq!(messages.len(), 2);
                    assert_named_extent(&messages[0], name, FIRST_DEST, &expected[..3]);
                    assert_named_extent(&messages[1], name, RETRY_DEST, &expected[3..]);
                } else {
                    assert!(
                        reads.observer_reads.is_empty(),
                        "disabled observer read guest bytes"
                    );
                    assert!(messages.is_empty(), "disabled observer emitted hashes");
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rng_readv_event_zero_and_malformed_requests_have_no_observer_effects() {
        // A failing user address limit query changes only the requests that
        // need a range checked, as Linux checks the count before any range.
        for query_fails in [false, true] {
            for (count, length, expected, imports) in [
                (0, 3, Ok(0), 0),
                (1025, 3, Err(Errno::EINVAL), 0),
                (1, usize::MAX, Err(Errno::EINVAL), 1),
            ] {
                let queries = usize::from(count == 1);
                let (expected, imports) = if query_fails && queries == 1 {
                    (None, 0)
                } else {
                    (Some(expected), imports)
                };
                for (_, call, _) in rng_vector_calls(count) {
                    let logs = BufferLog::default();
                    let _subscriber = tracing::subscriber::set_default(logs.clone());
                    let (tool, mut guest) = event_guest(FdType::Rng, None);
                    guest.user_address_limit_fails = query_fails;
                    let memory = guest.memory.clone();
                    memory.put_iovec(0, FIRST_DEST, length);
                    let result = tool.handle_syscall_event(&mut guest, call).await;
                    match expected {
                        Some(expected) => assert_eq!(
                            result.map_err(|error| error.into_errno().unwrap()),
                            expected
                        ),
                        None => assert!(matches!(result, Err(Error::Tool(_))), "{result:?}"),
                    }
                    assert_eq!(*guest.user_address_limit_queries.lock().unwrap(), queries);
                    assert_eq!(memory.bytes(FIRST_DEST, 8), [CANARY; 8]);
                    assert_eq!(
                        guest
                            .thread
                            .with_detfd(FD, |fd| fd.random_device_offset())
                            .unwrap(),
                        0
                    );
                    assert_eq!(*guest.releases.lock().unwrap(), 1);
                    let reads = memory.1.lock().unwrap();
                    assert_eq!(reads.imported_entries, imports);
                    assert!(reads.observer_reads.is_empty());
                    assert!(logs.0.lock().unwrap().is_empty());
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rng_scalar_zero_read_checks_access_without_touching_replay_placeholders() {
        for mode in [
            OFlag::O_RDONLY,
            OFlag::O_RDWR,
            OFlag::O_WRONLY,
            OFlag::O_ACCMODE,
            OFlag::O_PATH,
        ] {
            for (address, query_fails) in [(0, false), (usize::MAX, false), (0, true)] {
                let logs = BufferLog::default();
                let _subscriber = tracing::subscriber::set_default(logs.clone());
                let (tool, mut guest) = event_guest(FdType::Rng, None);
                guest.user_address_limit_fails = query_fails;
                let fd = DetFd::new(
                    FD,
                    mode,
                    FdType::Rng,
                    OpenFileId::new(DetTid::from_raw(1), 99),
                );
                fd.advance_random_device_offset(7);
                guest
                    .thread
                    .file_metadata
                    .lock()
                    .unwrap()
                    .file_handles
                    .insert(FD, fd);
                let call = reverie::syscalls::Read::new()
                    .with_fd(FD)
                    .with_buf(AddrMut::from_raw(address))
                    .with_len(0);
                let result = tool.handle_syscall_event(&mut guest, call.into()).await;
                // The access mode is checked before the range, so only a
                // readable descriptor asks for the user address limit, and
                // only there can the query's failure surface, as the tool's.
                let readable = mode == OFlag::O_RDONLY || mode == OFlag::O_RDWR;
                if readable && query_fails {
                    assert!(matches!(result, Err(Error::Tool(_))), "{result:?}");
                } else {
                    let expected = if !readable {
                        Err(Errno::EBADF)
                    } else if address == 0 {
                        Ok(0)
                    } else {
                        Err(Errno::EFAULT)
                    };
                    assert_eq!(
                        result.map_err(|error| error.into_errno().unwrap()),
                        expected
                    );
                }
                assert_eq!(
                    *guest.user_address_limit_queries.lock().unwrap(),
                    usize::from(readable)
                );
                assert_eq!(
                    guest
                        .thread
                        .with_detfd(FD, |fd| fd.random_device_offset())
                        .unwrap(),
                    7
                );
                assert!(guest.injected_iovecs.is_empty());
                assert_eq!(guest.injected_zero_reads, 0);
                assert!(guest.polls.lock().unwrap().is_empty());
                let reads = guest.memory.1.lock().unwrap();
                assert_eq!(reads.imported_entries, 0);
                assert!(reads.observer_reads.is_empty());
                assert!(logs.0.lock().unwrap().is_empty());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_rng_zero_reads_keep_the_backend_result() {
        for (fd, expected) in [(FD, Errno::EINVAL), (-1, Errno::EBADF)] {
            let (tool, mut guest) = event_guest(FdType::Regular, None);
            let call = reverie::syscalls::Read::new().with_fd(fd).with_len(0);
            let result = tool.handle_syscall_event(&mut guest, call.into()).await;
            assert!(matches!(result, Err(Error::Errno(error)) if error == expected));
            // The incumbent fd precheck rejects -1 before the handler's
            // injected zero-read path. A valid ordinary fd still reaches it.
            assert_eq!(guest.injected_zero_reads, usize::from(fd == FD));
            assert!(guest.memory.1.lock().unwrap().observer_reads.is_empty());
        }
    }

    /// The guest's msghdr for the recvmsg digest tests: one iovec array at
    /// `iov` with `count` entries.
    const MSG: usize = 0x3800;
    /// Outside the event arena, so a read there fails.
    const UNMAPPED: usize = 0x9000;

    fn recvmsg_with_iov(memory: &EventMemory, iov: usize, count: usize, flags: i32) -> Syscall {
        let mut bytes = memory.0.lock().unwrap();
        bytes[MSG..MSG + 56].fill(0);
        bytes[MSG + 16..MSG + 24].copy_from_slice(&iov.to_ne_bytes());
        bytes[MSG + 24..MSG + 32].copy_from_slice(&count.to_ne_bytes());
        drop(bytes);
        reverie::syscalls::Recvmsg::new()
            .with_sockfd(FD)
            .with_msg(AddrMut::from_raw(MSG))
            .with_flags(flags)
            .into()
    }

    fn digest(guest: &mut EventGuest, call: &Syscall, ret: i64) {
        detlog_io_buffers::<EventGuest, Detcore>(guest, call, ret, DetTid::from_raw(1), None)
    }

    fn assert_unobserved(message: &str, ret: i64, reason: &str) {
        assert_unobserved_call(message, "recvmsg", ret, reason);
    }

    fn assert_unobserved_call(message: &str, name: &str, ret: i64, reason: &str) {
        let expected =
            format!("[iobuf][dtid 1] {name} in fd={FD} unobserved ret={ret} reason={reason}");
        assert!(
            message.contains(&expected),
            "expected {expected}, got {message}"
        );
    }

    /// Writes `stat` into guest memory at `FIRST_DEST` and returns its bytes.
    fn put_stat(memory: &EventMemory, stat: &libc::stat) -> Vec<u8> {
        // SAFETY: `libc::stat` is plain old data; viewing it as bytes is sound.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (stat as *const libc::stat).cast::<u8>(),
                std::mem::size_of::<libc::stat>(),
            )
        }
        .to_vec();
        memory.0.lock().unwrap()[FIRST_DEST..FIRST_DEST + bytes.len()].copy_from_slice(&bytes);
        bytes
    }

    fn zeroed_stat() -> libc::stat {
        // SAFETY: an all-zero `libc::stat` is a valid value.
        unsafe { std::mem::zeroed() }
    }

    /// Every decoded field of a `struct stat` result names its own field: each
    /// field holds a distinct value, so a decoder that read one field for
    /// another, or `statx`'s layout for `stat`'s, prints a different line.
    #[test]
    fn every_field_of_a_stat_result_is_decoded_from_its_own_place() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Regular, None);
        let mut stat = zeroed_stat();
        stat.st_dev = 0x1234;
        stat.st_ino = 1001;
        stat.st_mode = libc::S_IFREG | 0o640;
        stat.st_nlink = 3;
        stat.st_uid = 11;
        stat.st_gid = 22;
        stat.st_rdev = 0x5678;
        stat.st_size = 4444;
        stat.st_blksize = 512;
        stat.st_blocks = 9;
        stat.st_atime = 101;
        stat.st_atime_nsec = 1;
        stat.st_mtime = 202;
        stat.st_mtime_nsec = 2;
        stat.st_ctime = 303;
        stat.st_ctime_nsec = 3;
        put_stat(&guest.memory, &stat);
        let call: Syscall = reverie::syscalls::Fstat::new()
            .with_fd(FD)
            .with_stat(Some(reverie::syscalls::StatPtr(
                AddrMut::from_raw(FIRST_DEST).unwrap(),
            )))
            .into();
        digest(&mut guest, &call, 0);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let expected = " mask=0x7ff dev=0x1234 ino=1001 mode=0o100640 nlink=3 uid=11 gid=22 \
                        rdev=0x5678 size=4444 blksize=512 blocks=9 atime=101.000000001 \
                        mtime=202.000000002 ctime=303.000000003 btime=0.000000000";
        assert!(
            messages[0].contains(expected),
            "expected {expected}, got {}",
            messages[0]
        );
    }

    /// The same for a `statx` result, whose layout differs from `stat`'s and
    /// which also carries a mask, a birth time and split device numbers.
    #[test]
    fn every_field_of_a_statx_result_is_decoded_from_its_own_place() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Regular, None);
        // SAFETY: an all-zero statx is a valid value.
        let mut statx: reverie::syscalls::linux_abi::Statx = unsafe { std::mem::zeroed() };
        statx.stx_mask = 0xfff;
        statx.stx_blksize = 512;
        statx.stx_nlink = 3;
        statx.stx_uid = 11;
        statx.stx_gid = 22;
        statx.stx_mode = (libc::S_IFREG | 0o640) as u16;
        statx.stx_ino = 1001;
        statx.stx_size = 4444;
        statx.stx_blocks = 9;
        statx.stx_atime.tv_sec = 101;
        statx.stx_atime.tv_nsec = 1;
        statx.stx_btime.tv_sec = 404;
        statx.stx_btime.tv_nsec = 4;
        statx.stx_ctime.tv_sec = 303;
        statx.stx_ctime.tv_nsec = 3;
        statx.stx_mtime.tv_sec = 202;
        statx.stx_mtime.tv_nsec = 2;
        statx.stx_rdev_major = 0x56;
        statx.stx_rdev_minor = 0x78;
        statx.stx_dev_major = 0x12;
        statx.stx_dev_minor = 0x34;
        // SAFETY: Statx is plain old data; viewing it as bytes is sound.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&statx as *const reverie::syscalls::linux_abi::Statx).cast::<u8>(),
                std::mem::size_of::<reverie::syscalls::linux_abi::Statx>(),
            )
        };
        guest.memory.0.lock().unwrap()[FIRST_DEST..FIRST_DEST + bytes.len()].copy_from_slice(bytes);
        let call: Syscall = reverie::syscalls::Statx::new()
            .with_dirfd(libc::AT_FDCWD)
            .with_statx(Some(reverie::syscalls::StatxPtr(
                AddrMut::from_raw(FIRST_DEST).unwrap(),
            )))
            .into();
        digest(&mut guest, &call, 0);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let dev = libc::makedev(0x12, 0x34);
        let rdev = libc::makedev(0x56, 0x78);
        let expected = format!(
            " mask=0xfff dev={dev:#x} ino=1001 mode=0o100640 nlink=3 uid=11 gid=22 \
             rdev={rdev:#x} size=4444 blksize=512 blocks=9 atime=101.000000001 \
             mtime=202.000000002 ctime=303.000000003 btime=404.000000004"
        );
        assert!(
            messages[0].contains(&expected),
            "expected {expected}, got {}",
            messages[0]
        );
    }

    /// The INFO record shows a stat result only as `st_mode` and `st_size`.
    /// Two results that differ in their device alone must still produce
    /// different `[iobuf]` records, and the record must name the device.
    #[test]
    fn a_stat_result_is_hashed_and_its_fields_are_named() {
        let call = crate::arch::fstatat_syscall(
            reverie::syscalls::Fstatat::new()
                .with_dirfd(libc::AT_FDCWD)
                .with_stat(Some(reverie::syscalls::StatPtr(
                    AddrMut::from_raw(FIRST_DEST).unwrap(),
                ))),
        );
        // x86_64 numbers fstatat as newfstatat.
        #[cfg(target_arch = "x86_64")]
        let name = "newfstatat";
        #[cfg(target_arch = "aarch64")]
        let name = "fstatat";
        let mut records = Vec::new();
        for dev in [0x6, 0x7] {
            let logs = BufferLog::default();
            let _subscriber = tracing::subscriber::set_default(logs.clone());
            let (_tool, mut guest) = event_guest(FdType::Regular, None);
            let mut stat = zeroed_stat();
            stat.st_dev = dev;
            stat.st_ino = 11;
            stat.st_mode = libc::S_IFDIR | 0o755;
            stat.st_size = 4096;
            let bytes = put_stat(&guest.memory, &stat);
            digest(&mut guest, &call, 0);
            let messages = logs.0.lock().unwrap();
            assert_eq!(messages.len(), 1, "{messages:?}");
            let expected = format!(
                "[iobuf][dtid 1] {name} in fd=-100 {FIRST_DEST:#x}+{}->{}",
                bytes.len(),
                Digest::new(&bytes)
            );
            assert!(
                messages[0].contains(&expected),
                "expected {expected}, got {}",
                messages[0]
            );
            assert!(
                messages[0].contains(&format!(" dev={dev:#x} ino=11 mode=0o40755 ")),
                "{}",
                messages[0]
            );
            records.push(messages[0].clone());
        }
        assert_ne!(
            records[0], records[1],
            "a different device must change the record"
        );
    }

    /// A failed stat call wrote nothing, so nothing is hashed; `fstat` names
    /// its descriptor; `statx` hashes its own, larger structure.
    #[test]
    fn stat_family_extents_follow_success_and_structure_size() {
        let memory = EventMemory::new();
        let stat_ptr = || {
            Some(reverie::syscalls::StatPtr(
                AddrMut::from_raw(FIRST_DEST).unwrap(),
            ))
        };
        let stat_len = std::mem::size_of::<libc::stat>() as u64;
        let calls: [(Syscall, u64); _] = [
            // x86_64 only: aarch64 has fstat, fstatat and statx alone.
            #[cfg(target_arch = "x86_64")]
            (
                reverie::syscalls::Stat::new().with_stat(stat_ptr()).into(),
                stat_len,
            ),
            #[cfg(target_arch = "x86_64")]
            (
                reverie::syscalls::Lstat::new().with_stat(stat_ptr()).into(),
                stat_len,
            ),
            (
                reverie::syscalls::Fstat::new()
                    .with_fd(FD)
                    .with_stat(stat_ptr())
                    .into(),
                stat_len,
            ),
            (
                crate::arch::fstatat_syscall(
                    reverie::syscalls::Fstatat::new().with_stat(stat_ptr()),
                ),
                stat_len,
            ),
            (
                reverie::syscalls::Statx::new()
                    .with_statx(Some(reverie::syscalls::StatxPtr(
                        AddrMut::from_raw(FIRST_DEST).unwrap(),
                    )))
                    .into(),
                std::mem::size_of::<reverie::syscalls::linux_abi::Statx>() as u64,
            ),
        ];
        for (call, len) in calls {
            assert_eq!(
                extents(&memory, &call, 0).unwrap(),
                vec![BufferExtent {
                    addr: FIRST_DEST as u64,
                    len
                }],
                "{}",
                call.name()
            );
            assert!(
                extents(&memory, &call, -2).unwrap().is_empty(),
                "{}",
                call.name()
            );
        }
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Regular, None);
        put_stat(&guest.memory, &zeroed_stat());
        let fstat: Syscall = reverie::syscalls::Fstat::new()
            .with_fd(FD)
            .with_stat(stat_ptr())
            .into();
        digest(&mut guest, &fstat, 0);
        digest(&mut guest, &fstat, -9);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains(&format!("fstat in fd={FD} ")),
            "{}",
            messages[0]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn certified_recvmsg_geometry_hashes_payload_overwriting_its_own_iovec() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (tool, mut guest) = event_guest(FdType::Socket, None);
        let memory = guest.memory.clone();
        memory.put_iovec(0, IOV, std::mem::size_of::<libc::iovec>());
        let call = recvmsg_with_iov(&memory, IOV, 1, 0);
        let captured =
            crate::syscalls::entry_import::EntryImport::capture_observation(&memory, &call)
                .expect("recvmsg is supported")
                .expect("all metadata is readable");
        assert_eq!(captured, vec![(IOV, std::mem::size_of::<libc::iovec>())]);
        guest.thread.entry_import = crate::syscalls::entry_import::EntryImport::with_observation(
            crate::syscalls::entry_import::EntryImport::capture(&memory, &call).map(Box::new),
            call,
            Some(Ok(captured)),
        );
        // The received bytes encode an unmapped pointer, while their actual
        // destination is the readable iovec object itself.
        memory.put_iovec(0, UNMAPPED, 1);
        let payload = memory.bytes(IOV, std::mem::size_of::<libc::iovec>());
        let before = memory.0.lock().unwrap().clone();
        let failure = tool
            .detlog_io_buffers_in_entry_view(
                &mut guest,
                &call,
                payload.len() as i64,
                DetTid::from_raw(1),
                None,
                0,
                None,
            )
            .await;
        assert!(
            failure.is_none(),
            "successful observation must keep the syscall result"
        );
        assert_eq!(
            *memory.0.lock().unwrap(),
            before,
            "observer must not write guest memory"
        );
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_named_extent(&messages[0], "recvmsg", IOV, &payload);
        let mut original = Vec::new();
        original.extend_from_slice(&IOV.to_ne_bytes());
        original.extend_from_slice(&std::mem::size_of::<libc::iovec>().to_ne_bytes());
        assert!(
            !messages[0].contains(&Digest::new(&original).to_string()),
            "metadata is not payload"
        );
    }

    #[test]
    fn actual_attempt_capture_is_complete_and_does_not_reuse_an_older_iovec() {
        let memory = EventMemory::new();
        let call = recvmsg_with_iov(&memory, IOV, 1, 0);
        memory.put_iovec(0, FIRST_DEST, 4);
        let first = crate::syscalls::entry_import::EntryImport::capture_observation(&memory, &call)
            .unwrap()
            .unwrap();
        memory.put_iovec(0, FIRST_DEST + 64, 2);
        let last = crate::syscalls::entry_import::EntryImport::capture_observation(&memory, &call)
            .unwrap()
            .unwrap();
        assert_eq!(first, vec![(FIRST_DEST, 4)]);
        assert_eq!(last, vec![(FIRST_DEST + 64, 2)]);
        let unreadable = recvmsg_with_iov(&memory, UNMAPPED, 1, 0);
        assert_eq!(
            crate::syscalls::entry_import::EntryImport::capture_observation(&memory, &unreadable),
            Some(Err(Errno::EFAULT)),
        );
        let entry = crate::syscalls::entry_import::EntryImport::with_observation(
            crate::syscalls::entry_import::EntryImport::capture(&memory, &call).map(Box::new),
            call,
            Some(Err(Errno::EFAULT)),
        )
        .unwrap();
        assert!(
            entry.observation_geometry().is_none(),
            "failed final capture must not reuse old metadata"
        );
    }

    /// A recvmsg whose header (here its iovec array) cannot be re-read after
    /// the call records an `unobserved` entry and does not fail: the guest
    /// keeps the kernel's result.
    #[test]
    fn an_unreadable_recvmsg_header_is_recorded_as_unobserved() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Socket, None);
        let memory = guest.memory.clone();
        let call = recvmsg_with_iov(&memory, UNMAPPED, 1, 0);
        digest(&mut guest, &call, 4);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_unobserved(&messages[0], 4, "header-or-iovec-unreadable");
    }

    /// Without MSG_TRUNC, a re-read iovec that holds fewer bytes than the
    /// call returned was overwritten: what it names is hashed, as before, and
    /// an `unobserved` entry follows. With MSG_TRUNC a datagram returns its
    /// full length, so the copied prefix is hashed with no entry.
    #[test]
    fn a_recvmsg_iovec_short_of_the_return_is_unobserved_unless_msg_trunc() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Socket, None);
        let memory = guest.memory.clone();
        memory.put_iovec(0, FIRST_DEST, 1);
        let call = recvmsg_with_iov(&memory, IOV, 1, 0);
        digest(&mut guest, &call, 16);
        {
            let messages = logs.0.lock().unwrap();
            assert_eq!(messages.len(), 2, "{messages:?}");
            assert_named_extent(&messages[0], "recvmsg", FIRST_DEST, &[CANARY; 1]);
            assert_unobserved(&messages[1], 16, "iovec-short covered=1");
        }
        logs.0.lock().unwrap().clear();
        let call = recvmsg_with_iov(&memory, IOV, 1, libc::MSG_TRUNC);
        digest(&mut guest, &call, 16);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_named_extent(&messages[0], "recvmsg", FIRST_DEST, &[CANARY; 1]);
    }

    /// A buffer that cannot be read keeps the lines hashed before it and ends
    /// with an `unobserved` entry naming it.
    #[test]
    fn an_unreadable_recvmsg_buffer_ends_its_digest_with_unobserved() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Socket, None);
        let memory = guest.memory.clone();
        memory.put_iovec(0, FIRST_DEST, 2);
        memory.put_iovec(1, UNMAPPED, 8);
        let call = recvmsg_with_iov(&memory, IOV, 2, 0);
        digest(&mut guest, &call, 6);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_named_extent(&messages[0], "recvmsg", FIRST_DEST, &[CANARY; 2]);
        assert_unobserved(
            &messages[1],
            6,
            &format!("buffer-unreadable at={UNMAPPED:#x}+4"),
        );
    }

    /// Every call's observation error is recorded as unobserved, as recvmsg's
    /// is; none fails the call. Before, a readv whose iovec array the
    /// observer could not read returned that errno to the guest, but only
    /// while the records were read.
    #[test]
    fn other_observation_errors_are_unobserved() {
        let logs = BufferLog::default();
        let _subscriber = tracing::subscriber::set_default(logs.clone());
        let (_tool, mut guest) = event_guest(FdType::Socket, None);
        let call: Syscall = reverie::syscalls::Readv::new()
            .with_fd(FD)
            .with_iov(Addr::from_raw(UNMAPPED))
            .with_len(1)
            .into();
        digest(&mut guest, &call, 4);
        let messages = logs.0.lock().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_unobserved_call(&messages[0], "readv", 4, "geometry-unreadable");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn procfs_reads_refuse_an_impossible_count_before_asking_the_user_address_limit() {
        // A procfs snapshot read checks the caller's range itself, as
        // `vfs_read`'s `access_ok` would. A count above isize::MAX is EFAULT
        // under every limit, so it is refused before the guest is asked for
        // its limit; a count that fits needs the guest's answer, and a failed
        // query is the tool's failure, never the guest's EFAULT. Both cases
        // end before a snapshot is taken.
        let beyond_limit = reverie::X86_64_FOUR_LEVEL_USER_ADDRESS_LIMIT as usize;
        for pread in [false, true] {
            for query_fails in [false, true] {
                for (address, len) in [(FIRST_DEST, isize::MAX as usize + 1), (beyond_limit, 8)] {
                    let (tool, mut guest) = event_guest(FdType::Regular, None);
                    guest.user_address_limit_fails = query_fails;
                    let fd = DetFd::new(
                        FD,
                        OFlag::O_RDONLY,
                        FdType::Regular,
                        OpenFileId::new(DetPid::from_raw(1), 99),
                    );
                    fd.set_procfs(
                        crate::procfs::ProcfsFile::from_path(std::path::Path::new(
                            "/proc/sys/fs/file-nr",
                        ))
                        .unwrap(),
                    );
                    guest
                        .thread
                        .file_metadata
                        .lock()
                        .unwrap()
                        .file_handles
                        .insert(FD, fd);
                    let buf = AddrMut::from_raw(address);
                    let call: Syscall = if pread {
                        reverie::syscalls::Pread64::new()
                            .with_fd(FD)
                            .with_buf(buf)
                            .with_len(len)
                            .with_offset(0)
                            .into()
                    } else {
                        reverie::syscalls::Read::new()
                            .with_fd(FD)
                            .with_buf(buf)
                            .with_len(len)
                            .into()
                    };
                    let result = tool.handle_syscall_event(&mut guest, call).await;
                    let asks = len <= isize::MAX as usize;
                    if asks && query_fails {
                        assert!(matches!(result, Err(Error::Tool(_))), "{result:?}");
                    } else {
                        assert!(
                            matches!(result, Err(Error::Errno(Errno::EFAULT))),
                            "{result:?}"
                        );
                    }
                    assert_eq!(
                        *guest.user_address_limit_queries.lock().unwrap(),
                        usize::from(asks)
                    );
                    assert!(
                        guest
                            .thread
                            .with_detfd(FD, |fd| fd.procfs_needs_snapshot())
                            .unwrap()
                    );
                    assert_eq!(guest.injected_zero_reads, 0);
                    assert!(guest.injected_iovecs.is_empty());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use reverie::syscalls;
    use reverie::syscalls::LocalMemory;

    #[test]
    fn socket_extents_keep_full_kernel_iovec_count_before_existing_bound() {
        let first = [0u8; 1];
        let second = [0u8; 1];
        let mut iovecs: Vec<libc::iovec> = (0..libc::UIO_MAXIOV)
            .map(|_| libc::iovec {
                iov_base: core::ptr::null_mut(),
                iov_len: 0,
            })
            .collect();
        iovecs[0] = libc::iovec {
            iov_base: first.as_ptr().cast_mut().cast(),
            iov_len: 1,
        };
        iovecs[1] = libc::iovec {
            iov_base: second.as_ptr().cast_mut().cast(),
            iov_len: 1,
        };
        // Explicit initialized guest bytes, including dirty header padding.
        // No padded by-value struct is reinterpreted as bytes.
        let mut guarded = [0x5au8; 88];
        guarded[16..72].fill(0);
        let header = &mut guarded[16..72];
        header[12..16].fill(0xa5);
        header[52..56].fill(0xa5);
        header[16..24].copy_from_slice(&(iovecs.as_ptr() as usize).to_ne_bytes());
        header[24..32].copy_from_slice(&((1usize << 32) + 1).to_ne_bytes());
        let before = guarded;
        let call = Syscall::Recvmsg(
            syscalls::Recvmsg::new()
                .with_msg(AddrMut::from_ptr(guarded[16..].as_ptr().cast::<Msghdr>())),
        );
        assert_eq!(
            extents(&LocalMemory::new(), &call, 2).unwrap(),
            vec![
                BufferExtent {
                    addr: first.as_ptr() as u64,
                    len: 1
                },
                BufferExtent {
                    addr: second.as_ptr() as u64,
                    len: 1
                },
            ],
        );
        assert_eq!(guarded, before);
    }

    /// A payload the observer cannot reserve is no payload, which the
    /// observer records as unobserved; it never aborts or fails the call.
    #[test]
    fn an_unreservable_observation_payload_is_none() {
        assert_eq!(observation_payload(usize::MAX), None);
        assert_eq!(observation_payload(3), Some(vec![0; 3]));
    }

    /// A divergence must be LOCATED, not merely detected -- that is the whole
    /// reason the chunk list exists, so it is asserted rather than assumed.
    #[test]
    fn chunk_digests_name_the_first_differing_window() {
        let len = 1468; // the real netlink dump size
        let left = vec![0xABu8; len];
        let mut right = left.clone();
        let offset = 900;
        right[offset] ^= 0xFF; // one flipped byte, nothing else
        let (chunk, l) = chunk_digests(&left);
        let (_, r) = chunk_digests(&right);
        assert_eq!(chunk, 256);
        assert_eq!(l.len(), r.len());
        let first_diff = l.iter().zip(&r).position(|(a, b)| a != b);
        assert_eq!(
            first_diff,
            Some(offset / chunk),
            "must name the window holding the flip"
        );
        // and ONLY that window: a single-byte change must not smear.
        assert_eq!(l.iter().zip(&r).filter(|(a, b)| a != b).count(), 1);
    }

    #[test]
    fn identical_buffers_produce_identical_chunk_lists() {
        let buf = vec![7u8; 1468];
        assert_eq!(chunk_digests(&buf).1, chunk_digests(&buf.clone()).1);
    }

    /// A buffer that fits in one chunk gets no list: it would only repeat the
    /// whole-extent digest, and this check is always on.
    #[test]
    fn a_single_chunk_extent_emits_no_list() {
        assert!(chunk_digests(&vec![0u8; CHUNK_MIN]).1.is_empty());
        assert!(chunk_digests(&[]).1.is_empty());
    }

    /// The log line must stay bounded however large the buffer is.
    #[test]
    fn the_chunk_count_is_capped_and_still_spans_the_extent() {
        for len in [2048usize, 65536, 1 << 20] {
            let (chunk, chunks) = chunk_digests(&vec![0u8; len]);
            assert!(
                chunks.len() <= CHUNK_CAP,
                "len {len} produced {} chunks",
                chunks.len()
            );
            assert!(
                chunk * chunks.len() >= len,
                "chunks must span the whole extent"
            );
        }
    }

    use super::*;

    #[test]
    fn clamp_bounds_the_extent_by_what_was_moved_not_by_capacity() {
        // A 4096-byte buffer that received 10 bytes must hash 10, not 4096:
        // the other 4086 are whatever was there before, which for a stack
        // buffer is previous frames and would report unrelated divergence.
        assert_eq!(
            clamp(Some(0x1000), 4096, 10),
            vec![BufferExtent {
                addr: 0x1000,
                len: 10
            }]
        );
    }

    #[test]
    fn clamp_never_exceeds_capacity() {
        // MSG_TRUNC lets a receive report more bytes than the buffer held.
        assert_eq!(
            clamp(Some(0x1000), 64, 4096),
            vec![BufferExtent {
                addr: 0x1000,
                len: 64
            }]
        );
    }

    #[test]
    fn nothing_is_hashed_for_a_null_buffer_or_an_empty_move() {
        assert!(clamp(None, 4096, 10).is_empty());
        assert!(clamp(Some(0x1000), 4096, 0).is_empty());
        assert!(clamp(Some(0x1000), 4096, -1).is_empty());
    }

    #[test]
    fn poll_hashes_the_whole_array_not_a_prefix() {
        // `poll` writes `revents` on every entry regardless of the return
        // value, so three descriptors are 3 * sizeof(pollfd) = 24 bytes even
        // when the call returns 0 ready.
        assert_eq!(
            whole(Some(0x2000), 3 * std::mem::size_of::<libc::pollfd>() as u64),
            vec![BufferExtent {
                addr: 0x2000,
                len: 24
            }]
        );
        assert!(whole(None, 24).is_empty());
        assert!(whole(Some(0x2000), 0).is_empty());
    }

    /// Linux reads `nfds` as an `unsigned int`; a high word set by the guest
    /// must not grow the observed array (2^32 + 1 entries would be a 32 GiB
    /// read for a one-descriptor call).
    #[test]
    fn poll_family_extents_use_the_low_32_bits_of_nfds() {
        let memory = LocalMemory::new();
        let nfds = (1_u64 << 32) | 1;
        let calls = [
            // x86_64 only: aarch64 has ppoll alone.
            #[cfg(target_arch = "x86_64")]
            Syscall::Poll(
                syscalls::Poll::new()
                    .with_fds(AddrMut::from_raw(0x2000))
                    .with_nfds(nfds as _),
            ),
            Syscall::Ppoll(
                syscalls::Ppoll::new()
                    .with_fds(AddrMut::from_raw(0x2000))
                    .with_nfds(nfds as _),
            ),
        ];
        for call in calls {
            assert_eq!(
                extents(&memory, &call, 1).unwrap(),
                vec![BufferExtent {
                    addr: 0x2000,
                    len: std::mem::size_of::<libc::pollfd>() as u64,
                }],
                "{}",
                call.name()
            );
        }
    }

    /// The gap this file had: `poll(...) = 0` produced no record at all,
    /// because the `ret <= 0` guard sat above the poll arms. The pre-existing
    /// test called `whole()` directly, so it passed throughout -- it could not
    /// see a short-circuit above the code it called.
    ///
    /// This drives `ret_gates_output`, which is the predicate the single guard
    /// consults, so the property is tested where it is decided rather than one
    /// level away from it.
    #[test]
    fn the_poll_family_is_exempt_from_the_return_value_guard() {
        let nfds = 3;
        let calls = [
            // x86_64 only: aarch64 has ppoll alone.
            #[cfg(target_arch = "x86_64")]
            Syscall::Poll(
                syscalls::Poll::new()
                    .with_fds(AddrMut::from_raw(0x2000))
                    .with_nfds(nfds),
            ),
            Syscall::Ppoll(
                syscalls::Ppoll::new()
                    .with_fds(AddrMut::from_raw(0x2000))
                    .with_nfds(nfds),
            ),
        ];
        for call in calls {
            assert!(
                !ret_gates_output(&call),
                "{} returns a count of READY DESCRIPTORS, not a byte count, so a \
                 zero return must not suppress its extent",
                call.name()
            );
        }

        // Everything else must stay gated, or a failed or empty call would hash
        // bytes the kernel never wrote.
        for call in [
            Syscall::Read(syscalls::Read::new()),
            Syscall::Recvmsg(syscalls::Recvmsg::new()),
            Syscall::Recvmmsg(syscalls::Recvmmsg::new()),
            Syscall::Sendmmsg(syscalls::Sendmmsg::new()),
        ] {
            assert!(
                ret_gates_output(&call),
                "{} returns a byte or message count, so a zero return means \
                 nothing was written",
                call.name()
            );
        }
    }

    #[test]
    fn direction_separates_kernel_produced_from_guest_produced() {
        assert_eq!(Direction::In.as_str(), "in");
        assert_eq!(Direction::Out.as_str(), "out");

        assert_eq!(
            direction(&Syscall::Preadv2(syscalls::Preadv2::new())),
            Direction::In
        );
        assert_eq!(
            direction(&Syscall::Pwritev2(syscalls::Pwritev2::new())),
            Direction::Out
        );
        assert_eq!(
            direction(&Syscall::Sendmmsg(syscalls::Sendmmsg::new())),
            Direction::Out
        );
    }

    #[test]
    fn vectored_v2_calls_are_hashed_over_their_complete_iovec_prefix() {
        for sysno in [syscalls::Sysno::preadv2, syscalls::Sysno::pwritev2] {
            assert!(
                HASHED_SYSCALLS.contains(&sysno),
                "{sysno:?} must remain in strict io-buffer observation"
            );
        }

        let first = [0_u8; 4];
        let second = [0_u8; 8];
        let third = [0_u8; 16];
        let iovecs = [
            libc::iovec {
                iov_base: first.as_ptr() as *mut libc::c_void,
                iov_len: first.len(),
            },
            libc::iovec {
                iov_base: second.as_ptr() as *mut libc::c_void,
                iov_len: second.len(),
            },
            libc::iovec {
                iov_base: third.as_ptr() as *mut libc::c_void,
                iov_len: third.len(),
            },
        ];
        let iov = Addr::from_ptr(iovecs.as_ptr());
        let calls = [
            Syscall::Preadv2(syscalls::Preadv2::new().with_iov(iov).with_iov_len(3)),
            Syscall::Pwritev2(syscalls::Pwritev2::new().with_iov(iov).with_iov_len(3)),
        ];
        let expected = vec![
            BufferExtent {
                addr: first.as_ptr() as u64,
                len: 4,
            },
            BufferExtent {
                addr: second.as_ptr() as u64,
                len: 2,
            },
        ];
        let memory = LocalMemory::new();

        for call in calls {
            assert_eq!(
                iovec_extent_arguments(&call),
                Some((iovecs.as_ptr() as usize, 3))
            );
            assert_eq!(extents(&memory, &call, 6).unwrap(), expected);
            assert!(extents(&memory, &call, 0).unwrap().is_empty());
            assert!(extents(&memory, &call, -1).unwrap().is_empty());
        }
    }

    /// Linux passes a vectored call's count on as an `unsigned int`, so a count
    /// with high bits set names only its low 32 bits' entries (Codex re-check
    /// #8 of https://github.com/rrnewton/hermit/pull/4031). The one `iovec`
    /// here ends where an inaccessible page begins, so decoding the full
    /// 64-bit count would read past it and fail.
    #[test]
    fn vectored_calls_decode_only_the_low_32_bits_of_their_iovec_count() {
        let page = crate::test_pages::page_size();
        // SAFETY: a fresh private anonymous mapping, unmapped below.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 * page,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        // SAFETY: the second page lies inside the mapping.
        let guard = unsafe { base.cast::<u8>().add(page) };
        assert_eq!(
            unsafe { libc::mprotect(guard.cast(), page, libc::PROT_NONE) },
            0
        );
        let data = [0_u8; 8];
        let slot = unsafe { guard.sub(std::mem::size_of::<libc::iovec>()) }.cast::<libc::iovec>();
        // SAFETY: `slot` is the last `iovec` of the writable first page.
        unsafe {
            slot.write(libc::iovec {
                iov_base: data.as_ptr() as *mut libc::c_void,
                iov_len: data.len(),
            })
        };
        let iov = Addr::from_ptr(slot.cast_const());
        let count = (1_u64 << 32) | 1;
        let calls = [
            Syscall::Readv(
                syscalls::Readv::new()
                    .with_iov(iov)
                    .with_len(count as usize),
            ),
            Syscall::Writev(
                syscalls::Writev::new()
                    .with_iov(iov)
                    .with_len(count as usize),
            ),
            Syscall::Preadv(
                syscalls::Preadv::new()
                    .with_iov(iov)
                    .with_iov_len(count as usize),
            ),
            Syscall::Pwritev(
                syscalls::Pwritev::new()
                    .with_iov(iov)
                    .with_iov_len(count as usize),
            ),
            Syscall::Preadv2(syscalls::Preadv2::new().with_iov(iov).with_iov_len(count)),
            Syscall::Pwritev2(syscalls::Pwritev2::new().with_iov(iov).with_iov_len(count)),
        ];
        let memory = LocalMemory::new();
        for call in calls {
            assert_eq!(iovec_extent_arguments(&call), Some((slot as usize, 1)));
            assert_eq!(
                extents(&memory, &call, 8).unwrap(),
                vec![BufferExtent {
                    addr: data.as_ptr() as u64,
                    len: 8,
                }]
            );
        }
        // SAFETY: the mapping made above, no longer referenced.
        assert_eq!(unsafe { libc::munmap(base, 2 * page) }, 0);
    }

    #[test]
    fn vectored_io_extents_stop_at_the_completed_byte_count() {
        let iovecs = [
            libc::iovec {
                iov_base: 0x1000usize as *mut libc::c_void,
                iov_len: 4,
            },
            libc::iovec {
                iov_base: 0x2000usize as *mut libc::c_void,
                iov_len: 8,
            },
            libc::iovec {
                iov_base: 0x3000usize as *mut libc::c_void,
                iov_len: 16,
            },
        ];

        assert_eq!(
            iovec_extents_from_slice(&iovecs, 6),
            vec![
                BufferExtent {
                    addr: 0x1000,
                    len: 4,
                },
                BufferExtent {
                    addr: 0x2000,
                    len: 2,
                },
            ]
        );
        assert!(iovec_extents_from_slice(&iovecs, 0).is_empty());
        assert!(iovec_extents_from_slice(&iovecs, -1).is_empty());
    }

    #[test]
    fn sendmmsg_hashes_only_completed_messages_and_each_reported_byte_prefix() {
        assert!(HASHED_SYSCALLS.contains(&syscalls::Sysno::sendmmsg));

        let first = [0_u8; 4];
        let second = [0_u8; 8];
        let third = [0_u8; 16];
        let first_iovecs = [
            libc::iovec {
                iov_base: first.as_ptr() as *mut libc::c_void,
                iov_len: first.len(),
            },
            libc::iovec {
                iov_base: second.as_ptr() as *mut libc::c_void,
                iov_len: second.len(),
            },
            libc::iovec {
                iov_base: third.as_ptr() as *mut libc::c_void,
                iov_len: third.len(),
            },
        ];
        let fourth = [0_u8; 5];
        let fifth = [0_u8; 7];
        let second_iovecs = [
            libc::iovec {
                iov_base: fourth.as_ptr() as *mut libc::c_void,
                iov_len: fourth.len(),
            },
            libc::iovec {
                iov_base: fifth.as_ptr() as *mut libc::c_void,
                iov_len: fifth.len(),
            },
        ];

        // SAFETY: `mmsghdr` is a plain C record and every field consumed by
        // `extents` is initialized below before LocalMemory reads it.
        let mut headers: [Mmsghdr; 2] = unsafe { std::mem::zeroed() };
        headers[0].msg_hdr.msg_iov = first_iovecs.as_ptr() as *mut libc::iovec;
        headers[0].msg_hdr.msg_iovlen = first_iovecs.len();
        headers[0].msg_len = 6;
        headers[1].msg_hdr.msg_iov = second_iovecs.as_ptr() as *mut libc::iovec;
        headers[1].msg_hdr.msg_iovlen = second_iovecs.len();
        headers[1].msg_len = 9;

        let call = Syscall::Sendmmsg(
            syscalls::Sendmmsg::new()
                .with_msgvec(Addr::from_ptr(headers.as_ptr().cast::<Msghdr>()))
                .with_vlen(2),
        );
        let memory = LocalMemory::new();
        let first_message = vec![
            BufferExtent {
                addr: first.as_ptr() as u64,
                len: 4,
            },
            BufferExtent {
                addr: second.as_ptr() as u64,
                len: 2,
            },
        ];
        assert_eq!(extents(&memory, &call, 1).unwrap(), first_message);

        let both_messages = vec![
            BufferExtent {
                addr: first.as_ptr() as u64,
                len: 4,
            },
            BufferExtent {
                addr: second.as_ptr() as u64,
                len: 2,
            },
            BufferExtent {
                addr: fourth.as_ptr() as u64,
                len: 5,
            },
            BufferExtent {
                addr: fifth.as_ptr() as u64,
                len: 4,
            },
        ];
        assert_eq!(extents(&memory, &call, 2).unwrap(), both_messages);
        assert!(extents(&memory, &call, 0).unwrap().is_empty());
        assert!(extents(&memory, &call, -1).unwrap().is_empty());
        assert_eq!(completed_mmsghdr_count(1, 2), 1);
    }

    const WORDS_BASE: usize = 0x10000;

    /// The ptrace backend's reads at the locked Reverie, over one mapping at
    /// `WORDS_BASE` that is write-only unless `readable`. A scalar read of up
    /// to eight bytes is one eight-byte `PTRACE_PEEKDATA` at its address,
    /// which reads any mapped byte and fails `EIO` past the mapping; any other
    /// read is `process_vm_readv`, which fails `EFAULT` without `PROT_READ`.
    struct PeekModel {
        data: Vec<u8>,
        readable: bool,
        peeks: std::sync::Mutex<Vec<usize>>,
    }

    impl PeekModel {
        fn new(data: &[u8], readable: bool) -> Self {
            Self {
                data: data.to_vec(),
                readable,
                peeks: Default::default(),
            }
        }

        fn copy(&self, start: usize, buf: &mut [u8]) -> Result<usize, Errno> {
            let offset = start.checked_sub(WORDS_BASE).ok_or(Errno::EIO)?;
            let end = offset.checked_add(buf.len()).ok_or(Errno::EIO)?;
            buf.copy_from_slice(self.data.get(offset..end).ok_or(Errno::EIO)?);
            Ok(buf.len())
        }

        fn readv(&self, start: usize, buf: &mut [u8]) -> Result<usize, Errno> {
            if !self.readable {
                return Err(Errno::EFAULT);
            }
            self.copy(start, buf).map_err(|_| Errno::EFAULT)
        }
    }

    impl MemoryAccess for PeekModel {
        fn read_vectored(
            &self,
            remote: &[std::io::IoSlice],
            local: &mut [std::io::IoSliceMut],
        ) -> Result<usize, Errno> {
            let ([remote], [local]) = (remote, local) else {
                panic!("one extent per vectored read")
            };
            self.readv(remote.as_ptr() as usize, local)
        }

        fn write_vectored(
            &mut self,
            _local: &[std::io::IoSlice],
            _remote: &mut [std::io::IoSliceMut],
        ) -> Result<usize, Errno> {
            unreachable!("the digest does not write")
        }

        fn read<'a, A>(&self, addr: A, buf: &mut [u8]) -> Result<usize, Errno>
        where
            A: Into<Addr<'a, u8>>,
        {
            let start = addr.into().as_raw();
            if buf.len() > 8 {
                return self.readv(start, buf);
            }
            self.peeks.lock().unwrap().push(start);
            let mut word = [0u8; 8];
            self.copy(start, &mut word)?;
            buf.copy_from_slice(&word[..buf.len()]);
            Ok(buf.len())
        }
    }

    /// Every placement of every extent in a write-only or readable 40-byte
    /// mapping, including flush against either end, is read exactly
    /// (https://github.com/rrnewton/hermit/issues/3823). The word method
    /// reads only aligned words inside the mapping, one per eight-byte slot
    /// the extent touches.
    #[test]
    fn read_written_reads_every_extent_of_a_write_only_mapping() {
        const LEN: usize = 40;
        let data: Vec<u8> = (1..=LEN as u8).collect();
        for len in 1..=LEN {
            for offset in 0..=LEN - len {
                let start = WORDS_BASE + offset;
                for readable in [false, true] {
                    let memory = PeekModel::new(&data, readable);
                    let mut buf = vec![0u8; len];
                    let at = AddrMut::<u8>::from_raw(start).unwrap();
                    super::read_written(&memory, at, &mut buf).unwrap();
                    assert_eq!(buf, data[offset..offset + len], "{readable} {len} {offset}");
                }

                let memory = PeekModel::new(&data, false);
                let mut buf = vec![0u8; len];
                super::read_words(&memory, start, &mut buf).unwrap();
                assert_eq!(buf, data[offset..offset + len], "words {len} {offset}");
                let first = start & !7;
                let expected: Vec<usize> = (first..start + len).step_by(8).collect();
                assert_eq!(*memory.peeks.lock().unwrap(), expected, "{len} {offset}");
            }
        }
    }

    /// An extent that is not all mapped still fails, with the first method's
    /// error: a peek's `EIO` up to eight bytes, `process_vm_readv`'s `EFAULT`
    /// beyond.
    #[test]
    fn read_written_fails_with_the_wide_error_when_no_method_can_read() {
        const LEN: usize = 40;
        let data = [7u8; LEN];
        for readable in [false, true] {
            for len in [1, 4, 8, 9, 16] {
                let memory = PeekModel::new(&data, readable);
                let mut buf = vec![0u8; len];
                let at = AddrMut::<u8>::from_raw(WORDS_BASE + LEN - len + 1).unwrap();
                let expected = if len <= 8 { Errno::EIO } else { Errno::EFAULT };
                assert_eq!(
                    super::read_written(&memory, at, &mut buf),
                    Err(expected),
                    "{readable} {len}"
                );
            }
        }
    }

    /// What the observer read from an extent, and the bytes actually there.
    type ReadAndContents = (Result<(Vec<u8>, usize), super::Error>, Vec<u8>);

    /// Write `bytes` at `offset` into pages protected as `prot`, where the
    /// guest can write them, and read the extent back as the observer does.
    fn read_extent_in(prot: &[i32], offset: usize, bytes: &[u8], records: bool) -> ReadAndContents {
        use reverie::syscalls::MemoryAccess;

        use crate::test_pages::Pages;
        use crate::test_pages::page_size;

        let pages = Pages::new(prot);
        let mut memory = LocalMemory::new();
        let mut at = 0;
        while at < bytes.len() {
            let len = (page_size() - (offset + at) % page_size()).min(bytes.len() - at);
            // A page the guest cannot write keeps its fill.
            let _ = memory.write_exact(pages.address(offset + at), &bytes[at..at + len]);
            at += len;
        }
        let addr = pages.address(offset).as_raw() as u64;
        let read = super::read_extent(&memory, addr, bytes.len() as u64, records);
        let contents = pages.contents();
        (read, contents[offset..offset + bytes.len()].to_vec())
    }

    /// Two `getdents64` records of one-byte names: 24 bytes each, of which
    /// Linux writes the first 21.
    fn two_records() -> Vec<u8> {
        let mut records = Vec::new();
        for (name, off) in [(b'a', 1), (b'b', 2)] {
            let entry = crate::dirents::DirEntry {
                name: vec![name],
                ino: 0x1111_1111_1111_1111,
                off: 0,
                ty: 8,
            };
            DirentFormat::Dirent64.encode(&entry, entry.ino, off, &mut records);
        }
        records
    }

    /// An extent the guest can read is hashed from what it holds. Of
    /// `getdents64` records, only the padding after the last name, which
    /// Linux does not write and which is at most 7 bytes, may be unreadable;
    /// it is hashed as zeros and
    /// reported. Every other byte hashed is what the guest holds. Any other
    /// unreadable byte, or any unreadable byte of another syscall's extent,
    /// is an error, whatever the guest's buffer holds.
    #[test]
    fn only_unwritten_directory_padding_may_be_unread() {
        use crate::test_pages::page_size;

        const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
        let records = two_records();
        assert_eq!(records.len(), 48);

        for flag in [false, true] {
            let (read, held) = read_extent_in(&[RW, RW], page_size() - 45, &records, flag);
            assert_eq!(read.unwrap(), (held, 0), "records {flag}");
        }

        // The last three bytes, padding, in a page the guest cannot access.
        let (read, held) = read_extent_in(&[RW, libc::PROT_NONE], page_size() - 45, &records, true);
        let (bytes, unread) = read.unwrap();
        assert_eq!(unread, 3);
        assert_eq!(bytes[..45], held[..45]);
        assert_eq!(bytes[..45], records[..45]);
        assert_eq!(bytes[45..], [0; 3]);

        // Not records; the last name; a write-only buffer; a write-only page
        // before a readable one. `LocalMemory` reads only with
        // `process_vm_readv`, so no method of `read_written` can read a
        // write-only page here; on ptrace the word read can (see
        // `read_written_reads_every_extent_of_a_write_only_mapping`).
        for (prot, offset, flag) in [
            ([RW, libc::PROT_NONE], page_size() - 45, false),
            ([RW, libc::PROT_NONE], page_size() - 44, true),
            ([libc::PROT_WRITE, libc::PROT_WRITE], 0, true),
            ([libc::PROT_WRITE, RW], page_size() - 24, true),
        ] {
            let (read, _) = read_extent_in(&prot, offset, &records, flag);
            assert!(read.is_err(), "{prot:?} at {offset}, records {flag}");
        }
    }
}
