/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use reverie::Errno;
use reverie::Guest;
use reverie::Stack;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Fallocate;
use reverie::syscalls::Ftruncate;
use reverie::syscalls::Getcwd;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::Getdents;
use reverie::syscalls::Getdents64;
use reverie::syscalls::Ioctl;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Pread64;
use reverie::syscalls::Read;
use reverie::syscalls::ReadAddr;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::Readlink;
use reverie::syscalls::Readlinkat;
use reverie::syscalls::Sendfile;
use reverie::syscalls::Statx;
use reverie::syscalls::Syscall;
use reverie::syscalls::Truncate;
use reverie::syscalls::family::StatFamily;
use reverie::syscalls::family::WriteFamily;
use reverie::syscalls::ioctl;

use super::RecorderWithHost;
use crate::event::FallocateEvent;
use crate::event::FileCloneEvent;
use crate::event::FileCloneImage;
use crate::event::FileExtent;
use crate::event::FtruncateEvent;
use crate::event::ReadEvent;
use crate::event::ReplayFdKind;
use crate::event::SendfileEvent;
use crate::event::StatEvent;
use crate::event::SyscallEvent;
use crate::event::TruncateEvent;
use crate::event::WriteEvent;
use crate::event::deterministic_ioctl_error;
use crate::event::xattr_query_output;
use crate::host::DescriptorAccess;
use crate::host::DescriptorKind;
use crate::host::RecordHost;
use crate::vectored_offset;

/// Why a recording that holds a successful `TIOCLINUX` cannot be replayed.
/// The recording keeps the call's return value (`successful_ioctl_event`),
/// not the byte some subcommands store through the argument.
pub(crate) const TIOCLINUX_SUCCESS_REASON: &str = "TIOCLINUX succeeded on a virtual console; its \
    result depends on its subcommand, and this recording keeps only the value it returned, not \
    the byte some subcommands write through the argument";

/// The recorder's decision on a forwarded ioctl `call` and its `result`: a
/// successful `TIOCLINUX` (which Linux gives only on a virtual console),
/// however its command is spelled (`detcore::linux_ioctl_request`), is
/// recorded as its return value and marks the recording as one replay
/// refuses, with the returned reason; a failure is recorded exactly, and
/// marks nothing; any other request marks nothing.
pub(crate) fn tioclinux_replay_refusal(
    call: Ioctl,
    result: &Result<i64, Errno>,
) -> Option<&'static str> {
    (matches!(
        detcore::linux_ioctl_request(call),
        ioctl::Request::TIOCLINUX(_)
    ) && result.is_ok())
    .then_some(TIOCLINUX_SUCCESS_REASON)
}

/// The event the recorder writes for a successful forwarded ioctl `call` that
/// returned `ret`, other than FICLONE and FICLONERANGE.
///
/// A successful TIOCLINUX, however its command is spelled, is recorded as its
/// return value, decided as its mark is (`tioclinux_replay_refusal`) and
/// before the decoded output, because replay's refusal reads a `Return` event
/// for it and its return value depends on its subcommand. The decoder captures
/// TIOCLINUX's one byte as an output, so deciding after `read_output` would
/// record that byte instead of the return value. FIOCLEX, FIONCLEX and FIONBIO
/// are recorded as their return value. Any other request with a decoded output
/// is recorded as that output, and the rest as their return value.
pub(crate) fn successful_ioctl_event<M: MemoryAccess>(
    call: Ioctl,
    ret: i64,
    memory: &M,
) -> Result<SyscallEvent, Errno> {
    let request = call.request();
    if tioclinux_replay_refusal(call, &Ok(ret)).is_some()
        || matches!(
            request,
            ioctl::Request::FIOCLEX | ioctl::Request::FIONCLEX | ioctl::Request::FIONBIO(_)
        )
    {
        return Ok(SyscallEvent::Return(ret));
    }
    match request.read_output(memory).transpose() {
        Some(output) => output.map(SyscallEvent::Ioctl),
        None => Ok(SyscallEvent::Return(ret)),
    }
}

/// Test-only fault hook, like `HERMIT_TEST_ACCEPT_BRACKET_FAULT`: set to a
/// `u32` n, the first forwarded `TIOCLINUX`'s result becomes `Ok(n)`, the one
/// way a test makes the recorder see a success, which Linux gives only on a
/// virtual console. Runtime-enabled code in the production binary, read from
/// the Hermit process's own environment, never the guest's; unset or
/// malformed, it changes nothing. It names itself in the recording's
/// `replay_refused`, the end-of-record banner and on stderr.
/// An n above `i32::MAX` gives `Ok(i32::MAX)` instead (`tioclinux_result_hook`),
/// and the hook fires at most once per recording (`tioclinux_hook_latch`).
const TIOCLINUX_RESULT_HOOK: &str = "HERMIT_TEST_TIOCLINUX_RESULT";

/// The hook's setting for a thread the recorder starts
/// (`Recorder::init_thread_state`): a recording's root thread reads it once,
/// with `read`, as the recording starts, and every later thread, in any of
/// the recording's processes, takes its creator's (`inherited`). The setting
/// is thus the recording's, read neither at every ioctl nor once per
/// process: a recording that starts after the variable is unset is not armed,
/// whatever an earlier recording in the same process read.
pub(super) fn tioclinux_hook_setting(
    inherited: Option<&Option<String>>,
    read: impl FnOnce() -> Option<String>,
) -> Option<String> {
    inherited.cloned().unwrap_or_else(read)
}

/// The hook's setting in the Hermit process's own environment, never the
/// guest's: `tioclinux_hook_setting`'s `read` as a recording starts.
pub(super) fn read_tioclinux_hook_setting() -> Option<String> {
    tioclinux_hook_setting_in(|name| std::env::var(name).ok())
}

/// The hook's setting in `environment`, asked for the hook's variable at
/// each call, never cached: the process's own environment in
/// `read_tioclinux_hook_setting`, an injected one in the tests, which so
/// never change the process's environment.
fn tioclinux_hook_setting_in(environment: impl FnOnce(&str) -> Option<String>) -> Option<String> {
    environment(TIOCLINUX_RESULT_HOOK)
}

/// The hook's latch for a thread the recorder starts
/// (`Recorder::init_thread_state`): a recording's root thread starts a new
/// one, unfired, and every later thread, in any of the recording's
/// processes, shares its creator's (`inherited`). The hook thus fires at most
/// once per recording, and a later recording in the same process fires its
/// own.
pub(super) fn tioclinux_hook_latch(inherited: Option<&Arc<AtomicBool>>) -> Arc<AtomicBool> {
    inherited.cloned().unwrap_or_default()
}

/// `raw`, the forwarded `call`'s result, through the hook set to `setting`:
/// `Ok(n)` and the note naming the hook, n and Linux's answer, when `setting`
/// is a `u32` n, `call` is a `TIOCLINUX` however spelled, and `fired` was
/// unset (which this sets); otherwise `raw`, with `fired` untouched.
/// An n above `i32::MAX` becomes `Ok(i32::MAX)`, and the note says it was
/// clamped: ioctl(2) returns an `int`, and a larger value would reach the
/// guest's libc as a negative `int` with errno unchanged (`u32::MAX` as -1,
/// 2147483648 as `INT_MIN`).
fn tioclinux_result_hook(
    call: Ioctl,
    raw: Result<i64, Errno>,
    setting: Option<&str>,
    fired: &AtomicBool,
) -> (Result<i64, Errno>, Option<String>) {
    let Some(value) = setting.and_then(|setting| setting.parse::<u32>().ok()) else {
        return (raw, None);
    };
    let tioclinux = matches!(
        detcore::linux_ioctl_request(call),
        ioctl::Request::TIOCLINUX(_)
    );
    if !tioclinux || fired.swap(true, Ordering::SeqCst) {
        return (raw, None);
    }
    let linux = raw.map_or_else(|errno| format!("{errno:?}"), |ret| ret.to_string());
    let (result, clamped) = match i32::try_from(value) {
        Ok(result) => (result, String::new()),
        Err(_) => (i32::MAX, format!(", clamped to {}", i32::MAX)),
    };
    let note = format!(
        "TIOCLINUX's result was replaced by the test hook {TIOCLINUX_RESULT_HOOK}={value}{clamped} \
         (Linux returned {linux}); this recording does not reflect Linux"
    );
    (Ok(i64::from(result)), Some(note))
}

/// Read the first `length` output bytes of a vectored read from the guest's
/// `iovec` array, flattened in read order. `length` is the syscall return value,
/// which may be smaller than the total iovec capacity (a short read), so we stop
/// once `length` bytes have been collected.
fn read_iovec_output<M: MemoryAccess>(
    memory: &M,
    iov_addr: Option<usize>,
    iovcnt: usize,
    length: usize,
) -> Result<Vec<u8>, Errno> {
    let mut buf = vec![0u8; length];
    if length == 0 {
        return Ok(buf);
    }
    let addr = iov_addr
        .and_then(Addr::<libc::iovec>::from_raw)
        .ok_or(Errno::EFAULT)?;
    let mut iovecs = vec![
        libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        };
        iovcnt
    ];
    // SAFETY: `iovec` holds only a raw pointer and a usize, so every bit pattern is a valid value.
    // TODO(zerocopy-mirror): use a derived zerocopy mirror instead.
    unsafe { memory.read_values_unchecked(addr, &mut iovecs) }?;

    let mut filled = 0;
    for iovec in iovecs {
        if filled == length {
            break;
        }
        let take = (length - filled).min(iovec.iov_len);
        if take == 0 {
            continue;
        }
        let src = Addr::<u8>::from_raw(iovec.iov_base as usize).ok_or(Errno::EFAULT)?;
        memory.read_exact(src, &mut buf[filled..filled + take])?;
        filled += take;
    }
    Ok(buf)
}

fn consumed_sigpipe_count(is_signalfd: bool, bytes: &[u8]) -> u64 {
    if !is_signalfd {
        return 0;
    }

    let (records, _) = bytes.as_chunks::<{ std::mem::size_of::<libc::signalfd_siginfo>() }>();
    records
        .iter()
        .filter(|info| {
            u32::from_ne_bytes(info[..std::mem::size_of::<u32>()].try_into().unwrap())
                == libc::SIGPIPE as u32
        })
        .count()
        .try_into()
        .expect("SIGPIPE signalfd record count overflow")
}

/// Where a write puts its bytes in a regular file.
#[derive(Clone, Copy, Debug)]
enum WritePlacement {
    /// At the descriptor's position, which the write advances: write, writev,
    /// and sendfile's output.
    Position,
    /// At an explicit offset, leaving the position: pwrite64 and pwritev.
    Explicit(i64),
    /// pwritev2: at an explicit offset unless it is -1, with its flags.
    Pwritev2 { offset: i64, flags: libc::c_int },
}

impl WritePlacement {
    fn of(syscall: WriteFamily) -> Self {
        match syscall {
            WriteFamily::Write(_) | WriteFamily::Writev(_) => Self::Position,
            WriteFamily::Pwrite64(call) => Self::Explicit(call.offset()),
            WriteFamily::Pwritev(call) => {
                Self::Explicit(vectored_offset(call.pos_l(), call.pos_h()))
            }
            WriteFamily::Pwritev2(call) => Self::Pwritev2 {
                offset: vectored_offset(call.pos_l(), call.pos_h()),
                flags: call.flags(),
            },
        }
    }
}

/// One write-like result with the descriptor classification that
/// accompanies it into its recorded `WriteEvent`.
struct ClassifiedWrite {
    result: Result<i64, Errno>,
    metadata: Option<reverie::DescriptorMetadata>,
}

fn write_advances_output_offset(placement: WritePlacement) -> bool {
    match placement {
        WritePlacement::Position => true,
        WritePlacement::Pwritev2 { offset, .. } => offset == -1,
        WritePlacement::Explicit(_) => false,
    }
}

/// The one required descriptor classification for a successful
/// recorded `fallocate`: both a failed fact read and unavailable
/// facts refuse the recording by name, so no apparently valid
/// unclassified extent event can be emitted.
fn required_fallocate_metadata(
    metadata: std::io::Result<Option<reverie::DescriptorMetadata>>,
) -> reverie::DescriptorMetadata {
    match metadata {
        Ok(Some(metadata)) => metadata,
        Ok(None) => panic!(
            "could not classify the recorded fallocate target without \
             changing its meaning: descriptor facts unavailable"
        ),
        Err(error) => panic!(
            "could not classify the recorded fallocate target without \
             changing its meaning: descriptor facts failed: {error}"
        ),
    }
}

fn uses_append_offset(status_flags: libc::c_int, write_flags: libc::c_int) -> bool {
    write_flags & libc::RWF_APPEND != 0
        || (status_flags & libc::O_APPEND != 0 && write_flags & libc::RWF_NOAPPEND == 0)
}

#[cfg(test)]
fn shares_open_file_description(left: libc::c_int, right: libc::c_int) -> bool {
    match crate::host::PtraceHost::same_open_file_description(left, right) {
        Ok(shared) => shared,
        Err(error) => {
            tracing::debug!(
                %error,
                left,
                right,
                "could not compare captured open-file descriptions"
            );
            false
        }
    }
}

fn output_file_offset<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    fd: libc::c_int,
    placement: WritePlacement,
    metadata: &reverie::DescriptorMetadata,
    count: i64,
) -> Option<i64> {
    if !metadata.is_file() {
        return None;
    }

    let fdinfo = H::fdinfo_text_at(access, fd).ok().flatten()?;
    let position = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("pos:\t"))
        .and_then(|value| value.parse::<i64>().ok())?;
    let status_flags = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("flags:\t"))
        .and_then(|value| i32::from_str_radix(value, 8).ok())
        .unwrap_or_default();
    let write_flags = match placement {
        WritePlacement::Pwritev2 { flags, .. } => flags,
        _ => 0,
    };
    if uses_append_offset(status_flags, write_flags) {
        return i64::try_from(metadata.len).ok()?.checked_sub(count);
    }

    match placement {
        WritePlacement::Explicit(offset) => Some(offset),
        WritePlacement::Pwritev2 { offset, .. } => (offset != -1)
            .then_some(offset)
            .or_else(|| position.checked_sub(count)),
        WritePlacement::Position => position.checked_sub(count),
    }
}

/// Whether a user access can read and write `address`, by the mapping of a
/// `/proc/<pid>/maps` listing that holds it: `(readable, writable)`, where on
/// x86 a writable mapping is also readable. `None` if no mapping holds it.
fn mapping_permissions(maps: &str, address: usize) -> Option<(bool, bool)> {
    maps.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (range, perms) = (fields.next()?, fields.next()?.as_bytes());
        let (start, end) = range.split_once('-')?;
        let (start, end) = (
            usize::from_str_radix(start, 16).ok()?,
            usize::from_str_radix(end, 16).ok()?,
        );
        let writable = perms.get(1) == Some(&b'w');
        (start..end)
            .contains(&address)
            .then_some((perms.first() == Some(&b'r') || writable, writable))
    })
}

/// The file-size limits (RLIMIT_FSIZE, soft) of the guest process `pid` and
/// of the recorder, in that order, `None` meaning unlimited; `None` overall
/// if either cannot be read.
fn file_size_limits(pid: reverie::Pid) -> Option<(Option<u64>, Option<u64>)> {
    let mut own = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `own` is a valid rlimit for getrlimit to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut own) } != 0 {
        return None;
    }
    let recorder = (own.rlim_cur != libc::RLIM_INFINITY).then_some(own.rlim_cur);
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", pid.as_raw())).ok()?;
    let guest = limits.lines().find_map(|line| {
        match line
            .strip_prefix("Max file size")?
            .split_whitespace()
            .next()?
        {
            "unlimited" => Some(None),
            limit => limit.parse::<u64>().ok().map(Some),
        }
    })?;
    Some((guest, recorder))
}

/// Whether a write ending at byte `end` stays within both the guest process
/// `pid`'s file-size limit and the recorder's, so that neither process can
/// reach EFBIG or SIGXFSZ and a write the recorder makes for the guest has the
/// guest's outcome.
fn within_file_size_limits(pid: reverie::Pid, end: u64) -> bool {
    file_size_limits(pid).is_some_and(|(guest, recorder)| {
        guest.is_none_or(|limit| end <= limit) && recorder.is_none_or(|limit| end <= limit)
    })
}

/// What `kcmp(KCMP_FILE)` says of a call's input and output descriptors.
#[derive(Debug, PartialEq, Eq)]
enum Descriptions {
    /// Two open file descriptions (kcmp orders them: 1 or 2).
    Distinct,
    /// One open file description (kcmp: 0).
    Shared,
    /// kcmp failed (-1: a kernel without it, or no access) and the two name
    /// one file, so either may be true and neither may be assumed.
    Unknown,
}

impl Descriptions {
    /// From kcmp's answer `order` and, for when kcmp fails, whether the two
    /// descriptors name the same file (`same_file`, by device and inode;
    /// `None` if that could not be read): two files are two descriptions.
    fn of(order: libc::c_long, same_file: Option<bool>) -> Self {
        match (order, same_file) {
            (0, _) => Self::Shared,
            (1 | 2, _) | (_, Some(false)) => Self::Distinct,
            _ => Self::Unknown,
        }
    }
}

/// Whether a copy of at most `count` bytes, written at the position of the
/// file `output` describes, ends within both file-size limits
/// (`within_file_size_limits`). `count` is the only bound: with input and
/// output one file, Linux reads back what the copy has just written and goes
/// on until `count` is used up, past the file's old end.
fn recorder_copy_fits(
    pid: reverie::Pid,
    output: &std::os::fd::OwnedFd,
    count: usize,
) -> Option<bool> {
    // SAFETY: `output` owns its descriptor; SEEK_CUR by 0 only reads the
    // position, where the copy writes.
    let at = u64::try_from(unsafe { libc::lseek(output.as_raw_fd(), 0, libc::SEEK_CUR) }).ok()?;
    Some(within_file_size_limits(pid, at.checked_add(count as u64)?))
}

/// `sendfile(output, input, &position, count)` made by the recorder on its
/// duplicates of the guest's two descriptors, so on the guest's own open file
/// descriptions, shared or not: the kernel makes the guest's copy. SIGXFSZ is
/// blocked on this thread for the call; whether the kernel raised one (at the
/// recorder's file-size limit) is returned beside the result, and the signal
/// is consumed.
fn recorder_sendfile(
    output: &std::os::fd::OwnedFd,
    input: &std::os::fd::OwnedFd,
    mut position: libc::loff_t,
    count: usize,
) -> (Result<i64, Errno>, bool) {
    // SAFETY: sigset operations on locals; pthread_sigmask changes only this
    // thread's mask, restored below; sendfile reads and updates `position`;
    // sigtimedwait with a zero timeout only takes a pending SIGXFSZ.
    unsafe {
        let mut xfsz: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut xfsz);
        libc::sigaddset(&mut xfsz, libc::SIGXFSZ);
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &xfsz, &mut previous);
        let copied = libc::sendfile(output.as_raw_fd(), input.as_raw_fd(), &mut position, count);
        let result = if copied < 0 {
            Err(Errno::last())
        } else {
            Ok(copied as i64)
        };
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let raised = libc::sigtimedwait(&xfsz, std::ptr::null_mut(), &now) == libc::SIGXFSZ;
        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        (result, raised)
    }
}

/// Runs `syscall`, whose offset argument holds `position` but is read-only,
/// so that it copies from `position` as Linux does without writing through
/// that argument.
///
/// - Two open file descriptions (`Descriptions::Distinct`): the input's
///   position is moved to `position` through the recorder's own descriptor,
///   the call runs with no offset argument, and the position is put back, so
///   the input's position is unchanged, as the offset form leaves it. The
///   guest makes the call; no guest memory is needed.
/// - A regular-file output otherwise (one description, or kcmp could not
///   tell): the recorder makes the call itself on duplicates of both
///   descriptors (`recorder_sendfile`), when the copy cannot reach either
///   file-size limit (`recorder_copy_fits`). SIGPIPE cannot arise for a
///   regular file.
/// - Otherwise: the offset goes in a scratch slot below the guest's stack and
///   the guest makes the call itself, meeting its own file-size limit.
///
/// With no room below the stack for that slot, a regular-file output is
/// copied by the recorder when its file-size limit is the guest's
/// (`copy_under_the_guests_limit`); anything else fails with EFAULT, as
/// Linux's call does, but without the copy Linux would have made.
async fn copy_at_offset<H: RecordHost, G: Guest<RecorderWithHost<H>>>(
    init: &H::InitStorage,
    guest: &mut G,
    pid: reverie::Pid,
    task: reverie::Pid,
    syscall: Sendfile,
    position: libc::loff_t,
) -> Result<Result<i64, Errno>, Errno> {
    let (descriptions, input, output_file) = {
        let access = DescriptorAccess::guest_bound(init, &mut *guest, task);
        let order = match H::guest_fds_share_description(&access, syscall.in_fd(), syscall.out_fd())
        {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(_) => -1,
        };
        let input_file = H::fd_metadata(&access, syscall.in_fd()).ok().flatten();
        let output_file = H::fd_metadata(&access, syscall.out_fd()).ok().flatten();
        let same_file = input_file
            .as_ref()
            .zip(output_file.as_ref())
            .map(|(input, output)| (input.device, input.inode) == (output.device, output.inode));
        let descriptions = Descriptions::of(order, same_file);
        let input = H::duplicate_guest_thread_fd(&access, pid, task, syscall.in_fd()).ok();
        (descriptions, input, output_file)
    };
    if descriptions == Descriptions::Distinct
        && let Some(input) = &input
    {
        // SAFETY: `input` owns its descriptor; these only move the shared
        // position, which is put back below.
        let saved = unsafe { libc::lseek(input.as_raw_fd(), 0, libc::SEEK_CUR) };
        if saved >= 0 && unsafe { libc::lseek(input.as_raw_fd(), position, libc::SEEK_SET) } >= 0 {
            let result = guest
                .inject(Syscall::Sendfile(syscall.with_offset(None)))
                .await;
            // SAFETY: as above.
            unsafe { libc::lseek(input.as_raw_fd(), saved, libc::SEEK_SET) };
            return Ok(result);
        }
    }
    // The recorder's own call needs both descriptors and a regular-file
    // output: the call runs in the recorder's process, where SIGPIPE cannot
    // arise for a regular file and the file-size limit is the recorder's.
    let pair = input
        .filter(|_| output_file.as_ref().is_some_and(|output| output.is_file()))
        .zip(
            H::duplicate_guest_thread_fd(
                &DescriptorAccess::guest_bound(init, &mut *guest, task),
                pid,
                task,
                syscall.out_fd(),
            )
            .ok(),
        );
    if let Some((input, output)) = &pair
        && recorder_copy_fits(pid, output, syscall.count()).unwrap_or(false)
    {
        return Ok(recorder_sendfile(output, input, position, syscall.count()).0);
    }
    let mut stack = guest.stack().await;
    let scratch = stack.reserve::<libc::loff_t>();
    let placed = stack.commit().and_then(|guard| {
        guest
            .memory()
            .write_value(scratch, &position)
            .map(|()| guard)
    });
    match (placed, pair) {
        (Ok(_guard), _) => Ok(guest
            .inject(Syscall::Sendfile(syscall.with_offset(Some(scratch))))
            .await),
        (Err(_), Some((input, output))) => {
            copy_under_the_guests_limit(guest, pid, syscall, &input, &output, position).await
        }
        // Linux would copy and then return EFAULT; this copy cannot be made,
        // so the call returns EFAULT without it (a disclosed difference).
        (Err(_), None) => Err(Errno::EFAULT),
    }
}

/// For a regular-file output whose copy could reach a file-size limit, on a
/// stack with no room for a scratch offset: what Linux does, without guest
/// memory, when the recorder's file-size limit is the guest's. The recorder
/// makes the whole call on its duplicates (`recorder_sendfile`): the kernel
/// validates it as it would the guest's, and copies up to the shared limit.
/// If its next write met the limit, the kernel raised SIGXFSZ in the recorder
/// instead of the guest; the recorder then has the guest write one byte at
/// the limit (pwrite64, whose buffer is never read), so the kernel raises the
/// guest's own SIGXFSZ, with the native signal information, and refuses the
/// write (EFBIG). Different limits cannot be copied this way: EFAULT without
/// the copy.
async fn copy_under_the_guests_limit<H: RecordHost, G: Guest<RecorderWithHost<H>>>(
    guest: &mut G,
    pid: reverie::Pid,
    syscall: Sendfile,
    input: &std::os::fd::OwnedFd,
    output: &std::os::fd::OwnedFd,
    position: libc::loff_t,
) -> Result<Result<i64, Errno>, Errno> {
    let (guest_limit, recorder_limit) = file_size_limits(pid).ok_or(Errno::EFAULT)?;
    if guest_limit != recorder_limit {
        return Err(Errno::EFAULT);
    }
    let (result, raised) = recorder_sendfile(output, input, position, syscall.count());
    if raised && let Some(limit) = guest_limit.and_then(|limit| libc::off_t::try_from(limit).ok()) {
        let buffer = syscall
            .offset()
            .and_then(|offset| reverie::syscalls::Addr::from_raw(offset.as_raw()));
        // The write's own result (EFBIG) is not the guest's; its signal is.
        let _ = guest
            .inject(Syscall::Pwrite64(
                reverie::syscalls::Pwrite64::new()
                    .with_fd(syscall.out_fd())
                    .with_buf(buffer)
                    .with_len(1)
                    .with_offset(limit),
            ))
            .await;
    }
    Ok(result)
}

/// Where in the input `handle_sendfile` reads back the bytes a copy wrote.
enum SendfileStart {
    /// At the offset the write side records for the output, which is the
    /// same file as the input, so the copy may have overwritten its input.
    Output,
    /// At this offset, if the guest's offset argument was readable (when it
    /// was not, the kernel fails the copy with EFAULT).
    Input(Option<i64>),
}

/// The input descriptor `handle_sendfile` reads the copied bytes back from,
/// and where, decided before the copy. Linux requires the input to be
/// readable, while the output may be write-only (`cp`, Python's
/// `shutil.copyfile`), so the bytes are always read through the input. When
/// the output is the same file, the copy may have overwritten its own input
/// (overlapping ranges), so they are read where they landed, at the output's
/// write offset; any other output cannot have changed the input, so they are
/// read where the copy began.
///
/// `None` when either descriptor is not open in task `task`'s table, so the
/// kernel fails the copy with EBADF. An input without a position, which
/// cannot be read back, is refused with EINVAL; Linux 7.1 refuses pipe, socket
/// and procfs inputs itself, and Detcore refuses any input it does not type as
/// a regular file or memfd (ENOSYS), so this is for a kernel that accepts one.
/// Callers handle either error by falling back to read and write, which record
/// their bytes. `offset` is the guest's offset argument, if it passed one,
/// with the value it held if readable.
fn sendfile_source<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    pid: reverie::Pid,
    task: reverie::Pid,
    syscall: Sendfile,
    offset: Option<Option<i64>>,
) -> Result<Option<(std::fs::File, SendfileStart)>, Errno> {
    let metadata = |fd: libc::c_int| H::fd_metadata(access, fd).ok().flatten();
    let (Some(input), Some(output)) = (metadata(syscall.in_fd()), metadata(syscall.out_fd()))
    else {
        return Ok(None);
    };
    let same_file = output.is_file()
        && input.is_file()
        && (input.device, input.inode) == (output.device, output.inode);
    let file = H::duplicate_guest_thread_fd(access, pid, task, syscall.in_fd())
        .map(std::fs::File::from)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::EBADF) => Errno::EBADF,
            _ => Errno::EINVAL,
        })?;
    let start = match (same_file, offset) {
        (true, _) => SendfileStart::Output,
        (false, Some(offset)) => SendfileStart::Input(offset),
        (false, None) => {
            // SAFETY: `file` owns its descriptor; SEEK_CUR by 0 only reads
            // the shared position.
            let position = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_CUR) };
            if position < 0 {
                return Err(Errno::EINVAL);
            }
            SendfileStart::Input(Some(position))
        }
    };
    Ok(Some((file, start)))
}

const MAX_CLONE_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CLONE_SIDECAR_BYTES: u64 = 1024 * 1024 * 1024;
const CLONE_COPY_CHUNK_BYTES: usize = 1024 * 1024;

fn read_dense_clone_snapshot(
    file: &std::fs::File,
    source_offset: u64,
    length: u64,
) -> std::io::Result<FileCloneImage> {
    if length > MAX_CLONE_SNAPSHOT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("clone snapshot is {length} bytes; limit is {MAX_CLONE_SNAPSHOT_BYTES}"),
        ));
    }
    let mut bytes = vec![0; length as usize];
    file.read_exact_at(&mut bytes, source_offset)?;
    Ok(FileCloneImage::Extents(
        (!bytes.is_empty())
            .then_some(FileExtent { offset: 0, bytes })
            .into_iter()
            .collect(),
    ))
}

fn clone_snapshot(
    file: &std::fs::File,
    source_offset: u64,
    length: u64,
) -> std::io::Result<FileCloneImage> {
    let mut extents = Vec::new();
    let mut total = 0u64;
    let mut cursor = source_offset;
    let end = source_offset.checked_add(length).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "clone source range overflow",
        )
    })?;

    while cursor < end {
        // SAFETY: file is an owned descriptor and cursor fits off_t on x86_64.
        let data = unsafe {
            libc::lseek(
                file.as_raw_fd(),
                cursor.try_into().unwrap(),
                libc::SEEK_DATA,
            )
        };
        if data == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            if error.raw_os_error() == Some(libc::EINVAL) {
                return read_dense_clone_snapshot(file, source_offset, length);
            }
            return Err(error);
        }
        // SAFETY: file is an owned descriptor and data was returned by lseek.
        let hole = unsafe { libc::lseek(file.as_raw_fd(), data, libc::SEEK_HOLE) };
        if hole == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENXIO) {
                return Err(error);
            }
        }
        let data = data as u64;
        let hole = if hole == -1 {
            end
        } else {
            (hole as u64).min(end)
        };
        if data >= end {
            break;
        }
        let extent_length = hole.saturating_sub(data);
        total = total.checked_add(extent_length).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "clone snapshot size overflow",
            )
        })?;
        if total > MAX_CLONE_SNAPSHOT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!(
                    "clone data extents total {total} bytes; limit is {MAX_CLONE_SNAPSHOT_BYTES}"
                ),
            ));
        }
        let mut bytes = vec![0; extent_length as usize];
        file.read_exact_at(&mut bytes, data)?;
        extents.push(FileExtent {
            offset: data - source_offset,
            bytes,
        });
        cursor = hole;
    }

    Ok(FileCloneImage::Extents(extents))
}

fn spool_clone_snapshot(
    source: &std::fs::File,
    source_offset: u64,
    length: u64,
    data: &std::path::Path,
) -> std::io::Result<FileCloneImage> {
    let directory = data.join("clone");
    std::fs::create_dir_all(&directory)?;

    let sidecar = tempfile::Builder::new()
        .prefix("image-")
        .tempfile_in(&directory)?;
    sidecar.as_file().set_len(length)?;

    let mut total = 0u64;
    let mut cursor = source_offset;
    let end = source_offset.checked_add(length).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "clone source range overflow",
        )
    })?;
    let mut buffer = vec![0; CLONE_COPY_CHUNK_BYTES];
    while cursor < end {
        // SAFETY: source is owned and cursor fits off_t on x86_64.
        let data_offset = unsafe {
            libc::lseek(
                source.as_raw_fd(),
                cursor.try_into().unwrap(),
                libc::SEEK_DATA,
            )
        };
        let (data_offset, hole) = if data_offset == -1 {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENXIO) => break,
                Some(libc::EINVAL) => (source_offset, end),
                _ => return Err(error),
            }
        } else {
            // SAFETY: source is owned and data_offset came from lseek.
            let hole = unsafe { libc::lseek(source.as_raw_fd(), data_offset, libc::SEEK_HOLE) };
            if hole == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ENXIO) {
                    return Err(error);
                }
            }
            (
                data_offset as u64,
                if hole == -1 {
                    end
                } else {
                    (hole as u64).min(end)
                },
            )
        };
        let extent_length = hole.saturating_sub(data_offset);
        if data_offset >= end {
            break;
        }
        total = total.checked_add(extent_length).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "clone sidecar size overflow",
            )
        })?;
        if total > MAX_CLONE_SIDECAR_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!(
                    "clone sidecar data exceeds {MAX_CLONE_SIDECAR_BYTES} byte recording quota"
                ),
            ));
        }

        let mut offset = data_offset;
        while offset < hole {
            let count = usize::try_from((hole - offset).min(buffer.len() as u64)).unwrap();
            source.read_exact_at(&mut buffer[..count], offset)?;
            sidecar
                .as_file()
                .write_all_at(&buffer[..count], offset - source_offset)?;
            offset += count as u64;
        }
        cursor = hole;
    }
    sidecar.as_file().sync_data()?;
    let (_, path) = sidecar.keep().map_err(|error| error.error)?;
    let relative = path.strip_prefix(data).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("clone sidecar escaped recording directory: {error}"),
        )
    })?;

    Ok(FileCloneImage::Sidecar(
        relative.to_string_lossy().into_owned(),
    ))
}

fn capture_clone_snapshot(
    source: &std::fs::File,
    source_offset: u64,
    length: u64,
    data: &std::path::Path,
) -> std::io::Result<FileCloneImage> {
    let inline_error = match clone_snapshot(source, source_offset, length) {
        Ok(snapshot) => return Ok(snapshot),
        Err(error) => error,
    };

    tracing::warn!(
        error = %inline_error,
        "inline clone snapshot unavailable; spooling sparse replay sidecar"
    );
    spool_clone_snapshot(source, source_offset, length, data)
}

fn private_clone_snapshot<H: RecordHost, G>(
    access: &DescriptorAccess<'_, H, G>,
    pid: reverie::Pid,
    destination_fd: libc::c_int,
    source: &std::fs::File,
    source_offset: u64,
    length: u64,
) -> std::io::Result<std::fs::File> {
    let destination = H::fd_link(access, destination_fd)?;
    let relative = destination.strip_prefix("/").map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("clone destination is not an absolute path: {destination:?}"),
        )
    })?;
    let parent = relative.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("clone destination has no parent: {destination:?}"),
        )
    })?;
    let parent = std::path::PathBuf::from(format!("/proc/{}/root", pid.as_raw())).join(parent);
    let private = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_TMPFILE | libc::O_CLOEXEC)
        .mode(0o600)
        .open(&parent)?;

    if length == 0 {
        return Ok(private);
    }
    let range = libc::file_clone_range {
        src_fd: source.as_raw_fd() as i64,
        src_offset: source_offset,
        src_length: length,
        dest_offset: 0,
    };
    // SAFETY: private and source are valid regular-file descriptors, and range
    // points to an initialized file_clone_range for the duration of ioctl.
    let result = unsafe {
        libc::ioctl(
            private.as_raw_fd(),
            libc::FICLONERANGE,
            std::ptr::addr_of!(range),
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(private)
}

impl<H: RecordHost> RecorderWithHost<H> {
    /// Records the vectored read family (`readv`/`preadv`/`preadv2`). Writes only
    /// need their return count (see `handle_write_family`), but vectored reads
    /// scatter output across guest `iovec` buffers, so we capture the exact
    /// returned bytes flattened in read order.
    pub(super) async fn handle_readv_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        iov_addr: Option<usize>,
        iovcnt: usize,
        fd: libc::c_int,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        let event = match result {
            Ok(length) => {
                match read_iovec_output(&guest.memory(), iov_addr, iovcnt, length as usize) {
                    Ok(bytes) => {
                        let pid = guest.pid();
                        let kind = H::classify_fd(
                            &mut DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                            fd,
                        )
                        .await;
                        Ok(SyscallEvent::ReadvV2(ReadEvent {
                            consumed_sigpipe_count: consumed_sigpipe_count(
                                kind == DescriptorKind::Signalfd,
                                &bytes,
                            ),
                            replay_fd_kind: match kind {
                                DescriptorKind::Eventfd => ReplayFdKind::Eventfd,
                                DescriptorKind::RegularFile => ReplayFdKind::RegularFile,
                                DescriptorKind::Signalfd | DescriptorKind::Other => {
                                    ReplayFdKind::None
                                }
                            },
                            bytes,
                        }))
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        self.record_event(guest, event);

        result
    }

    pub(super) async fn handle_read<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Read,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        let event = match result {
            Ok(length) => {
                let mut buf = vec![0; length as usize];
                // A read that transfers nothing never touches the buffer,
                // which may then be NULL.
                let copied = if buf.is_empty() {
                    Ok(())
                } else {
                    syscall
                        .buf()
                        .ok_or(Errno::EFAULT)
                        .and_then(|addr| guest.memory().read_exact(addr, &mut buf))
                };
                match copied {
                    Ok(()) => {
                        let pid = guest.pid();
                        let kind = H::classify_fd(
                            &mut DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                            syscall.fd(),
                        )
                        .await;
                        Ok(SyscallEvent::ReadV2(ReadEvent {
                            consumed_sigpipe_count: consumed_sigpipe_count(
                                kind == DescriptorKind::Signalfd,
                                &buf,
                            ),
                            bytes: buf,
                            replay_fd_kind: match kind {
                                DescriptorKind::Eventfd => ReplayFdKind::Eventfd,
                                DescriptorKind::RegularFile => ReplayFdKind::RegularFile,
                                DescriptorKind::Signalfd | DescriptorKind::Other => {
                                    ReplayFdKind::None
                                }
                            },
                        }))
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        self.record_event(guest, event);

        result
    }

    pub(super) async fn handle_pread64<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Pread64,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                // A read that transfers nothing never touches the buffer,
                // which may then be NULL.
                if !buf.is_empty() {
                    let addr = syscall.buf().ok_or(Errno::EFAULT)?;
                    guest.memory().read_exact(addr, &mut buf)?;
                }
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }

    pub(super) async fn handle_write_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: WriteFamily,
    ) -> Result<i64, Errno> {
        let result = guest.inject(Syscall::from(syscall)).await;
        let pid = guest.pid();
        let event = self
            .write_event(
                guest,
                pid,
                pid,
                syscall.fd(),
                WritePlacement::of(syscall),
                result,
            )
            .await;
        self.record_event(guest, Ok(SyscallEvent::WriteV2(event)));

        result
    }

    /// Runs `sendfile` and records what it copied, where its input stopped
    /// and its output side, so replay applies the copy rather than running it
    /// against its own descriptors, which for an input the guest did not create
    /// are not that file (https://github.com/rrnewton/hermit/issues/4416).
    ///
    /// The copied bytes are read back through the input after the copy (see
    /// `sendfile_source`). Whether that read is possible is decided before the
    /// copy runs; a copy that cannot be recorded is refused rather than run.
    pub(super) async fn handle_sendfile<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Sendfile,
    ) -> Result<i64, Errno> {
        let pid = guest.pid();
        let task = guest.tid();
        // The offset argument as Linux sees it: the recorder reads guest
        // memory with debugger rights, which also reach a page the guest
        // cannot read, so the mappings decide. `Some(None)` is an argument
        // Linux cannot read: it fails the call with EFAULT before copying.
        let permissions = syscall.offset().map(|address| {
            let start = address.as_raw();
            let end = start.saturating_add(std::mem::size_of::<libc::loff_t>() - 1);
            std::fs::read_to_string(format!("/proc/{}/maps", pid.as_raw()))
                .ok()
                .and_then(|maps| {
                    let (start, end) = (
                        mapping_permissions(&maps, start)?,
                        mapping_permissions(&maps, end)?,
                    );
                    Some((start.0 && end.0, start.1 && end.1))
                })
                .unwrap_or((false, false))
        });
        let offset = syscall.offset().map(|offset| {
            permissions
                .is_some_and(|(readable, _)| readable)
                .then(|| guest.memory().read_value(offset).ok())
                .flatten()
        });
        // Linux reads the offset argument, copies, then writes the final
        // offset back through the guest's pointer and returns EFAULT if it
        // cannot, whatever the copy returned. A readable but read-only
        // argument therefore gets a real copy and EFAULT. Writing the final
        // offset is the one step a recording cannot replay through that
        // pointer, so the copy is run another way (`copy_at_offset`), its
        // effects are recorded as usual, and the guest gets the EFAULT Linux
        // gives.
        let offset_fault =
            matches!(offset, Some(Some(_))) && permissions.is_some_and(|(_, writable)| !writable);
        let source = match sendfile_source::<H, G>(
            &DescriptorAccess::guest_bound(&self.init, &mut *guest, task),
            pid,
            task,
            syscall,
            offset,
        ) {
            Ok(source) => source,
            Err(error) => {
                self.record_event(guest, Err(error));
                return Err(error);
            }
        };
        let result = match (offset_fault, offset.flatten()) {
            (true, Some(position)) => {
                match copy_at_offset(&self.init, guest, pid, task, syscall, position).await {
                    Ok(result) => result,
                    Err(error) => {
                        self.record_event(guest, Err(error));
                        return Err(error);
                    }
                }
            }
            _ => guest.inject(Syscall::Sendfile(syscall)).await,
        };
        let write = self
            .write_event(
                guest,
                pid,
                task,
                syscall.out_fd(),
                WritePlacement::Position,
                result,
            )
            .await;
        let bytes = match (result, source) {
            (Ok(count), Some((file, start))) if count > 0 => {
                let start = match start {
                    SendfileStart::Output => write.replay_file_offset.or(write.output_offset),
                    SendfileStart::Input(start) => start,
                };
                let mut bytes = vec![0; count as usize];
                match start.and_then(|start| u64::try_from(start).ok()) {
                    Some(start) => file
                        .read_exact_at(&mut bytes, start)
                        .map(|()| bytes)
                        .map_err(|_| Errno::EIO),
                    None => Err(Errno::EIO),
                }
            }
            (Ok(count), None) if count > 0 => Err(Errno::EIO),
            _ => Ok(Vec::new()),
        };
        // A copy that cannot be read back cannot be replayed; the guest sees
        // the error replay will return. Only a file changed from outside the
        // guest between the copy and the read gets here.
        if let Err(error) = bytes {
            self.record_event(guest, Err(error));
            return Err(error);
        }
        let offset_after = match (result, syscall.offset()) {
            (Ok(_), Some(offset)) if !offset_fault => guest.memory().read_value(offset).ok(),
            _ => None,
        };
        self.record_event(
            guest,
            bytes.map(|bytes| {
                SyscallEvent::Sendfile(SendfileEvent {
                    bytes,
                    offset_after,
                    write,
                    offset_fault,
                })
            }),
        );

        if offset_fault {
            Err(Errno::EFAULT)
        } else {
            result
        }
    }

    /// The output side of a write of `result` bytes to `fd` in the table of
    /// task `task` of process `pid`, placed as `placement`: the captured
    /// output it reaches, the regular-file offset replay writes at, and the
    /// SIGPIPE the kernel generated.
    async fn write_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        pid: reverie::Pid,
        task: reverie::Pid,
        fd: libc::c_int,
        placement: WritePlacement,
        result: Result<i64, Errno>,
    ) -> WriteEvent {
        let metadata = H::fd_metadata(
            &DescriptorAccess::guest_bound(&self.init, &mut *guest, task),
            fd,
        )
        .ok()
        .flatten();
        self.write_event_classified(
            guest,
            pid,
            task,
            fd,
            placement,
            ClassifiedWrite { result, metadata },
        )
        .await
    }

    /// `write_event` with the descriptor classification supplied
    /// by the caller, for handlers whose recorded effect makes
    /// that classification a required fact. It is consumed here
    /// exactly once; there is no second best-effort lookup.
    async fn write_event_classified<G: Guest<Self>>(
        &self,
        guest: &mut G,
        pid: reverie::Pid,
        task: reverie::Pid,
        fd: libc::c_int,
        placement: WritePlacement,
        classified: ClassifiedWrite,
    ) -> WriteEvent {
        let ClassifiedWrite { result, metadata } = classified;
        let outputs = guest.thread_state().outputs;
        let (output_fd, shares_output_ofd) = metadata.as_ref().map_or((None, false), |metadata| {
            let (stdout_matches, stderr_matches) = outputs.matching(metadata);
            let candidate = (metadata.is_file() && (stdout_matches || stderr_matches))
                .then(|| {
                    H::duplicate_guest_thread_fd(
                        &DescriptorAccess::guest_bound(&self.init, &mut *guest, task),
                        pid,
                        task,
                        fd,
                    )
                    .ok()
                })
                .flatten();
            let stdout_shares = stdout_matches
                && candidate.as_ref().is_some_and(|candidate| {
                    Self::output_ofd_matches(guest, libc::STDOUT_FILENO, candidate)
                });
            let stderr_shares = stderr_matches
                && candidate.as_ref().is_some_and(|candidate| {
                    Self::output_ofd_matches(guest, libc::STDERR_FILENO, candidate)
                });

            if stdout_shares {
                (Some(libc::STDOUT_FILENO), true)
            } else if stderr_shares {
                (Some(libc::STDERR_FILENO), true)
            } else if stdout_matches {
                (Some(libc::STDOUT_FILENO), false)
            } else if stderr_matches {
                (Some(libc::STDERR_FILENO), false)
            } else {
                (None, false)
            }
        });
        let file_offset = match (result, metadata.as_ref()) {
            (Ok(count), Some(metadata)) => output_file_offset::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, task),
                fd,
                placement,
                metadata,
                count,
            ),
            _ => None,
        };
        let output_offset = output_fd.and(file_offset);
        let advances_output_offset =
            output_offset.is_some() && shares_output_ofd && write_advances_output_offset(placement);
        let generated_sigpipe = result == Err(Errno::EPIPE)
            && metadata.is_some_and(|metadata| metadata.is_fifo() || metadata.is_socket());
        let replay_fd_kind = if result.is_ok() && output_fd.is_none() {
            self.fd_replay_kind(guest, task, fd).await
        } else {
            ReplayFdKind::None
        };
        let replay_file_offset = (replay_fd_kind == ReplayFdKind::RegularFile)
            .then_some(file_offset)
            .flatten();
        let replay_file_advances_offset =
            replay_file_offset.is_some() && write_advances_output_offset(placement);
        WriteEvent {
            result,
            output_fd,
            output_offset,
            generated_sigpipe,
            advances_output_offset,
            replay_fd_kind,
            replay_file_offset,
            replay_file_advances_offset,
        }
    }

    // TODO-HUMAN-REVIEW(#557): Audit captured-output ftruncate recording.
    pub(super) async fn handle_ftruncate<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Ftruncate,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        let metadata = {
            let pid = guest.pid();
            H::fd_metadata(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                syscall.fd(),
            )
            .ok()
            .flatten()
        };
        let outputs = guest.thread_state().outputs;
        let output_fd = if result.is_ok() {
            metadata
                .as_ref()
                .and_then(|metadata| match outputs.matching(metadata) {
                    (true, _) => Some(libc::STDOUT_FILENO),
                    (false, true) => Some(libc::STDERR_FILENO),
                    (false, false) => None,
                })
        } else {
            None
        };
        self.record_event(
            guest,
            Ok(SyscallEvent::FtruncateV2(FtruncateEvent {
                result,
                output_fd,
                length: syscall.length(),
                replay_regular_file: result.is_ok()
                    && metadata.is_some_and(|metadata| metadata.is_file()),
            })),
        );
        result
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(6805): recorded fallocate file effects.
    pub(super) async fn handle_fallocate<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Fallocate,
    ) -> Result<i64, Errno> {
        let (pid, task) = (guest.pid(), guest.tid());
        let result = guest.inject(syscall).await;
        // Extent effects are required facts. Read the target's
        // classification once and thread that same fact into the
        // event construction below; do not discard it and let a
        // second best-effort lookup silently encode `None`.
        let metadata = result.is_ok().then(|| {
            required_fallocate_metadata(H::fd_metadata(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, task),
                syscall.fd(),
            ))
        });
        // The descriptor classification a write through it gets:
        // captured output, shared-backing regular file, or neither.
        let write = self
            .write_event_classified(
                guest,
                pid,
                task,
                syscall.fd(),
                WritePlacement::Explicit(syscall.offset()),
                ClassifiedWrite { result, metadata },
            )
            .await;
        self.record_event(guest, Ok(SyscallEvent::Fallocate(FallocateEvent { write })));
        result
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(6805): recorded pathname truncate.
    pub(super) async fn handle_truncate<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Truncate,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;
        let file_id = if result.is_ok() {
            Some(self.truncated_file_identity(guest, syscall).await)
        } else {
            None
        };
        self.record_event(
            guest,
            Ok(SyscallEvent::Truncate(TruncateEvent {
                result,
                file_id,
                length: syscall.length(),
            })),
        );
        result
    }

    /// The identity of the file `syscall` just truncated, named
    /// with a guest `newfstatat` (flags 0, so a final symlink is
    /// followed exactly as `truncate` follows it) whose stat
    /// buffer lives on a guest stack slot this probe reserves:
    /// no guest descriptor is allocated, so a full descriptor
    /// table records exactly as Linux ran. Identity here is
    /// required, not best-effort: any failure refuses the
    /// recording by name rather than recording a truncate replay
    /// cannot route.
    async fn truncated_file_identity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Truncate,
    ) -> (u64, u64) {
        use reverie::Stack as _;
        use reverie::syscalls::Newfstatat;

        let mut stack = guest.stack().await;
        let statbuf = stack.reserve::<libc::stat>();
        let _guard = stack.commit().unwrap_or_else(|error| {
            panic!(
                "could not name the recorded truncate target without changing \
                 its meaning: could not reserve a guest stat buffer: {error:?}"
            )
        });
        let result = guest
            .inject_with_retry(
                Newfstatat::new()
                    .with_dirfd(libc::AT_FDCWD)
                    .with_path(syscall.path())
                    .with_stat(Some(reverie::syscalls::StatPtr(statbuf)))
                    .with_flags(reverie::syscalls::AtFlags::empty()),
            )
            .await;
        let stat = match result {
            Ok(_) => statbuf
                .cast::<detcore::guest_abi::GuestStat>()
                .read(&guest.memory())
                .unwrap_or_else(|error| {
                    panic!(
                        "could not name the recorded truncate target without changing \
                     its meaning: could not read its stat: {error:?}"
                    )
                }),
            Err(error) => panic!(
                "could not name the recorded truncate target without changing \
                 its meaning: stat probe failed: {error:?}"
            ),
        };
        drop(_guard);
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            panic!(
                "could not name the recorded truncate target without changing \
                 its meaning: target is not a regular file"
            );
        }
        (stat.st_dev, stat.st_ino)
    }

    pub(super) async fn handle_stat_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: StatFamily,
    ) -> Result<i64, Errno> {
        let result = guest.inject(Syscall::from(syscall)).await;

        self.record_event(
            guest,
            result.and_then(|ret| {
                debug_assert_eq!(ret, 0);
                let statbuf = syscall.stat().ok_or(Errno::EFAULT)?.read(&guest.memory())?;
                Ok(SyscallEvent::Stat(StatEvent { statbuf }))
            }),
        );

        result
    }

    pub(super) async fn handle_statfs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
        buf: Option<AddrMut<'_, libc::statfs>>,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|ret| {
                debug_assert_eq!(ret, 0);
                let mut bytes = vec![0; std::mem::size_of::<libc::statfs>()];
                guest
                    .memory()
                    .read_exact(buf.ok_or(Errno::EFAULT)?.cast(), &mut bytes)?;
                Ok(SyscallEvent::Statfs(bytes))
            }),
        );

        result
    }

    pub(super) async fn handle_statx<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Statx,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|ret| {
                debug_assert_eq!(ret, 0);
                let statbuf = syscall
                    .statx()
                    .ok_or(Errno::EFAULT)?
                    .read(&guest.memory())?;
                Ok(SyscallEvent::Statx(statbuf.into()))
            }),
        );

        result
    }

    /// ioctl is a beast of a syscall. We try to handle the common cases here.
    pub(super) async fn handle_ioctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Ioctl,
    ) -> Result<i64, Errno> {
        let request = syscall.request();

        if let Some(error) = deterministic_ioctl_error(&request) {
            self.record_event(guest, Err(error));
            return Err(error);
        }

        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(https://github.com/facebookexperimental/hermit/issues/546):
        // Review the TIOCLINUX test hook. Every route Reverie takes returns
        // through this one await, and the hook sees its result before an
        // errno is recorded or returned.
        let raw = guest.inject(syscall).await;
        let state = guest.thread_state();
        let setting = state.tioclinux_hook_setting.as_deref();
        let fired = &state.tioclinux_hook_fired;
        let (raw, note) = tioclinux_result_hook(syscall, raw, setting, fired);
        if let Some(note) = note {
            detcore::detlog::note_test_hook(state.recording, &note);
        }
        let ret = raw.inspect_err(|&err| {
            self.record_event(guest, Err(err));
        })?;

        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(https://github.com/facebookexperimental/hermit/issues/546):
        // Review the mark on a successful TIOCLINUX.
        // A successful TIOCLINUX, however its command is spelled, keeps Linux's
        // answer for the guest, and is recorded below as its return value, but
        // replay cannot reproduce it (`tioclinux_replay_refusal`), so the
        // recording is marked.
        if let Some(reason) = tioclinux_replay_refusal(syscall, &Ok(ret)) {
            tracing::error!("[record] ioctl(TIOCLINUX) returned {ret}: {reason}");
            detcore::detlog::record_replay_refusal(reason);
        }

        if matches!(
            request,
            ioctl::Request::FICLONE(_) | ioctl::Request::FICLONERANGE(_)
        ) {
            let (source_fd, source_offset, requested_length, destination_offset, truncate) =
                match request {
                    ioctl::Request::FICLONE(fd) => (fd, 0, None, 0, true),
                    ioctl::Request::FICLONERANGE(Some(address)) => {
                        // SAFETY: `file_clone_range` holds only an i64 and three u64s, so every bit
                        // pattern is a valid value. TODO(zerocopy-mirror): use a derived zerocopy
                        // mirror instead.
                        let range: libc::file_clone_range =
                            unsafe { guest.memory().read_value_unchecked(address) }
                                .expect("successful FICLONERANGE has a readable argument");
                        (
                            range.src_fd as libc::c_int,
                            range.src_offset,
                            (range.src_length != 0).then_some(range.src_length),
                            range.dest_offset,
                            false,
                        )
                    }
                    ioctl::Request::FICLONERANGE(None) => {
                        unreachable!("successful FICLONERANGE has a non-null argument")
                    }
                    _ => unreachable!(),
                };
            let source = {
                let pid = guest.pid();
                std::fs::File::from(
                    H::duplicate_guest_fd(
                        &DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                        pid,
                        source_fd,
                    )
                    .expect("failed to duplicate clone source descriptor"),
                )
            };
            let source_length = source
                .metadata()
                .expect("failed to stat clone source descriptor")
                .len();
            let replacement_length = requested_length.unwrap_or_else(|| {
                source_length
                    .checked_sub(source_offset)
                    .expect("successful clone source offset exceeds file length")
            });
            let clone_pid = guest.pid();
            let private = private_clone_snapshot::<H, G>(
                &DescriptorAccess::guest_bound(&self.init, &mut *guest, clone_pid),
                clone_pid,
                syscall.fd(),
                &source,
                source_offset,
                replacement_length,
            )
            .unwrap_or_else(|error| panic!("failed to make private clone snapshot: {error}"));
            let image = capture_clone_snapshot(&private, 0, replacement_length, &self.data)
                .unwrap_or_else(|error| panic!("failed to snapshot private clone: {error}"));
            let length = {
                let pid = guest.pid();
                match H::fd_metadata(
                    &DescriptorAccess::guest_bound(&self.init, &mut *guest, pid),
                    syscall.fd(),
                ) {
                    Ok(Some(metadata)) => metadata.len,
                    Ok(None) => panic!(
                        "failed to stat cloned destination fd {}: descriptor is closed",
                        syscall.fd()
                    ),
                    Err(error) => {
                        panic!(
                            "failed to stat cloned destination fd {}: {error}",
                            syscall.fd()
                        )
                    }
                }
            };
            self.record_event(
                guest,
                Ok(SyscallEvent::FileClone(FileCloneEvent {
                    length,
                    destination_offset,
                    replacement_length,
                    truncate_destination: truncate,
                    image,
                })),
            );
        } else if matches!(
            request,
            ioctl::Request::FIOCLEX | ioctl::Request::FIONCLEX | ioctl::Request::FIONBIO(_)
        ) || crate::event::ioctl_status_only(&request)
        {
            self.record_event(guest, Ok(SyscallEvent::Return(ret)));
        } else if let Some(buffer) = crate::event::ioctl_int_output(&request) {
            // The status, then the int the call wrote, which replay writes
            // back (`crate::event::ioctl_int_output`).
            self.record_event(guest, Ok(SyscallEvent::Return(ret)));
            let mut bytes = vec![0; crate::event::IOCTL_INT_OUTPUT_SIZE];
            let read = buffer
                .ok_or(Errno::EFAULT)
                .and_then(|buffer| guest.memory().read_exact(buffer, &mut bytes));
            self.record_event(guest, read.map(|()| SyscallEvent::Bytes(bytes)));
        } else {
            // Every other typed request, through the decoder, with a
            // successful TIOCLINUX kept as its return value. The arms above
            // keep the requests this recorder already represented exactly
            // (status only, or status plus the int the call wrote), so a
            // recording's shape for them does not change here.
            self.record_event(guest, successful_ioctl_event(syscall, ret, &guest.memory()));
        }

        Ok(ret)
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_readlink<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Readlink,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                let addr = syscall.buf().ok_or(Errno::EFAULT)?.cast::<u8>();
                guest.memory().read_exact(addr, &mut buf)?;
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(6805): recorded ordinary-path readlinkat.
    pub(super) async fn handle_readlinkat<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Readlinkat,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                let addr = syscall.buf().ok_or(Errno::EFAULT)?.cast::<u8>();
                guest.memory().read_exact(addr, &mut buf)?;
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }

    // TODO-HUMAN-REVIEW(PR-3601)
    /// Records an xattr query. A sized query records the bytes the kernel
    /// copied out, whose count is the return value. A zero-size query copies
    /// nothing and returns the length the value needs, so that is recorded
    /// instead.
    pub(super) async fn handle_xattr_query<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let (buf, size) = xattr_query_output(&syscall)
            .unwrap_or_else(|| unreachable!("xattr query recording called for {syscall:?}"));
        let result = guest.inject(syscall).await;

        if size == 0 {
            self.record_event(guest, result.map(SyscallEvent::Return));
        } else {
            self.record_event(
                guest,
                result.and_then(|length| {
                    let mut bytes = vec![0; length as usize];
                    // An empty list succeeds without touching the buffer,
                    // which may then be NULL.
                    if !bytes.is_empty() {
                        guest
                            .memory()
                            .read_exact(buf.ok_or(Errno::EFAULT)?, &mut bytes)?;
                    }
                    Ok(SyscallEvent::Bytes(bytes))
                }),
            );
        }

        result
    }

    // TODO-HUMAN-REVIEW(#3598)
    /// Records the path `getcwd` copied out. The raw syscall returns the
    /// length including the terminating NUL, so the recorded bytes include it.
    pub(super) async fn handle_getcwd<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Getcwd,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                let addr = syscall.buf().ok_or(Errno::EFAULT)?.cast::<u8>();
                guest.memory().read_exact(addr, &mut buf)?;
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }

    // TODO-HUMAN-REVIEW(#3598)
    /// Record a successful `chdir(2)` or `fchdir(2)` as the directory it
    /// actually entered. The spelled path may go through host symlinks or `..`
    /// components that the replay root lacks, and an fchdir descriptor may be
    /// a replay placeholder, so replay moves to this resolved name instead.
    pub(super) async fn handle_working_directory_change<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.map(|_| {
                let cwd = crate::record_replay_path::process_cwd_path(guest.tid()).unwrap_or_else(
                    |error| panic!("could not record the directory {syscall:?} entered: {error}"),
                );
                SyscallEvent::Bytes(cwd.into_os_string().into_vec())
            }),
        );

        result
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_getdents<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Getdents,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                let addr = syscall.dirent().ok_or(Errno::EFAULT)?.cast::<u8>();
                guest.memory().read_exact(addr, &mut buf)?;
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }

    pub(super) async fn handle_getdents64<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Getdents64,
    ) -> Result<i64, Errno> {
        let result = guest.inject(syscall).await;

        self.record_event(
            guest,
            result.and_then(|length| {
                let mut buf = vec![0; length as usize];
                let addr = syscall.dirent().ok_or(Errno::EFAULT)?.cast::<u8>();
                guest.memory().read_exact(addr, &mut buf)?;
                Ok(SyscallEvent::Bytes(buf))
            }),
        );

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_fallocate_metadata_passes_the_one_fact_through() {
        let metadata = reverie::DescriptorMetadata::from(reverie::DescriptorMetadataFields {
            mode: libc::S_IFREG,
            rdev: 0,
            device: 7,
            inode: 11,
            len: 13,
        });
        assert_eq!(required_fallocate_metadata(Ok(Some(metadata))), metadata);
    }

    #[test]
    #[should_panic(expected = "descriptor facts unavailable")]
    fn required_fallocate_metadata_rejects_unavailable_facts() {
        let _ = required_fallocate_metadata(Ok(None));
    }

    #[test]
    #[should_panic(expected = "descriptor facts failed")]
    fn required_fallocate_metadata_rejects_a_failed_fact_read() {
        let _ = required_fallocate_metadata(Err(std::io::Error::other("fdinfo failed")));
    }

    /// A successful TIOCLINUX, zero or a positive value, marks the recording
    /// with its reason, whether its command is spelled as Linux's 32-bit
    /// `TIOCLINUX` or with high bits set, which Linux reads as the same
    /// request; a failure, which is recorded exactly, marks nothing, and so
    /// does a success of any other request.
    #[test]
    fn only_a_successful_tioclinux_marks_the_recording() {
        let call = |command: usize| {
            Ioctl::new()
                .with_fd(3)
                .with_request(ioctl::Request::from_raw(command, 0x1000))
        };
        for command in [0x541c, 0x1_0000_541c, 0xffff_ffff_0000_541c] {
            for success in [Ok(0), Ok(7)] {
                assert_eq!(
                    tioclinux_replay_refusal(call(command), &success),
                    Some(TIOCLINUX_SUCCESS_REASON),
                    "{command:#x} {success:?}"
                );
            }
            for failure in [Err(Errno::ENOTTY), Err(Errno::EBADF)] {
                assert_eq!(
                    tioclinux_replay_refusal(call(command), &failure),
                    None,
                    "{command:#x} {failure:?}"
                );
            }
        }
        // FIOASYNC, canonical and with high bits set, and a command whose low
        // 32 bits are not TIOCLINUX.
        for command in [0x5452, 0x1_0000_5452, 0x541c_0000] {
            assert_eq!(
                tioclinux_replay_refusal(call(command), &Ok(0)),
                None,
                "{command:#x}"
            );
        }
        assert!(TIOCLINUX_SUCCESS_REASON.starts_with("TIOCLINUX succeeded"));
    }

    /// The event the recorder writes for a successful TIOCLINUX is its return
    /// value, the `Return` event replay's refusal reads, for the canonical
    /// command and for spellings with high bits set, although the decoder
    /// captures the canonical command's byte as an output. CI has no virtual
    /// console, so this checks the recorder's choice at unit level, on memory
    /// that holds a subcommand byte. A request with a decoded output (TIOCOUTQ,
    /// an `int`) is still recorded as that output.
    #[test]
    fn a_successful_tioclinux_is_recorded_as_its_return_value() {
        let memory = reverie::syscalls::LocalMemory::new();
        let mut argument = [6u8, 0xc5];
        let address = argument.as_mut_ptr() as usize;
        assert_eq!(
            ioctl::Request::from_raw(0x541c, address).read_output(&memory),
            Ok(Some(ioctl::Output::Other(vec![6]))),
            "the decoder captures the canonical TIOCLINUX byte"
        );
        for command in [0x541c, 0x1_0000_541c, 0xffff_ffff_0000_541c] {
            let call = Ioctl::new()
                .with_fd(3)
                .with_request(ioctl::Request::from_raw(command, address));
            for ret in [0, 7] {
                let event = successful_ioctl_event(call, ret, &memory);
                assert!(
                    matches!(event, Ok(SyscallEvent::Return(value)) if value == ret),
                    "{command:#x} returned {ret}: {event:?}"
                );
            }
        }

        let mut queued = 7i32.to_ne_bytes();
        let call = Ioctl::new()
            .with_fd(3)
            .with_request(ioctl::Request::from_raw(
                0x5411,
                queued.as_mut_ptr() as usize,
            ));
        let event = successful_ioctl_event(call, 0, &memory);
        assert!(
            matches!(&event, Ok(SyscallEvent::Ioctl(ioctl::Output::Other(bytes))) if bytes[..] == queued[..]),
            "TIOCOUTQ: {event:?}"
        );
    }

    /// The TIOCLINUX test hook: unset, malformed (empty, negative,
    /// overflowing, not a number) or on another request, it is the identity
    /// and leaves its latch; set to n, it replaces the first TIOCLINUX
    /// result, however the command is spelled, with `Ok(n)`, once, clamping
    /// an n above `i32::MAX` to it rather than wrapping, and its note names
    /// n, any clamp and Linux's answer.
    #[test]
    fn the_tioclinux_test_hook_replaces_one_tioclinux_result_and_names_itself() {
        let call = |command: usize| {
            Ioctl::new()
                .with_fd(3)
                .with_request(ioctl::Request::from_raw(command, 0x1000))
        };
        let fired = AtomicBool::new(false);
        let enotty = Err(Errno::ENOTTY);
        for setting in [None, Some(""), Some("-1"), Some("4294967296"), Some("7x")] {
            let unchanged = tioclinux_result_hook(call(0x541c), enotty, setting, &fired);
            assert_eq!(unchanged, (enotty, None), "{setting:?}");
        }
        for command in [0x5452, 0x541c_0000] {
            let unchanged = tioclinux_result_hook(call(command), enotty, Some("7"), &fired);
            assert_eq!(unchanged, (enotty, None), "{command:#x}");
        }
        assert!(!fired.load(Ordering::SeqCst));
        let (result, note) = tioclinux_result_hook(call(0x1_0000_541c), enotty, Some("7"), &fired);
        assert_eq!(result, Ok(7));
        assert_eq!(
            note.as_deref(),
            Some(
                "TIOCLINUX's result was replaced by the test hook HERMIT_TEST_TIOCLINUX_RESULT=7 \
                 (Linux returned ENOTTY); this recording does not reflect Linux"
            )
        );
        let again = tioclinux_result_hook(call(0x541c), enotty, Some("0"), &fired);
        assert_eq!(again, (enotty, None), "it fires once");
        let fresh = AtomicBool::new(false);
        let max = Some("4294967295");
        let (result, note) = tioclinux_result_hook(call(0x541c), Ok(3), max, &fresh);
        assert_eq!(result, Ok(2_147_483_647));
        let clamped = "=4294967295, clamped to 2147483647 (Linux returned 3);";
        assert!(note.unwrap().contains(clamped));
        let fresh = AtomicBool::new(false);
        let largest = Some("2147483647");
        let (result, note) = tioclinux_result_hook(call(0x541c), Ok(3), largest, &fresh);
        assert_eq!(result, Ok(2_147_483_647));
        assert!(note.unwrap().contains("=2147483647 (Linux returned 3);"));
    }

    /// The TIOCLINUX hook's setting is a recording's. Recording A starts
    /// with the variable set, and a later thread of A inherits it without
    /// reading again; recording B starts in the same process after the
    /// variable is unset, so B and its later threads are not armed. With B's
    /// own latch, which has not fired, B's TIOCLINUX keeps Linux's answer and
    /// no note, and A's later thread still fires through A's latch. The
    /// environment is never touched: each recording's read at its start is
    /// the injected `read`.
    #[test]
    fn a_recording_started_after_the_tioclinux_hook_is_unset_is_not_armed() {
        fn unread() -> Option<String> {
            panic!("a later thread reads no setting")
        }
        let call = Ioctl::new()
            .with_fd(3)
            .with_request(ioctl::Request::from_raw(0x541c, 0x1000));
        let enotty = Err(Errno::ENOTTY);
        let first = tioclinux_hook_setting(None, || Some("7".to_owned()));
        let first_later = tioclinux_hook_setting(Some(&first), unread);
        let second = tioclinux_hook_setting(None, || None);
        let second_later = tioclinux_hook_setting(Some(&second), unread);
        assert_eq!(first_later.as_deref(), Some("7"));
        let first_latch = tioclinux_hook_latch(None);
        let second_latch = tioclinux_hook_latch(None);
        for setting in [&second, &second_later] {
            let unchanged = tioclinux_result_hook(call, enotty, setting.as_deref(), &second_latch);
            assert_eq!(unchanged, (enotty, None), "B is not armed");
        }
        assert!(!second_latch.load(Ordering::SeqCst));
        let later_latch = tioclinux_hook_latch(Some(&first_latch));
        let setting = first_later.as_deref();
        let (result, note) = tioclinux_result_hook(call, enotty, setting, &later_latch);
        assert_eq!(result, Ok(7));
        let named = "HERMIT_TEST_TIOCLINUX_RESULT=7 (Linux returned ENOTTY);";
        assert!(note.unwrap().contains(named));
    }

    /// The TIOCLINUX hook fires at most once per recording. Each recording's
    /// root thread starts a latch of its own, which every later thread of
    /// that recording shares: recording A fires once, and A's later thread
    /// then does not; recording B, later in the same process and armed the
    /// same way, fires its own hook once, through any of its threads, and then
    /// no more.
    #[test]
    fn a_second_recording_in_the_same_process_fires_its_own_hook_once() {
        let call = Ioctl::new()
            .with_fd(3)
            .with_request(ioctl::Request::from_raw(0x541c, 0x1000));
        let enotty = Err(Errno::ENOTTY);
        let armed = Some("7");
        let first = tioclinux_hook_latch(None);
        let first_later = tioclinux_hook_latch(Some(&first));
        let (result, note) = tioclinux_result_hook(call, enotty, armed, &first);
        assert_eq!((result, note.is_some()), (Ok(7), true), "A fires");
        let again = tioclinux_result_hook(call, enotty, armed, &first_later);
        assert_eq!(again, (enotty, None), "A's later thread shares A's latch");
        let second = tioclinux_hook_latch(None);
        let second_later = tioclinux_hook_latch(Some(&second));
        assert!(!second.load(Ordering::SeqCst), "B's latch is its own");
        let (result, note) = tioclinux_result_hook(call, enotty, armed, &second_later);
        assert_eq!((result, note.is_some()), (Ok(7), true), "B fires");
        let again = tioclinux_result_hook(call, enotty, armed, &second);
        assert_eq!(again, (enotty, None), "B fires once");
        assert!(first.load(Ordering::SeqCst), "A's latch stays fired");
    }

    /// Each read of the TIOCLINUX hook's setting asks the environment for the
    /// hook's variable as it is then: set, the read returns its value; unset
    /// after that, the next read returns nothing; set again to another value,
    /// the read returns that one. A cached read in `tioclinux_hook_setting_in`
    /// (a `LazyLock` or any static) would keep the first value, and so arm a
    /// recording that starts after the variable is unset. The environment is
    /// injected (`tioclinux_hook_setting_in`), so this test never changes the
    /// process's own, which other tests' threads may read at the same time.
    /// It does not call `read_tioclinux_hook_setting`, the one-line delegate
    /// to `std::env::var` that recordings use: a cache added there would not
    /// fail it.
    #[test]
    fn each_read_of_the_tioclinux_hook_setting_sees_the_environment_as_it_is_then() {
        let asked = std::cell::RefCell::new(Vec::new());
        let environment = |value: Option<&'static str>| {
            let asked = &asked;
            move |name: &str| {
                asked.borrow_mut().push(name.to_owned());
                value.map(str::to_owned)
            }
        };
        assert_eq!(
            tioclinux_hook_setting_in(environment(Some("7"))).as_deref(),
            Some("7")
        );
        assert_eq!(
            tioclinux_hook_setting_in(environment(None)),
            None,
            "the variable was unset after the first read; a cached read (a LazyLock or any \
             static) would still return the first value, 7"
        );
        assert_eq!(
            tioclinux_hook_setting_in(environment(Some("9"))).as_deref(),
            Some("9"),
            "the read returns the injected environment's value"
        );
        assert_eq!(
            asked.into_inner(),
            [TIOCLINUX_RESULT_HOOK; 3],
            "each read asks the environment for the hook's variable, once"
        );
    }

    /// Whether a user access can read and write sendfile's offset argument
    /// decides how it is recorded
    /// (https://github.com/rrnewton/hermit/pull/4422 reviews).
    #[test]
    fn mapping_permissions_follow_the_read_and_write_bits() {
        let maps = "\
            1000-2000 r--p 00000000 00:00 0\n\
            2000-3000 rw-p 00000000 00:00 0\n\
            3000-4000 -w-p 00000000 00:00 0\n\
            4000-5000 ---p 00000000 00:00 0\n\
            5000-6000 --xp 00000000 00:00 0\n";
        for (address, permissions) in [
            (0x0fff, None),
            (0x1000, Some((true, false))),
            (0x1fff, Some((true, false))),
            (0x2000, Some((true, true))),
            (0x2fff, Some((true, true))),
            (0x3000, Some((true, true))),
            (0x4000, Some((false, false))),
            (0x5000, Some((false, false))),
            (0x6000, None),
        ] {
            assert_eq!(
                mapping_permissions(maps, address),
                permissions,
                "{address:#x}"
            );
        }
    }

    /// Only kcmp's 0 proves one open file description, and only 1 or 2, or
    /// two different files, prove two; a failure (-1) on one file proves
    /// neither, so neither route that assumes one is taken
    /// (https://github.com/rrnewton/hermit/pull/4422 reviews).
    #[test]
    fn only_kcmp_answers_decide_whether_descriptions_are_shared() {
        for same_file in [None, Some(true), Some(false)] {
            assert_eq!(Descriptions::of(0, same_file), Descriptions::Shared);
            assert_eq!(Descriptions::of(1, same_file), Descriptions::Distinct);
            assert_eq!(Descriptions::of(2, same_file), Descriptions::Distinct);
        }
        assert_eq!(Descriptions::of(-1, Some(false)), Descriptions::Distinct);
        assert_eq!(Descriptions::of(-1, Some(true)), Descriptions::Unknown);
        assert_eq!(Descriptions::of(-1, None), Descriptions::Unknown);
        assert_eq!(Descriptions::of(3, Some(true)), Descriptions::Unknown);
    }

    #[test]
    fn vectored_offsets_combine_both_abi_halves() {
        if std::mem::size_of::<usize>() == 8 {
            assert_eq!(vectored_offset(0x1_0000_0002, 0), 0x1_0000_0002);
            assert_eq!(vectored_offset(u64::MAX, 0), -1);
        } else {
            assert_eq!(vectored_offset(2, 1), 0x1_0000_0002);
            assert_eq!(vectored_offset(u32::MAX as u64, u32::MAX as u64), -1);
        }
    }

    #[test]
    fn rwf_noappend_overrides_descriptor_append_mode() {
        assert!(uses_append_offset(libc::O_APPEND, 0));
        assert!(uses_append_offset(0, libc::RWF_APPEND));
        assert!(!uses_append_offset(libc::O_APPEND, libc::RWF_NOAPPEND));
    }

    #[test]
    fn kcmp_distinguishes_dup_from_reopened_file() {
        use std::os::fd::AsRawFd as _;
        use std::os::fd::FromRawFd as _;

        let file = tempfile::NamedTempFile::new().unwrap();
        let original = file.as_file().as_raw_fd();
        // SAFETY: original is open and F_DUPFD_CLOEXEC returns a new descriptor.
        let duplicate =
            unsafe { libc::fcntl(original, libc::F_DUPFD_CLOEXEC, libc::STDERR_FILENO + 1) };
        assert_ne!(duplicate, -1);
        // SAFETY: fcntl returned a descriptor owned by this test.
        let duplicate = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicate) };
        let reopened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(file.path())
            .unwrap();
        assert!(shares_open_file_description(
            original,
            duplicate.as_raw_fd()
        ));
        assert!(!shares_open_file_description(
            original,
            reopened.as_raw_fd()
        ));
    }
}
