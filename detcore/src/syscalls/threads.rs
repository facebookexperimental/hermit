/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! System calls for dealing with threads and concurrency.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use procfs::process::Process;
use reverie::BackendCapabilities;
use reverie::Error;
use reverie::GlobalRPC;
use reverie::Guest;
use reverie::Pid;
use reverie::Stack;
use reverie::Tool;
use reverie::syscalls;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::CloneFlags;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::ReadAddr;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Timespec;
use reverie::syscalls::WaitPidFlag;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::trace;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::SharedMemoryObjectId;
use crate::config::BlockingMode;
use crate::config::Config;
use crate::config::SchedHeuristic;
use crate::memory::MemoryMetadata;
use crate::resources::ExternalOpId;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::run_mode::RunMode;
use crate::scheduler::FutexSignalWatch;
use crate::scheduler::HostTimedSignalScope;
use crate::scheduler::SchedValue;
use crate::scheduler::expiry_log::ExpiryKind;
use crate::scheduler::pid_namespaces::GuestPidAnswer;
use crate::syscalls::guest_siginfo::GuestSiginfo;
use crate::syscalls::helpers::NonblockableSyscall;
use crate::syscalls::helpers::RestartCall;
use crate::syscalls::helpers::keep_restart_block;
use crate::syscalls::helpers::record_retry_event;
use crate::syscalls::helpers::retry_nonblocking_syscall;
use crate::syscalls::helpers::retry_nonblocking_syscall_with_timeout;
use crate::syscalls::pi_futex;
use crate::syscalls::pi_futex::LockPiStep;
use crate::syscalls::pi_futex::PiFutexState;
use crate::syscalls::pi_futex::PiHandOver;
use crate::syscalls::pi_futex::UnlockPiStep;
use crate::syscalls::robust_list;
use crate::syscalls::time::HostClock;
use crate::syscalls::time::HostClockReadings;
use crate::tool_global::FutexAction;
use crate::tool_global::GlobalState;
use crate::tool_global::ResumeStatus;
use crate::tool_global::await_exact_child_physical_exit;
use crate::tool_global::cancel_exec;
use crate::tool_global::child_tid_clear_address;
use crate::tool_global::consume_child_wait;
use crate::tool_global::create_child_thread;
use crate::tool_global::futex_action;
use crate::tool_global::hold_turn_for_group_exit;
use crate::tool_global::host_timed_signals;
use crate::tool_global::prepare_exec;
use crate::tool_global::process_group;
use crate::tool_global::ready_child_wait;
use crate::tool_global::record_host_timed_signals;
use crate::tool_global::resource_request;
use crate::tool_global::set_child_tid_address;
use crate::tool_global::thread_is_live;
use crate::tool_global::thread_observe_time;
use crate::tool_global::wait_for_child_lifecycle;
use crate::tool_global::yield_once;
use crate::tool_local::Detcore;
use crate::tool_local::PendingVfork;
use crate::tool_local::RobustListExit;
use crate::tool_local::RobustListOwner;
use crate::tool_local::RobustListWake;
use crate::tool_local::ThreadState;
use crate::types::ChildWaitExitClass;
use crate::types::ChildWaitSelector;
use crate::types::ChildWaitSnapshot;
use crate::types::ChildWaitSpec;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::ExactChildWaitState;
use crate::types::FutexID;
use crate::types::LogicalTime;
use crate::types::SigWrapper;
use crate::r#unsafe::ReportedUsage;
use crate::r#unsafe::write_rusage;

#[path = "affinity.rs"]
mod affinity;
#[path = "emulated_waitid.rs"]
mod emulated_waitid;

// Preserve the historical Detcore ABI while hiding the host's configured CPU
// count. This represents one virtual CPU in a fixed 128-bit kernel mask.
pub(crate) const VIRTUAL_CPUSET_BYTES: usize = 16;

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(D133765135): fixed guest page size for clone3 bounds.
/// The guest's page size for the `clone3` size bound Linux applies in
/// `copy_clone_args_from_user` (`usize > PAGE_SIZE` is `E2BIG`,
/// kernel/fork.c:2768-2769 at v6.17): fixed at 4096 on x86_64, as
/// Detcore's other guest-page sizing spells it (for example the
/// `PAGE` constants in `detcore/src/lib.rs` and
/// `syscalls/namespace.rs`), never the host's
/// `sysconf(_SC_PAGESIZE)`, which no guest-visible clone3 decision
/// may consult. Every clone3 size bound in this file uses it:
/// `clone3_set_tid_refusal` here. The one read of a clone3's
/// arguments (`chosen_ids::read_clone_args`) sizes its own bound
/// from the runtime page, as the kernel that runs the call does.
const GUEST_PAGE_SIZE: usize = 4096;

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_WHO_PGRP: libc::c_int = 2;
const IOPRIO_WHO_USER: libc::c_int = 3;
const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
const IOPRIO_CLASS_BE: libc::c_int = 2;
const IOPRIO_BE_NORM: libc::c_int = 4;
const IOPRIO_DEFAULT_EFFECTIVE: libc::c_int =
    (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | IOPRIO_BE_NORM;

// sched_attr wire contract, from include/uapi/linux/sched/types.h. These are
// spelled out rather than derived from `size_of::<libc::sched_attr>()`: the
// value the kernel reports back on the E2BIG paths and the offset past which
// trailing bytes must be zero are properties of the KERNEL's struct, which is
// larger than the libc crate's 48-byte mirror. Deriving either from a Rust type
// would silently re-point the contract if that type ever grows a field.
const SCHED_ATTR_SIZE_VER0: u32 = 48; // first published struct
const SCHED_ATTR_SIZE_VER1: u32 = 56; // adds sched_util_{min,max}
/// The kernel's own `sizeof(struct sched_attr)`. Two things key off it: bytes at
/// or beyond this offset must be zero, and it is the value written back into
/// `uattr->size` when the request is refused with E2BIG.
const SCHED_ATTR_KERNEL_SIZE: u32 = SCHED_ATTR_SIZE_VER1;
/// `sched_copy_attr` and `sched_getattr` refuse a buffer larger than one page
/// (kernel/sched/syscalls.c).
fn sched_attr_max_size() -> u32 {
    u32::try_from(crate::page::page_size()).expect("the page size fits in u32")
}

/// The scheduling policy Detcore presents as every thread's current one.
///
/// This is not a guess about the host. It is the value `handle_sched_getattr`
/// writes back for every thread, so it is the policy a guest observes and the
/// only policy `SCHED_FLAG_KEEP_POLICY` can be keeping.
const VIRTUAL_CURRENT_POLICY: u32 = libc::SCHED_OTHER as u32;

/// Outcome of scanning the bytes past the kernel's `struct sched_attr`.
#[derive(Debug, Eq, PartialEq)]
enum TailVerdict {
    AllZero,
    /// A byte the kernel does not understand was set: `copy_struct_from_user`
    /// reports this as E2BIG, after storing its own size back.
    NotZeroed,
    /// Guest memory could not be read before any non-zero byte was seen.
    Faulted,
}

/// Reads of eight bytes or fewer take safeptrace's `PTRACE_PEEKDATA` path,
/// which reads a whole aligned word and BYPASSES GUEST PAGE PROTECTIONS. Only a
/// read strictly larger than that reaches `process_vm_readv`, which honours
/// them. Note this is not symmetric with the write side: `write` special-cases
/// a length of exactly eight, so splitting a write in half escapes it, while
/// `read` special-cases eight *or fewer* and splitting only makes it worse.
const MIN_PROTECTION_RESPECTING_READ: usize = std::mem::size_of::<u64>() + 1;

/// Scan `tail_len` bytes at `base + tail_off` the way `check_zeroed_user` does.
///
/// Two things here are load-bearing and neither is visible from the outcome
/// alone, only from the ORDER the outcome is reached in.
///
/// First, Linux scans FORWARD and stops at the first thing it finds. A non-zero
/// byte followed later by an unreadable page is E2BIG, because the scan never
/// reaches the page; an unreadable page reached before any non-zero byte is
/// EFAULT. Reading the whole tail up front and judging afterwards collapses
/// both into EFAULT and silently changes the errno a guest sees.
///
/// Second, every read here is kept strictly larger than eight bytes, for the
/// reason on [`MIN_PROTECTION_RESPECTING_READ`]. Where the remainder is
/// smaller, the window is extended BACKWARDS over bytes already scanned rather
/// than shortened; re-reading a byte is free and only the new bytes are judged.
fn scan_tail_is_zeroed<M: MemoryAccess>(
    memory: &M,
    base: AddrMut<u8>,
    tail_off: usize,
    tail_len: usize,
) -> TailVerdict {
    const CHUNK: usize = 256;
    let mut done = 0usize;
    let mut buf = [0u8; CHUNK];
    while done < tail_len {
        let remaining = tail_len - done;
        let want = remaining.min(CHUNK);
        // Extend backwards when the remainder alone would be a small read.
        // The window may reach back past the start of the tail into the
        // `sched_attr` prefix: the kernel has already read those bytes, so they
        // are readable, and only the new bytes are judged below. Clamping this
        // to `done` alone left a 1-byte tail with nowhere to grow into and
        // issued exactly the small read this constant exists to avoid.
        let back = MIN_PROTECTION_RESPECTING_READ
            .saturating_sub(want)
            .min(done + tail_off);
        let read_len = want + back;
        let start = tail_off + done - back;
        let Some(addr) = base
            .as_raw()
            .checked_add(start)
            .and_then(AddrMut::<u8>::from_raw)
        else {
            return TailVerdict::Faulted;
        };
        // A failed read means zero NEW bytes were obtained; the `got < read_len`
        // check below is what turns that into `Faulted`. Written `unwrap_or(0)`
        // rather than `unwrap_or_default()` so the 0 stays visible.
        let got = memory.read(addr, &mut buf[..read_len]).unwrap_or(0);
        // Judge only the bytes that are genuinely new AND genuinely read.
        let new_from = back.min(got);
        if buf[new_from..got].iter().any(|byte| *byte != 0) {
            return TailVerdict::NotZeroed;
        }
        if got < read_len {
            // The scan stopped at an unreadable byte with nothing non-zero
            // before it, which is `check_zeroed_user`'s -EFAULT.
            return TailVerdict::Faulted;
        }
        done += want;
    }
    TailVerdict::AllZero
}

// Scheduling policies, from include/uapi/linux/sched.h.
const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_DEADLINE: u32 = 6;
const SCHED_EXT: u32 = 7;
/// The kernel's `MAX_RT_PRIO`; valid real-time priorities are 1..=99.
const MAX_RT_PRIO: u32 = 100;

// Byte offsets of the fields this handler inspects. Taken from the UAPI struct
// rather than from a Rust mirror, for the reason given above.
const SCHED_ATTR_OFF_POLICY: usize = 4;
const SCHED_ATTR_OFF_FLAGS: usize = 8;
const SCHED_ATTR_OFF_PRIORITY: usize = 20;
const SCHED_ATTR_OFF_RUNTIME: usize = 24;
const SCHED_ATTR_OFF_DEADLINE: usize = 32;
const SCHED_ATTR_OFF_PERIOD: usize = 40;

// sched_attr.sched_flags bits, from include/uapi/linux/sched.h.
const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;
const SCHED_FLAG_RECLAIM: u64 = 0x02;
const SCHED_FLAG_DL_OVERRUN: u64 = 0x04;
const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;
const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;
const SCHED_FLAG_UTIL_CLAMP: u64 = SCHED_FLAG_UTIL_CLAMP_MIN | SCHED_FLAG_UTIL_CLAMP_MAX;
const SCHED_FLAG_ALL: u64 = SCHED_FLAG_RESET_ON_FORK
    | SCHED_FLAG_RECLAIM
    | SCHED_FLAG_DL_OVERRUN
    | SCHED_FLAG_KEEP_POLICY
    | SCHED_FLAG_KEEP_PARAMS
    | SCHED_FLAG_UTIL_CLAMP;

/// Whether Linux accepts `policy` as a scheduling policy for `sched_setattr`.
/// This is the kernel's `valid_policy()`: idle, fair, rt, deadline or ext. Note
/// the gap at 4 -- SCHED_ISO is reserved and never valid -- and that 7 is
/// SCHED_EXT, which `valid_policy()` accepts on a kernel built with
/// CONFIG_SCHED_CLASS_EXT.
fn is_valid_sched_policy(policy: u32) -> bool {
    matches!(
        policy,
        // SCHED_OTHER/NORMAL, FIFO, RR, BATCH
        0 | 1 | 2 | 3
        // SCHED_IDLE
        | 5
        | SCHED_DEADLINE
        | SCHED_EXT
    )
}

/// The kernel's `rt_policy()`: the two fixed-priority real-time policies.
fn is_rt_policy(policy: u32) -> bool {
    policy == SCHED_FIFO || policy == SCHED_RR
}

/// The kernel's `__checkparam_dl()`, restricted to the parts that are pure ABI.
///
/// The kernel's final test compares the period against
/// `sysctl_sched_dl_period_{min,max}`, which are runtime-tunable. That bound is
/// a property of the host's configuration rather than of the interface, so it
/// is deliberately not reproduced here -- see the handler's doc comment for the
/// other cases in that class.
fn deadline_params_are_valid(runtime: u64, deadline: u64, period: u64) -> bool {
    // deadline != 0
    if deadline == 0 {
        return false;
    }
    // The kernel truncates DL_SCALE (10) bits, so runtime must be at least that
    // big to survive the truncation.
    if runtime < (1u64 << 10) {
        return false;
    }
    // The MSB is reserved for wrap-around and sign handling.
    if deadline & (1u64 << 63) != 0 || period & (1u64 << 63) != 0 {
        return false;
    }
    // A zero period means "same as the deadline".
    let period = if period == 0 { deadline } else { period };
    // runtime <= deadline <= period
    runtime <= deadline && deadline <= period
}

/// Apply `sched_copy_attr`'s size rules to the `size` the guest declared.
///
/// `Ok(n)` is the effective size to copy with; `Err(())` means the request is
/// refused with E2BIG *and* the kernel first writes its own struct size back
/// into `uattr->size`, so the caller owes that store.
///
/// The zero case is not a mistake: the kernel carries an explicit ABI
/// compatibility quirk, `if (!size) size = SCHED_ATTR_SIZE_VER0;`, so a
/// zero-sized request is a well-formed VER0 request and succeeds.
fn sched_attr_effective_size(declared: u32) -> Result<u32, ()> {
    let size = if declared == 0 {
        SCHED_ATTR_SIZE_VER0
    } else {
        declared
    };
    if !(SCHED_ATTR_SIZE_VER0..=sched_attr_max_size()).contains(&size) {
        return Err(());
    }
    Ok(size)
}

/// The descriptor fields this handler inspects, decoded from the guest's bytes.
#[derive(Clone, Copy, Debug)]
struct SchedAttrFields {
    policy: u32,
    sched_flags: u64,
    priority: u32,
    runtime: u64,
    deadline: u64,
    period: u64,
}

/// The checks that run in `sched_copy_attr` and in the `sched_setattr` wrapper,
/// i.e. everything the kernel decides *before* it looks the target pid up.
///
/// `size` is the effective size from [`sched_attr_effective_size`], so the
/// util-clamp rule can be stated in the same terms the kernel uses.
///
/// Measured: with a pid that does not exist, both of these still report their
/// own errno rather than ESRCH, which is what places them on this side of the
/// lookup.
fn validate_sched_attr_before_lookup(size: u32, attr: &SchedAttrFields) -> Result<(), Errno> {
    // `sched_copy_attr`: util-clamp lives past the VER0 tail, so asking for it
    // with a VER0 buffer is incoherent.
    if attr.sched_flags & SCHED_FLAG_UTIL_CLAMP != 0 && size < SCHED_ATTR_SIZE_VER1 {
        return Err(Errno::EINVAL);
    }
    // `sched_setattr`: the policy is compared as a *signed* int, and this test
    // sits above the KEEP_POLICY substitution below, so the sign bit is refused
    // even when the policy field is otherwise ignored.
    if (attr.policy as i32) < 0 {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

/// The checks inside `__sched_setscheduler`, i.e. everything the kernel decides
/// *after* it has resolved the target pid.
///
/// Measured: with a pid that does not exist, every rule here reports ESRCH
/// instead, which is what places them on this side of the lookup.
fn validate_sched_attr_after_lookup(attr: &SchedAttrFields) -> Result<(), Errno> {
    // `sched_setattr` rewrites the policy to SETPARAM_POLICY (-1) when
    // KEEP_POLICY is set, and `__sched_setscheduler` then takes its
    // `policy < 0` branch. That branch does not skip the policy-dependent
    // rules -- it REUSES THE TASK'S CURRENT POLICY and applies them against
    // that. `valid_policy()` is the only thing it skips, which is why an
    // undefined value in the ignored field still passes.
    //
    // Detcore's current policy is not unknown: `handle_sched_getattr` reports
    // SCHED_OTHER, nice 0, priority 0 for every thread, unconditionally, and
    // that is the whole of the guest-visible scheduling state this sandbox
    // exposes. So KEEP_POLICY substitutes SCHED_OTHER here. Treating it as
    // "no policy" and skipping the rules accepted, for instance,
    // KEEP_POLICY with sched_priority=1, which Linux refuses because a
    // non-real-time current policy requires priority 0.
    //
    // These two sites must stay in step: if `handle_sched_getattr` ever
    // reports a different virtual policy, this substitution follows it.
    let policy = if attr.sched_flags & SCHED_FLAG_KEEP_POLICY != 0 {
        Some(VIRTUAL_CURRENT_POLICY)
    } else {
        if !is_valid_sched_policy(attr.policy) {
            return Err(Errno::EINVAL);
        }
        Some(attr.policy)
    };
    // No undefined sched_flags bits.
    if attr.sched_flags & !SCHED_FLAG_ALL != 0 {
        return Err(Errno::EINVAL);
    }
    // Valid priorities are 1..=MAX_RT_PRIO-1 for the real-time policies and
    // exactly 0 for every other policy, so the priority and the policy have to
    // agree; the kernel states that as `rt_policy(policy) != (prio != 0)`.
    if attr.priority > MAX_RT_PRIO - 1 {
        return Err(Errno::EINVAL);
    }
    if let Some(policy) = policy {
        if is_rt_policy(policy) != (attr.priority != 0) {
            return Err(Errno::EINVAL);
        }
        if policy == SCHED_DEADLINE
            && !deadline_params_are_valid(attr.runtime, attr.deadline, attr.period)
        {
            return Err(Errno::EINVAL);
        }
    }
    Ok(())
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-881)
fn virtual_ioprio(which: libc::c_int) -> Result<i64, Errno> {
    match which {
        IOPRIO_WHO_PROCESS => Ok(0),
        IOPRIO_WHO_PGRP | IOPRIO_WHO_USER => Ok(i64::from(IOPRIO_DEFAULT_EFFECTIVE)),
        _ => Err(Errno::EINVAL),
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaitidSigchldFields {
    pid: libc::pid_t,
    uid: libc::uid_t,
    status: libc::c_int,
    utime: libc::c_long,
    stime: libc::c_long,
}

#[repr(C)]
union WaitidSiginfoFields {
    _alignment: *mut libc::c_void,
    #[allow(dead_code)]
    sigchld: WaitidSigchldFields,
}

#[repr(C)]
struct WaitidSiginfoHead {
    _base: [libc::c_int; 3],
    fields: WaitidSiginfoFields,
}

fn wait_status_is_termination(status: libc::c_int) -> bool {
    libc::WIFEXITED(status) || libc::WIFSIGNALED(status)
}

fn waitid_code_is_termination(code: libc::c_int) -> bool {
    matches!(code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED)
}

/// Extra blocking-wait scratch, reserved only when the frame the wait
/// already has holds no slot the guest's outputs don't cover. With it the
/// waitid frame is 304 bytes against at most 272 of outputs, and the
/// wait4 frame 176 against 148, which leaves an eight-byte slot however
/// the outputs are placed. An ordinary wait, whose outputs alias nothing,
/// keeps the frame it always had.
const MASK_RESTORE_SCRATCH: usize = 128;

// Stack::reserve panics on overflow. All the waitid allocations are whole
// words. The blocking form also pushes two signal masks and an action;
// the mask-restore scratch is checked where it's reserved, since only
// an aliasing output needs it.
fn waitid_fits(stack: &impl Stack, blocking: bool) -> bool {
    let masks = if blocking {
        2 * size_of::<KernelSigset>() + size_of::<KernelSigaction>()
    } else {
        0
    };
    stack.capacity().saturating_sub(stack.size()) >= masks + size_of::<GuestSiginfo>()
}

/// An eight-byte slot inside `scratch` that overlaps no guest output
/// span, or `None` when the outputs cover the frame. The blocking waits
/// reserve enough scratch that a slot always exists
/// (`MASK_RESTORE_SCRATCH`); the search itself makes no such assumption.
fn mask_restore_slot(scratch: (usize, usize), outputs: &[(usize, usize)]) -> Option<usize> {
    let (start, end) = scratch;
    (start..=end.saturating_sub(size_of::<KernelSigset>())).find(|&at| {
        end - start >= size_of::<KernelSigset>()
            && outputs.iter().all(|&(output, length)| {
                length == 0
                    || at + size_of::<KernelSigset>() <= output
                    || at >= output.saturating_add(length)
            })
    })
}

/// The whole committed scratch frame, whichever way this backend's
/// scratch grows.
fn scratch_range(spans: &[(usize, usize)]) -> (usize, usize) {
    (
        spans.iter().map(|&(at, _)| at).min().expect("a frame"),
        spans
            .iter()
            .map(|&(at, length)| at + length)
            .max()
            .expect("a frame"),
    )
}

/// The spans a waitid's guest outputs occupy: the whole `siginfo_t`,
/// whose padding and tail Linux leaves alone, and the whole `rusage`,
/// which an error leaves alone. A null output is an empty span.
fn waitid_output_spans(call: syscalls::Waitid) -> [(usize, usize); 2] {
    [
        call.info()
            .map_or((0, 0), |info| (info.as_raw(), size_of::<GuestSiginfo>())),
        call.rusage().map_or((0, 0), |rusage| {
            (rusage.as_raw(), size_of::<libc::rusage>())
        }),
    ]
}

/// Extend `scratch` with the restore reservation when no slot in it is
/// free, or answer `None` when the stack hasn't room for that either.
/// The frame's addresses are known before commit, so an ordinary wait
/// pays nothing for a guarantee only aliasing outputs need.
fn scratch_with_restore_slot(
    stack: &mut impl Stack,
    scratch: (usize, usize),
    outputs: &[(usize, usize)],
) -> Option<(usize, usize)> {
    if mask_restore_slot(scratch, outputs).is_some() {
        return Some(scratch);
    }
    if stack.capacity().saturating_sub(stack.size()) < MASK_RESTORE_SCRATCH {
        return None;
    }
    let extra = stack.reserve::<[u64; MASK_RESTORE_SCRATCH / 8]>();
    Some(scratch_range(&[
        (scratch.0, scratch.1 - scratch.0),
        (extra.as_raw(), MASK_RESTORE_SCRATCH),
    ]))
}

fn wait4_output_spans(call: syscalls::Wait4) -> [(usize, usize); 2] {
    [
        call.wstatus()
            .map_or((0, 0), |status| (status.as_raw(), size_of::<libc::c_int>())),
        call.rusage().map_or((0, 0), |rusage| {
            (rusage.as_raw(), size_of::<libc::rusage>())
        }),
    ]
}

const WAITID_SCRATCH: &str = "waitid needs writable scratch space to observe child events";
const WAIT4_SCRATCH: &str = "wait4 needs writable scratch below the guest stack";
const WAITID_UNORDERED_POLL: &str =
    "waitid cannot confirm consumption for a null WNOHANG poll without sequential child tracking";

/// Keep both guest outputs out of all probes. A consuming kernel wait
/// takes effect before either output can fault, and WNOHANG needs si_pid
/// even when the caller omitted infop.
fn waitid_probe(call: syscalls::Waitid, info: AddrMut<GuestSiginfo>) -> syscalls::Waitid {
    call.with_info(Some(info.cast())).with_rusage(None)
}

/// Linux kernel/exit.c, SYSCALL_DEFINE5(waitid): six put_user stores in
/// order. Leave the union padding and all bytes after si_status alone.
/// `MemoryAccess::write_value` lands each word whole or not at all on
/// the Tool memories that enter this path, so the stores before a fault
/// stay and the faulting word does not change.
fn copy_waitid_info(
    memory: &mut impl MemoryAccess,
    call: syscalls::Waitid,
    info: &GuestSiginfo,
) -> Result<(), Errno> {
    use std::mem::offset_of;

    let Some(out) = call.info() else {
        return Ok(());
    };
    const CHILD: usize = offset_of!(WaitidSiginfoHead, fields);
    let (pid, uid, status) = (info.pid(), info.uid(), info.status());
    for (offset, word) in [
        (offset_of!(libc::siginfo_t, si_signo), info.signo()),
        (offset_of!(libc::siginfo_t, si_errno), info.errno()),
        (offset_of!(libc::siginfo_t, si_code), info.code()),
        (CHILD + offset_of!(WaitidSigchldFields, pid), pid),
        (CHILD + offset_of!(WaitidSigchldFields, uid), uid as i32),
        (CHILD + offset_of!(WaitidSigchldFields, status), status),
    ] {
        let address = out
            .as_raw()
            .checked_add(offset)
            .and_then(AddrMut::from_raw)
            .ok_or(Errno::EFAULT)?;
        memory.write_value(address, &word)?;
    }
    Ok(())
}

/// An error Linux's waitid itself answers. `sys_waitid` stores the six
/// zeroed fields on its way out whatever the error is, so a faulting
/// `infop` wins over the selector error, the stores before the fault
/// stay, and a null `infop` copies nothing. Rusage is not touched.
///
/// The typed refusals for a wait Hermit cannot service at all do not
/// come through here, and that is a decision rather than an omission:
/// Linux never answered a wait with no scratch, an unordered poll, or
/// a nested namespace Hermit cannot translate, so there is no copyout
/// to mirror, and a faulting output must not turn the refusal into a
/// kernel-looking EFAULT. A descriptor Detcore cannot classify is the
/// other way, because the emulated path copies out for its matching
/// refusal and the backends should not disagree about the buffer. The
/// errnos a proven host descriptor answers there aren't refusals at
/// all — EBADF and ECHILD are Linux's, and EOPNOTSUPP names a stable
/// pidfd Detcore can't retain — so they carry the copyout too.
fn waitid_error(memory: &mut impl MemoryAccess, call: syscalls::Waitid, errno: Errno) -> Error {
    match copy_waitid_info(memory, call, &GuestSiginfo::zeroed()) {
        Ok(()) => errno.into(),
        Err(fault) => fault.into(),
    }
}

/// Linux's `kernel_waitid_prepare` (kernel/exit.c), in its order: the
/// options before the selector, so a bad option bit answers EINVAL even
/// where the pid names no child, and then a selector Linux does not
/// have, or an id its selector excludes. Running this at entry is also
/// what keeps an unknown selector from reaching a kernel probe, whose
/// scratch output would have hidden the guest's copyout.
fn validate_waitid_arguments(call: syscalls::Waitid) -> Result<(), Errno> {
    let event_options = libc::WEXITED | libc::WSTOPPED | libc::WCONTINUED;
    let allowed_options = event_options
        | libc::WNOHANG
        | libc::WNOWAIT
        | libc::__WNOTHREAD
        | libc::__WALL
        | libc::__WCLONE;
    if call.options() & event_options == 0 || call.options() & !allowed_options != 0 {
        return Err(Errno::EINVAL);
    }
    match call.which() {
        which if which == libc::P_ALL as i32 => Ok(()),
        which if which == libc::P_PID as i32 && call.pid() > 0 => Ok(()),
        which if which == libc::P_PGID as i32 && call.pid() >= 0 => Ok(()),
        // Linux refuses a negative descriptor before it looks one up.
        which if which == libc::P_PIDFD as i32 && call.pid() >= 0 => Ok(()),
        _ => Err(Errno::EINVAL),
    }
}

/// `child` is the task `info_value.pid()` names (`Detcore::task_of_guest_pid`).
fn finish_waitid_result<T, G>(
    guest: &mut G,
    call: syscalls::Waitid,
    value: i64,
    mut info_value: GuestSiginfo,
    child: DetPid,
    consumed: &mut Option<DetPid>,
) -> Result<i64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    // waitid writes either zeroed output or the SIGCHLD siginfo_t variant.
    let child_pid = info_value.pid();
    if child_pid != 0 {
        if call.options() & libc::WNOWAIT == 0 && waitid_code_is_termination(info_value.code()) {
            guest.thread_state_mut().reap_child_process_cpu_time(child);
            // Neither output fault undoes the physical reap.
            *consumed = Some(child);
        }
        if let Some(rusage) = call.rusage() {
            // Host CPU and scheduling counters are not deterministic.
            write_rusage(&mut guest.memory(), rusage, &ReportedUsage::ZERO)?;
        }
    }
    info_value.clear_cpu_accounting();
    copy_waitid_info(&mut guest.memory(), call, &info_value)?;
    Ok(value)
}

#[derive(Debug, Eq, PartialEq)]
enum ExactWaitPollDecision {
    ChildReady,
    AwaitPhysicalExit,
    ReapAfterLogicalExit,
    Interrupted,
    Retry,
}

fn exact_wait_poll_decision(
    child_ready: bool,
    signaled: bool,
    lifecycle: Option<ExactChildWaitState>,
) -> ExactWaitPollDecision {
    if child_ready {
        ExactWaitPollDecision::ChildReady
    } else if lifecycle == Some(ExactChildWaitState::PhysicalExitPending) {
        ExactWaitPollDecision::AwaitPhysicalExit
    } else if matches!(
        lifecycle,
        Some(ExactChildWaitState::LogicallyExited | ExactChildWaitState::PhysicallyExited)
    ) {
        ExactWaitPollDecision::ReapAfterLogicalExit
    } else if signaled {
        ExactWaitPollDecision::Interrupted
    } else {
        ExactWaitPollDecision::Retry
    }
}

/// A pending signal interrupts a stale wait only while a child remains.
/// When the stale child was the last one, Linux answers ECHILD, and the
/// callers break with it before asking this.
fn stale_any_wait_must_interrupt(
    signaled: bool,
    next_ready: Option<DetPid>,
    still_has_child: bool,
) -> bool {
    still_has_child && signaled && next_ready.is_none()
}

fn terminal_child_wait_spec(
    selector: ChildWaitSelector,
    caller: DetTid,
    options: libc::c_int,
) -> ChildWaitSpec {
    let exit_class = if options & libc::__WALL != 0 {
        ChildWaitExitClass::Any
    } else if options & libc::__WCLONE != 0 {
        ChildWaitExitClass::Clone
    } else {
        ChildWaitExitClass::Sigchld
    };
    ChildWaitSpec {
        selector,
        owner: (options & libc::__WNOTHREAD != 0).then_some(caller),
        exit_class,
    }
}

fn validate_wait4_arguments(pid: libc::pid_t, options: WaitPidFlag) -> Result<(), Errno> {
    let allowed_options = WaitPidFlag::WNOHANG
        | WaitPidFlag::WUNTRACED
        | WaitPidFlag::WCONTINUED
        | WaitPidFlag::__WNOTHREAD
        | WaitPidFlag::__WCLONE
        | WaitPidFlag::__WALL;

    // Linux kernel/exit.c:kernel_wait4 rejects unknown option bits before it
    // interprets the pid selector.
    if options.bits() & !allowed_options.bits() != 0 {
        return Err(Errno::EINVAL);
    }
    // The same function returns ESRCH for INT_MIN before looking for children,
    // because negating that selector is not representable as a pid_t.
    if pid == libc::pid_t::MIN {
        return Err(Errno::ESRCH);
    }
    Ok(())
}

// A serial emulated child wait (today KVM) represents terminal events only, including the terminal subset
// of WUNTRACED. `__WNOTHREAD` is enforced by the logical owner filter in
// `terminal_child_wait_spec`, and exact-child completion strips it before
// the backend call. Keep unsupported and unknown low-int bits on the
// backend's prevalidation path; they must not select or consume a logical
// child.
pub(super) fn wait4_uses_terminal_selector(
    options: WaitPidFlag,
    serial_emulated_wait: bool,
) -> bool {
    if serial_emulated_wait {
        options.bits() & !(libc::WNOHANG | libc::WUNTRACED | libc::__WNOTHREAD) == 0
    } else {
        !options.intersects(
            WaitPidFlag::WUNTRACED
                | WaitPidFlag::WCONTINUED
                | WaitPidFlag::__WCLONE
                | WaitPidFlag::__WALL,
        )
    }
}

/// The one completion order a backend that emulates child waits
/// (`BackendCapabilities::emulates_child_waits`) needs for both wait4 and
/// waitid, split around the backend's exact-child call.
///
/// Backend waitability precedes the child's final owner-hook CPU prefix, so
/// the caller first waits, under its retained grant and birth-owned identity,
/// for that publication. No new scheduler turn or user-memory identity read
/// occurs.
pub(super) async fn await_selected_child_cpu_publication<G, T>(
    guest: &mut G,
    child: DetPid,
    call: &str,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    if guest
        .thread_state()
        .wait_for_child_cpu_publication(child)
        .await
    {
        Ok(())
    } else {
        Err(Error::Tool(anyhow::anyhow!(
            "emulated {call} selected child has no owned final CPU publication"
        )))
    }
}

/// After the backend's exact-child call consumed `child` (it returned the
/// child, or EFAULT after selecting it), retire it: reap its final CPU time
/// and consume Detcore's logical wait. Shared by wait4 and waitid.
pub(super) async fn retire_selected_child<G, T>(
    guest: &mut G,
    child: DetPid,
    call: &str,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    guest.thread_state_mut().reap_child_process_cpu_time(child);
    if consume_child_wait(guest, child).await {
        Ok(())
    } else {
        Err(Error::Tool(anyhow::anyhow!(
            "emulated {call} selected child was not logically consumed"
        )))
    }
}

pub(super) async fn complete_selected_emulated_wait4<G, T>(
    guest: &mut G,
    call: syscalls::Wait4,
    child: DetPid,
) -> Result<i64, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    await_selected_child_cpu_publication(guest, child, "wait4").await?;
    // Selection already applied `__WNOTHREAD` through the logical owner
    // filter; the backend's raw wait4 accepts only WNOHANG and WUNTRACED.
    // Keep exactly those, as the waitid exact-child completion does.
    let exact = call
        .with_pid(child.as_raw())
        .with_options(WaitPidFlag::from_bits_retain(
            call.options().bits() & (libc::WNOHANG | libc::WUNTRACED),
        ));
    let result = guest.inject(exact).await;
    match result {
        Ok(pid) if pid == i64::from(child.as_raw()) => {}
        // The supported KVM wait4 selects/consumes before either status or
        // rusage copyout. EFAULT therefore consumed this exact child too.
        Err(Errno::EFAULT) => {}
        unexpected => {
            return Err(Error::Tool(anyhow::anyhow!(
                "emulated wait4 selected-child invariant failed: {unexpected:?} for {child}"
            )));
        }
    }
    retire_selected_child(guest, child, "wait4").await?;
    result.map_err(Error::from)
}

fn child_wait_can_retry_after_stale(spec: ChildWaitSpec) -> bool {
    !matches!(spec.selector, ChildWaitSelector::Exact(_))
}

pub(super) type KernelSigset = u64;
pub(super) const KERNEL_SIGSET_SIZE: usize = std::mem::size_of::<KernelSigset>();

fn signal_is_blocked(mask: &KernelSigset, signal: SigWrapper) -> bool {
    let raw_signal = signal.raw();
    (1..=KernelSigset::BITS as i32).contains(&raw_signal)
        && mask & (1_u64 << (raw_signal as u32 - 1)) != 0
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable)]
pub(super) struct KernelSigaction {
    pub(super) handler: u64,
    pub(super) flags: u64,
    pub(super) restorer: u64,
    pub(super) mask: KernelSigset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WaitSignalDisposition {
    Interrupt,
    Restart,
}

fn signal_default_disposition_does_not_interrupt_child_wait(signal: SigWrapper) -> bool {
    matches!(
        signal.raw(),
        libc::SIGCHLD | libc::SIGCONT | libc::SIGURG | libc::SIGWINCH
    )
}

/// Whether `signal`'s default action ends the process, by terminating it or
/// dumping core (signal(7)): every signal except those whose default is to be
/// ignored, to stop or to continue. SIGKILL, which no handler or callback
/// sees, is left out as well. On DBT, real-time signals do not reach
/// Detcore's signal path today (<https://github.com/rrnewton/hermit/issues/4192>).
fn signal_default_action_ends_the_process(signal: SigWrapper) -> bool {
    !matches!(
        signal.raw(),
        libc::SIGCHLD
            | libc::SIGCONT
            | libc::SIGURG
            | libc::SIGWINCH
            | libc::SIGSTOP
            | libc::SIGTSTP
            | libc::SIGTTIN
            | libc::SIGTTOU
            | libc::SIGKILL
    )
}

/// Whether a run may retire a process's other threads in the turn that
/// delivers a signal ending the process (`Scheduler::commit_fatal_delivery`):
/// its threads are serialized, the kernel's signal state is the guest's own,
/// from which the delivering thread reads that the kernel carries the default
/// action out, and no gdbserver is attached, whose client decides the signal
/// when it resumes the thread.
pub(crate) fn retires_others_at_fatal_delivery(cfg: &Config) -> bool {
    cfg.sequentialize_threads && cfg.backend.kernel_signal_state_is_guests && !cfg.gdbserver
}

/// Whether delivering `signal` to the calling thread now ends its process,
/// by an action left at a default that terminates or dumps core: `None` when
/// it does not, else whether the kernel's signal state also shows that
/// resuming the thread with `signal` carries the action out
/// ([`KernelSignalState::delivery_carries_out_a_fatal_default`]), asked only
/// when `may_retire_others`. Detcore's copy of the dispositions answers the
/// first question without a read for most deliveries (a handled or ignored
/// signal); the kernel's state is read at most once.
pub(crate) fn fatal_default_delivery<G, T>(
    guest: &G,
    signal: i32,
    may_retire_others: bool,
) -> Option<bool>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    match fatal_delivery_observation(guest, signal, may_retire_others) {
        FatalDeliveryObservation::Fatal { may_retire_others } => Some(may_retire_others),
        FatalDeliveryObservation::Nonfatal | FatalDeliveryObservation::Unknown => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FatalDeliveryObservation {
    Nonfatal,
    Fatal { may_retire_others: bool },
    Unknown,
}

/// Keep unavailable native/copy evidence distinct from a known nonfatal
/// disposition. The old scheduler decision retains its exact Option mapping.
pub(crate) fn fatal_delivery_observation<G, T>(
    guest: &G,
    signal: i32,
    may_retire_others: bool,
) -> FatalDeliveryObservation
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let copied = super::signal_shadow::copied_dispositions_for(guest, signal)
        .map(|copied| default_action_ends_process(copied.ignored, copied.caught, signal));
    if copied == Some(false) {
        return FatalDeliveryObservation::Nonfatal;
    }
    let kernel = (copied.is_none() || may_retire_others)
        .then(|| crate::syscalls::read_guest_thread_signal_state(guest).ok())
        .flatten();
    match copied.or_else(|| kernel.map(|state| state.default_action_ends_process(signal))) {
        Some(true) => FatalDeliveryObservation::Fatal {
            may_retire_others: may_retire_others
                && kernel.is_some_and(|state| state.delivery_carries_out_a_fatal_default(signal)),
        },
        Some(false) => FatalDeliveryObservation::Nonfatal,
        None => FatalDeliveryObservation::Unknown,
    }
}

fn signal_has_uncatchable_default_disposition(signal: SigWrapper) -> bool {
    matches!(signal.raw(), libc::SIGKILL | libc::SIGSTOP)
}

pub(super) async fn wait_signal_disposition<G, T>(
    guest: &mut G,
    status: ResumeStatus,
    guest_signal_mask: &KernelSigset,
    action_addr: AddrMut<'_, KernelSigaction>,
    inspect_action: bool,
) -> Result<Option<WaitSignalDisposition>, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let ResumeStatus::Signaled(signals) = status else {
        return Ok(None);
    };
    let Some(mut signals) = signals else {
        return Ok(Some(WaitSignalDisposition::Interrupt));
    };
    signals.sort_by_key(|signal| signal.raw());
    for signal in signals {
        if signal_is_blocked(guest_signal_mask, signal) {
            continue;
        }
        if signal_has_uncatchable_default_disposition(signal) {
            return Ok(Some(WaitSignalDisposition::Interrupt));
        }
        if !inspect_action {
            return Ok(Some(WaitSignalDisposition::Interrupt));
        }
        let call = syscalls::RtSigaction::new()
            .with_signum(signal.raw())
            .with_action(None)
            .with_old_action(Some(action_addr.cast()))
            .with_sigsetsize(std::mem::size_of::<u64>());
        guest.inject_with_retry(call).await?;
        let action: KernelSigaction = guest.memory().read_value(action_addr)?;
        if action.handler == libc::SIG_IGN as u64
            || action.handler == libc::SIG_DFL as u64
                && signal_default_disposition_does_not_interrupt_child_wait(signal)
        {
            continue;
        }
        return Ok(Some(
            if action.handler != libc::SIG_DFL as u64 && action.flags & libc::SA_RESTART as u64 != 0
            {
                WaitSignalDisposition::Restart
            } else {
                WaitSignalDisposition::Interrupt
            },
        ));
    }
    Ok(None)
}

/// The signals a precise futex wait holds in its own check after a wake:
/// `SIGCHLD` and every signal a host-timed source can post (`host_timed`),
/// except a signal the scheduler committed to it at the wake (`committed`)
/// that no host-timed source can post too
/// (https://github.com/rrnewton/hermit/issues/4005).
pub(crate) fn futex_wait_held_after_wake(
    host_timed: KernelSigset,
    committed: KernelSigset,
) -> KernelSigset {
    (kernel_sigset_bit(libc::SIGCHLD) | host_timed) & !(committed & !host_timed)
}

/// The signals that end a precise futex wait at its own check: those pending
/// and interrupting it (`interrupting`) that it does not hold (`held`), or,
/// when there are none, a guest's thread-directed `SIGCHLD` in its private
/// queue that the schedule recorded (`PrivatePending`). Such a copy may have
/// been sent before this wait parked, and the drain that ends a parked wait for
/// it never saw this wait, so only this check can. `/proc` cannot tell it from
/// a copy a host-timed source posted, so its bit only prompts the question
/// (https://github.com/rrnewton/hermit/issues/4132).
///
/// A pending copy Linux discarded when it was sent does not end the wait,
/// whatever handler exists now: the scheduler's record of such copies
/// (`DiscardedSignalControl::Bits`) is subtracted, per queue, from every
/// signal (`without_discarded`,
/// <https://github.com/rrnewton/hermit/issues/4293>).
pub(crate) async fn futex_wait_pending_signals<G, T>(
    guest: &mut G,
    state: &KernelSignalState,
    interrupting: KernelSigset,
    held: KernelSigset,
    host_timed: KernelSigset,
    committed: KernelSigset,
) -> KernelSigset
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let pending = without_discarded(guest, state, interrupting & !held, committed).await;
    let sigchld = kernel_sigset_bit(libc::SIGCHLD) & !host_timed;
    if pending == 0
        && interrupting & state.thread_pending & held & sigchld != 0
        && matches!(
            crate::tool_global::child_exit_sigchld(
                guest,
                crate::scheduler::child_exit_sigchld::ChildExitSigchldControl::PrivatePending,
            )
            .await,
            crate::scheduler::child_exit_sigchld::ChildExitSigchldAnswer::Placed(true)
        )
    {
        return sigchld;
    }
    pending
}

/// `pending`, a set of this thread's pending signals, without each one whose
/// only pending copies Linux discarded when they were sent, as the scheduler
/// recorded them (`scheduler::discarded_at_send`). Asks the scheduler only
/// when such a signal could be there.
///
/// No signal is exempt, not even one the wake's answer names: that answer
/// carries the drain's batch too, whose copy a sender may have flushed
/// (`SIG_IGN`) and sent again, discarded, before this check; Linux then has
/// no copy to deliver (the Claude re-check of the R2b-1 design, R4-1,
/// https://github.com/rrnewton/hermit/issues/4273). A copy the scheduler
/// itself sent kept clears its bit, so applying the record to it changes
/// nothing. `committed` is kept for the callers' hold and is not used here.
pub(crate) async fn without_discarded<G, T>(
    guest: &mut G,
    state: &KernelSignalState,
    pending: KernelSigset,
    committed: KernelSigset,
) -> KernelSigset
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    use crate::scheduler::discarded_at_send::DiscardedSignalAnswer;
    use crate::scheduler::discarded_at_send::DiscardedSignalControl;
    use crate::scheduler::discarded_at_send::STANDARD_SIGNALS;
    if pending & STANDARD_SIGNALS == 0
        || !crate::scheduler::discarded_at_send::records(guest.config())
    {
        return pending;
    }
    let DiscardedSignalAnswer::Bits { thread, process } =
        crate::tool_global::discarded_signal(guest, DiscardedSignalControl::Bits).await
    else {
        return pending;
    };
    with_kept_copies(state, thread, process, pending, committed)
}

/// `pending` without each signal whose only pending copies the record marks
/// as discarded at send (`thread` for the thread's queue, `process` for the
/// shared queue). The pure part of `without_discarded`. No signal is exempt,
/// not even one in `committed`, the set the wake's answer names, which can
/// hold a drain batch's copy that was flushed and sent again, discarded
/// (R4-1 of the R2b-1 design re-checks,
/// <https://github.com/rrnewton/hermit/issues/4273>).
pub(crate) fn with_kept_copies(
    state: &KernelSignalState,
    thread: u64,
    process: u64,
    pending: KernelSigset,
    committed: KernelSigset,
) -> KernelSigset {
    let _ = committed;
    let kept = (state.thread_pending & !thread) | (state.shared_pending & !process);
    pending & kept
}

/// The one-bit kernel sigset for `raw_signal` (1-based), or 0 when out of range.
pub(crate) fn kernel_sigset_bit(raw_signal: i32) -> KernelSigset {
    if (1..=KernelSigset::BITS as i32).contains(&raw_signal) {
        1_u64 << (raw_signal as u32 - 1)
    } else {
        0
    }
}

/// The exit signal that a child created by this clone-family call sends to
/// the calling process when it exits, at a moment set by host timing, as a
/// kernel sigset; 0 when there is none to hold. Linux sends a child's exit
/// signal to the process that created it. A thread (`CLONE_THREAD`) sends
/// none. SIGCHLD is already held in every gated wait. A `CLONE_PARENT` child
/// sends the caller's own exit signal to the caller's parent instead, and that
/// signal is SIGCHLD or was recorded for that parent when it created the
/// caller's process (a reparent to another process resets it to SIGCHLD).
pub(crate) fn clone_host_timed_signals(
    flags: CloneFlags,
    exit_signal: libc::c_int,
) -> KernelSigset {
    if flags.intersects(CloneFlags::CLONE_THREAD | CloneFlags::CLONE_PARENT)
        || exit_signal == libc::SIGCHLD
    {
        0
    } else {
        kernel_sigset_bit(exit_signal)
    }
}

/// One thread's signal state as the kernel reports it in
/// `/proc/<pid>/task/<tid>/status`.
///
/// The kernel is the authority for a guest thread's mask, dispositions, and
/// pending signals on backends that run the guest as real host threads. Reading
/// the state has no effect on the guest, unlike a probe syscall around which a
/// signal can be dequeued and held by the backend
/// (https://github.com/rrnewton/hermit/issues/3146).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct KernelSignalState {
    /// Signals pending for the thread or its whole thread group (`SigPnd | ShdPnd`).
    pub(crate) pending: KernelSigset,
    /// Signals pending on the thread's private queue (`SigPnd`).
    pub(crate) thread_pending: KernelSigset,
    /// Signals pending on the thread group's shared queue (`ShdPnd`).
    pub(crate) shared_pending: KernelSigset,
    /// The thread's current signal mask (`SigBlk`).
    pub(crate) blocked: KernelSigset,
    /// Signals whose disposition is `SIG_IGN` (`SigIgn`).
    pub(crate) ignored: KernelSigset,
    /// Signals with a handler installed (`SigCgt`).
    pub(crate) caught: KernelSigset,
}

impl KernelSignalState {
    /// The value of one of the three signal-mask fields of
    /// `/proc/<pid>/status` that these sets carry (`SigBlk`, `SigIgn` or
    /// `SigCgt`), for a reader that names the field as it names a `/proc`
    /// line; `None` for any other name.
    pub(crate) fn status_field(&self, field: &str) -> Option<KernelSigset> {
        match field {
            "SigBlk" => Some(self.blocked),
            "SigIgn" => Some(self.ignored),
            "SigCgt" => Some(self.caught),
            _ => None,
        }
    }
}

/// [`KernelSignalState::default_action_ends_process`] given only the
/// thread's ignored and caught sets, from wherever they come (the kernel's
/// `/proc` view or Detcore's copy, `signal_shadow::copied_dispositions`).
pub(crate) fn default_action_ends_process(
    ignored: KernelSigset,
    caught: KernelSigset,
    signal: i32,
) -> bool {
    let bit = kernel_sigset_bit(signal);
    let stops_or_continues = [
        libc::SIGSTOP,
        libc::SIGTSTP,
        libc::SIGTTIN,
        libc::SIGTTOU,
        libc::SIGCONT,
    ]
    .into_iter()
    .fold(0, |set, signal| set | kernel_sigset_bit(signal));
    signal == libc::SIGKILL
        || ((ignored | caught | default_ignored_signals() | stops_or_continues) & bit) == 0
}

/// The signals a process with dispositions `ignored` and `caught` discards
/// when they are generated and unblocked: those set to `SIG_IGN`, and the
/// default-ignored ones with no handler (`sig_task_ignored`).
pub(crate) fn ignored_at_generation(ignored: KernelSigset, caught: KernelSigset) -> KernelSigset {
    ignored | (default_ignored_signals() & !caught)
}

impl KernelSignalState {
    /// Parse the five signal lines of a `/proc/<pid>/task/<tid>/status`
    /// file, from its raw bytes. The file's `Name:` line is
    /// the thread's `comm`, which a guest may set to bytes that are not
    /// UTF-8 (`PR_SET_NAME` accepts any bytes); the five signal lines are
    /// ASCII, so no line but those five is decoded here.
    pub(crate) fn parse_bytes(status: &[u8]) -> Option<Self> {
        let mut thread_pending = None;
        let mut shared_pending = None;
        let mut state = KernelSignalState::default();
        let mut blocked = None;
        let mut ignored = None;
        let mut caught = None;
        for line in status.split(|byte| *byte == b'\n') {
            let Some(colon) = line.iter().position(|byte| *byte == b':') else {
                continue;
            };
            let (key, value) = (&line[..colon], &line[colon + 1..]);
            let slot = match key {
                b"SigPnd" => &mut thread_pending,
                b"ShdPnd" => &mut shared_pending,
                b"SigBlk" => &mut blocked,
                b"SigIgn" => &mut ignored,
                b"SigCgt" => &mut caught,
                _ => continue,
            };
            let value = std::str::from_utf8(value).ok()?.trim();
            *slot = Some(KernelSigset::from_str_radix(value, 16).ok()?);
        }
        state.thread_pending = thread_pending?;
        state.shared_pending = shared_pending?;
        state.pending = state.thread_pending | state.shared_pending;
        state.blocked = blocked?;
        state.ignored = ignored?;
        state.caught = caught?;
        Some(state)
    }

    /// The signal sets a backend reports for a task (`reverie::SignalSets`:
    /// `SigPnd`, `ShdPnd`, `SigBlk`, `SigIgn` and `SigCgt`, as Linux shows
    /// them in the task's status file), in this type's terms, as
    /// [`parse_bytes`](Self::parse_bytes) builds them from that file.
    pub(crate) fn from_backend_sets(sets: &reverie::SignalSets) -> Self {
        KernelSignalState {
            pending: sets.pending | sets.shared_pending,
            thread_pending: sets.pending,
            shared_pending: sets.shared_pending,
            blocked: sets.blocked,
            ignored: sets.ignored,
            caught: sets.caught,
        }
    }

    /// Signals whose delivery, while unblocked in `mask`, ends a blocking wait: a
    /// caught signal runs its handler, and a `SIG_DFL` signal terminates, dumps
    /// core, or stops the process. Ignored signals and the default-ignored
    /// `SIGCHLD`, `SIGCONT`, `SIGURG`, and `SIGWINCH` do not, and neither does the
    /// backend's own preemption signal.
    pub(crate) fn interrupting(&self, mask: KernelSigset) -> KernelSigset {
        let default_action = !(self.ignored | self.caught);
        (self.caught | (default_action & !default_ignored_signals()))
            & !mask
            & !kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32)
    }

    /// Signals Linux discards when they are generated while unblocked: those
    /// set to `SIG_IGN`, and the default-ignored `SIGCHLD`, `SIGCONT`, `SIGURG`
    /// and `SIGWINCH` while they have no handler (`sig_task_ignored`). A blocked
    /// signal is never discarded, since its disposition may change before it is
    /// unblocked. Under ptrace the kernel queues even these for the tracer, so
    /// the pending set alone does not show the discard.
    pub(crate) fn discarded_at_generation(&self) -> KernelSigset {
        self.ignored_at_generation() & !self.blocked
    }

    /// The signals [`discarded_at_generation`](Self::discarded_at_generation)
    /// names, before the mask: those set to `SIG_IGN`, and the default-ignored
    /// ones with no handler. A caller that knows a better mask than `SigBlk`
    /// (`scheduler::discarded_at_send`) applies its own.
    pub(crate) fn ignored_at_generation(&self) -> KernelSigset {
        ignored_at_generation(self.ignored, self.caught)
    }

    /// Whether delivering `signal` now ends the process: its disposition is
    /// `SIG_DFL` and its default action terminates or dumps core, not ignores,
    /// stops or continues. `SIGKILL` always does.
    pub(crate) fn default_action_ends_process(&self, signal: i32) -> bool {
        default_action_ends_process(self.ignored, self.caught, signal)
    }

    /// Whether resuming the thread from a delivery stop with `signal` makes
    /// the kernel carry out its default action and end the process: the
    /// thread does not block `signal`, which `ptrace_signal` would requeue,
    /// and [`Self::default_action_ends_process`].
    pub(crate) fn delivery_carries_out_a_fatal_default(&self, signal: i32) -> bool {
        self.blocked & kernel_sigset_bit(signal) == 0 && self.default_action_ends_process(signal)
    }

    /// The job-control stop signals `SIGTSTP`, `SIGTTIN`, and `SIGTTOU` whose
    /// disposition is still `SIG_DFL`.
    ///
    /// Linux does not stop a process for one of these when its process group is
    /// orphaned: `get_signal` discards the signal (`is_current_pgrp_orphaned`),
    /// and a wait it reached restarts as if no signal had arrived. Whether a
    /// group is orphaned depends on the parents and sessions of every process in
    /// it, which Detcore does not track.
    pub(crate) fn default_job_control_stops(&self) -> KernelSigset {
        [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU]
            .into_iter()
            .fold(0, |set, signal| set | kernel_sigset_bit(signal))
            & !(self.ignored | self.caught)
    }

    /// The signals that end a blocking wait under the guest's `mask`: those
    /// [`interrupting`](Self::interrupting) names, without the default job-control
    /// stops ([`default_job_control_stops`](Self::default_job_control_stops)) when
    /// `defers_default_stops` is set.
    ///
    /// A wait sets it when Linux's restart of the call keeps its deadline
    /// (`NonblockableSyscall::restart_keeps_deadline`): a `poll` with a positive
    /// timeout, and a timed futex wait. Detcore keeps that deadline for the
    /// kernel's restart only when the wait ends with `ERESTART_RESTARTBLOCK`, which
    /// a stop signal the backend holds does not (`held_signal_restart_errno`), so
    /// ending such a wait for a default stop that Linux discards in an orphaned
    /// process group could restart it with a fresh timeout, and it would return
    /// late. Left alone, the wait keeps its deadline, as on hermit main, and a stop
    /// that Linux does not discard takes effect when the call returns rather than
    /// when the signal arrives (https://github.com/rrnewton/hermit/issues/3358).
    /// `SIGSTOP`, a caught stop signal, and a fatal one still end the wait.
    pub(crate) fn interrupting_wait(
        &self,
        mask: KernelSigset,
        defers_default_stops: bool,
    ) -> KernelSigset {
        let interrupting = self.interrupting(mask);
        if defers_default_stops {
            interrupting & !self.default_job_control_stops()
        } else {
            interrupting
        }
    }

    /// Pending signals that would end a blocking wait under the guest's `mask`
    /// (see [`interrupting_wait`](Self::interrupting_wait)).
    pub(crate) fn pending_interrupting(
        &self,
        mask: KernelSigset,
        defers_default_stops: bool,
    ) -> KernelSigset {
        self.pending & self.interrupting_wait(mask, defers_default_stops)
    }

    /// The signal the kernel dequeues next for this thread while `mask` is
    /// blocked, and the queue it comes from, or `None` if no unblocked signal is
    /// pending.
    ///
    /// As in `dequeue_signal` and `next_signal` (`kernel/signal.c`), the thread's
    /// private queue goes before the thread group's shared queue, and within a
    /// queue a synchronous signal (`SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGTRAP`,
    /// `SIGFPE`, `SIGSYS`) goes before the lowest-numbered other one.
    pub(crate) fn next_dequeued(&self, mask: KernelSigset) -> Option<(i32, SignalQueue)> {
        let synchronous = SYNCHRONOUS_SIGNALS
            .into_iter()
            .fold(0, |set, signal| set | kernel_sigset_bit(signal));
        let first = |queued: KernelSigset| {
            let deliverable = queued & !mask;
            let preferred = if deliverable & synchronous != 0 {
                deliverable & synchronous
            } else {
                deliverable
            };
            (preferred != 0).then(|| preferred.trailing_zeros() as i32 + 1)
        };
        first(self.thread_pending)
            .map(|signal| (signal, SignalQueue::Thread))
            .or_else(|| first(self.shared_pending).map(|signal| (signal, SignalQueue::Shared)))
    }

    /// The signals pending on `queue`.
    pub(crate) fn queued(&self, queue: SignalQueue) -> KernelSigset {
        match queue {
            SignalQueue::Thread => self.thread_pending,
            SignalQueue::Shared => self.shared_pending,
        }
    }
}

/// The signals whose default action ignores them.
pub(crate) fn default_ignored_signals() -> KernelSigset {
    [libc::SIGCHLD, libc::SIGCONT, libc::SIGURG, libc::SIGWINCH]
        .into_iter()
        .fold(0, |set, signal| set | kernel_sigset_bit(signal))
}

/// The signals an instruction raises, which the kernel dequeues before any other
/// signal on the same queue (`SYNCHRONOUS_MASK` in `kernel/signal.c`).
const SYNCHRONOUS_SIGNALS: [i32; 6] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGTRAP,
    libc::SIGFPE,
    libc::SIGSYS,
];

/// One of a thread's two queues of pending signals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SignalQueue {
    /// The thread's private queue (`SigPnd`).
    Thread,
    /// The thread group's shared queue (`ShdPnd`).
    Shared,
}

/// Set once per Hermit process, by [`refuse_host_signal_state_reads`], when
/// the backend's guest thread IDs do not name host tasks (KVM): a host
/// `/proc/<pid>/task/<tid>/status` would then describe an unrelated host task,
/// if any, chosen by host thread-ID allocation, so its signal state must never
/// decide a guest-visible outcome. Every read that exists today is gated off on
/// such a backend by a capability (`Config::models_signal_targets`,
/// `supports_blocked_wait_signal_interruption` or one of the four capabilities
/// split out of it, `reports_child_exit_publication`, a
/// nested PID namespace, or the guard in
/// `restartable_internal_io_interrupting_signals`); this latch is the backstop
/// for a future path that misses its gate.
#[cfg(not(test))]
static HOST_SIGNAL_STATE_READS_REFUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// The latch for unit tests, per test thread, so that tests reading their
    /// own real `/proc` state run beside one that sets it.
    static HOST_SIGNAL_STATE_READS_REFUSED_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Whether a backend with `backend`'s capabilities forbids host `/proc` signal
/// state reads for its guest threads: exactly when its guest thread IDs do not
/// name host tasks (`procfs_inode::guest_tids_name_host_tasks`).
pub(crate) fn refuses_host_signal_state_reads(backend: &BackendCapabilities) -> bool {
    !crate::procfs_inode::guest_tids_name_host_tasks(backend, None)
}

/// Latch the refusal for this process when `backend` forbids host `/proc`
/// signal state reads ([`refuses_host_signal_state_reads`]). Called once, when
/// Detcore's global state is created for a run.
pub(crate) fn refuse_host_signal_state_reads(backend: &BackendCapabilities) {
    if !refuses_host_signal_state_reads(backend) {
        return;
    }
    #[cfg(not(test))]
    HOST_SIGNAL_STATE_READS_REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    HOST_SIGNAL_STATE_READS_REFUSED_FOR_TEST.with(|refused| refused.set(true));
}

/// Whether host `/proc` signal state reads are refused in this process
/// ([`refuse_host_signal_state_reads`]).
pub(crate) fn host_signal_state_reads_refused() -> bool {
    #[cfg(not(test))]
    {
        HOST_SIGNAL_STATE_READS_REFUSED.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(test)]
    {
        HOST_SIGNAL_STATE_READS_REFUSED_FOR_TEST.with(|refused| refused.get())
    }
}

/// Whether a host signal syscall that `site` would make to guest thread
/// `tid` of process `pid` (or to the process, where `tid` is its leader) is
/// refused: exactly where host signal state reads are
/// ([`host_signal_state_reads_refused`]), because the backend's guest thread
/// IDs do not name host tasks (KVM). There the number names an unrelated host
/// task, if any, chosen by host thread-ID allocation, or one of Hermit's own
/// (https://github.com/rrnewton/hermit/issues/4950), so the send must not
/// happen. A refusal is logged by name (`host-signal-send`) and the caller
/// skips the send, as a refused `/proc` read is skipped
/// ([`read_kernel_signal_state`]). This is the send latch of SIGSHARE's
/// design (section 7.3): every scheduler send on such a backend goes through
/// the backend's publication instead, and this backstop catches a path that
/// misses its gate. Only the test-only fault hooks log and go on; a send whose
/// signal the guest would see ends the run instead
/// ([`host_signal_send_refusal`]).
pub(crate) fn host_signal_send_refused(site: &str, pid: i32, tid: i32, signal: i32) -> bool {
    match host_signal_send_refusal(site, pid, tid, signal) {
        Some(refusal) => {
            error!("{}", refusal);
            true
        }
        None => false,
    }
}

/// [`host_signal_send_refused`]'s refusal as the message that ends the run, for
/// a send whose signal the guest would see: `None` where the send may be made.
/// Skipping such a send would silently lose a signal Linux delivers, a
/// different guest result than Linux's, which principle 6 forbids; so the
/// scheduler ends the run with it (`exit_on_scheduler_refusal`), as it ends
/// the run for its other refusals (the coord7 review of
/// <https://github.com/rrnewton/hermit/pull/5221>, finding 6).
pub(crate) fn host_signal_send_refusal(
    site: &str,
    pid: i32,
    tid: i32,
    signal: i32,
) -> Option<String> {
    host_signal_state_reads_refused().then(|| {
        format!(
            "HERMIT_REFUSAL host-signal-send: {} would send host signal {} to guest thread {} \
             (process {}): this backend's guest thread IDs do not name host tasks, so nothing \
             was sent",
            site, signal, tid, pid
        )
    })
}

/// Read `tid`'s signal state from the kernel.
///
/// On a backend whose guest thread IDs do not name host tasks
/// ([`host_signal_state_reads_refused`]) the read is refused with `ENOSYS`
/// before it reaches `/proc`: a caller that needs the state ends the run by
/// name (`BlockedWaitSignalError::StateUnreadable`), and one that treats an
/// unreadable state as unknown keeps its documented fallback. Either way no
/// unrelated host task's state reaches a decision.
pub(crate) fn read_kernel_signal_state(pid: Pid, tid: Pid) -> Result<KernelSignalState, Errno> {
    #[cfg(test)]
    if let Some(result) = signal_state_read_seam::scripted(pid, tid) {
        return result;
    }
    if host_signal_state_reads_refused() {
        static REPORTED: std::sync::Once = std::sync::Once::new();
        REPORTED.call_once(|| {
            error!(
                "refused a host /proc signal state read of guest thread {} (process {}): this \
                 backend's guest thread IDs do not name host tasks",
                tid.as_raw(),
                pid.as_raw()
            );
        });
        return Err(Errno::ENOSYS);
    }
    let status = status_files::read(pid, tid)?;
    KernelSignalState::parse_bytes(&status).ok_or(Errno::EIO)
}

/// Drop thread `tid`'s open status files (`status_files`). Called when the
/// thread exits; a later read of a reused TID opens the file afresh.
pub(crate) fn forget_thread_status(tid: Pid) {
    status_files::forget(tid);
}

/// Keep status files open from now on, in this process (`status_files`).
/// Only a process that never shares a guest's descriptor table may call this:
/// Hermit's own process, where Detcore traces the guest from outside. Detcore
/// linked into a guest (the in-guest runtimes) never calls it, so it reads the
/// path each time and no descriptor of its appears in the guest's table.
pub(crate) fn keep_status_files_open() {
    status_files::enable();
}

/// The raw bytes of a process's or thread's `/proc` status file, read
/// through the kept-descriptor cache (`status_files`): only the handle
/// is cached, bounded at that cache's capacity with the plain path read
/// beyond it, and every call preads the current contents from offset 0,
/// so no guest-visible state can go stale. A kept file stays bound to
/// the task's `struct pid` (Linux `fs/proc/base.c` `proc_single_show`
/// renders that task on every read): across an ordinary exec it reads
/// the same task afresh, and across a de_thread takeover
/// `exchange_tids` (`kernel/pid.c`, called from `fs/exec.c`'s
/// de_thread) moves that struct pid to the exec'ing thread, so the
/// held process file reads the new leader exactly as a fresh open
/// would, while the file for the exec'ing thread's old tid follows
/// that struct pid to the replaced leader and reads `ESRCH` once it
/// is released, so it is dropped. `None` when the file cannot be
/// read.
/// Callers that must refuse where guest thread IDs do not name host
/// tasks check [`host_signal_state_reads_refused`] themselves, as
/// before.
pub(crate) fn read_proc_status(pid: Pid, tid: Option<Pid>) -> Option<Vec<u8>> {
    match tid {
        Some(tid) => status_files::read(pid, tid).ok(),
        None => status_files::read_process(pid).ok(),
    }
}

/// Whether a status file for thread `tid` of process `pid` is kept open
/// now, for a test to prove a read went through the cache.
#[cfg(test)]
pub(crate) fn status_file_kept_for_test(pid: Pid, tid: Pid) -> bool {
    status_files::keeps(pid, tid)
}

/// `/proc/<pid>/task/<tid>/status`, kept open per traced thread, so that a
/// signal-state read is one pread(2) at offset 0 rather than an open(2),
/// read(2) and close(2). A gated wait reads its thread's state at every turn,
/// and every open(2) runs the host's file-open security hooks: measured on
/// 2026-10-24, Hermit spent 20.7% of its samples opening this file and 18.5% in
/// security_file_open alone, and on hosts where a BPF file-open hook takes its
/// slow path (a mount walk and a contended map update) the same opens made the
/// inherited-terminal poll tests of hermit-cli/tests/external_signal_interrupt.rs
/// spend six times their ordinary system CPU.
///
/// An open procfs task file stays bound to the task's `struct pid`: after
/// that task is released it reads ESRCH, never a later task given the same
/// number (a reused number gets a new `struct pid`; Linux `kernel/pid.c`).
/// So a failed read drops the entry and opens the path once more, which reads
/// exactly what reading the path did before this cache. At most `CAPACITY`
/// map-owned files are kept; that is the whole resource guarantee. It rests
/// on Hermit's own descriptor limit leaving that much headroom (the usual
/// soft limit is far above 256): under a descriptor limit already nearly
/// exhausted by other files, an open can still fail EMFILE, which these
/// readers report exactly as the same open failing did before the cache
/// (ESRCH here, then each caller's existing unreadable-state handling), and
/// no entry is retained from a failed open. Past capacity, reads open the
/// path as before.
///
/// Files are kept only once `enable` has run in the process, which Hermit's
/// own binary does at startup ([`keep_status_files_open`]). Where Detcore runs
/// inside the guest (liteinst, in-guest-trap, DBT, SaBRe), a kept file would
/// be a descriptor in the guest's own table, visible to it and inherited by its
/// children; there nothing enables keeping, every read is the plain byte
/// read of the path, and the map is never created (a `BTreeMap`,
/// so no hasher state either).
mod status_files {
    use std::collections::BTreeMap;
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;
    use std::sync::LazyLock;
    use std::sync::Mutex;

    use reverie::Pid;
    use reverie::syscalls::Errno;

    /// The most status files kept open at once.
    pub(super) const CAPACITY: usize = 256;

    /// The kept files, by (pid, tid).
    type Kept = BTreeMap<(i32, i32), Arc<File>>;

    static OPEN: LazyLock<Mutex<Kept>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

    /// Whether this process keeps files (`enable`).
    #[cfg(not(test))]
    static KEEPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[cfg(test)]
    thread_local! {
        /// The switch for unit tests, per test thread, so that a test that
        /// keeps no files runs beside one that keeps them.
        static KEEPS_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Keep files from now on (`keep_status_files_open`).
    pub(super) fn enable() {
        #[cfg(not(test))]
        KEEPS.store(true, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        KEEPS_FOR_TEST.with(|keeps| keeps.set(true));
    }

    fn enabled() -> bool {
        #[cfg(not(test))]
        {
            KEEPS.load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(test)]
        {
            KEEPS_FOR_TEST.with(|keeps| keeps.get())
        }
    }

    fn open() -> std::sync::MutexGuard<'static, Kept> {
        OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The whole file, read from offset 0. procfs regenerates a status file
    /// for every read that starts at offset 0. The bytes are returned
    /// undecoded: the `Name:` line is the thread's `comm`, which need not
    /// be UTF-8, and only the ASCII signal lines are parsed from them.
    fn read_whole(file: &File) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(4096);
        loop {
            let filled = bytes.len();
            bytes.resize(filled + 4096, 0);
            let read = file.read_at(&mut bytes[filled..], filled as u64)?;
            bytes.truncate(filled + read);
            if read == 0 {
                break;
            }
        }
        Ok(bytes)
    }

    #[cfg(test)]
    thread_local! {
        /// A test-only capacity override, so a test can prove the
        /// beyond-capacity fallback without keeping `CAPACITY` files.
        static CAPACITY_FOR_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    fn capacity() -> usize {
        #[cfg(test)]
        if let Some(capacity) = CAPACITY_FOR_TEST.with(|capacity| capacity.get()) {
            return capacity;
        }
        CAPACITY
    }

    #[cfg(test)]
    pub(super) fn set_capacity_for_test(capacity: Option<usize>) {
        CAPACITY_FOR_TEST.with(|cell| cell.set(capacity));
    }

    /// Which status file to read, constructed as a path only when the
    /// caller actually opens it: a cache hit formats no path and so
    /// allocates nothing beyond the status bytes themselves.
    enum StatusFile {
        Thread(Pid, Pid),
        Process(Pid),
    }

    impl StatusFile {
        /// The kept entry's key: thread files by `(pid, tid)`, the
        /// process file by `(pid, 0)`, a sentinel tid no thread has.
        fn key(&self) -> (i32, i32) {
            match self {
                StatusFile::Thread(pid, tid) => (pid.as_raw(), tid.as_raw()),
                StatusFile::Process(pid) => (pid.as_raw(), 0),
            }
        }

        fn path(&self) -> String {
            match self {
                StatusFile::Thread(pid, tid) => {
                    format!("/proc/{}/task/{}/status", pid.as_raw(), tid.as_raw())
                }
                StatusFile::Process(pid) => format!("/proc/{}/status", pid.as_raw()),
            }
        }
    }

    /// The status file `file`, kept under its key when keeping is
    /// enabled and the cache has room; a plain path read otherwise.
    /// A kept file that no longer reads is dropped and the path is
    /// opened once more, exactly as reading the path did before.
    fn read_key(file: StatusFile) -> Result<Vec<u8>, Errno> {
        if !enabled() {
            return std::fs::read(file.path()).map_err(|_| Errno::ESRCH);
        }
        let key = file.key();
        let kept = open().get(&key).cloned();
        if let Some(kept_file) = kept {
            if let Ok(bytes) = read_whole(&kept_file)
                && !bytes.is_empty()
            {
                return Ok(bytes);
            }
            open().remove(&key);
        }
        let opened = File::open(file.path()).map_err(|_| Errno::ESRCH)?;
        let bytes = read_whole(&opened).map_err(|_| Errno::ESRCH)?;
        let mut files = open();
        if files.len() < capacity() {
            files.insert(key, Arc::new(opened));
        }
        Ok(bytes)
    }

    /// Thread `tid`'s status file bytes. `ESRCH` when it cannot be read, as
    /// when the path could not be read before this cache.
    pub(super) fn read(pid: Pid, tid: Pid) -> Result<Vec<u8>, Errno> {
        read_key(StatusFile::Thread(pid, tid))
    }

    /// Process `pid`'s own status file bytes (`/proc/<pid>/status`, its
    /// leader's), kept under the sentinel tid 0, which no thread has.
    pub(super) fn read_process(pid: Pid) -> Result<Vec<u8>, Errno> {
        read_key(StatusFile::Process(pid))
    }

    /// Drop every kept file of thread `tid`, and the process entry keyed
    /// by it when `tid` is that process's leader. The process drop is
    /// not what makes a de_thread takeover correct: `exchange_tids`
    /// (Linux `kernel/pid.c`, from `fs/exec.c`'s de_thread) moves the
    /// leader's `struct pid` to the exec'ing thread, so the held process
    /// file already reads the new leader exactly as a fresh open would;
    /// dropping on the old leader's exit hook simply retires the entry
    /// with its thread entries.
    pub(super) fn forget(tid: Pid) {
        if !enabled() {
            return;
        }
        open().retain(|&(kept_pid, kept_tid), _| {
            kept_tid != tid.as_raw() && !(kept_tid == 0 && kept_pid == tid.as_raw())
        });
    }

    /// How many files are kept open now.
    #[cfg(test)]
    pub(super) fn kept() -> usize {
        open().len()
    }

    /// Whether a file of thread `tid` of process `pid` is kept open.
    #[cfg(test)]
    pub(super) fn keeps(pid: Pid, tid: Pid) -> bool {
        open().contains_key(&(pid.as_raw(), tid.as_raw()))
    }

    /// The kept file of thread `tid` of process `pid`, if one is kept, for a
    /// test to read without the fallback to the path.
    #[cfg(test)]
    pub(super) fn kept_file(pid: Pid, tid: Pid) -> Option<Arc<File>> {
        open().get(&(pid.as_raw(), tid.as_raw())).cloned()
    }

    /// `read_whole`, for tests.
    #[cfg(test)]
    pub(super) fn read_kept(file: &File) -> std::io::Result<Vec<u8>> {
        read_whole(file)
    }
}

/// Why a blocked wait ended the run instead of returning to the guest
/// (https://github.com/rrnewton/hermit/issues/3146). A wait call cannot return
/// the underlying error natively, and resuming the guest after the second
/// failure would leave every blockable signal blocked in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockedWaitSignalError {
    /// The thread still exists, but its signal state could not be read from
    /// `/proc` (`errno` is `ESRCH` for an unreadable file, `EIO` for one that
    /// does not parse).
    StateUnreadable { pid: Pid, tid: Pid, errno: Errno },
    /// The guest's own signal mask could not be put back after the wait blocked
    /// every signal. `last_error` is the last injected call's error.
    MaskNotRestored {
        pid: Pid,
        tid: Pid,
        attempts: usize,
        last_error: Option<Errno>,
    },
}

impl std::fmt::Display for BlockedWaitSignalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StateUnreadable { pid, tid, errno } => write!(
                f,
                "cannot read the signal state of guest thread {tid} (process {pid}) from \
                 /proc while it waits: {errno}"
            ),
            Self::MaskNotRestored {
                pid,
                tid,
                attempts,
                last_error,
            } => {
                write!(
                    f,
                    "cannot restore the signal mask of guest thread {tid} (process {pid}) \
                     after a blocked wait ({attempts} attempts"
                )?;
                if let Some(errno) = last_error {
                    write!(f, ", last error {errno}")?;
                }
                f.write_str("); it would resume with every signal blocked")
            }
        }
    }
}

impl std::error::Error for BlockedWaitSignalError {}

/// Whether thread `tid` of process `pid` no longer exists.
pub(crate) fn guest_thread_is_gone(pid: Pid, tid: Pid) -> bool {
    // SAFETY: signal 0 only checks that the thread exists and may be signalled.
    let result = unsafe { libc::syscall(libc::SYS_tgkill, pid.as_raw(), tid.as_raw(), 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Read `tid`'s signal state when `pid` may not be its thread group.
///
/// Reverie can report the creating process's pid for a process that a raw
/// `clone` without `CLONE_THREAD` created, so `/proc/<pid>/task/<tid>` does not
/// exist although the thread does. `/proc/<tid>/task/<tid>` names any live
/// thread, its own thread group's leader or not, so it is read before the
/// thread is taken to be gone (https://github.com/rrnewton/hermit/issues/3982).
pub(crate) fn read_thread_signal_state(pid: Pid, tid: Pid) -> Result<KernelSignalState, Errno> {
    read_kernel_signal_state(pid, tid).or_else(|error| {
        if pid == tid {
            Err(error)
        } else {
            read_kernel_signal_state(tid, tid)
        }
    })
}

/// Whether thread `tid` no longer exists, when `pid` may not be its thread
/// group ([`read_thread_signal_state`]). `tkill` names the thread without a
/// thread group, so a live thread under a wrong `pid` is not taken to be gone.
pub(crate) fn thread_is_gone(pid: Pid, tid: Pid) -> bool {
    if !guest_thread_is_gone(pid, tid) {
        return false;
    }
    // SAFETY: signal 0 only checks that the thread exists and may be signalled.
    let result = unsafe { libc::syscall(libc::SYS_tkill, tid.as_raw(), 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// [`read_wait_signal_state`] for a thread whose reported `pid` may not be its
/// thread group ([`read_thread_signal_state`]).
pub(crate) fn read_thread_wait_signal_state(
    pid: Pid,
    tid: Pid,
) -> Result<KernelSignalState, Error> {
    match read_thread_signal_state(pid, tid) {
        Ok(state) => Ok(state),
        Err(_) if thread_is_gone(pid, tid) => Err(Errno::ERESTARTNOINTR.into()),
        Err(errno) => Err(Error::Tool(anyhow::Error::new(
            BlockedWaitSignalError::StateUnreadable { pid, tid, errno },
        ))),
    }
}

/// Read the signal state of `tid`, which is stopped inside a blocked wait.
///
/// The read's own error never reaches the guest, because no wait call returns
/// `ESRCH` or `EIO` for it. If the thread no longer exists (it was killed while
/// it waited), the call ends with `ERESTARTNOINTR`, which no thread observes.
/// Otherwise the run ends with [`BlockedWaitSignalError::StateUnreadable`].
pub(crate) fn read_wait_signal_state(pid: Pid, tid: Pid) -> Result<KernelSignalState, Error> {
    match read_kernel_signal_state(pid, tid) {
        Ok(state) => Ok(state),
        Err(_) if guest_thread_is_gone(pid, tid) => Err(Errno::ERESTARTNOINTR.into()),
        Err(errno) => Err(Error::Tool(anyhow::Error::new(
            BlockedWaitSignalError::StateUnreadable { pid, tid, errno },
        ))),
    }
}

/// Whether Detcore reads a guest thread's signal state from the backend
/// rather than from host `/proc`, on a backend with `backend`'s
/// capabilities: exactly where the backend owns signal delivery because its
/// guest threads are not host tasks (`provides_process_signal_control`,
/// KVM), so `/proc/<pid>/task/<tid>` would describe an unrelated host task
/// ([`refuses_host_signal_state_reads`]). There the backend reports the
/// sets itself: per callback (`Guest::signal_sets`) and run-wide
/// (`ProcessSignalControl::signal_sets`). Every other backend (ptrace,
/// LiteInst, SaBRe, DBT) keeps its `/proc` read unchanged.
pub(crate) fn reads_signal_state_from_backend(backend: &BackendCapabilities) -> bool {
    backend.provides_process_signal_control
}

/// Whether a backend with `backend`'s capabilities restarts a guest call that
/// a signal woke only by running the call again after `ERESTARTSYS`, and
/// cannot hand the kernel's signal delivery Linux's other restart codes
/// (`ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`): it owns signal delivery
/// (`provides_process_signal_control`), so no kernel `handle_signal` sees the
/// call's return, and it does not hand the delivery a restart errno
/// (`supports_blocked_wait_signal_interruption`, which promises exactly that).
/// True on KVM alone today.
///
/// Linux turns `ERESTARTNOHAND` and `ERESTART_RESTARTBLOCK` into `EINTR`
/// whenever a handler runs, whatever `SA_RESTART` says, and restarts the call
/// when none does (`handle_signal`, arch/x86/kernel/signal.c:266-270 at v6.17,
/// and `arch_do_signal_or_restart`); `ERESTARTSYS` restarts after a handler
/// with `SA_RESTART`. Where only `ERESTARTSYS` reaches the delivery, Detcore
/// settles a woken `poll`, unmasked `ppoll` or recorded-socket wait itself at
/// its return (`woken_poll_errno`) and keeps a `poll`'s end time for its rerun
/// (`Detcore::keep_deadline_for_rerun`). Every site that decides so reads this
/// one predicate (the coord7 review of
/// <https://github.com/rrnewton/hermit/pull/5221>, finding 4). Once KVM can
/// hand the delivery a restart errno (N8a), it declares
/// `supports_blocked_wait_signal_interruption` and this turns false there.
pub(crate) fn restarts_woken_calls_only_through_erestartsys(backend: &BackendCapabilities) -> bool {
    backend.provides_process_signal_control && !backend.supports_blocked_wait_signal_interruption
}

#[cfg(test)]
mod restarts_woken_calls_tests {
    use crate::config::Config;

    /// Residual R1 of the musereviewc review of
    /// <https://github.com/rrnewton/hermit/pull/5221>: every row of the
    /// capability table. A backend that leaves signal delivery to the kernel
    /// (`provides_process_signal_control` false: ptrace, LiteInst,
    /// InGuestTrap, SaBRe, DBT) hands `handle_signal` the call's own restart
    /// code, so it never restarts only through `ERESTARTSYS`, whether or not
    /// it also declares restart-errno delivery.
    #[test]
    fn only_a_backend_owning_delivery_without_restart_codes_restarts_through_erestartsys() {
        for (owns_delivery, restart_codes, expected) in [
            (true, false, true),
            (true, true, false),
            (false, true, false),
            (false, false, false),
        ] {
            let config = Config::default().with_backend(|backend| {
                backend.provides_process_signal_control = owns_delivery;
                backend.supports_blocked_wait_signal_interruption = restart_codes;
            });
            assert_eq!(
                super::restarts_woken_calls_only_through_erestartsys(&config.backend),
                expected,
                "owns_delivery={owns_delivery} restart_codes={restart_codes}"
            );
        }
    }

    /// The rows for which that predicate holds today, by name. The
    /// Interruptible entry check's held-set reasoning
    /// (`entry_pending_interrupts`) is audited only for these rows: a
    /// future backend that makes the predicate hold fails here until its
    /// signal-delivery ownership is audited the same way (seat N3).
    #[test]
    fn only_the_audited_rows_restart_only_through_erestartsys() {
        use reverie::BackendCapabilities as Caps;
        for (name, caps, expected) in [
            ("PTRACE", Caps::PTRACE, false),
            ("E9PATCH", Caps::E9PATCH, false),
            ("LITEINST_IN_GUEST", Caps::LITEINST_IN_GUEST, false),
            ("SABRE", Caps::SABRE, false),
            ("DBT", Caps::DBT, false),
            ("KVM", Caps::KVM, true),
        ] {
            assert_eq!(
                super::restarts_woken_calls_only_through_erestartsys(&caps),
                expected,
                "{name}"
            );
        }
    }
}

/// The errno for a backend's answer that names no signal sets: the errno it
/// gave (`ESRCH` for a task that is gone, `EAGAIN` for a read an exec
/// overlapped), or `ENOSYS` where it does not report the fact, which callers
/// already treat as an unreadable state.
pub(crate) fn signal_sets_errno(error: reverie::FactError) -> Errno {
    match error {
        reverie::FactError::Errno(errno) => errno,
        _ => Errno::ENOSYS,
    }
}

/// The calling thread's signal state, from the backend where Detcore reads
/// it there ([`reads_signal_state_from_backend`]: `Guest::signal_sets`, in
/// this thread's own callback, while it is stopped), and `None` elsewhere,
/// where the caller keeps its `/proc` read.
fn backend_signal_state_of_caller<G, T>(guest: &G) -> Option<Result<KernelSignalState, Errno>>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    backend_signal_state_of(guest, guest.tid())
}

/// Guest thread `tid`'s signal state, from the backend where Detcore reads
/// it there ([`reads_signal_state_from_backend`]: `Guest::signal_sets`,
/// which names any live guest thread of this run, numbered as `Guest::tid`
/// numbers it), and `None` elsewhere, where the caller keeps its `/proc`
/// read.
fn backend_signal_state_of<G, T>(guest: &G, tid: Pid) -> Option<Result<KernelSignalState, Errno>>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    reads_signal_state_from_backend(&guest.config().backend).then(|| {
        guest
            .signal_sets(tid)
            .map(|sets| KernelSignalState::from_backend_sets(&sets))
            .map_err(signal_sets_errno)
    })
}

/// [`read_thread_signal_state`] of guest thread `tid` (of process `pid`, as
/// the caller names it), read in a handler of any guest thread: from the
/// backend where its guest threads are not host tasks
/// ([`reads_signal_state_from_backend`]), so that no host task's `/proc`
/// state reaches a decision there, and from `/proc` elsewhere, as before
/// (SIGSHARE S3a).
pub(crate) fn read_guest_task_signal_state<G, T>(
    guest: &G,
    pid: Pid,
    tid: Pid,
) -> Result<KernelSignalState, Errno>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    backend_signal_state_of(guest, tid).unwrap_or_else(|| read_thread_signal_state(pid, tid))
}

/// [`read_wait_signal_state`] of the calling thread, read from the backend
/// where its guest threads are not host tasks
/// ([`reads_signal_state_from_backend`]), with the same errors as
/// [`read_guest_wait_signal_state`] there. Elsewhere it is exactly
/// [`read_wait_signal_state`], which, unlike [`read_thread_wait_signal_state`],
/// reads only `/proc/<pid>/task/<tid>` (SIGSHARE S3a).
pub(crate) fn read_guest_group_wait_signal_state<G, T>(
    guest: &G,
) -> Result<KernelSignalState, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    match backend_signal_state_of_caller(guest) {
        None => read_wait_signal_state(guest.pid(), guest.tid()),
        Some(read) => backend_wait_answer(guest.pid(), guest.tid(), read),
    }
}

/// A blocked wait's reading of a backend's answer: the state, or
/// `ERESTARTNOINTR` for a thread the backend no longer knows (`ESRCH`), which
/// nothing observes, or the end of the run for any other failure, as for the
/// `/proc` read.
fn backend_wait_answer(
    pid: Pid,
    tid: Pid,
    read: Result<KernelSignalState, Errno>,
) -> Result<KernelSignalState, Error> {
    match read {
        Ok(state) => Ok(state),
        Err(Errno::ESRCH) => Err(Errno::ERESTARTNOINTR.into()),
        Err(errno) => Err(Error::Tool(anyhow::Error::new(
            BlockedWaitSignalError::StateUnreadable { pid, tid, errno },
        ))),
    }
}

/// [`read_kernel_signal_state`] of the calling thread, read from the backend
/// where its guest threads are not host tasks
/// ([`reads_signal_state_from_backend`]), so that no host task's `/proc`
/// state reaches a decision there.
pub(crate) fn read_guest_signal_state<G, T>(guest: &G) -> Result<KernelSignalState, Errno>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    backend_signal_state_of_caller(guest)
        .unwrap_or_else(|| read_kernel_signal_state(guest.pid(), guest.tid()))
}

/// [`read_thread_signal_state`] of the calling thread, read from the backend
/// where its guest threads are not host tasks
/// ([`reads_signal_state_from_backend`]), so that no host task's `/proc`
/// state reaches a decision there.
pub(crate) fn read_guest_thread_signal_state<G, T>(guest: &G) -> Result<KernelSignalState, Errno>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    backend_signal_state_of_caller(guest)
        .unwrap_or_else(|| read_thread_signal_state(guest.pid(), guest.tid()))
}

/// [`read_thread_wait_signal_state`] of the calling thread, read from the
/// backend where its guest threads are not host tasks
/// ([`reads_signal_state_from_backend`]). There, a thread the backend no
/// longer knows (`ESRCH`) ends the call with `ERESTARTNOINTR`, which nothing
/// observes, and any other failure ends the run, as for the `/proc` read.
pub(crate) fn read_guest_wait_signal_state<G, T>(guest: &G) -> Result<KernelSignalState, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    match backend_signal_state_of_caller(guest) {
        None => read_thread_wait_signal_state(guest.pid(), guest.tid()),
        Some(read) => backend_wait_answer(guest.pid(), guest.tid(), read),
    }
}

/// A test seam in front of the `/proc` read in [`read_kernel_signal_state`].
#[cfg(test)]
pub(crate) mod signal_state_read_seam {
    use std::cell::RefCell;

    use reverie::Pid;
    use reverie::syscalls::Errno;

    use super::KernelSignalState;

    type Script = Box<dyn FnMut(Pid, Pid) -> Option<Result<KernelSignalState, Errno>>>;

    thread_local! {
        static SCRIPT: RefCell<Option<Script>> = const { RefCell::new(None) };
    }

    /// Removes the installed script when dropped.
    pub(crate) struct Installed(());

    impl Drop for Installed {
        fn drop(&mut self) {
            SCRIPT.with(|script| script.borrow_mut().take());
        }
    }

    /// Answer this thread's reads with `script`; `None` falls through to `/proc`.
    pub(crate) fn install(
        script: impl FnMut(Pid, Pid) -> Option<Result<KernelSignalState, Errno>> + 'static,
    ) -> Installed {
        SCRIPT.with(|slot| *slot.borrow_mut() = Some(Box::new(script)));
        Installed(())
    }

    pub(super) fn scripted(pid: Pid, tid: Pid) -> Option<Result<KernelSignalState, Errno>> {
        SCRIPT.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .and_then(|script| script(pid, tid))
        })
    }
}

pub(super) fn blocked_signal_mask() -> KernelSigset {
    // Preserve libc's definition of the blockable set (notably its reserved
    // NPTL signals) while converting the result to the kernel's one-word ABI.
    let mut libc_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigfillset(&mut libc_mask);
        libc::sigdelset(&mut libc_mask, reverie::PERF_EVENT_SIGNAL as i32);
    }
    (1..=KernelSigset::BITS as i32).fold(0, |mask, raw_signal| {
        if unsafe { libc::sigismember(&libc_mask, raw_signal) } == 1 {
            mask | (1_u64 << (raw_signal as u32 - 1))
        } else {
            mask
        }
    })
}

/// Whether a managed child wait reads the guest's mask without replacing it
/// (`block_signals_for_disposition`), and so restores nothing after:
/// - on a backend whose application signals the runtime already holds while
///   the callback runs (DBT, `requires_thread_directed_process_signals`);
/// - under the in-guest delivery gate (A5 step 3c.1e B,
///   <https://github.com/rrnewton/hermit/issues/4485>): the in-guest runtime
///   runs every callback under its own mask, which blocks every blockable
///   guest signal, so the guest's are held already; the query is answered from
///   the guest's saved mask (`Guest::resume_signal_mask`'s record), and a
///   block would make the mask the request publishes, and the guest resumes
///   under, "every signal blocked" until the restore.
fn reads_mask_in_place(config: &Config) -> bool {
    config.backend.requires_thread_directed_process_signals || config.in_guest_signal_delivery
}

pub(super) async fn block_signals_for_disposition<G, T>(
    guest: &mut G,
    blocked_mask_addr: Addr<'_, KernelSigset>,
    old_mask_addr: AddrMut<'_, KernelSigset>,
) -> Result<KernelSigset, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let block_signals = syscalls::RtSigprocmask::new()
        .with_how(libc::SIG_SETMASK)
        .with_set((!reads_mask_in_place(guest.config())).then_some(blocked_mask_addr.cast()))
        .with_oldset(Some(old_mask_addr.cast()))
        .with_sigsetsize(KERNEL_SIGSET_SIZE);
    guest.inject_with_retry(block_signals).await?;
    let guest_mask: KernelSigset = guest.memory().read_value(old_mask_addr)?;
    if scheduler_reads_saved_guest_mask(guest.config()) {
        // While the private mask is installed, the kernel (or, on KVM, the
        // backend's signal state) reports Detcore's mask for this thread; the
        // scheduler's child-exit classification and its record of copies
        // Linux discarded at send must read the guest's own (the Claude
        // re-check of the R2b-1 design, R4-3; SIGSHARE S4 for KVM).
        crate::tool_global::set_saved_guest_sigmask(guest, Some(guest_mask)).await;
    }
    Ok(guest_mask)
}

/// Put the guest's own mask back after a managed wait, from the value
/// Detcore held outside guest memory. The scratch word the kernel wrote
/// that value into at entry cannot be read again here: the guest picks
/// its output pointers, and an `infop` aimed at the scratch frame has
/// the result copyout zero the saved mask, after which restoring from
/// that address unblocks every signal the guest had blocked. The value
/// goes back through a scratch slot no output overlaps
/// (`mask_restore_slot`), so the restore can neither read the result as
/// a mask nor overwrite it, on the fault paths as much as the others.
/// `scratch` is the whole committed frame, whose contents the wait no
/// longer needs, and `outputs` the spans the guest's results occupy.
pub(super) async fn restore_signals_after_disposition<G, T>(
    guest: &mut G,
    saved_mask: KernelSigset,
    scratch: (usize, usize),
    outputs: &[(usize, usize)],
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    if !reads_mask_in_place(guest.config()) {
        let slot = mask_restore_slot(scratch, outputs).ok_or_else(|| {
            Error::Tool(anyhow::anyhow!(
                "no scratch slot is free of the guest outputs for the signal mask"
            ))
        })?;
        let slot = AddrMut::<KernelSigset>::from_raw(slot).ok_or(Errno::EFAULT)?;
        guest.memory().write_value(slot, &saved_mask)?;
        let old_mask: Addr<'_, KernelSigset> = slot.into();
        let restore_signals = syscalls::RtSigprocmask::new()
            .with_how(libc::SIG_SETMASK)
            .with_set(Some(old_mask.cast()))
            .with_oldset(None)
            .with_sigsetsize(KERNEL_SIGSET_SIZE);
        guest.inject_with_retry(restore_signals).await?;
    }
    if scheduler_reads_saved_guest_mask(guest.config()) {
        crate::tool_global::set_saved_guest_sigmask(guest, None).await;
    }
    Ok(())
}

/// Whether the scheduler reads a thread's guest mask while a managed child
/// wait holds it under Detcore's private mask (`saved_guest_sigmasks`): for
/// its child-exit classification where publication is reported, or where it
/// decides a controlled exit's notification from the backend's signal state
/// (`reads_signal_state_from_backend`, SIGSHARE S4), and for its record of
/// copies Linux discarded at send.
fn scheduler_reads_saved_guest_mask(config: &Config) -> bool {
    crate::scheduler::child_exit_publication(&config.backend).is_ok()
        || reads_signal_state_from_backend(&config.backend)
        || crate::scheduler::discarded_at_send::records(config)
}

async fn interrupted_child_wait_result<G, T, S>(
    guest: &mut G,
    call: S,
    disposition: WaitSignalDisposition,
) -> Result<i64, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
    S: SyscallInfo,
{
    if !guest
        .config()
        .backend
        .requires_thread_directed_process_signals
    {
        return Err(Errno::ERESTARTSYS.into());
    }
    if disposition == WaitSignalDisposition::Interrupt {
        return Err(Errno::EINTR.into());
    }
    // The tail injection never returns, so the restore after the loop
    // can't clear the saved mask. Clear it here, or the scheduler keeps
    // reading a mask from a wait that already ended.
    if scheduler_reads_saved_guest_mask(guest.config()) {
        crate::tool_global::set_saved_guest_sigmask(guest, None).await;
    }
    guest.tail_inject(call).await
}

/// A genuinely interrupted waitid, completed before its handler runs.
/// Linux's wrapper attempts the six zero stores before the signal return
/// decision (`sys_waitid`, kernel/exit.c, as the emulated path's
/// `finish_without_event` mirrors), so a handler reads zeros rather
/// than the caller's stale bytes, a restarting handler reads them
/// before the re-entry, and a faulting output answers EFAULT instead
/// of restarting or interrupting. Only a wait the scheduler or a
/// kernel probe has actually resolved reaches this: a probe a signal
/// stopped before it ran is retried, never treated as an interruption,
/// because it has not shown whether a child was ready. Wait4 keeps its
/// own path, since Linux copies nothing out for its errors.
async fn interrupted_waitid_result<G, T>(
    guest: &mut G,
    call: syscalls::Waitid,
    disposition: WaitSignalDisposition,
) -> Result<i64, Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    copy_waitid_info(&mut guest.memory(), call, &GuestSiginfo::zeroed())?;
    interrupted_child_wait_result(guest, call, disposition).await
}

fn snapshot_process_group(pid: Pid) -> Result<libc::pid_t, Errno> {
    let pgrp = Process::new(pid.as_raw())
        .and_then(|process| process.stat())
        .map(|stat| stat.pgrp)
        .map_err(|_| Errno::ESRCH)?;
    if pgrp == 0 {
        Err(Errno::EOPNOTSUPP)
    } else {
        Ok(pgrp)
    }
}

/// Whether the tracer can read a guest's descriptor table from host
/// procfs at all. The backend's host reads have to reach guest threads,
/// the tool must not share the guest's descriptor table, and guest tids
/// have to name host tasks, which leaves ptrace and e9patch. Inside a
/// guest, procfs is the guest's own surface and its numbers aren't
/// Detcore's to trust; under DBT or KVM the numbers name another task
/// entirely. Status flags and a closed number need only this proof,
/// because the tracer sits outside the guest's chroot and PID namespace
/// and neither answer interprets the `Pid:` line. The fifo and stream
/// host reads gate themselves the same way, in `fifo_peer` and
/// `stream_task_gone`.
fn tracer_can_read_guest_fd_table(backend: BackendCapabilities, physical_tid: Option<i32>) -> bool {
    backend.host_task_reads_reach_guest_threads
        && !backend.tool_shares_guest_descriptor_table
        && crate::procfs_inode::guest_tids_name_host_tasks(&backend, physical_tid)
}

/// Whether a host descriptor read can name the process a pidfd holds,
/// which needs more than the table being readable. A caller in a nested
/// PID namespace numbers tasks differently than the fdinfo does, a
/// changed root moves the surface the guest sees, and sequentialized
/// threads are what make the caller's turn order the reads.
fn host_pidfd_identity_is_proven(
    backend: BackendCapabilities,
    physical_tid: Option<i32>,
    nested_pid_namespace: bool,
    changed_root: bool,
    sequentialize_threads: bool,
) -> bool {
    tracer_can_read_guest_fd_table(backend, physical_tid)
        && !nested_pid_namespace
        && !changed_root
        && sequentialize_threads
}

/// What the host kernel holds at a descriptor number Detcore cannot
/// classify from its own model, read through the calling thread, whose table may not be its
/// leader's, from `/proc/<tid>/fdinfo/<fd>` and
/// the link beside it, where `tracer_can_read_guest_fd_table` holds.
/// Linux resolves a pidfd once, at entry (`kernel_waitid_prepare`,
/// kernel/exit.c), and this is that resolution read back:
/// `pidfd_show_fdinfo` (fs/pidfs.c) prints the process number in the
/// reader's PID namespace, or -1 once the task is released. The gate is
/// what makes that number a DetPid, not a habit of today's ids.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostDescriptor {
    /// A pidfd. `target` is `None` where the kernel printed -1, and
    /// `ino` is the pidfs inode, which one read can compare with the
    /// next: the kernel gives every pidfd for one task the same inode
    /// and never hands a released task's inode out again, so agreement
    /// proves the same task rather than the same file.
    Pidfd {
        target: Option<DetPid>,
        ino: u64,
        flags: libc::c_int,
    },
    /// A file that is not a pidfd, or an `O_PATH` descriptor, which
    /// `fdget` does not open either way: Linux answers EBADF.
    NotPidfd { flags: libc::c_int },
    /// The link or the fdinfo could not be read as Linux writes them, so
    /// the kind is not proven and only the status flags stand.
    Unknown { flags: libc::c_int },
}

impl HostDescriptor {
    fn flags(self) -> libc::c_int {
        match self {
            Self::Pidfd { flags, .. } | Self::NotPidfd { flags } | Self::Unknown { flags } => flags,
        }
    }
}

/// Why a host descriptor read produced no descriptor. A closed number is
/// proven only where the descriptor's entry is missing from a table the
/// reader can see; a dumpable-0 guest, a permission failure, or text
/// Linux never prints proves nothing, and a blocking wait refuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostDescriptorError {
    Closed,
    Unreadable,
}

/// The descriptor Linux's `fdinfo` text and `fd` link describe. The link
/// decides the kind, because only a pidfd links to `anon_inode:[pidfd]`,
/// while a `Pid:` line alone is a format other files could grow. Status
/// flags Linux did not print as octal prove nothing.
fn parse_host_descriptor(
    fdinfo: &str,
    link: Option<&std::ffi::OsStr>,
) -> Result<HostDescriptor, HostDescriptorError> {
    let field = |name: &str| {
        fdinfo
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
    };
    let flags = field("flags:")
        .and_then(|flags| libc::c_int::from_str_radix(flags, 8).ok())
        .ok_or(HostDescriptorError::Unreadable)?;
    if flags & libc::O_PATH != 0 {
        return Ok(HostDescriptor::NotPidfd { flags });
    }
    let Some(link) = link else {
        return Ok(HostDescriptor::Unknown { flags });
    };
    if link != std::ffi::OsStr::new("anon_inode:[pidfd]") {
        return Ok(HostDescriptor::NotPidfd { flags });
    }
    let parsed = field("Pid:")
        .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        .zip(field("ino:").and_then(|ino| ino.parse::<u64>().ok()));
    Ok(match parsed {
        Some((-1, ino)) => HostDescriptor::Pidfd {
            target: None,
            ino,
            flags,
        },
        Some((pid, ino)) if pid > 0 => HostDescriptor::Pidfd {
            target: Some(DetPid::from_raw(pid)),
            ino,
            flags,
        },
        _ => HostDescriptor::Unknown { flags },
    })
}

fn host_descriptor(tid: Pid, fd: libc::c_int) -> Result<HostDescriptor, HostDescriptorError> {
    let table = format!("/proc/{}", tid.as_raw());
    let fdinfo = match std::fs::read_to_string(format!("{table}/fdinfo/{fd}")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Missing proves closed only from a table this reader can
            // list; an unlistable one hides every number alike.
            return Err(
                if crate::util::find_in_directory(
                    std::path::Path::new(&format!("{table}/fdinfo")),
                    |_| Some(()),
                )
                .is_ok()
                {
                    HostDescriptorError::Closed
                } else {
                    HostDescriptorError::Unreadable
                },
            );
        }
        Err(_) => return Err(HostDescriptorError::Unreadable),
    };
    let link = std::fs::read_link(format!("{table}/fd/{fd}")).ok();
    parse_host_descriptor(&fdinfo, link.as_deref().map(std::path::Path::as_os_str))
}

/// What a blocking wait may do with the pidfd the host kernel named.
/// Every errno here has its own reason, because `EOPNOTSUPP` without one
/// is the broad fail-open the ruling refused: it goes only to a pidfd
/// whose target is a stable process Detcore never knew. Disagreement between the reads isn't
/// unsupported at all. It's unproven, so it refuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostPidfdRetention {
    /// The process, with the incarnation of its number.
    Retained(DetPid, u32),
    /// Linux's `ECHILD`: no task behind the pidfd, or an exit the
    /// scheduler already consumed.
    Gone,
    /// Linux's `EBADF`.
    NotPidfd,
    /// A stable pidfd for a non-leader thread, live or exited. No
    /// thread is a waitable child, so Linux answers ECHILD.
    Thread,
    /// A stable pidfd for a number with no scheduler record: a process
    /// outside the run, or one Detcore never registered.
    Outside,
    /// The reads disagreed, or the second one failed. Nothing is proven.
    Unstable,
    /// The first read proved no kind.
    Unknown,
}

/// The retention two descriptor reads and one scheduler lookup prove
/// between them. A descriptor that isn't a pidfd, and one with no task
/// behind it, are each true at the instant of the first read, so neither
/// needs a second. A named target does, whatever the scheduler said: the
/// second read has to carry the same pidfs inode and the same number, or
/// -1 for a gone exit or a thread, since the host teardown
/// can finish between the reads and that transition still names the same
/// task. Status flags may change, because a flag flip isn't an identity
/// change, and the wait keeps the flags it sampled first.
fn host_pidfd_retention(
    first: HostDescriptor,
    target: Option<crate::scheduler::HostPidfdTarget>,
    second: Option<Result<HostDescriptor, HostDescriptorError>>,
) -> HostPidfdRetention {
    use crate::scheduler::HostPidfdTarget;
    let (named, ino) = match first {
        HostDescriptor::NotPidfd { .. } => return HostPidfdRetention::NotPidfd,
        HostDescriptor::Unknown { .. } => return HostPidfdRetention::Unknown,
        HostDescriptor::Pidfd { target: None, .. } => return HostPidfdRetention::Gone,
        HostDescriptor::Pidfd {
            target: Some(named),
            ino,
            ..
        } => (named, ino),
    };
    let (
        Some(target),
        Some(Ok(HostDescriptor::Pidfd {
            target: reread,
            ino: reread_ino,
            ..
        })),
    ) = (target, second)
    else {
        return HostPidfdRetention::Unstable;
    };
    if reread_ino != ino {
        return HostPidfdRetention::Unstable;
    }
    match (target, reread) {
        (HostPidfdTarget::Process { incarnation }, Some(reread)) if reread == named => {
            HostPidfdRetention::Retained(named, incarnation)
        }
        (HostPidfdTarget::Gone, Some(reread)) if reread == named => HostPidfdRetention::Gone,
        (HostPidfdTarget::Gone, None) => HostPidfdRetention::Gone,
        (HostPidfdTarget::Thread, Some(reread)) if reread == named => HostPidfdRetention::Thread,
        (HostPidfdTarget::Thread, None) => HostPidfdRetention::Thread,
        (HostPidfdTarget::Unknown, Some(reread)) if reread == named => HostPidfdRetention::Outside,
        _ => HostPidfdRetention::Unstable,
    }
}

/// The retention for the descriptor at `fd`, from the read the caller
/// took in its turn. The clone that made such a pidfd proved nothing at
/// the time — a vfork child shares the caller's memory and runs first,
/// so it can rewrite the pidfd word, and a sibling can reuse the number
/// before the caller resumes (`clone_pidfd_address`, issue 4443) — but a
/// wait resolves its descriptor at its own entry, and the gate plus the
/// caller's turn order these reads. One channel stays unordered: a
/// background call of a sibling entering the kernel at a host-timed
/// moment. The second read is what catches it, since a number closed or
/// reused between the reads can't present the same pidfs inode for the
/// same task, and disagreement refuses rather than answering. Flags are
/// the exception, as `host_pidfd_retention` explains.
async fn retain_host_pidfd<T, G>(
    guest: &mut G,
    fd: libc::c_int,
    first: HostDescriptor,
) -> HostPidfdRetention
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let HostDescriptor::Pidfd {
        target: Some(named),
        ..
    } = first
    else {
        return host_pidfd_retention(first, None, None);
    };
    let target = crate::tool_global::host_pidfd_target(guest, named).await;
    host_pidfd_retention(first, Some(target), Some(host_descriptor(guest.tid(), fd)))
}

/// The errno a proven retention answers, or `None` where the wait
/// refuses. Linux never waits on a thread, so a thread pidfd is ECHILD
/// in every option shape, measured on this host's kernel for WEXITED,
/// __WALL, __WCLONE and WSTOPPED alike. Only a process Detcore never
/// knew is unsupported.
fn host_pidfd_errno(retention: HostPidfdRetention) -> Option<Errno> {
    match retention {
        HostPidfdRetention::NotPidfd => Some(Errno::EBADF),
        HostPidfdRetention::Gone | HostPidfdRetention::Thread => Some(Errno::ECHILD),
        HostPidfdRetention::Outside => Some(Errno::EOPNOTSUPP),
        HostPidfdRetention::Retained(..)
        | HostPidfdRetention::Unstable
        | HostPidfdRetention::Unknown => None,
    }
}

/// What a `waitid(P_PIDFD)` descriptor names, retained at entry: the
/// pidfd's process, held for the wait's whole duration so a later close or
/// reuse of the guest's descriptor number cannot change what is waited
/// for, as Linux's held struct pid reference preserves it (`kernel_waitid`,
/// kernel/exit.c). Classifies as `emulated_waitid::pidfd_target` does for
/// the emulated path, except that the process is held by its number and the
/// incarnation that number had when Detcore learned the pidfd's identity
/// (`DetFd::pidfd_identity`), so a pidfd without that incarnation is unknown
/// here. A pidfd the model doesn't hold can still be resolved at the wait's
/// entry, where `host_pidfd_identity_is_proven` holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetainedPidfdWait {
    /// The process the pidfd names, the incarnation its number had when
    /// Detcore learned the identity, and whether its description is
    /// nonblocking.
    Process {
        target: DetPid,
        incarnation: u32,
        nonblocking: bool,
    },
    /// Linux answers EBADF.
    NotPidfd,
    /// Detcore cannot tell what the descriptor names; the reason says why.
    Unknown(&'static str),
}

fn retained_pidfd_wait(
    ty: crate::fd::FdType,
    identity: Option<(DetPid, u32)>,
    status_flags: libc::c_int,
    blocking_mode_unknown: bool,
) -> RetainedPidfdWait {
    use crate::fd::FdType;
    match ty {
        FdType::Pidfd => match identity {
            None => RetainedPidfdWait::Unknown(
                "it is a pidfd whose process Detcore did not record with its incarnation",
            ),
            Some(_) if blocking_mode_unknown => {
                RetainedPidfdWait::Unknown("Detcore does not know whether the pidfd is nonblocking")
            }
            Some((target, incarnation)) => RetainedPidfdWait::Process {
                target,
                incarnation,
                nonblocking: status_flags & libc::O_NONBLOCK != 0,
            },
        },
        FdType::Regular if status_flags & libc::O_PATH == 0 => RetainedPidfdWait::Unknown(
            "Detcore did not open it as a pidfd and cannot tell whether it is one",
        ),
        _ => RetainedPidfdWait::NotPidfd,
    }
}

/// ECHILD unless `retained`, the process a `waitid(P_PIDFD)` retained at
/// entry and the incarnation its number had when the pidfd was created, is
/// still that process: it exists, a zombie included, and no other task has
/// been given its number since (`Scheduler::cpu_clock_process`,
/// `InodePool::incarnation`). Linux's pidfd holds the process's struct pid,
/// so once the process has been reaped a wait through it answers ECHILD,
/// even where a new task holds the number (`__do_wait`, kernel/exit.c), and
/// `sys_waitid` zeroes `info`'s fields on that error, as here. Asked in the
/// caller's own turn: at entry, after every hand-off, and so before every
/// scheduler question, pid lookup and injection that names the number.
/// Nothing is asked where no pidfd is retained.
async fn check_retained_pidfd<T, G>(
    guest: &mut G,
    retained: Option<(DetPid, u32)>,
    call: syscalls::Waitid,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let Some((target, incarnation)) = retained else {
        return Ok(());
    };
    if crate::tool_global::cpu_clock_process(guest, target).await == Some((target, incarnation)) {
        return Ok(());
    }
    // The guest's own output, never a probe's scratch siginfo: probes
    // reserve scratch so a consuming wait can take effect before either
    // guest output can fault, and that address must not stand in for
    // this zeroing. A null infop copies nothing.
    Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FutexTimeout {
    Relative(u64),
    Absolute(LogicalTime),
}

/// Linux's `timespec64_valid`, which `futex_init_timeout` applies: a negative
/// second count or a nanosecond count outside `0..1e9` is EINVAL. Any other
/// value is valid, however large.
fn futex_timespec_is_valid(timeout: Timespec) -> bool {
    timeout.tv_sec >= 0 && (0..1_000_000_000).contains(&timeout.tv_nsec)
}

/// The largest futex timeout in nanoseconds: `timespec64_to_ktime` clamps a
/// valid timespec beyond it to `KTIME_MAX` rather than refusing it.
const FUTEX_KTIME_MAX_NANOS: u64 = i64::MAX as u64;

fn parse_futex_timeout(futex_op: i32, timeout: Timespec) -> Result<FutexTimeout, Errno> {
    if !futex_timespec_is_valid(timeout) {
        return Err(Errno::EINVAL);
    }
    let seconds = timeout.tv_sec as u64;
    let nanoseconds = timeout.tv_nsec as u64;
    // `timespec64_to_ktime`: KTIME_MAX from KTIME_SEC_MAX seconds on.
    let timeout_nanos = if seconds >= FUTEX_KTIME_MAX_NANOS / 1_000_000_000 {
        FUTEX_KTIME_MAX_NANOS
    } else {
        seconds * 1_000_000_000 + nanoseconds
    };
    // Mask off FUTEX_PRIVATE_FLAG / FUTEX_CLOCK_REALTIME before matching the
    // command: FUTEX_WAIT_BITSET measures its timeout as an *absolute* deadline,
    // whereas plain FUTEX_WAIT uses a *relative* one. A private-flagged
    // FUTEX_WAIT_BITSET (e.g. 0x89) must still be recognized as the BITSET
    // command; comparing the raw op would misclassify it as relative and add
    // the absolute deadline to the current time (leaking the epoch).
    //
    // FUTEX_LOCK_PI and FUTEX_LOCK_PI2 take absolute deadlines too
    // (`futex_init_timeout`, kernel/futex/syscalls.c:147-157 at v6.16).
    if matches!(
        futex_op & libc::FUTEX_CMD_MASK,
        libc::FUTEX_WAIT_BITSET | libc::FUTEX_LOCK_PI | libc::FUTEX_LOCK_PI2
    ) {
        Ok(FutexTimeout::Absolute(LogicalTime::from_nanos(
            timeout_nanos,
        )))
    } else {
        Ok(FutexTimeout::Relative(timeout_nanos))
    }
}

/// The clock an absolute futex deadline is measured on: CLOCK_REALTIME with
/// FUTEX_CLOCK_REALTIME, and always for FUTEX_LOCK_PI, which `do_futex` gives
/// `FLAGS_CLOCKRT` (kernel/futex/syscalls.c:114-116 at v6.16); otherwise
/// CLOCK_MONOTONIC.
fn futex_deadline_clock(futex_op: i32) -> syscalls::ClockId {
    if futex_op & libc::FUTEX_CLOCK_REALTIME != 0
        || futex_op & libc::FUTEX_CMD_MASK == libc::FUTEX_LOCK_PI
    {
        syscalls::ClockId::CLOCK_REALTIME
    } else {
        syscalls::ClockId::CLOCK_MONOTONIC
    }
}

/// The host clocks `Detcore::futex_host_deadline` reads for a futex
/// `timeout` on the futex's clock `clock` (`futex_deadline_clock`), in the
/// order it reads them: one `CLOCK_MONOTONIC` read for a relative timeout and
/// for an absolute `CLOCK_MONOTONIC` one (whose deadline does not use it),
/// and for an absolute `CLOCK_REALTIME` one a `CLOCK_REALTIME` read and then
/// a `CLOCK_MONOTONIC` read. [`futex_host_deadline_from`] combines the
/// readings. Which clock is read second decides which way the time between
/// the two reads errs: read second, realtime would make the host deadline
/// early by it, so realtime is read first and the deadline errs late, which
/// Linux allows (`tests::absolute_realtime_futex_host_deadline_is_never_early`).
fn futex_host_deadline_reads(
    timeout: FutexTimeout,
    clock: syscalls::ClockId,
) -> &'static [HostClock] {
    match timeout {
        FutexTimeout::Relative(_) => &[HostClock::Monotonic],
        FutexTimeout::Absolute(_) if clock == syscalls::ClockId::CLOCK_MONOTONIC => {
            &[HostClock::Monotonic]
        }
        FutexTimeout::Absolute(_) => &[HostClock::Realtime, HostClock::Monotonic],
    }
}

/// The host `CLOCK_MONOTONIC` deadline of a futex wait whose `timeout` is on
/// the futex's clock `clock`, from the `readings` that
/// [`futex_host_deadline_reads`] named: a relative timeout adds its duration
/// to the monotonic reading; an absolute `CLOCK_MONOTONIC` one is its own
/// deadline, the guest's clock being the host's; an absolute
/// `CLOCK_REALTIME` one adds the time from the realtime reading to the
/// deadline to the monotonic reading.
fn futex_host_deadline_from(
    timeout: FutexTimeout,
    clock: syscalls::ClockId,
    readings: HostClockReadings,
) -> u64 {
    let monotonic_now = || {
        readings
            .monotonic
            .expect("futex_host_deadline_reads names CLOCK_MONOTONIC")
    };
    match timeout {
        FutexTimeout::Relative(nanos) => monotonic_now().saturating_add(nanos),
        FutexTimeout::Absolute(absolute) if clock == syscalls::ClockId::CLOCK_MONOTONIC => {
            absolute.as_nanos()
        }
        FutexTimeout::Absolute(absolute) => {
            let realtime_now = readings
                .realtime
                .expect("futex_host_deadline_reads names CLOCK_REALTIME for a realtime deadline");
            monotonic_now().saturating_add(absolute.as_nanos().saturating_sub(realtime_now))
        }
    }
}

pub(crate) fn rebase_absolute_timeout(
    deadline: LogicalTime,
    clock_now: LogicalTime,
    logical_now: LogicalTime,
) -> LogicalTime {
    logical_now + Duration::from_nanos(deadline.as_nanos().saturating_sub(clock_now.as_nanos()))
}

fn absolute_timeout_uses_host_clock(
    deadline: LogicalTime,
    host_clock_now: LogicalTime,
    logical_now: LogicalTime,
) -> bool {
    deadline.as_nanos().abs_diff(host_clock_now.as_nanos())
        < deadline.as_nanos().abs_diff(logical_now.as_nanos())
}

/// Where a futex wait takes its deadline from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FutexDeadline {
    /// The call's own timeout.
    FromCall,
    /// The deadline an interrupted timed futex wait kept for the kernel's restart
    /// (`RestartBlock`), and its host deadline under `hermit record` with real
    /// time (`RestartBlock::host_deadline`).
    Restart(Option<LogicalTime>, Option<u64>),
}

/// How a sequentialized `sched_yield` yields to the scheduler
/// ([`sched_yield_route`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchedYieldRoute {
    /// A recorded chaos priority change point with a fresh random priority.
    ChaosReprioritize,
    /// A one-turn `SchedYield`, with the timeslice statistics reset.
    ReplayStrongYield,
    /// A `SchedYield` that the scheduler turns into a yield epoch.
    ChaosYieldEpoch,
    /// A `SleepUntil(0)` yield, granted at once.
    WeakYield,
    /// The end of the caller's timeslice, as at a timer expiry.
    EndTimeslice,
}

/// Choose how a sequentialized `sched_yield` yields; it reads only the
/// configuration, so a record and its replay choose alike.
///
/// - In chaos mode, thread-interleaving diversity (and thus fairness) comes
///   from re-randomizing thread priorities at preemption-timer expirations.
///   When timer preemption is disabled (`--max-timeslice disabled`),
///   priorities are fixed at thread creation and never change, so a thread
///   that spins on sched_yield while holding the numerically-lowest priority
///   would starve every thread it waits on (GH #81). There sched_yield is an
///   explicit chaos reprioritization point, recorded for chaos replay.
/// - With the timer on, chaos still redraws a priority only when a slice
///   expires, which a sched_yield loop may never reach
///   (https://github.com/rrnewton/hermit/issues/4068). There sched_yield is a
///   `SchedYield`, which the scheduler turns into a yield epoch
///   (`Scheduler::requeue_after`): the caller keeps its band, and once it has
///   passed another runnable thread over more than
///   `PLAIN_YIELDS_BEFORE_EPOCH` times it is not selected again until a thread
///   that did not yield has had a turn. It changes no
///   priority, draws nothing from the chaos PRNG and consumes no recorded
///   preemption point, so a preemption replay under `--chaos` makes the same
///   decision. A schedule replay keeps the weak yield it always had, with or
///   without `--chaos` (`Config::chaos_draws_schedule`), and so
///   does a backend that does not deliver the preemption timer
///   (`BackendCapabilities::delivers_preemption_timer_events`): there a thread handed the
///   turn that never makes a syscall would never give it back.
/// - `--sched-heuristic=random` also keeps the weak yield. It draws a uniform
///   pick among the queued threads at every turn, so a yielder cannot hold
///   the CPU from the thread it waits on, and an epoch would only force the
///   yielders into near-equal shares: on the fp-reduction chaos cell
///   (https://github.com/rrnewton/hermit/issues/4150) it cut the outcomes
///   over 32 seeds to fewer than the 7 of 8 classes the cell requires.
///   `StickyRandom` keeps its pick across turns, so it keeps the epoch.
fn sched_yield_route(cfg: &Config) -> SchedYieldRoute {
    if cfg.chaos_draws_schedule() && cfg.max_timeslice.is_none() {
        SchedYieldRoute::ChaosReprioritize
    } else if !cfg.chaos && cfg.replay_preemptions_from.is_some() {
        SchedYieldRoute::ReplayStrongYield
    } else if cfg.chaos
        && cfg.replay_schedule_from.is_none()
        && cfg.backend.delivers_preemption_timer_events
        && cfg.sched_heuristic != SchedHeuristic::Random
    {
        SchedYieldRoute::ChaosYieldEpoch
    } else if cfg.chaos || cfg.replay_schedule_from.is_some() {
        SchedYieldRoute::WeakYield
    } else {
        SchedYieldRoute::EndTimeslice
    }
}

/// Whether a clone (a vfork, when `is_vfork`) draws its child's starting
/// priority before the clone (`ThreadState::prepare_vfork_child_priority`):
/// a vfork under chaos, replaying neither preemptions nor a schedule.
fn draws_vfork_child_priority(cfg: &Config, is_vfork: bool) -> bool {
    is_vfork
        && cfg.chaos
        && cfg.replay_preemptions_from.is_none()
        && cfg.replay_schedule_from.is_none()
}

/// A clone's preparation in its parent, made by the run mode's choice
/// boundary ([`crate::run_mode::ChoiceDraw`]) because it draws a vfork
/// child's starting priority (`ThreadState::prepare_vfork_child_priority`)
/// where the run draws one (`draws_vfork_child_priority`). The whole
/// transaction runs under one borrow of the thread's state: the state
/// checks, the clone flags and the blocking operation's syscall count, then,
/// for a vfork, the draw and the pending vfork. (The draw only reads the
/// thread's state, so the count it reads first is the one it would read
/// after.) It yields the parent's thread ID and that syscall count, which
/// names the clone's blocking operation.
///
/// It borrows the clone's inputs where they live, in the clone handler (its
/// `self` among them), rather than copying them in ahead of the
/// transaction: the transaction then reads each where it uses it, as the
/// clone code did before the boundary existed, so a clone that is not a
/// vfork reads none of the vfork's.
pub(crate) struct ClonePreparation<'a, 'd, T: RunMode> {
    detcore: &'a &'d Detcore<T>,
    flags: &'a CloneFlags,
    is_vfork: &'a bool,
    child_tid_addr: &'a usize,
    exit_signal: &'a libc::c_int,
    user_namespace_owner_may_differ: &'a bool,
}

impl<T: RunMode, G: Guest<Detcore<T>>> crate::run_mode::ChoiceDraw<T, G>
    for ClonePreparation<'_, '_, T>
{
    type Output = (DetTid, u64);

    fn draws(&self, _guest: &G) -> bool {
        draws_vfork_child_priority(&self.detcore.cfg, *self.is_vfork)
    }

    /// Inlined, so that a boundary that draws at once runs the transaction
    /// as the clone code wrote it, with the thread's state borrowed once.
    #[inline(always)]
    fn draw(
        self,
        guest: &mut G,
        _announcement: crate::run_mode::Announcement<T::Choices>,
    ) -> (DetTid, u64) {
        let ts = guest.thread_state_mut();
        assert_eq!(ts.clone_flags, None);
        assert!(ts.pending_vfork.is_none());
        ts.clone_flags = Some(*self.flags);

        let parent_dettid = ts.dettid;
        let sequence = ts.stats.syscall_count;
        if *self.is_vfork {
            let child_priority = if draws_vfork_child_priority(&self.detcore.cfg, *self.is_vfork) {
                Some(ts.prepare_vfork_child_priority())
            } else {
                None
            };
            ts.pending_vfork = Some(PendingVfork {
                parent_dettid,
                op: ExternalOpId::new(parent_dettid, sequence),
                parent_detpid: ts.detpid.expect("detpid unset"),
                child_tid_addr: *self.child_tid_addr,
                flags: *self.flags,
                exit_signal: *self.exit_signal,
                child_priority,
                user_namespace_owner_may_differ: *self.user_namespace_owner_may_differ,
            });
        }
        (parent_dettid, sequence)
    }
}

impl<T: RunMode> Detcore<T> {
    async fn futex_timeout_deadline<G: Guest<Self>>(
        &self,
        guest: &mut G,
        futex_flags: i32,
        timeout: Option<Addr<'_, Timespec>>,
    ) -> Result<Option<LogicalTime>, Error> {
        let Some(timeout) = timeout else {
            return Ok(None);
        };
        let timeout = parse_futex_timeout(futex_flags, guest.memory().read_value(timeout)?)?;
        match timeout {
            FutexTimeout::Relative(nanos) => {
                let now = thread_observe_time(guest).await;
                Ok(Some(now + Duration::from_nanos(nanos)))
            }
            FutexTimeout::Absolute(deadline)
                if self.cfg.virtualize_time
                    && !self.cfg.backend.guest_clock_reads_bypass_backend =>
            {
                Ok(Some(deadline))
            }
            FutexTimeout::Absolute(deadline) => {
                let clockid = futex_deadline_clock(futex_flags);

                let mut stack = guest.stack().await;
                let clock_output = syscalls::TimespecMutPtr(stack.reserve());
                let _stack_guard = stack.commit()?;
                let clock_call = syscalls::ClockGettime::new()
                    .with_clockid(clockid)
                    .with_tp(Some(clock_output));
                if self.cfg.virtualize_time && self.cfg.backend.guest_clock_reads_bypass_backend {
                    // Read the same live host clock as a direct guest vDSO call. Replaying a
                    // recorded value here would compare this run's host-domain deadline with the
                    // previous run's clock and turn a short timeout into an arbitrary long one.
                    guest.inject(Syscall::from(clock_call)).await?;
                } else {
                    self.record_or_replay(guest, clock_call).await?;
                }
                let clock_now = match parse_futex_timeout(
                    libc::FUTEX_WAIT_BITSET,
                    guest.memory().read_value(clock_output.0)?,
                )? {
                    FutexTimeout::Absolute(time) => time,
                    FutexTimeout::Relative(_) => unreachable!(),
                };
                let logical_now = thread_observe_time(guest).await;
                if self.cfg.virtualize_time
                    && !absolute_timeout_uses_host_clock(deadline, clock_now, logical_now)
                {
                    return Ok(Some(deadline));
                }
                Ok(Some(rebase_absolute_timeout(
                    deadline,
                    clock_now,
                    logical_now,
                )))
            }
        }
    }

    /// The deadline of a futex wait, from the call's timeout or from the record an
    /// interrupted wait kept for its restart (`FutexDeadline`).
    async fn futex_deadline<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        deadline: FutexDeadline,
    ) -> Result<Option<LogicalTime>, Error> {
        match deadline {
            FutexDeadline::FromCall => {
                self.futex_timeout_deadline(guest, call.futex_op(), call.timeout())
                    .await
            }
            FutexDeadline::Restart(deadline, _) => Ok(deadline),
        }
    }

    /// Under `hermit record` with real time, and its replay, the host
    /// deadline of a futex wait whose virtual deadline is `virtual_deadline`:
    /// a restart keeps its original one; a relative timeout adds its duration
    /// to one recorded `CLOCK_MONOTONIC` read; an absolute `CLOCK_MONOTONIC`
    /// one is its own deadline, the guest's clock being the host's; an
    /// absolute `CLOCK_REALTIME` one converts through a recorded realtime
    /// read. `None` without a timeout, and outside that mode. The clocks are
    /// read in [`futex_host_deadline_reads`]'s order and combined by
    /// [`futex_host_deadline_from`]. A signal that stops a read ends the call
    /// with the futex's own restart code for a signal
    /// (`NonblockableSyscall::kernel_restart_errno`) as an interrupted arming
    /// read maps it (`time::interrupted_arming_errno`): `ERESTARTNOHAND` for
    /// a timed wait, whose `ERESTART_RESTARTBLOCK` would need the host
    /// deadline for its restart block, and `ERESTARTNOINTR` for a timed
    /// `FUTEX_LOCK_PI` or `FUTEX_LOCK_PI2`. `kind` (`Futex` or `Pilock`)
    /// marks the call where a host deadline is decided
    /// (`Detcore::mark_host_clock_wait`).
    async fn futex_host_deadline<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        deadline: FutexDeadline,
        virtual_deadline: Option<LogicalTime>,
        kind: ExpiryKind,
    ) -> Result<Option<u64>, Error> {
        if !self.timed_waits_on_host_clock() || virtual_deadline.is_none() {
            return Ok(None);
        }
        if let FutexDeadline::Restart(_, host_deadline) = deadline {
            if host_deadline.is_some() {
                self.mark_host_clock_wait(guest, kind);
            }
            return Ok(host_deadline);
        }
        let Some(timeout) = call.timeout() else {
            return Ok(None);
        };
        let timeout = parse_futex_timeout(call.futex_op(), guest.memory().read_value(timeout)?)?;
        let clock = futex_deadline_clock(call.futex_op());
        let readings = self
            .recorded_host_clocks_arming(
                guest,
                futex_host_deadline_reads(timeout, clock),
                kind,
                call.kernel_restart_errno(),
            )
            .await?;
        Ok(Some(futex_host_deadline_from(timeout, clock, readings)))
    }

    /// Promotes the open file descriptions whose model must stay one copy
    /// (random devices and timerfds, `ThreadState::promote_shared_open_files`)
    /// before this handler's native fork, process-copying clone or exec, on a
    /// backend whose tool runs inside the guest and whose runtime routes those
    /// operations through this handler (in-guest LiteInst). DBT runs them
    /// natively and its runtime promotes there; ptrace and KVM keep the one
    /// copy outside the guest. It runs inside the caller's turn, before the
    /// operation can expose a child or a new image
    /// (<https://github.com/rrnewton/hermit/issues/4381>).
    fn promote_before_native_lifecycle<G: Guest<Self>>(&self, guest: &G) {
        let backend = &guest.config().backend;
        if self.cfg.sequentialize_threads
            && backend.promotes_open_files_before_native_lifecycle
            && !crate::syscalls::timerfd::detcore_runs_outside_the_guest(backend)
        {
            guest.thread_state().promote_shared_open_files().expect(
                "could not publish shared open file descriptions before a native fork or exec",
            );
        }
    }

    /// Before a clone that makes a process, where Detcore runs inside each
    /// guest process: the record sequences of per-process files move to
    /// Detcore's global state (`ThreadState::share_procfs_sequences`), so the
    /// copies of the tool's state the fork makes share them, as Linux's
    /// processes share the one `struct file` and `seq_file`. In-guest
    /// LiteInst does so as it promotes (`promote_before_native_lifecycle`),
    /// and DBT's runtime before its native fork; this covers SaBRe, whose
    /// runtime promotes nothing. Only with sequentialized threads, whose turns
    /// order every process's operations on the sequence.
    fn share_procfs_sequences_before_copy<G: Guest<Self>>(&self, guest: &G) {
        if self.cfg.sequentialize_threads
            && !crate::syscalls::timerfd::detcore_runs_outside_the_guest(&guest.config().backend)
        {
            guest.thread_state().share_procfs_sequences();
        }
    }

    /// Before a clone that makes a user namespace: Linux makes the caller's
    /// effective user ID the new namespace's owner (`create_user_ns`,
    /// kernel/user_namespace.c:82-136 in 6.17), and Detcore's record of user
    /// namespaces (`scheduler::user_namespaces`) takes that owner to be the
    /// real user ID every guest task has. It is, unless the caller runs, or
    /// was forked from, an image of a set-user-ID file: Detcore makes the
    /// credential-setting calls no-ops, so an exec is the one way a guest
    /// task's effective ID comes to differ from its real one, which never
    /// changes. The caller's IDs as the kernel beneath holds them (injected
    /// `getuid` and `geteuid`, read before the clone, as `create_user_ns`
    /// reads them) decide: true for a caller whose two differ, or that reads
    /// either as the overflow ID 65534 (two such IDs may still differ), or
    /// whose IDs cannot be read. Only once the clone has made the namespace is
    /// that noted, for that namespace alone
    /// (`UserNamespaces::note_owner_may_differ`), by the turn that registers
    /// the new process: a clone that fails (EINVAL for `CLONE_NEWUSER` with
    /// `CLONE_FS`; EPERM for a creator whose IDs its namespace does not map)
    /// makes no namespace and notes nothing.
    async fn user_namespace_owner_may_differ<G: Guest<Self>>(&self, guest: &mut G) -> bool {
        /// `overflowuid`'s default, which an ID the caller's user namespace
        /// does not map reads as.
        const OVERFLOW_ID: i64 = 65534;
        let uid = guest.inject(syscalls::Getuid::new()).await;
        let euid = guest.inject(syscalls::Geteuid::new()).await;
        !matches!((uid, euid), (Ok(uid), Ok(euid)) if uid == euid && uid != OVERFLOW_ID)
    }

    /// Make sure, once per thread, at its first clone, that Detcore's model
    /// knows the guest-visible parent of the thread's process: where it does
    /// not (`procfs::task_stat::TaskStatFacts::parent` is `None`), the
    /// process's real parent is outside the guest's tree (the run's root,
    /// and a `CLONE_PARENT` child of such a process), and the process's own
    /// `getppid` answer, injected here, in its own turn, is recorded
    /// (`Scheduler::record_external_parent`), as its first open of its own
    /// rendered `stat` records it. A process it creates can then read that
    /// parent in the process's rendered `stat` (package K item 2b slice
    /// 2b-1): Linux reads it from `real_parent` at each read (`do_task_stat`)
    /// and it does not change during the run. Not under record and replay,
    /// where Detcore renders no procfs file.
    async fn record_external_parent_at_clone<G: Guest<Self>>(&self, guest: &mut G) {
        if self.cfg.recordreplay_modes || guest.thread_state().external_parent_checked {
            return;
        }
        guest.thread_state_mut().external_parent_checked = true;
        let Some(process) = guest.thread_state().detpid else {
            return;
        };
        let facts = crate::tool_global::task_stat_facts(
            guest,
            crate::procfs::BoundTask {
                process: process.as_raw(),
                thread: None,
            },
        )
        .await;
        if facts.parent.is_some() || facts.process != Some(process.as_raw()) {
            return;
        }
        if let Ok(parent) = guest.inject(syscalls::Getppid::new()).await {
            crate::tool_global::record_external_parent(guest, process, parent as i32).await;
        }
    }

    /// Clone, clone3, fork, vfork system calls
    ///
    /// A clone3's `struct clone_args`, and the `set_tid` array it names, are
    /// read once, first. Linux reads them once too
    /// (`copy_clone_args_from_user`, kernel/fork.c: the struct, then the
    /// array) and acts on those copies alone, but the guest's own struct and
    /// array can change while this call runs, whenever a sibling thread runs
    /// meanwhile (without sequentialized threads). So every check, record and
    /// plan below is made from those reads (`Clone3Read`, `SetTidRead`), and
    /// the call is issued from copies of them, whatever its plan
    /// (`inject_clone_family`): what Detcore records and checks for the child,
    /// the flags its initialization consumes and the id the reused-id refusal
    /// asks about among them, is what the backend runs.
    pub async fn handle_clone_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clone_family: syscalls::family::CloneFamily,
    ) -> Result<i64, Error> {
        let (clone3_read, set_tid_read) = match &clone_family {
            syscalls::family::CloneFamily::Clone3(clone) => {
                let memory = guest.memory();
                let witness = super::chosen_ids::FaultWitness::for_backend(
                    &guest.config().backend,
                    guest.tid().as_raw(),
                );
                let read = super::chosen_ids::read_clone_args(&memory, witness, clone);
                let set_tid = super::chosen_ids::read_clone3_set_tid(&memory, witness, &read);
                (Some(read), set_tid)
            }
            _ => (None, None),
        };
        if let (syscalls::family::CloneFamily::Clone3(clone), Some(read)) =
            (&clone_family, &clone3_read)
            && let Some(refusal) = self
                .clone3_set_tid_refusal(guest, clone, read, set_tid_read.as_ref())
                .await
        {
            return refusal;
        }
        // Linux's EINVAL for the flags, on every backend, so that a backend
        // is asked only for a clone Linux would perform and declines only
        // one it cannot (`UnsupportedOperation::Clone`). A clone3's stack is
        // checked against the user address limit the backend reports, the
        // one its kernel's `access_ok` enforces (`clone3_args_einval`).
        let user_limit = matches!(clone_family, syscalls::family::CloneFamily::Clone3(_))
            .then(|| guest.user_address_limit().ok().map(|limit| limit.max_end))
            .flatten();
        if linux_refuses_clone_flags(&clone_family, clone3_read.as_ref(), user_limit) {
            return Err(Errno::EINVAL.into());
        }
        // A struct that every kernel fails before it creates anything gets
        // Linux's answer here, from the one read (`Clone3Read::Refused`): the
        // size alone (E2BIG over a page, EINVAL under the first version), or a
        // read that is proved to fault (EFAULT), which are the first checks of
        // `copy_clone_args_from_user` and `copy_struct_from_user`. The backend
        // is not asked to read the guest's struct again.
        if let Some(super::chosen_ids::Clone3Read::Refused(errno)) = &clone3_read {
            return Err((*errno).into());
        }
        // A clone3's flags, exit signal and child tid address are fields of
        // that read, which takes exactly the struct's `size` bytes, as
        // `copy_from_user` does: Reverie's typed read of the whole 88-byte
        // struct fails for a valid 64-byte one at the end of a mapping, which
        // lost them. A struct that could not be read whole has none (but its
        // flags, where they could be read alone): the kernel fails the call,
        // or reads what Detcore could not.
        let (flags, exit_signal, child_tid) = match &clone_family {
            syscalls::family::CloneFamily::Clone3(_) => {
                let field = |offset| clone3_read.as_ref().and_then(|read| read.field(offset));
                (
                    field(0).map_or_else(CloneFlags::empty, CloneFlags::from_bits_truncate),
                    field(32).map_or(0, |signal| signal as libc::c_int),
                    field(16).map_or(0, |address| address as usize),
                )
            }
            syscalls::family::CloneFamily::Clone(clone) => (
                clone_family.flags(&guest.memory()),
                (clone.flags().bits() & 0xff) as libc::c_int,
                clone_family.child_tid(&guest.memory()),
            ),
            #[cfg(not(target_arch = "aarch64"))]
            _ => (
                clone_family.flags(&guest.memory()),
                libc::SIGCHLD,
                clone_family.child_tid(&guest.memory()),
            ),
        };
        let ctid = child_tid_clear_address(flags, child_tid);
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(D133765135): virtual-capability clone gate.
        // Detcore refuses a namespace clone with EPERM only when the
        // caller's effective capability set lacks CAP_SYS_ADMIN for it
        // (clone_namespace_refused). The legacy exit-signal byte is
        // stripped first (CSIGNAL, kernel/fork.c:2739); a clone3 is
        // gated only after Linux's earlier checks are established clean
        // (copy_clone_args_from_user's size/copy/tail checks and
        // clone3_args_valid, kernel/fork.c:2768-2849), so a partial
        // struct keeps its EFAULT, a nonzero tail its E2BIG, a set_tid
        // clone and a CLONE_PARENT clone keep the backend's ordered
        // answers, and an argument EINVAL keeps precedence. The gate
        // judges the call's one read of its arguments (`clone3_read`),
        // never a second read of guest memory a sibling could have
        // rewritten: a struct Detcore could not read whole is deferred,
        // and one every kernel refuses already returned above. Every
        // NEWUSER-including clone is exempt, and a caller in a
        // guest-created user namespace reads back the full set there
        // through the injected capget. A failed capability read returns
        // its error as it is; Ok(None) defers to the backend. LiteInst
        // clones executed natively outside handle_clone_family do not
        // pass this gate; they are reported through
        // register_external_child.
        let gate_flags = match &clone_family {
            syscalls::family::CloneFamily::Clone(_) => u64::from(flags.bits() as u32) & !0xff,
            _ => u64::from(flags.bits() as u32),
        };
        let validation_deferred = match &clone_family {
            syscalls::family::CloneFamily::Clone3(_) => {
                flags.contains(CloneFlags::CLONE_PARENT)
                    || !matches!(
                        &clone3_read,
                        Some(super::chosen_ids::Clone3Read::Bytes(bytes))
                            if !clone3_earlier_error_deferred(bytes, user_limit)
                    )
            }
            _ => flags.contains(CloneFlags::CLONE_PARENT),
        };
        if !validation_deferred
            && crate::syscall_classification::clone_requires_sys_admin(gate_flags)
            && gate_flags & crate::syscall_classification::CLONE_NEWUSER_FLAG == 0
        {
            let virtual_set = Self::inject_effective_capabilities(guest)
                .await?
                .unwrap_or(u64::MAX);
            if crate::syscall_classification::clone_namespace_refused(gate_flags, virtual_set) {
                crate::syscall_histogram::mark_refused::<T, _>(guest);
                return Err(Errno::EPERM.into());
            }
        }
        // Without sequentialized threads a sibling can run while this call
        // does, and rewrite the pidfd word before it is read back, so no
        // pidfd is tracked then.
        let pidfd_address = guest
            .config()
            .sequentialize_threads
            .then(|| clone_pidfd_address(&clone_family, clone3_read.as_ref(), flags))
            .flatten();
        // Only a CLONE_VFORK parent waits for its child. Every backend runs a
        // forked process child concurrently with its parent and dispatches a
        // cloned thread's syscalls through this tool.
        let is_vfork = flags.contains(CloneFlags::CLONE_VFORK);

        // D41 with IR-5 (A5 step 3c.1c): the first statement of the vfork
        // branch, before `clone_flags` and `pending_vfork` are set, the
        // descriptors promoted or the signal-state copy cloned, so a vfork not
        // run leaves none of them for the death path's exit lifecycle to read.
        if is_vfork && let Some(refused) = super::helpers::kernel_run_entry_refusal(guest)? {
            return Err(refused);
        }

        // A clone that makes a user namespace makes it the caller's effective
        // user ID's (`user_namespace_owner_may_differ`): read now, noted once
        // the clone has made the namespace. Only where Detcore renders procfs
        // files, whose access checks read the record of user namespaces: not
        // under record and replay.
        let user_namespace_owner_may_differ = flags.contains(CloneFlags::CLONE_NEWUSER)
            && !flags.contains(CloneFlags::CLONE_THREAD)
            && !self.cfg.recordreplay_modes
            && self.user_namespace_owner_may_differ(guest).await;

        // The caller's process's guest-visible parent, where its real parent
        // is outside the guest's tree, before the clone makes a process that
        // could read the caller's stat.
        self.record_external_parent_at_clone(guest).await;

        // The child's ID, when Detcore chooses the IDs: taken here, in this
        // turn, before the vfork parent below gives the turn up.
        let clone_plan = self
            .plan_clone_id(
                guest,
                &Syscall::from(clone_family),
                clone3_read.as_ref(),
                set_tid_read.as_ref(),
            )
            .await?;

        // The clone's preparation draws a vfork child's starting priority,
        // before the clone (`ClonePreparation`).
        let (parent_dettid, sequence) = crate::run_mode::choose!(
            T,
            G,
            guest,
            crate::choice::ChoiceSite::VforkChildPriority,
            ClonePreparation {
                detcore: &self,
                flags: &flags,
                is_vfork: &is_vfork,
                child_tid_addr: &ctid,
                exit_signal: &exit_signal,
                user_namespace_owner_may_differ: &user_namespace_owner_may_differ,
            },
        );
        let blocking_child_op_id = ExternalOpId::new(parent_dettid, sequence);

        // A child's exit signal other than SIGCHLD reaches this process when
        // the child exits, at a moment set by host timing. Record it in this
        // turn, before the child exists, for every thread of the caller's
        // process, and never forget it (`Scheduler::record_host_timed_signals`).
        let exit_signals = clone_host_timed_signals(flags, exit_signal);
        if exit_signals != 0 && guest.config().backend.host_timed_signals_are_physical {
            record_host_timed_signals(guest, HostTimedSignalScope::Caller, exit_signals).await;
        }

        if !flags.contains(CloneFlags::CLONE_THREAD) {
            self.promote_before_native_lifecycle(guest);
            self.share_procfs_sequences_before_copy(guest);
        }

        // Actions shared with a new process are withdrawn from the
        // scheduler before the child exists.
        super::signal_shadow::before_clone(guest, flags.bits()).await;

        // From here until it returns, the clone may have made a task the
        // run's record does not name yet (a vfork child runs before its
        // parent's clone returns), so it counts as one (`LiveTasks`). Noted
        // in this turn, before the vfork parent below gives the turn up.
        guest
            .thread_state()
            .live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .begin_clone(parent_dettid);

        trace!("[detcore, dtid {}] parent invoking clone.", parent_dettid);

        // A CLONE_VFORK parent cannot resume until the child execs or exits.
        // Relinquish the parent's scheduler turn before entering that
        // blocking operation.
        if is_vfork && self.cfg.sequentialize_threads {
            let mut resources = Resources::new(parent_dettid);
            resources.insert(
                ResourceID::BlockingVfork(blocking_child_op_id),
                Permission::RW,
            );
            resources.fyi("clone_vfork");
            resource_request(guest, resources).await;
            // Out of the run's sequence until the continuation's grant below;
            // a controlled run refuses a scheduling choice asked meanwhile.
            crate::choice::SchedulingChoices::leave_turn(
                &mut guest.thread_state_mut().choices,
                crate::choice::OffTurn::VforkWait,
            );
        }

        let sysno = Syscall::from(clone_family).number();
        // Whatever the plan, a `clone3` is issued from copies of the struct and
        // array just read (`inject_clone_family`).
        let reads = CloneReads {
            clone3: clone3_read.as_ref(),
            set_tid: set_tid_read.as_ref(),
        };
        let (maybe_res, injected, refused_because) = match self
            .inject_clone_family(guest, clone_family, flags, reads, clone_plan)
            .await
        {
            CloneInjection::Ran(result) => (result, true, None),
            // No call ran: Linux's own answer, from the one read.
            CloneInjection::Answered(errno) => (Err(errno), false, None),
            // No call ran, and the guest's own arguments were not issued in
            // the copies' place. The errno is what the guest gets with
            // --allow-unsupported-syscalls (ENOMEM: a clone Linux could not
            // complete).
            CloneInjection::Refused { errno, reason } => (Err(errno), false, Some(reason)),
            // No call ran, and none could be issued from copies that no thread
            // of the guest can write while it runs: the guest is answered as a
            // kernel without `clone3` answers, and the reason is named in the
            // log ([`note_clone3_unavailable`]). The run goes on: the C library
            // calls `clone`, which has no struct to rewrite.
            CloneInjection::Unavailable { errno, reason } => {
                note_clone3_unavailable(parent_dettid, &reason);
                (Err(errno), false, None)
            }
        };
        // Ask before anything else is injected: the next injection replaces
        // the backend's record.
        let refusal = if maybe_res.is_err() && injected {
            guest.take_unsupported_refusal()
        } else {
            None
        };

        if is_vfork && self.cfg.sequentialize_threads {
            let mut resources = Resources::new(parent_dettid);
            if maybe_res.is_err() {
                // TODO-HUMAN-REVIEW(PR-1152): Review failed deferred-vfork cancellation.
                // The scheduler cannot infer failure from the absence of a registered child: a
                // successful child may also register after this continuation. Report the known
                // injected-syscall outcome explicitly so the scheduler can cancel the barrier and
                // re-admit this parent before we propagate the original error below.
                resources.insert(
                    ResourceID::VforkFailed(blocking_child_op_id),
                    Permission::RW,
                );
                resources.fyi("clone_vfork_failed");
            } else {
                resources.insert(
                    ResourceID::BlockedExternalContinue(blocking_child_op_id),
                    Permission::RW,
                );
                resources.fyi("clone_vfork");
            }
            resource_request(guest, resources).await;
            crate::choice::SchedulingChoices::rejoin_turn(&mut guest.thread_state_mut().choices);
        }

        let ts = guest.thread_state_mut();
        ts.clone_flags = None; // Unset, now that it has been read by the child.
        ts.pending_vfork = None;
        // The clone returned, in this turn: the child it made, if any, is
        // one of the run's tasks from here until a wait reaps its process.
        let child = maybe_res.as_ref().ok().map(|&res| {
            let child = DetTid::from_raw(res as i32);
            let process = if flags.contains(CloneFlags::CLONE_THREAD) {
                ts.detpid.expect("detpid unset")
            } else {
                child
            };
            (child, process)
        });
        ts.live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .end_clone(parent_dettid, child);

        // A backend that cannot create the child says so with a typed refusal
        // (an in-guest backend runs one thread of the guest; KVM cannot give a
        // child some of the sharing Linux allows). Answering the guest with
        // the refusal's errno would be an error Linux never gives a valid
        // clone, so the run is refused instead, as for an exec the backend
        // cannot perform, and named on stderr when the run ends
        // (`report_refusal_reason`).
        let source = if refusal.is_some() {
            "refused by the backend"
        } else {
            "refused"
        };
        let diagnostic = refusal
            .map(|refusal| refusal.diagnostic.to_string())
            .or(refused_because);
        if let (Some(diagnostic), Err(errno)) = (diagnostic, &maybe_res) {
            let named = CloneFlags::from_bits_retain(flags.bits() & !0xff);
            crate::syscalls::helpers::report_refusal_reason(
                self.cfg.panic_on_unsupported_syscalls,
                &format!(
                    "[dtid {parent_dettid}] {sysno} {source}: {diagnostic} (flags {named:?}, \
                     exit signal {exit_signal}). No child was created."
                ),
            );
            if !self.cfg.panic_on_unsupported_syscalls {
                crate::tool_global::report_unsupported_syscall(guest, sysno).await;
            }
            return self
                .refuse_unserviceable_operation_because(guest, sysno, *errno, &diagnostic)
                .await;
        }

        let res = maybe_res?;

        if !flags.contains(CloneFlags::CLONE_THREAD) {
            // Only a successful process clone can let another process mutate
            // inherited open file descriptions. Failed clone-family calls leave
            // the previously observed flock state authoritative.
            guest.thread_state().forget_flock_modes();
        }
        if !flags.contains(CloneFlags::CLONE_FILES) {
            // The child's table is a copy of this one: the descriptions the
            // lock ledger does not follow now have references it never saw
            // taken. Marked here too, for the backends whose child is a copy of
            // this tool state (`FileMetadata::fork_for` marks the child's).
            guest.thread_state().mark_untracked_references_escaped();
        }

        // Match ordinary clone: the parent consumes the priority entropy after
        // the child has inherited the parent state.
        if is_vfork
            && self.cfg.chaos
            && self.cfg.replay_preemptions_from.is_none()
            && self.cfg.replay_schedule_from.is_none()
        {
            let _ = guest
                .thread_state_mut()
                .chaos_prng_next_u64("child_priority");
        }

        let child_tid = Pid::from_raw(res as i32);
        let child_dettid = DetTid::from_raw(child_tid.into()); // TODO(T78538674), virtualized tid/pid
        trace!(
            "[detcore] dtid {} cloned, continuing parent + register new thread.",
            child_dettid
        );

        if !is_vfork {
            create_child_thread(guest, child_dettid, ctid, Some(flags), exit_signal, None).await;
            // The clone made the namespace: note its owner, in the turn that
            // registered the child (a vfork child notes its own at its
            // registration, `Detcore::handle_thread_start`).
            if user_namespace_owner_may_differ {
                crate::tool_global::note_user_namespace_owner_may_differ(guest, child_dettid).await;
            }
        }

        if let Some(address) = pidfd_address {
            self.register_clone_pidfd(guest, address, child_dettid)
                .await;
        }

        {
            // The child will have updated their pedigree, we update ours before continuing.
            let parent_pedigree = &mut guest.thread_state_mut().pedigree;
            let child_pedigree = parent_pedigree.fork_mut();
            debug!(
                "[dtid {}] after creating child thread (tid {}, pedigree {}) parents pedigree becomes {}",
                parent_dettid, child_dettid, child_pedigree, parent_pedigree,
            );
        }

        // A nested creator sees its child's pid in its own PID namespace, as
        // the kernel returned it; Reverie reports the container's
        // (https://github.com/rrnewton/hermit/issues/4090).
        if guest.thread_state().nested_pid_namespace {
            let refusal = match crate::tool_global::local_pid(guest, child_dettid).await {
                Ok(Some(local)) => return Ok(local as i64),
                Ok(None) => {
                    format!("child {child_dettid} has no pid recorded in its creator's namespace")
                }
                Err(reason) => reason,
            };
            tracing::error!(
                "[detcore, dtid {}] the pid a clone in a nested PID namespace returns cannot be translated: {} (https://github.com/rrnewton/hermit/issues/4090)",
                parent_dettid,
                refusal,
            );
            return self
                .refuse_unserviceable_operation(
                    guest,
                    reverie::syscalls::Sysno::clone,
                    Errno::ENOSYS,
                )
                .await;
        }
        Ok(child_dettid.as_raw() as i64)
    }

    // TODO-HUMAN-REVIEW(PR-2985): Review scheduler tracking of set_tid_address.
    /// `set_tid_address` system call.
    ///
    /// Linux owns the guest-visible registration and return value. Detcore
    /// mirrors the accepted address into the scheduler so its modeled
    /// CHILD_CLEARTID wake targets the same word as the backend.
    pub async fn handle_set_tid_address<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SetTidAddress,
    ) -> Result<i64, Error> {
        let address = call.tidptr().map_or(0, |pointer| pointer.as_raw());
        crate::reserved_input::expose_local_overlap(
            guest,
            address as u64,
            4,
            "clear-tid-reserved-reference",
        )?;
        let result = self
            .record_or_replay(guest, Syscall::SetTidAddress(call))
            .await?;
        if guest.config().sequentialize_threads {
            set_child_tid_address(guest, address).await;
        }
        trace!(
            "[detcore, dtid {}] child TID clear address registered: {address:#x}",
            guest.thread_state().dettid,
        );
        Ok(result)
    }

    /// `set_robust_list` system call.
    ///
    /// Still a pass-through: Linux owns the registration and supplies the
    /// result, and Detcore only records the head address so it can replay
    /// `exit_robust_list()` when the thread dies (see
    /// `Self::run_robust_list_owner_death`). Recording happens only after the
    /// kernel accepts the call, so a rejected length or address never becomes
    /// Detcore state.
    ///
    /// The call goes through `record_or_replay`, like every other pass-through.
    /// Using `Guest::inject` directly would keep the classification but drop the
    /// behavior it implies: the syscall would vanish from a `hermit record`
    /// trace, and a log recorded by a build that did record it would no longer
    /// replay.
    // AUTONOMOUS-BOT-IMPLEMENTED
    pub async fn handle_set_robust_list<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SetRobustList,
    ) -> Result<i64, Error> {
        let head = call.head().map(AddrMut::as_raw);
        let len = call.len();
        if let Some(head) = head {
            crate::reserved_input::expose_local_overlap(
                guest,
                head as u64,
                len as u64,
                "robust-list-reserved-reference",
            )?;
        }
        let res = self
            .record_or_replay(guest, Syscall::SetRobustList(call))
            .await?;
        // TODO-HUMAN-REVIEW(PR-2223): Review robust-list
        // head tracking used to drive owner-death wakeups.
        let recorded = match head {
            // `set_robust_list(NULL, ...)` unregisters the list.
            None => None,
            // Fail closed, and not dead code: `len` is the guest's own argument,
            // so a 32-bit guest (or a bug) can present the 12-byte
            // `compat_robust_list_head`, whose fields sit at different offsets.
            // The 64-bit walk would misread it, so refuse to record it at all
            // rather than walk a layout we cannot parse.
            Some(_) if len != robust_list::ROBUST_LIST_HEAD_LEN => None,
            Some(addr) => Some(addr),
        };
        guest.thread_state_mut().record_robust_list_head(recorded);
        trace!(
            "[detcore, dtid {}] robust-list head registered: {:?}",
            guest.thread_state().dettid,
            recorded,
        );
        Ok(res)
    }

    /// Replay Linux's `exit_robust_list()` for the calling thread.
    ///
    /// Linux runs this from `mm_release()` while a task dies. Detcore performs
    /// the same walk and issues the wake against its own modeled waiter pool,
    /// which is where precise-mode futex waiters actually live. Where the
    /// native exit walks the list too ([`OwnerDeathPath::Kernel`],
    /// [`OwnerDeathPath::Barrier`]), Detcore leaves the atomic word transition
    /// to Linux, and the wake reaches a waiter only after Linux has made it.
    /// Where none does ([`OwnerDeathPath::Detcore`], KVM), Detcore makes each
    /// transition itself with the guest's atomic compare-and-exchange, in this
    /// thread's own turn, before its wake. The algorithm is in
    /// [`crate::syscalls::robust_list`]; this function only supplies guest
    /// memory and the scheduler wake.
    ///
    /// Only the precise futex model needs this. Polling and external modes park
    /// waiters in the host kernel, which performs its own robust-list cleanup;
    /// and without thread sequentialization Detcore does not model futexes at
    /// all.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-2223): Review owner-death wakeup
    // emulation, which changes how a dying thread's peers are scheduled.
    async fn run_robust_list_owner_death<G: Guest<Self>>(&self, guest: &mut G) {
        let Some(path) = self.robust_owner_death_path() else {
            return;
        };
        let Some(head) = guest.thread_state().robust_list_head else {
            return;
        };
        let dettid = guest.thread_state().dettid;
        // Which TID goes in the comparison? Not one Detcore hands out: `gettid`
        // is a reviewed pass-through, and glibc puts the value the kernel
        // supplied through `CLONE_PARENT_SETTID` into the lock word, not a
        // `gettid` result. The comparison is valid for a narrower reason —
        // `DetTid` currently *is* the raw namespaced `Tid`. `init_thread_state`
        // builds every one with `DetPid::from_raw(tid.into())` (detcore/src/lib.rs,
        // `lib.rs:1257` at this commit), four lines under
        // `// TODO(T78538674): virtualize tid, extend tid<=>dettid mapping here.`
        // Completing that TODO breaks this comparison, which would then have to
        // map back to the guest-visible TID.
        // `hermit-cli/tests/robust_futex_owner_death.rs` is the tripwire: it
        // fails the moment the two diverge.
        let owner_tid = dettid.as_raw() as u32;

        let mut marked = HashMap::new();
        let mut unsupported = None;
        let transition = if path == OwnerDeathPath::Detcore {
            OwnerWordTransition::Detcore {
                unsupported: &mut unsupported,
            }
        } else {
            OwnerWordTransition::Linux
        };
        let mut effects = GuestRobustEffects::<'_, G, T> {
            guest,
            dettid,
            staged_wakes: None,
            marked: &mut marked,
            transition,
            tool: PhantomData,
        };
        let outcome = robust_list::exit_robust_list(&mut effects, head, owner_tid).await;
        // A later exit_group of this group must not walk this list again: on
        // DBT and KVM it walks at its grant, which may come before this
        // thread's exit hook drops the registration.
        if matches!(path, OwnerDeathPath::Barrier | OwnerDeathPath::Detcore) {
            guest.thread_state().mark_robust_list_walked_by_tool();
        }
        if let Some(errno) = unsupported {
            self.refuse_unexchangeable_owner_word(guest, dettid, errno, OwnerDeath::Exit)
                .await;
        }
        if outcome.head_unreadable {
            trace!(
                "[detcore, dtid {}] unreadable robust-list head at {:#x}; no owner-death wakeups",
                dettid, head,
            );
        } else if outcome.aborted || outcome.next_faulted || outcome.truncated {
            trace!(
                "[detcore, dtid {}] robust-list walk stopped early after {} entr(ies): {:?}",
                dettid, outcome.entries_visited, outcome,
            );
        }
    }

    /// Read every registered robust list in the current thread group while
    /// its address space still exists, but hold its modeled wakes until the
    /// corresponding exit callback. On ptrace that callback confirms Linux has
    /// completed the atomic owner-word update.
    ///
    /// On [`OwnerDeathPath::Barrier`] nothing is staged. An exit_group walks
    /// the words and wakes their waiters at once instead
    /// (`Self::handle_exit_group`), and no waiter runs before the kernel has
    /// ended the group. A delivered signal
    /// may still be caught or ignored: Detcore must not mark a live owner's
    /// word, and that backend's native exit callback cannot tell which signal
    /// ended the thread group. Nor on [`OwnerDeathPath::Detcore`], where
    /// Detcore walks, stores and wakes at the exit itself, and for a signal
    /// only once its default action is known to end the group
    /// (`Self::walk_robust_lists_before_fatal_delivery`).
    pub(crate) async fn stage_thread_group_robust_list_wakes<G: Guest<Self>>(
        &self,
        guest: &mut G,
        reason: RobustListExit,
    ) {
        match self.robust_owner_death_path() {
            None | Some(OwnerDeathPath::Barrier) | Some(OwnerDeathPath::Detcore) => {}
            Some(OwnerDeathPath::Kernel) => {
                let staged = self
                    .read_thread_group_robust_list_wakes(guest, OwnerDeath::Exit)
                    .await;
                guest.thread_state().stage_robust_list_wakes(reason, staged);
            }
        }
    }

    /// Replay Linux's `exit_robust_list()` for each `(owner, head)` of the
    /// current thread group, in owner order, as that owner's list, waking at
    /// once ([`OwnerDeathPath::Barrier`], [`OwnerDeathPath::Detcore`]). On
    /// Barrier the threads the grant killed have not made their native exits
    /// (`ThreadState::wait_for_exit_group_robust_walk`), so every word reads as
    /// the guest left it, and Linux makes the transitions; on Detcore no
    /// native exit ever walks, and Detcore makes them itself.
    async fn run_thread_group_robust_list_owner_death<G: Guest<Self>>(
        &self,
        guest: &mut G,
        heads: Vec<RobustListOwner>,
        path: OwnerDeathPath,
    ) {
        // One group exit: a word Linux marks under one owner reads as marked
        // under every later one.
        let mut marked = HashMap::new();
        let mut unsupported = None;
        for RobustListOwner {
            dettid: owner,
            head,
        } in heads
        {
            let transition = if path == OwnerDeathPath::Detcore {
                OwnerWordTransition::Detcore {
                    unsupported: &mut unsupported,
                }
            } else {
                OwnerWordTransition::Linux
            };
            let mut effects = GuestRobustEffects::<'_, G, T> {
                guest,
                dettid: owner,
                staged_wakes: None,
                marked: &mut marked,
                transition,
                tool: PhantomData,
            };
            let outcome =
                robust_list::exit_robust_list(&mut effects, head, owner.as_raw() as u32).await;
            if outcome.head_unreadable || outcome.aborted {
                trace!(
                    "[detcore, dtid {}] robust-list owner death stopped early: {:?}",
                    owner, outcome,
                );
            }
            if let Some(errno) = unsupported {
                self.refuse_unexchangeable_owner_word(guest, owner, errno, OwnerDeath::Exit)
                    .await;
            }
        }
    }

    /// The owner-word transitions of a thread group that dies as a whole,
    /// where Detcore makes them itself ([`OwnerDeathPath::Detcore`]): at the
    /// grant of the `Exit` request that ends the group (an exit_group, or a
    /// SIGKILL a thread sends its own process), whose filing
    /// (`ThreadState::file_exit_group_for_robust_lists`) kept the threads the
    /// grant killed registered. Every registration current at the grant is
    /// walked, in owner order, as `do_group_exit` makes each thread's own exit
    /// walk its list (`do_exit`, `exit_mm_release`, `futex_exit_release`),
    /// less a thread whose own exit Detcore already walked.
    async fn run_granted_group_robust_list_owner_death<G: Guest<Self>>(&self, guest: &mut G) {
        guest.thread_state().begin_exit_group_robust_walk();
        let owners = guest.thread_state().robust_list_owners_for_exit_group();
        guest
            .thread_state()
            .mark_robust_lists_walked_by_tool(&owners);
        self.run_thread_group_robust_list_owner_death(guest, owners, OwnerDeathPath::Detcore)
            .await;
        guest.thread_state().finish_exit_group_robust_walk();
    }

    /// Refuse the run, by name, at a robust-list owner word the backend
    /// cannot exchange atomically ([`robust_list::FutexCasOutcome::Unsupported`]),
    /// where no Linux exit or exec will mark it ([`OwnerDeathPath::Detcore`]):
    /// Linux marks such a word `FUTEX_OWNER_DIED` and wakes a waiter at its
    /// owner's death, or at an exec once it can no longer fail, and skipping
    /// it would leave that waiter parked for good. `death` words the message:
    /// an exec walks only once it can no longer fail
    /// (`Self::commit_exec_robust_lists`), so a failed exec never gets here.
    async fn refuse_unexchangeable_owner_word<G: Guest<Self>>(
        &self,
        guest: &mut G,
        owner: DetTid,
        errno: Errno,
        death: OwnerDeath,
    ) -> ! {
        let message = match death {
            OwnerDeath::Exit => format!(
                "hermit: thread {owner} died owning a robust futex whose word this backend \
                 cannot exchange atomically ({errno}); Linux marks that word \
                 FUTEX_OWNER_DIED and wakes a waiter at the owner's death, and no Linux exit \
                 does that for this backend's threads, so the run is refused \
                 (https://github.com/rrnewton/hermit/issues/4529)"
            ),
            OwnerDeath::Exec => format!(
                "hermit: an exec that can no longer fail walks thread {owner}'s robust list, \
                 which holds a robust futex whose word this backend cannot exchange \
                 atomically ({errno}); Linux marks that word FUTEX_OWNER_DIED and wakes a \
                 waiter there (futex_exec_release), and no Linux exec does that for this \
                 backend's threads, so the run is refused \
                 (https://github.com/rrnewton/hermit/issues/4529)"
            ),
        };
        tracing::error!("{message}");
        let _ = std::io::Write::write_fmt(
            &mut crate::util::RetryingStderr,
            format_args!("{message}\n"),
        );
        crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            .await
    }

    /// How this backend orders owner-death wakes after Linux's walk, or `None`
    /// where Detcore does not model robust-futex owner death.
    ///
    /// Only the precise futex model needs owner death modeled. Polling and
    /// external modes park waiters in the host kernel, which performs its own
    /// robust-list cleanup; and without thread sequentialization Detcore does
    /// not model futexes at all.
    fn robust_owner_death_path(&self) -> Option<OwnerDeathPath> {
        owner_death_path(&self.cfg)
    }

    /// Whether a SIGKILL that a thread sends its own process walks the
    /// process's robust lists at the grant of the `Exit` request it files
    /// (`Self::reserve_controlled_self_sigkill_exit`, the only route such a
    /// SIGKILL takes on a backend that cancels killed threads' RPCs), as an
    /// exit_group does: on [`OwnerDeathPath::Detcore`], where no Linux exit
    /// walks them. Elsewhere the sender records the lists for Linux's walk
    /// (`Self::record_sigkill_robust_lists`) or the backend walks them.
    pub(crate) fn sigkill_of_own_process_walks_robust_lists(&self) -> bool {
        self.robust_owner_death_path() == Some(OwnerDeathPath::Detcore)
    }

    /// The walk of [`Self::sigkill_of_own_process_walks_robust_lists`], at the
    /// grant: every registration of the sender's process, stored and woken in
    /// the sender's turn, before the send that ends the process.
    pub(crate) async fn walk_robust_lists_of_granted_sigkill<G: Guest<Self>>(&self, guest: &mut G) {
        self.run_granted_group_robust_list_owner_death(guest).await;
    }

    /// Whether a successful exec gives the new image a robust-list state of
    /// its own (`ThreadState::start_robust_list_process_for_exec`): on
    /// [`OwnerDeathPath::Detcore`], where an exit_group filed by a thread the
    /// exec killed would otherwise keep that thread's old registration listed
    /// for a walk that stores into the new image.
    pub(crate) fn exec_starts_a_new_robust_list_process(&self) -> bool {
        self.robust_owner_death_path() == Some(OwnerDeathPath::Detcore)
    }

    /// Before the send of SIGKILL reservation `token`, record the robust list
    /// of every thread the send kills (`Scheduler::sigkill_dying_threads`),
    /// for its exit callback to walk ([`Self::sigkill_robust_list_wakes`]).
    ///
    /// Linux walks a dying thread's robust list in its own exit, before its
    /// address space goes away (`exit_mm_release`, `futex_exit_release`,
    /// `exit_robust_list`), however the thread dies. A SIGKILL leaves no stop
    /// at which Detcore could read the list, and the exit callback comes after
    /// the address space is gone, so the sender reads it here, in its own turn.
    /// Nothing changes the list between this read and Linux's walk: the
    /// victims run no guest code again, and no other guest thread takes a turn
    /// before the send. Only the backends whose exit callback follows Linux's
    /// walk need it ([`OwnerDeathPath::Kernel`]), and those run Detcore in the
    /// tracer, which may read every guest's memory.
    pub(crate) async fn record_sigkill_robust_lists<G: Guest<Self>>(
        &self,
        guest: &mut G,
        token: u64,
    ) {
        if self.robust_owner_death_path() != Some(OwnerDeathPath::Kernel) {
            return;
        }
        let mut lists = Vec::new();
        for (tid, mm) in crate::tool_global::sigkill_dying_threads(guest, token).await {
            if let Some(list) = robust_list::record_robust_list(tid.as_raw()).await {
                lists.push((tid, mm, list));
            }
        }
        if !lists.is_empty() {
            crate::tool_global::record_sigkill_robust_lists(guest, token, lists).await;
        }
    }

    /// In the exit callback of a thread a SIGKILL ended, replay Linux's
    /// `exit_robust_list` over the list the SIGKILL's sender recorded for it
    /// ([`Self::record_sigkill_robust_lists`]) and deliver its wakes: one
    /// waiter per futex Linux marked `FUTEX_OWNER_DIED` with `FUTEX_WAITERS`
    /// set, and one per pending word that held no owner. Linux has made every
    /// owner-word transition by now, as for the other exits on this path. A
    /// victim's wakes are held until every victim of the send is accounted and
    /// then run in victim order (`Scheduler::retain_sigkill_victim_wakes`); the
    /// sender of a send that ended its own process still holds its `Exit`
    /// grant, so its wakes run at once, before any other thread takes a turn.
    pub(crate) async fn sigkill_robust_list_wakes<R: GlobalRPC<GlobalState>>(
        &self,
        global_state: &R,
        thread_state: &ThreadState<T>,
        exit_signal: Option<i32>,
    ) {
        if exit_signal != Some(libc::SIGKILL)
            || self.robust_owner_death_path() != Some(OwnerDeathPath::Kernel)
            // A list staged for this exit is delivered by the staged path.
            || thread_state.has_matching_robust_list_exit(exit_signal)
        {
            return;
        }
        let time = thread_state.thread_logical_time.clone();
        let mm = thread_state.mm_id;
        let Some(list) =
            crate::tool_global::take_sigkill_robust_list(time.clone(), global_state, mm).await
        else {
            return;
        };
        let dettid = thread_state.dettid;
        // The owner word holds the TID the kernel gave the thread, which is the
        // raw `DetTid` (see `Self::run_robust_list_owner_death`).
        let (futexes, outcome) =
            robust_list::owner_death_wakes_in_snapshot(&list, dettid.as_raw() as u32, |address| {
                thread_state.futex_id(address, false)
            })
            .await;
        if outcome.head_unreadable || outcome.aborted || outcome.next_faulted || outcome.truncated {
            trace!(
                "[detcore, dtid {}] SIGKILLed thread's robust-list walk stopped early: {:?}",
                dettid, outcome,
            );
        }
        let wakes: Vec<(DetTid, RobustListWake)> = futexes
            .into_iter()
            .map(|futex| (dettid, RobustListWake { futex }))
            .collect();
        let identities: Vec<FutexID> = wakes.iter().map(|(_, wake)| wake.futex).collect();
        let counts =
            crate::tool_global::robust_list_wakes_after_exit(time, global_state, mm, wakes).await;
        // A held batch is answered with no counts and logged when it runs.
        for (futex, count) in identities.into_iter().zip(counts) {
            info!(
                "[detcore, dtid {}] robust-list owner death woke {} waiter(s) on futex {:?} after physical exit",
                dettid, count, futex,
            );
        }
    }

    /// The owner-death wakes a successful execve makes Linux deliver, in
    /// delivery order, for a backend that runs the native execve outside
    /// Detcore's handler and so cannot stage them in this thread's state (DBT,
    /// whose new image starts a fresh runtime). Read while the old image is
    /// mapped, before the native exec; none where Detcore does not model
    /// owner death (<https://github.com/rrnewton/hermit/issues/4268>).
    pub async fn exec_robust_list_wakes<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Vec<(DetTid, FutexID)> {
        if self.robust_owner_death_path().is_none() {
            return Vec::new();
        }
        let wakes = self
            .read_thread_group_robust_list_wakes(guest, OwnerDeath::Exec)
            .await;
        crate::tool_local::flatten_exec_robust_list_wakes(wakes)
            .into_iter()
            .map(|(owner, wake)| (owner, wake.futex))
            .collect()
    }

    /// The owner-death wakes Linux's `exit_robust_list` would make for every
    /// registered robust list in the current thread group, read without
    /// changing guest memory, held for the caller to deliver: Linux makes the
    /// owner-word transitions ([`Self::robust_list_wakes_of`]). A thread whose
    /// own exit Detcore already walked (its head stays registered while an
    /// exit_group is filed) is left out, as an exit_group's walk leaves it
    /// out, so no list is walked twice (Claude review of
    /// https://github.com/rrnewton/hermit/pull/4352, F4).
    async fn read_thread_group_robust_list_wakes<G: Guest<Self>>(
        &self,
        guest: &mut G,
        death: OwnerDeath,
    ) -> Vec<(DetTid, Vec<RobustListWake>)> {
        let owners = guest.thread_state().robust_list_owners_for_exit_group();
        self.robust_list_wakes_of(guest, death, owners, false).await
    }

    /// At the entry of an exec, where Detcore walks the robust lists itself
    /// ([`OwnerDeathPath::Detcore`]): keep what the walk needs for the exec's
    /// point of no return ([`Self::commit_exec_robust_lists`]), the old
    /// image's `memory_metadata` and `mm_id` and the registrations to walk,
    /// read now, before the entry gives the thread the new image's state. A
    /// walk of lists that hold no entry and no pending entry would change
    /// nothing, so nothing is kept for one. Every other guest thread is held
    /// off from here to the point of no return, so the registrations cannot
    /// change in between.
    fn plan_exec_robust_lists<G: Guest<Self>>(
        &self,
        guest: &mut G,
        memory_metadata: &Arc<Mutex<MemoryMetadata>>,
        mm_id: crate::types::MmId,
    ) {
        let owners = guest.thread_state().robust_list_owners_for_exit_group();
        if !owners
            .iter()
            .any(|owner| robust_list_holds_an_entry(guest, owner.head))
        {
            return;
        }
        guest.thread_state_mut().exec_robust_commit = Some(crate::tool_local::ExecRobustCommit {
            owners,
            memory_metadata: Arc::clone(memory_metadata),
            mm_id,
        });
    }

    /// The robust-list walk an exec owes where Detcore walks the lists itself
    /// ([`OwnerDeathPath::Detcore`], KVM), made where Linux makes it: once the
    /// exec can no longer fail, with the old image still mapped. The backend
    /// calls `Tool::handle_exec_commit` there, after it has read the path,
    /// argv and envp and validated the new image, before it replaces the
    /// image; Linux's `begin_new_exec` passes `point_of_no_return`, ends the
    /// other threads in `de_thread`, and walks the lists from `exec_mmap`'s
    /// `exec_mm_release` (`futex_exec_release`), after `do_execveat_common`
    /// copied the strings (fs/exec.c). So a failed exec walks nothing, and no
    /// store can change a string the exec copies. Every list kept at the
    /// exec's entry ([`Self::plan_exec_robust_lists`]) is walked, the caller's
    /// last and as the thread group ID's ([`Self::robust_list_wakes_of`]),
    /// each word stored with the guest's compare-and-exchange; a word the
    /// backend cannot exchange refuses the run by name, at this point and so
    /// only for an exec that succeeds. The walk's wakes name the old image's
    /// futexes, and wait for the new image's first callback
    /// (`ThreadState::stage_robust_list_wakes_for_exec`).
    pub(crate) async fn commit_exec_robust_lists<G: Guest<Self>>(&self, guest: &mut G) {
        let Some(crate::tool_local::ExecRobustCommit {
            owners,
            memory_metadata,
            mm_id,
        }) = guest.thread_state_mut().exec_robust_commit.take()
        else {
            return;
        };
        // The exec's entry gave the thread the new image's mapping model and
        // address-space identity; the walk's futex keys are the old image's.
        let (new_memory_metadata, new_mm_id) = {
            let thread_state = guest.thread_state_mut();
            (
                std::mem::replace(&mut thread_state.memory_metadata, memory_metadata),
                std::mem::replace(&mut thread_state.mm_id, mm_id),
            )
        };
        // A thread the exec ends must not walk its list again at its own exit.
        guest
            .thread_state()
            .mark_robust_lists_walked_by_tool(&owners);
        let wakes = self
            .robust_list_wakes_of(guest, OwnerDeath::Exec, owners, true)
            .await;
        let thread_state = guest.thread_state_mut();
        thread_state.memory_metadata = new_memory_metadata;
        thread_state.mm_id = new_mm_id;
        thread_state.stage_robust_list_wakes_for_exec(wakes);
    }

    /// Refuse the run, by name, when a successful exec's new image starts
    /// with its robust-list walk unmade: the backend replaced the image
    /// without calling `Tool::handle_exec_commit`, so the walk Linux makes at
    /// the exec ([`Self::commit_exec_robust_lists`]) never ran, and a waiter
    /// on a word the old image owned would stay parked for good.
    pub(crate) async fn refuse_unwalked_exec<G: Guest<Self>>(&self, guest: &mut G) -> ! {
        let dettid = guest.thread_state().dettid;
        let message = format!(
            "hermit: thread {dettid}'s exec replaced its image without the backend reporting \
             the exec's point of no return (Tool::handle_exec_commit), so the robust-list walk \
             Linux makes there did not run, and the run is refused \
             (https://github.com/rrnewton/hermit/issues/4529)"
        );
        tracing::error!("{message}");
        let _ = std::io::Write::write_fmt(
            &mut crate::util::RetryingStderr,
            format_args!("{message}\n"),
        );
        crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            .await
    }

    /// Refuse the run, by name, when the backend reported that an exec could
    /// no longer fail (`Tool::handle_exec_commit`, which made the robust-list
    /// walk) and the exec then failed: the walk's stores are made, and Linux
    /// makes none for an exec that fails.
    async fn refuse_failed_committed_exec<G: Guest<Self>>(
        &self,
        guest: &mut G,
        errno: impl std::fmt::Display,
    ) -> ! {
        let dettid = guest.thread_state().dettid;
        let message = format!(
            "hermit: thread {dettid}'s exec failed ({errno}) after the backend reported that it \
             could no longer fail (Tool::handle_exec_commit) and its robust lists were walked; \
             Linux walks nothing at a failed exec, so the run is refused \
             (https://github.com/rrnewton/hermit/issues/4529)"
        );
        tracing::error!("{message}");
        let _ = std::io::Write::write_fmt(
            &mut crate::util::RetryingStderr,
            format_args!("{message}\n"),
        );
        crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            .await
    }

    /// Walk each of `owners`' robust lists as Linux's `exit_robust_list`
    /// does, returning each owner's owner-death wakes, held for the caller to
    /// deliver. With `detcore_stores` false the walk only reads guest memory:
    /// Linux makes the owner-word transitions. With it true
    /// ([`OwnerDeathPath::Detcore`]), Detcore makes them, with the guest's
    /// atomic compare-and-exchange, and a word the backend cannot exchange
    /// refuses the run by name (`Self::refuse_unexchangeable_owner_word`).
    /// Callers decide whether Detcore models owner death at all
    /// ([`Self::robust_owner_death_path`]).
    ///
    /// Each list is walked as its owner's, with that owner's TID, except the
    /// caller's own list in an exec by a thread that is not the group leader.
    /// `de_thread` gives that caller the leader's TID (`exchange_tids`) before
    /// `exec_mm_release` walks its list, so `handle_futex_death` compares the
    /// owner words with the thread group ID and leaves a word the caller owns
    /// under its old TID alone (fs/exec.c, kernel/futex/core.c).
    async fn robust_list_wakes_of<G: Guest<Self>>(
        &self,
        guest: &mut G,
        death: OwnerDeath,
        owners: Vec<RobustListOwner>,
        detcore_stores: bool,
    ) -> Vec<(DetTid, Vec<RobustListWake>)> {
        let caller = guest.thread_state().dettid;
        let tgid = guest.thread_state().detpid.expect("detpid unset");
        let mut heads: Vec<(DetTid, usize)> = owners
            .into_iter()
            .map(|owner| (owner.dettid, owner.head))
            .collect();
        if death == OwnerDeath::Exec {
            // de_thread waits until every other thread has exited, each walking
            // its own list, before exec_mm_release walks the caller's; with
            // marks carried across lists, the caller's must come last (Claude
            // review of https://github.com/rrnewton/hermit/pull/4277 at
            // 65138a17, N5).
            heads.sort_by_key(|(owner, _)| *owner == caller);
        }
        let mut staged = Vec::with_capacity(heads.len());
        let mut marked = HashMap::new();
        let mut unsupported = None;
        for (owner, head) in heads {
            let walked_as = if death == OwnerDeath::Exec && owner == caller {
                tgid.as_raw()
            } else {
                owner.as_raw()
            };
            let mut wakes = Vec::new();
            let transition = if detcore_stores {
                OwnerWordTransition::Detcore {
                    unsupported: &mut unsupported,
                }
            } else {
                OwnerWordTransition::Linux
            };
            let mut effects = GuestRobustEffects::<'_, G, T> {
                guest,
                dettid: owner,
                staged_wakes: Some(&mut wakes),
                marked: &mut marked,
                transition,
                tool: PhantomData,
            };
            let outcome = robust_list::exit_robust_list(&mut effects, head, walked_as as u32).await;
            if outcome.head_unreadable || outcome.aborted {
                trace!(
                    "[detcore, dtid {}] could not stage complete robust-list owner-death effects: {:?}",
                    owner, outcome,
                );
            }
            if let Some(errno) = unsupported {
                self.refuse_unexchangeable_owner_word(guest, owner, errno, death)
                    .await;
            }
            staged.push((owner, wakes));
        }
        staged
    }

    /// Exit system call
    pub async fn handle_exit<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Exit,
    ) -> Result<i64, Error> {
        // This thread may be its process's last (`crate::guest_log`).
        crate::guest_log::flush_unsent();
        // A raw `exit` of a process's last thread ends the process as an
        // `exit_group` does, and the scheduler then sends the parent's SIGCHLD
        // with Linux's siginfo, as for `handle_exit_group`. Only the exit grant
        // knows whether this thread is the last, so every raw exit reports its
        // status, kept for this thread alone until that grant settles it.
        if self.cfg.backend.reports_kernel_child_exit_signals {
            let uid = real_uid(guest.tid().as_raw()).unwrap_or_else(|| unsafe { libc::getuid() });
            crate::tool_global::child_exit_sigchld(
                guest,
                crate::scheduler::child_exit_sigchld::ChildExitSigchldControl::RawExitStatus {
                    code: libc::CLD_EXITED,
                    status: call.status() & 0xff,
                    uid,
                },
            )
            .await;
        }
        // The leader's raw exit is the exit code its zombie keeps
        // (`task_struct::exit_code`, `(status & 0xff) << 8`, kernel/exit.c:1069
        // in 6.17), which the process's `stat` shows unless the group later
        // dies as a whole (`Scheduler::record_exit_code`). Recorded in its
        // turn, before the exit that makes it a zombie.
        let state = guest.thread_state();
        if let Some(process) = state.detpid
            && process.as_raw() == state.dettid.as_raw()
        {
            crate::tool_global::record_exit_code(guest, process, (call.status() & 0xff) << 8).await;
        }
        let request = guest.thread_state().mk_request(
            ResourceID::Exit {
                group: false,
                process: guest.thread_state().detpid.expect("detpid unset"),
                mm: guest.thread_state().mm_id,
            },
            Permission::RW,
        );
        resource_request(guest, request).await;
        // Granted: still one of the run's tasks until the grant is committed
        // below (`LiveTasks`).
        let dettid = guest.thread_state().dettid;
        guest
            .thread_state()
            .live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .note_exit(dettid);
        self.run_robust_list_owner_death(guest).await;
        // A leader whose group lives on is a zombie from here until its last
        // sibling leaves, and its backend reports its exit only then: it
        // leaves the scheduler now, after its last request
        // (https://github.com/rrnewton/hermit/issues/4100).
        let state = guest.thread_state();
        if self.cfg.sequentialize_threads
            && state
                .detpid
                .is_some_and(|pid| pid.as_raw() == state.dettid.as_raw())
            && crate::tool_global::retire_exited_leader(guest).await
            && self.cfg.replay_data.is_some()
        {
            // The recorder reads the process's descriptor table through its
            // leader, which is a zombie from here, so it would record the
            // group's later output as ordinary writes that replay drops
            // (https://github.com/rrnewton/hermit/issues/4244).
            let message = format!(
                "hermit: thread-group leader {} exited while its threads run on, which record \
                 and replay cannot yet capture, so the run is refused \
                 (https://github.com/rrnewton/hermit/issues/4244)",
                guest.thread_state().dettid
            );
            tracing::error!("{message}");
            let _ = std::io::Write::write_fmt(
                &mut crate::util::RetryingStderr,
                format_args!("{message}\n"),
            );
            crate::tool_global::unrecoverable_shutdown(
                guest,
                detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
            )
            .await;
        }
        // A table's last holder takes it with its exit: after the grant, just
        // before the native exit, as an exit_group does
        // (`Self::release_table_at_exit`).
        self.release_table_at_exit(guest, false).await;
        // The grant is committed: the last thing this thread does in its turn
        // before the native exit, after which, with sequentialized threads,
        // it never runs again. Where the backend reports the exit complete
        // afterwards (`BackendCapabilities::runs_exit_robust_list`: its exit
        // hook comes after the kernel's `mm_release`), a thread that does not
        // lead its process leaves the run's tasks here, its report awaited
        // before any off-turn binder call is issued. A leader stays, a zombie,
        // until a wait reaps its process, as does every thread elsewhere
        // (`LiveTasks::commit_thread_exit`).
        if self.cfg.sequentialize_threads && self.cfg.backend.runs_exit_robust_list {
            let detpid = guest.thread_state().detpid.expect("detpid unset");
            guest
                .thread_state()
                .live_tasks
                .lock()
                .expect("live tasks mutex poisoned")
                .commit_thread_exit(dettid, detpid);
        }
        // It's ok here that we skip running the posthook:
        guest.tail_inject(call).await
    }

    /// Exit_group system call
    pub async fn handle_exit_group<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::ExitGroup,
    ) -> Result<i64, Error> {
        crate::reserved_input::before_exit_group(guest)?;
        // One of the last points where this process's unsent warnings can
        // still be reported (`crate::guest_log`).
        crate::guest_log::flush_unsent();
        // Where the kernel also notifies the parent, the scheduler sends the
        // parent's SIGCHLD itself and gives it the siginfo Linux would
        // (`scheduler::child_exit_sigchld`): CLD_EXITED and the exit code.
        if self.cfg.backend.reports_kernel_child_exit_signals {
            let uid = real_uid(guest.tid().as_raw()).unwrap_or_else(|| unsafe { libc::getuid() });
            crate::tool_global::child_exit_sigchld(
                guest,
                crate::scheduler::child_exit_sigchld::ChildExitSigchldControl::ExitStatus {
                    code: libc::CLD_EXITED,
                    status: call.status() & 0xff,
                    uid,
                },
            )
            .await;
        }
        // The exit code the zombie keeps until it is reaped, which its
        // rendered `/proc/<pid>/stat` shows (field 52): `exit_group` passes
        // the status shifted left by 8 to `do_group_exit` (kernel/exit.c:1113
        // in 6.17), on every backend (`Scheduler::record_exit_code`).
        if let Some(process) = guest.thread_state().detpid {
            crate::tool_global::record_exit_code(guest, process, (call.status() & 0xff) << 8).await;
        }
        // On [`OwnerDeathPath::Barrier`] the walk follows the grant and wakes
        // at once, as an exit does (`Self::run_robust_list_owner_death`):
        // nothing can call the exit_group off, the grant logically kills the
        // group's other threads, so none of them runs guest code again, and
        // the scheduler commits no turn until the kernel has ended every
        // thread of the group, so no waiter runs before Linux has marked its
        // word. Holding the wakes for the exit callbacks would lose them on
        // DBT, which answers a logically killed thread's callback
        // `ThreadExited`. Read the registrations at the grant, as Linux's
        // walks use the ones current when each thread dies. Filing first keeps
        // an exiting thread's head registered until then and holds the killed
        // threads' native exits until the walk is done
        // (`ThreadState::file_exit_group_for_robust_lists`,
        // `ThreadState::wait_for_exit_group_robust_walk`): a killed thread's
        // native exit would otherwise let Linux mark and clear its words before
        // the walk reads them. The lists stay mapped until the native
        // exit_group.
        //
        // On [`OwnerDeathPath::Detcore`] the walk follows the grant too, and
        // stores each owner word itself: no Linux exit will. Filing keeps the
        // killed threads' registrations for the walk however early their exit
        // hooks run.
        let path = self.robust_owner_death_path();
        if matches!(
            path,
            Some(OwnerDeathPath::Barrier) | Some(OwnerDeathPath::Detcore)
        ) {
            guest.thread_state().file_exit_group_for_robust_lists();
        }
        let request = guest.thread_state().mk_request(
            ResourceID::Exit {
                group: true,
                process: guest.thread_state().detpid.expect("detpid unset"),
                mm: guest.thread_state().mm_id,
            },
            Permission::RW,
        );
        resource_request(guest, request).await;
        // Every task of the process exited, each counted among the run's
        // tasks until a wait reaps it (`LiveTasks`).
        let detpid = guest.thread_state().detpid.expect("detpid unset");
        guest
            .thread_state()
            .live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .note_process_exit(detpid);
        match path {
            Some(OwnerDeathPath::Barrier) => {
                guest.thread_state().begin_exit_group_robust_walk();
                let owners = guest.thread_state().robust_list_owners_for_exit_group();
                self.run_thread_group_robust_list_owner_death(
                    guest,
                    owners,
                    OwnerDeathPath::Barrier,
                )
                .await;
                guest.thread_state().finish_exit_group_robust_walk();
            }
            Some(OwnerDeathPath::Detcore) => {
                self.run_granted_group_robust_list_owner_death(guest).await
            }
            Some(OwnerDeathPath::Kernel) | None => {
                self.stage_thread_group_robust_list_wakes(guest, RobustListExit::ExitGroup)
                    .await
            }
        }
        // Every thread of the process exits with it: a table only they held
        // goes with this exit, once the grant has logically ended the other
        // threads, so none of them runs again against a table Detcore has let
        // go, and before the native exit_group, so no turn runs between
        // (`Self::release_table_at_exit`).
        self.release_table_at_exit(guest, true).await;
        // It's ok here that we skip running the posthook:
        guest.tail_inject(call).await
    }

    /// On DBT, end the thread group in the schedule before a signal that
    /// ends it by default is delivered natively
    /// (<https://github.com/rrnewton/hermit/issues/4278>). DynamoRIO carries
    /// out such a default action itself, and before the process exits it
    /// synchronizes with every other thread of it. A thread waiting for its
    /// turn is blocked in the client's call to the coordinator, inside a
    /// DynamoRIO event callback, where DynamoRIO cannot suspend it, so the
    /// dying thread waited for it forever. The `Exit` grant of an exit_group
    /// logically kills the group's other threads and cancels their pending
    /// requests, so each returns from its callback and can be synchronized;
    /// the robust lists are walked as an exit_group's are. Returns whether it
    /// ended the group.
    ///
    /// The decision is the action read in this thread's `InboundSignal` turn.
    /// Linux commits it under the signal lock: for an unblocked signal,
    /// `complete_signal` sets `SIGNAL_GROUP_EXIT` and queues SIGKILL to every
    /// other thread of the group, so no sibling runs another user instruction
    /// after the decision. Filing the `Exit` request ends this thread's turn,
    /// so the thread first asks that the request be granted at the very next
    /// turn (`Scheduler::hold_turn_for_group_exit`). No sibling takes a turn
    /// between the decision and the grant, which logically kills the siblings,
    /// so none runs guest code before the native delivery (Claude re-check of
    /// https://github.com/rrnewton/hermit/pull/4387).
    ///
    /// Should a sibling still run first, its action change must not undo the
    /// decision. DynamoRIO reads the action again when it delivers, so after
    /// the grant the action is read again and, if a sibling changed it, set
    /// back to `SIG_DFL` in this dying process, and the delivery carries out
    /// the committed decision (Codex review of
    /// https://github.com/rrnewton/hermit/pull/4387, P1).
    ///
    /// The gate is this backend's: DynamoRIO carries out a default action in
    /// the process and synchronizes every thread before it exits. Today only
    /// DBT sends process signals to a named thread
    /// (`requires_thread_directed_process_signals`), so that flag selects it.
    pub(crate) async fn end_thread_group_before_fatal_delivery<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> bool {
        if !(self.cfg.sequentialize_threads
            && self.cfg.backend.requires_thread_directed_process_signals)
            || !signal_default_action_ends_the_process(signal)
        {
            return false;
        }
        match self.signal_is_left_at_default(guest, signal).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                tracing::warn!(
                    "[detcore, dtid {}] cannot read the disposition of {}: {}",
                    guest.thread_state().dettid,
                    signal,
                    error
                );
                return false;
            }
        }
        info!(
            "[detcore, dtid {}] {} ends its thread group by default",
            guest.thread_state().dettid,
            signal
        );
        let barrier = self.robust_owner_death_path() == Some(OwnerDeathPath::Barrier);
        if barrier {
            guest.thread_state().file_exit_group_for_robust_lists();
        }
        let dettid = guest.thread_state().dettid;
        if !hold_turn_for_group_exit(guest, dettid).await {
            tracing::warn!(
                "[detcore, dtid {}] the scheduler did not hold the turn for the group exit of {}",
                dettid,
                signal
            );
        }
        let request = guest.thread_state().mk_request(
            ResourceID::Exit {
                group: true,
                process: guest.thread_state().detpid.expect("detpid unset"),
                mm: guest.thread_state().mm_id,
            },
            Permission::RW,
        );
        resource_request(guest, request).await;
        match self.signal_is_left_at_default(guest, signal).await {
            Ok(true) => {}
            changed => {
                info!(
                    "[detcore, dtid {}] the action for {} changed after the delivery decision \
                     ({:?}); restoring SIG_DFL in the dying process",
                    guest.thread_state().dettid,
                    signal,
                    changed.map(|default| !default)
                );
                if let Err(error) = self.restore_default_action(guest, signal).await {
                    tracing::warn!(
                        "[detcore, dtid {}] cannot restore SIG_DFL for {}: {}",
                        guest.thread_state().dettid,
                        signal,
                        error
                    );
                }
            }
        }
        if barrier {
            guest.thread_state().begin_exit_group_robust_walk();
            let owners = guest.thread_state().robust_list_owners_for_exit_group();
            self.run_thread_group_robust_list_owner_death(guest, owners, OwnerDeathPath::Barrier)
                .await;
            guest.thread_state().finish_exit_group_robust_walk();
        }
        true
    }

    /// Before a signal whose delivery ends the thread group by its default
    /// action, on a backend where Detcore makes the owner-word transitions
    /// ([`OwnerDeathPath::Detcore`], KVM): walk every registered robust list
    /// of the group, as each thread's death in `do_group_exit` walks its own,
    /// storing and waking in this, the delivering thread's, `InboundSignal`
    /// turn. Returns whether it walked; the caller then returns from the
    /// delivery hook at once, without the post-handler hook, which could end
    /// this turn and let a thread of the dying group run guest code after its
    /// list was walked (`Detcore::inbound_delivered`). The backend carries the
    /// default action out as soon as the hook returns, so no guest code runs
    /// between this walk and the group's end, as none does in Linux between
    /// `complete_signal` queueing SIGKILL to every thread of the group and
    /// their exits' walks.
    ///
    /// A signal that is caught, ignored, or whose default is not to end the
    /// process (`signal_default_action_ends_the_process`) leaves every word
    /// alone, as Linux does. A walk of lists that hold no entry and no pending
    /// entry changes nothing, so the action, which costs an injected call to
    /// read, is read only when some list holds one (glibc registers a list for
    /// every thread, but holds entries in it only while a robust mutex is
    /// locked), and nothing changes for a group none of whose lists holds
    /// one. No Linux exit walks the lists for this backend's threads, so the
    /// decision cannot be guessed: an action that cannot be read refuses the
    /// run by name (`Self::refuse_unreadable_fatal_action`).
    pub(crate) async fn walk_robust_lists_before_fatal_delivery<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> bool {
        if self.robust_owner_death_path() != Some(OwnerDeathPath::Detcore)
            || !signal_default_action_ends_the_process(signal)
        {
            return false;
        }
        let owners = guest.thread_state().robust_list_owners_for_exit_group();
        if !owners
            .iter()
            .any(|owner| robust_list_holds_an_entry(guest, owner.head))
        {
            return false;
        }
        match self.signal_is_left_at_default(guest, signal).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                self.refuse_unreadable_fatal_action(guest, signal, error)
                    .await
            }
        }
        guest
            .thread_state()
            .mark_robust_lists_walked_by_tool(&owners);
        self.run_thread_group_robust_list_owner_death(guest, owners, OwnerDeathPath::Detcore)
            .await;
        true
    }

    /// Refuse the run, by name, when the action for `signal`, whose default
    /// ends the thread group, cannot be read while a robust list of the group
    /// holds an entry, on a backend where Detcore makes the owner-word
    /// transitions ([`OwnerDeathPath::Detcore`]). Linux walks every list of
    /// the group when the action is the default and none when it is not, and
    /// no Linux exit walks them for this backend's threads, so guessing either
    /// way could leave a waiter parked for good or mark a live owner's word.
    async fn refuse_unreadable_fatal_action<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
        error: Error,
    ) -> ! {
        let dettid = guest.thread_state().dettid;
        let message = format!(
            "hermit: thread {dettid} took {signal}, whose default action ends its thread group, \
             while a robust list of the group holds an entry, and the signal's action cannot \
             be read ({error}); Linux walks every robust list of the group when the action is \
             the default, and no Linux exit walks them for this backend's threads, so the run \
             is refused (https://github.com/rrnewton/hermit/issues/4529)"
        );
        tracing::error!("{message}");
        let _ = std::io::Write::write_fmt(
            &mut crate::util::RetryingStderr,
            format_args!("{message}\n"),
        );
        crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
            .await
    }

    /// Set the guest's action for `signal` to `SIG_DFL`.
    async fn restore_default_action<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> Result<(), Error> {
        let default = KernelSigaction {
            handler: libc::SIG_DFL as u64,
            flags: 0,
            restorer: 0,
            mask: 0,
        };
        let mut stack = guest.stack().await;
        let action_addr = stack.push(default);
        let _guard = stack.commit()?;
        let call = syscalls::RtSigaction::new()
            .with_signum(signal.raw())
            .with_action(Some(action_addr.cast()))
            .with_old_action(None)
            .with_sigsetsize(std::mem::size_of::<u64>());
        guest.inject_with_retry(call).await?;
        // Detcore's own change, which the signal-state copy does not record:
        // the copy, and the actions it shares, are unknown now.
        super::signal_shadow::give_up(
            guest,
            "Detcore reset an action to the default before a fatal delivery",
        );
        Ok(())
    }

    /// Whether the guest's action for `signal` is the default (`SIG_DFL`),
    /// as the backend reports it to the guest.
    async fn signal_is_left_at_default<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> Result<bool, Error> {
        let mut stack = guest.stack().await;
        let action_addr = stack.reserve::<KernelSigaction>();
        let _guard = stack.commit()?;
        let call = syscalls::RtSigaction::new()
            .with_signum(signal.raw())
            .with_action(None)
            .with_old_action(Some(action_addr.cast()))
            .with_sigsetsize(std::mem::size_of::<u64>());
        guest.inject_with_retry(call).await?;
        let action: KernelSigaction = guest.memory().read_value(action_addr)?;
        Ok(action.handler == libc::SIG_DFL as u64)
    }

    /// Futex system call, which can block.
    pub async fn handle_futex<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
    ) -> Result<i64, Error> {
        self.handle_futex_from(guest, call, FutexDeadline::FromCall)
            .await
    }

    /// `handle_futex`, taking a wait's deadline from `deadline`. A `restart_syscall`
    /// resumes an interrupted timed futex wait here with the deadline it kept,
    /// and the value is compared again, as in Linux's `futex_wait_restart`
    /// (`Detcore::handle_restart_syscall`).
    pub(crate) async fn handle_futex_from<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        deadline: FutexDeadline,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        // Detcore emulates the futex commands below, so it also answers, as Linux's
        // `do_futex` (kernel/futex/syscalls.c) does, for the ones it does not serve:
        // before the futex address is even looked at.
        if self.cfg.sequentialize_threads
            && !matches!(self.cfg.debug_futex_mode, BlockingMode::External)
        {
            match classify_futex_command(call.futex_op()) {
                FutexCommand::Served => {}
                FutexCommand::NoSys => return Err(Error::Errno(Errno::ENOSYS)),
                FutexCommand::RequeuePi(name) => {
                    return self
                        .refuse_futex_command(
                            guest,
                            name,
                            "Detcore does not emulate requeue-PI futexes (PI condition variables)",
                        )
                        .await;
                }
            }
        }
        // FUTEX_REQUEUE, FUTEX_CMP_REQUEUE and FUTEX_WAKE_OP key their words
        // without reading `uaddr` (only CMP_REQUEUE compares it), and NULL is a
        // valid private key for them, so they take their own path before the
        // NULL passthrough and the read below.
        if self.cfg.sequentialize_threads
            && !matches!(self.cfg.debug_futex_mode, BlockingMode::External)
        {
            let command = call.futex_op() & libc::FUTEX_CMD_MASK;
            // The priority-inheritance lock commands read and write their word
            // themselves, NULL included (EFAULT), and park on the precise
            // model's waiter pool, which polling mode does not keep.
            if let Some(name) = pi_lock_command_name(command) {
                if matches!(self.cfg.debug_futex_mode, BlockingMode::Polling) {
                    return self
                        .refuse_futex_command(guest, name, POLLING_REFUSAL)
                        .await;
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                return if command == libc::FUTEX_UNLOCK_PI {
                    self.handle_futex_unlock_pi(guest, call).await
                } else {
                    self.handle_futex_lock_pi(guest, call, command).await
                };
            }
            // FUTEX_WAKE and FUTEX_WAKE_BITSET only key their word too, and a
            // requeue can leave a modeled waiter on any admitted private key,
            // NULL or unmapped included, which a wake must still reach.
            if matches!(command, libc::FUTEX_WAKE | libc::FUTEX_WAKE_BITSET)
                && matches!(self.cfg.debug_futex_mode, BlockingMode::Precise)
            {
                return self.handle_futex_wake(guest, call, command).await;
            }
            let name = match command {
                libc::FUTEX_REQUEUE => Some("FUTEX_REQUEUE"),
                libc::FUTEX_CMP_REQUEUE => Some("FUTEX_CMP_REQUEUE"),
                libc::FUTEX_WAKE_OP => Some("FUTEX_WAKE_OP"),
                _ => None,
            };
            if let Some(name) = name {
                // Polling waiters are not on a waiter list that a requeue or a
                // WAKE_OP's second wake could act on.
                if matches!(self.cfg.debug_futex_mode, BlockingMode::Polling) {
                    return self
                        .refuse_futex_command(guest, name, POLLING_REFUSAL)
                        .await;
                }
                return if command == libc::FUTEX_WAKE_OP {
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    self.handle_futex_wake_op(guest, call).await
                } else {
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    self.handle_futex_requeue(guest, call, command).await
                };
            }
        }
        let ptr = match call.uaddr() {
            None => {
                // null pointer error:
                return Ok(guest.inject(call).await?);
            }
            Some(x) => x,
        };
        if self.cfg.sequentialize_threads
            && !matches!(self.cfg.debug_futex_mode, BlockingMode::External)
            && !AddrMut::as_raw(ptr).is_multiple_of(std::mem::size_of::<u32>())
        {
            // `get_futex_key` refuses a misaligned futex word before any access.
            return Err(Error::Errno(Errno::EINVAL));
        }
        if !self.cfg.sequentialize_threads {
            return crate::syscalls::helpers::inject_keeping_kernel_restart(guest, call).await;
        }
        let polling = match self.cfg.debug_futex_mode {
            BlockingMode::External => {
                return self.record_or_replay_blocking(guest, call.into()).await;
            }
            BlockingMode::Precise => false,
            BlockingMode::Polling => true,
        };
        // Only the waits compare the word, and they read it as Linux's
        // `futex_wait_setup` does, with user-mode permissions: EFAULT for an
        // unmapped, PROT_NONE or otherwise unreadable word
        // (https://github.com/rrnewton/hermit/issues/4030). A wake left to the
        // polling mode reads nothing, as Linux's `futex_wake` reads nothing.
        //
        // Linux checks a wait's other arguments first, without touching the
        // word: `sys_futex` (kernel/futex/syscalls.c) copies and validates the
        // timeout (EFAULT, EINVAL), then `__futex_wait` refuses a zero bitset
        // (EINVAL). A restarted wait keeps its validated deadline.
        let init_val = match call.futex_op() & libc::FUTEX_CMD_MASK {
            command @ (libc::FUTEX_WAIT | libc::FUTEX_WAIT_BITSET) => {
                if matches!(deadline, FutexDeadline::FromCall)
                    && let Some(timeout) = call.timeout()
                {
                    let timeout = read_user_timespec(guest, timeout.as_raw())?;
                    if !futex_timespec_is_valid(timeout) {
                        return Err(Error::Errno(Errno::EINVAL));
                    }
                }
                if command == libc::FUTEX_WAIT_BITSET && call.val3() == 0 {
                    return Err(Error::Errno(Errno::EINVAL));
                }
                read_futex_word(guest, AddrMut::as_raw(ptr))?
            }
            _ => 0,
        };
        trace!(
            "[detcore, dtid {}] futex op with memory address containing value {}",
            &dettid, init_val
        );
        if polling {
            self.handle_futex_polling(guest, call, init_val, deadline)
                .await
        } else {
            self.handle_futex_blocking(guest, call, init_val, deadline)
                .await
        }
    }

    /// Blocking (precise) Futex implementation.
    /// Here we use a two-phase request to the scheduler: before and after the futex wait/wake
    /// side effects. We EMULATE futex calls and NEVER run them inside the kernel.
    pub(crate) async fn handle_futex_blocking<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        init_val: i32,
        deadline: FutexDeadline,
    ) -> Result<i64, Error> {
        let ptr = call.uaddr().unwrap();
        let futexid = guest.thread_state().futex_id(
            AddrMut::as_raw(ptr),
            call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0,
        );
        let futex_op = call.futex_op() & libc::FUTEX_CMD_MASK;
        let bitset = match futex_op {
            libc::FUTEX_WAKE_BITSET | libc::FUTEX_WAIT_BITSET => call.val3() as u32,
            _ => u32::MAX,
        };
        if bitset == 0 {
            return Err(Error::Errno(Errno::EINVAL));
        }
        let dettid = guest.thread_state().dettid;
        match futex_op {
            libc::FUTEX_WAIT | libc::FUTEX_WAIT_BITSET => {
                if init_val != call.val() {
                    info!(
                        "[detcore, dtid {}] Futex wait running immediately because it will fizzle ({} != {}).",
                        &dettid,
                        init_val,
                        call.val()
                    );
                    Err(Error::Errno(Errno::EAGAIN))
                } else {
                    let maybe_timeout_lt = self.futex_deadline(guest, call, deadline).await?;
                    let host_deadline = self
                        .futex_host_deadline(
                            guest,
                            call,
                            deadline,
                            maybe_timeout_lt,
                            ExpiryKind::Futex,
                        )
                        .await?;
                    // D50 reader 9 (A5 step 3c.1c): the capability, or the
                    // in-guest delivery gate, which decides by the design's
                    // deliverable set under the thread's published mask.
                    let gated = guest.config().in_guest_signal_delivery;
                    let signal_interruption = guest
                        .config()
                        .backend
                        .supports_blocked_wait_signal_interruption
                        || gated;
                    // Whether this wait was woken for a signal and is checking again.
                    let mut rewait = false;
                    // The signals the scheduler committed to this waiter at that wake
                    // (`SchedValue::Signaled`), which this turn's check counts although
                    // the wait holds them (https://github.com/rrnewton/hermit/issues/4005).
                    let mut committed_wake: KernelSigset = 0;
                    // Whether a wait request reached the scheduler. A wait that
                    // ends before its first one, on a pending signal or a failed
                    // read, sends no `WaitFinished`, as before.
                    let mut requested = false;
                    let res = loop {
                        // On a backend whose kernel reports the guest's signal state,
                        // a blocked, ignored, or default-ignored signal leaves the wait
                        // parked until its wakeup or its original deadline. As in
                        // Linux, one already pending when the value matches ends the
                        // wait at once with the futex's restart errno. A `SIGCHLD`
                        // ends it only when the scheduler committed it to this
                        // waiter at its wake, sent at a commit point (a child's
                        // child-exit timer, or a POSIX timer: `committed_wake`,
                        // https://github.com/rrnewton/hermit/issues/4005), or when it
                        // is a guest's thread-directed copy in this thread's private
                        // queue that the schedule recorded (`futex_wait_pending_signals`,
                        // https://github.com/rrnewton/hermit/issues/4132); any other
                        // stays pending until the call returns, because the kernel
                        // also posts one for a child event at a moment set by host
                        // timing (https://github.com/rrnewton/hermit/issues/3146). Nor does
                        // a signal that a host-timed source armed by a guest can
                        // post to this process, such as a parent-death signal
                        // (`host_timed_signals`, read here in this thread's turn).
                        //
                        // The same check decides a wait the scheduler woke for a
                        // signal. The scheduler commits such a wake without this
                        // thread running, and queues the thread to run next so that it
                        // is the thread that dequeues the signal. Checking again here,
                        // in the thread's own turn, keeps the restart errno for a
                        // signal the kernel will deliver to this thread as the call
                        // returns. If another thread took the signal first (a chaos
                        // schedule can run one ahead) or it became ignored, the wait
                        // parks again with its original absolute deadline, as
                        // `__futex_wait` retries a wait woken with no signal pending:
                        // an expired deadline ends it at the scheduler's next timed pop
                        // with ETIMEDOUT. Before parking again it reads the word, as
                        // `futex_wait_setup` does on that retry (see the re-check below).
                        // Returning the restart errno with nothing to deliver would
                        // instead have leaked it to the guest, or restarted the call
                        // with a fresh timeout.
                        //
                        // The scheduler is given only the mask, which only this thread
                        // can change and so cannot change while it is parked. A sibling
                        // can change the dispositions at any time, so the scheduler
                        // reads them when it commits a wake, not here
                        // (https://github.com/rrnewton/hermit/issues/3146).
                        let signal_watch = match self
                            .futex_wait_signal_watch(
                                guest,
                                call,
                                gated,
                                signal_interruption,
                                &mut committed_wake,
                            )
                            .await
                        {
                            Ok(watch) => watch,
                            Err(error) => break Err(error),
                        };
                        if rewait {
                            // No signal is pending for this thread, so Linux's
                            // `__futex_wait` retries `futex_wait_setup`, which reads the
                            // word again with user-mode permissions: EFAULT if it cannot,
                            // EAGAIN if it changed, and otherwise the wait parks again
                            // (https://github.com/rrnewton/hermit/issues/4033). While the
                            // wait was off the waiter list a `FUTEX_WAKE` could not reach
                            // it, and a waker that saw no waiter is consistent with
                            // exactly this retry window.
                            let observed = match read_futex_word(guest, AddrMut::as_raw(ptr)) {
                                Ok(observed) => observed,
                                Err(error) => break Err(error),
                            };
                            if observed != call.val() {
                                trace!(
                                    "[detcore, dtid {}] futex value changed while its wait was woken for a signal ({} != {}); EAGAIN",
                                    &dettid,
                                    observed,
                                    call.val()
                                );
                                break Err(Error::Errno(Errno::EAGAIN));
                            }
                            debug!(
                                "[detcore, dtid {}] futex wait woken for a signal that is not pending for it; waiting again until {:?}",
                                &dettid, maybe_timeout_lt
                            );
                        }
                        requested = true;
                        let ans = futex_action(
                            guest,
                            FutexAction::WaitRequest(maybe_timeout_lt, signal_watch, host_deadline),
                            &futexid,
                            init_val,
                            bitset,
                        )
                        .await;
                        if signal_interruption && let Some(SchedValue::Signaled(committed)) = ans {
                            committed_wake = committed;
                            // The scheduler ended the wait for a signal that
                            // interrupted it under the dispositions the kernel held
                            // when the wake was committed. The check at the top of the
                            // loop decides, in this thread's turn, whether it is still
                            // pending here.
                            rewait = true;
                            continue;
                        }
                        break if ans != Some(SchedValue::TimeOut) {
                            let expected = call.val();
                            // AUTONOMOUS-BOT-IMPLEMENTED
                            // TODO-HUMAN-REVIEW(#845): Review exited-thread futex diagnostics.
                            match guest.memory().read_value(ptr) {
                                Ok(observed) => {
                                    trace!(
                                        "[detcore, dtid {}] after (emulated) futex wait, memory value is {}, expected {}",
                                        &dettid, observed, expected,
                                    );
                                    if expected == observed {
                                        debug!(
                                            "WARNING: fishy that the futex value did not change before wakeup. Weird application-level protocol.\n"
                                        );
                                    }
                                }
                                Err(error) => trace!(
                                    "[detcore, dtid {}] skipped post-wait futex memory diagnostic: {}",
                                    &dettid, error,
                                ),
                            }
                            Ok(0)
                        } else {
                            trace!("[detcore, dtid {}] futex wait timed out", &dettid);
                            Err(Error::Errno(Errno::ETIMEDOUT))
                        };
                    };
                    if requested {
                        futex_action(guest, FutexAction::WaitFinished, &futexid, init_val, bitset)
                            .await;
                    }
                    crate::syscalls::helpers::keep_restart_block_with_host(
                        guest,
                        &res,
                        RestartCall::Futex(call),
                        maybe_timeout_lt,
                        host_deadline,
                    )
                    .await;
                    res
                }
            }
            // `classify_futex_command` already answered every other command.
            _ => Err(Error::Errno(Errno::ENOSYS)),
        }
    }

    /// The check a precise futex wait makes before it parks, and again in its
    /// own turn after the scheduler woke it for a signal (see
    /// `Self::handle_futex_blocking`): `Err` with the call's restart errno
    /// when a signal pending for this thread ends the wait, otherwise what the
    /// scheduler watches while the thread is parked. `committed_wake` holds the
    /// signals the scheduler committed to this waiter at its last wake, which
    /// this check counts and clears.
    async fn futex_wait_signal_watch<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        gated: bool,
        signal_interruption: bool,
        committed_wake: &mut KernelSigset,
    ) -> Result<Option<FutexSignalWatch>, Error> {
        let dettid = guest.thread_state().dettid;
        if gated {
            // Under the gate: a deliverable signal pending at
            // the park, or still pending after a wake, ends the
            // wait with the futex's restart errno, its end
            // recorded for the restart checkpoint (D40).
            let state = read_guest_group_wait_signal_state(guest)?;
            let mask = super::helpers::gated_own_mask(guest, state.blocked);
            if let Some(end) = crate::wait_signal_end::wait_end(
                &state,
                mask,
                guest.config().in_guest_reserved_signals,
            ) {
                let errno = call.kernel_restart_errno();
                trace!(
                    "[detcore, dtid {}] futex wait ended under the in-guest delivery gate by {:?}: {:?}",
                    &dettid, end, errno
                );
                guest.thread_state_mut().wait_signal_end = Some(end);
                return Err(Error::Errno(errno));
            }
            // The futex wait files no `Resources` request, so
            // it publishes the guest's mask itself, before its
            // wait request, as every request does under the gate
            // (step 3c.1b, carried into 3c.1c): the scheduler's
            // readers then see this wait's mask, not an earlier
            // request's. None clears the entry, as at a request.
            let published =
                crate::tool_global::publish_request_guest_mask(guest, &Resources::new(dettid));
            crate::tool_global::set_saved_guest_sigmask(guest, published).await;
            Ok(Some(FutexSignalWatch {
                unblocked: !mask & !kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32),
                defers_default_stops: call.restart_keeps_deadline(),
                pid: guest.pid().as_raw(),
                tid: guest.tid().as_raw(),
            }))
        } else if signal_interruption {
            // A failed read is never the call's errno
            // (`read_wait_signal_state`).
            let state = read_guest_group_wait_signal_state(guest)?;
            // A timed futex wait lets a default job-control stop
            // wait for its deadline (`KernelSignalState::interrupting_wait`).
            let defers_default_stops = call.restart_keeps_deadline();
            let host_timed = host_timed_signals(guest).await;
            let committed = std::mem::take(committed_wake);
            let held = futex_wait_held_after_wake(host_timed, committed);
            let pending = futex_wait_pending_signals(
                guest,
                &state,
                state.pending_interrupting(state.blocked, defers_default_stops),
                held,
                host_timed,
                committed,
            )
            .await;
            if pending != 0 {
                let errno = call.kernel_restart_errno();
                trace!(
                    "[detcore, dtid {}] futex wait interrupted by pending signals {:#x}: {:?}",
                    &dettid, pending, errno
                );
                return Err(Error::Errno(errno));
            }
            Ok(Some(FutexSignalWatch {
                unblocked: !state.blocked & !kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32),
                defers_default_stops,
                pid: guest.pid().as_raw(),
                tid: guest.tid().as_raw(),
            }))
        } else {
            Ok(None)
        }
    }

    /// What the scheduler holds for the PI futex `futexid`, whose word holds
    /// `word` (`Scheduler::pi_futex_state`), or `None` for a logically killed
    /// caller, which the scheduler answers with a plain value and which never
    /// returns to the guest.
    async fn pi_futex_state<G: Guest<Self>>(
        &self,
        guest: &mut G,
        futexid: &FutexID,
        word: u32,
    ) -> Option<PiFutexState> {
        match futex_action(
            guest,
            FutexAction::PiState(pi_futex::word_owner(word)),
            futexid,
            word as i32,
            u32::MAX,
        )
        .await
        {
            Some(SchedValue::PiFutex(state)) => Some(state),
            _ => None,
        }
    }

    /// FUTEX_LOCK_PI, FUTEX_LOCK_PI2 and FUTEX_TRYLOCK_PI, as Linux's
    /// `futex_lock_pi` (kernel/futex/pi.c:918-1125 at v6.16), in its order:
    /// - a LOCK_PI or LOCK_PI2 timeout is copied and checked first (`EFAULT`,
    ///   `EINVAL`), by `sys_futex` (kernel/futex/syscalls.c:168-175). It is an
    ///   absolute deadline, on CLOCK_REALTIME for LOCK_PI and on CLOCK_MONOTONIC
    ///   for LOCK_PI2 unless it sets FUTEX_CLOCK_REALTIME (`futex_init_timeout`,
    ///   syscalls.c:147-157). TRYLOCK_PI takes none (`futex_cmd_has_timeout`);
    /// - the word is keyed for writing (`get_futex_key`: `EINVAL` misaligned,
    ///   `EFAULT`) and read (`EFAULT`);
    /// - `pi_futex::lock_pi_step` decides, as `futex_lock_pi_atomic` does, from
    ///   the word and the scheduler's state for it; a word it changes is written
    ///   with the guest's permissions (`EFAULT`);
    /// - a blocked caller parks as a PI waiter behind the owner. It ends handed
    ///   the lock (0), at its deadline (`ETIMEDOUT`), or for a pending signal
    ///   with `ERESTARTNOINTR`, which the kernel always restarts (pi.c:1124);
    ///   the restarted call starts over and reads its absolute deadline again,
    ///   as Linux's does.
    ///
    /// A waiter handed the lock by its owner's death writes its own TID into the
    /// word (`pi_futex::owner_death_word`). A waiter handed the lock and then
    /// signalled before its turn keeps the lock, as Linux's
    /// `rt_mutex_cleanup_proxy_lock` keeps it (pi.c:1067-1068).
    ///
    /// The word holds a TID as the caller's PID namespace numbers it. Detcore's
    /// thread IDs are the container namespace's, so a caller in a nested PID
    /// namespace is refused by name.
    ///
    /// The read and write of the word are atomic with respect to the guest:
    /// Detcore runs one guest thread at a time and this one holds the turn, so
    /// none of the kernel's compare-and-exchange retries arises. A word in a
    /// file-backed shared mapping, which a process outside Hermit could change,
    /// is refused by name, as FUTEX_WAKE_OP's is.
    // TODO-HUMAN-REVIEW(#4616): Review the emulated priority-inheritance lock:
    // its word transitions, first-in-first-out waiter order and owner-death
    // hand-over.
    async fn handle_futex_lock_pi<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        command: i32,
    ) -> Result<i64, Error> {
        let trylock = command == libc::FUTEX_TRYLOCK_PI;
        let name = pi_lock_command_name(command).expect("a PI lock command");
        if guest.thread_state().nested_pid_namespace {
            return self
                .refuse_futex_command(guest, name, NESTED_PID_NAMESPACE_REFUSAL)
                .await;
        }
        if !trylock && let Some(timeout) = call.timeout() {
            let timeout = read_user_timespec(guest, timeout.as_raw())?;
            if !futex_timespec_is_valid(timeout) {
                return Err(Error::Errno(Errno::EINVAL));
            }
        }
        let private = call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0;
        let uaddr = futex_uaddr(&call);
        let futexid = futex_key(guest, uaddr, private, KeyAccess::Write).await?;
        if futex_word_is_file_backed(guest, uaddr) {
            return self
                .refuse_futex_command(guest, name, FILE_BACKED_WORD_REFUSAL)
                .await;
        }
        let dettid = guest.thread_state().dettid;
        let caller = pi_futex::guest_tid(dettid);
        let gated = guest.config().in_guest_signal_delivery;
        let signal_interruption = guest
            .config()
            .backend
            .supports_blocked_wait_signal_interruption
            || gated;
        // The deadline, computed once, at the first park, and under `hermit
        // record` with real time its host deadline with it.
        let mut deadline: Option<Option<LogicalTime>> = None;
        let mut host_deadline: Option<u64> = None;
        let mut committed_wake: KernelSigset = 0;
        // The signal check made after a wake for a signal, before the word is
        // read again.
        let mut rewait_watch: Option<Option<FutexSignalWatch>> = None;
        let mut requested = false;
        let res = loop {
            let word = match read_futex_word(guest, uaddr) {
                Ok(word) => word as u32,
                Err(error) => break Err(error),
            };
            let Some(state) = self.pi_futex_state(guest, &futexid, word).await else {
                break Err(Error::Errno(Errno::ERESTARTNOINTR));
            };
            let step = pi_futex::lock_pi_step(word, caller, state, trylock);
            trace!(
                "[detcore, dtid {}] {:?} on the word at {:#x}, holding {:#x}, with {:?}: {:?}",
                dettid,
                pi_lock_command_name(command),
                uaddr,
                word,
                state,
                step
            );
            let (owner, write) = match step {
                LockPiStep::Fail { errno, write } => {
                    break write
                        .map_or(Ok(()), |value| write_futex_word(guest, uaddr, value))
                        .and(Err(Error::Errno(errno)));
                }
                LockPiStep::Acquire(value) => {
                    break write_futex_word(guest, uaddr, value).map(|()| 0);
                }
                LockPiStep::Block { owner, write } => (owner, write),
            };
            if let Some(value) = write
                && let Err(error) = write_futex_word(guest, uaddr, value)
            {
                break Err(error);
            }
            let signal_watch = match rewait_watch.take() {
                Some(watch) => watch,
                None => match self
                    .futex_wait_signal_watch(
                        guest,
                        call,
                        gated,
                        signal_interruption,
                        &mut committed_wake,
                    )
                    .await
                {
                    Ok(watch) => watch,
                    Err(error) => break Err(error),
                },
            };
            let timeout = match deadline {
                Some(timeout) => timeout,
                None => {
                    let timeout = if trylock {
                        None
                    } else {
                        match self
                            .futex_timeout_deadline(guest, call.futex_op(), call.timeout())
                            .await
                        {
                            Ok(timeout) => timeout,
                            Err(error) => break Err(error),
                        }
                    };
                    host_deadline = match self
                        .futex_host_deadline(
                            guest,
                            call,
                            FutexDeadline::FromCall,
                            timeout,
                            ExpiryKind::Pilock,
                        )
                        .await
                    {
                        Ok(host_deadline) => host_deadline,
                        Err(error) => break Err(error),
                    };
                    *deadline.insert(timeout)
                }
            };
            requested = true;
            let answer = futex_action(
                guest,
                FutexAction::PiLockWait(timeout, signal_watch, owner, host_deadline),
                &futexid,
                word as i32,
                u32::MAX,
            )
            .await;
            match futex_action(guest, FutexAction::PiTake, &futexid, 0, u32::MAX).await {
                Some(SchedValue::PiTaken(Some(PiHandOver::Unlock))) => break Ok(0),
                Some(SchedValue::PiTaken(Some(PiHandOver::OwnerDeath))) => {
                    break write_futex_word(guest, uaddr, pi_futex::owner_death_word(caller))
                        .map(|()| 0);
                }
                _ => {}
            }
            match answer {
                Some(SchedValue::TimeOut) => break Err(Error::Errno(Errno::ETIMEDOUT)),
                Some(SchedValue::Signaled(committed)) if signal_interruption => {
                    // Linux's waiter stays queued unless the signal is still
                    // pending in its own turn: check that first, then decide
                    // again from the word.
                    committed_wake = committed;
                    match self
                        .futex_wait_signal_watch(
                            guest,
                            call,
                            gated,
                            signal_interruption,
                            &mut committed_wake,
                        )
                        .await
                    {
                        Ok(watch) => rewait_watch = Some(watch),
                        Err(error) => break Err(error),
                    }
                }
                // A wake for a signal where the backend does not report the
                // kernel's signal state, or a logically killed caller, which
                // never returns to the guest: the kernel restarts the call.
                _ => break Err(Error::Errno(Errno::ERESTARTNOINTR)),
            }
        };
        if requested {
            futex_action(guest, FutexAction::WaitFinished, &futexid, 0, u32::MAX).await;
        }
        res
    }

    /// FUTEX_UNLOCK_PI, as Linux's `futex_unlock_pi` (kernel/futex/pi.c:1132-1293
    /// at v6.16), in its order: the word is read first (`EFAULT`), only the
    /// thread it names may unlock it (`EPERM`), then it is keyed for writing
    /// (`EINVAL` misaligned, `EFAULT`), and `pi_futex::unlock_pi_step` decides:
    /// 0 for a word with no waiter, a hand-over to the longest PI waiter, whose
    /// TID is written with `FUTEX_WAITERS` before it is woken (`wake_futex_pi`),
    /// or `EINVAL` where the word and the queued waiters disagree. The word is
    /// written with the guest's permissions (`EFAULT`), atomically with respect
    /// to the guest for the reason `Self::handle_futex_lock_pi` gives.
    // TODO-HUMAN-REVIEW(#4616): Review the emulated priority-inheritance unlock
    // and its hand-over to the longest waiter.
    async fn handle_futex_unlock_pi<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
    ) -> Result<i64, Error> {
        if guest.thread_state().nested_pid_namespace {
            return self
                .refuse_futex_command(guest, "FUTEX_UNLOCK_PI", NESTED_PID_NAMESPACE_REFUSAL)
                .await;
        }
        let uaddr = futex_uaddr(&call);
        let word = read_futex_word(guest, uaddr)? as u32;
        let dettid = guest.thread_state().dettid;
        if pi_futex::word_owner(word) != pi_futex::guest_tid(dettid) {
            return Err(Error::Errno(Errno::EPERM));
        }
        let private = call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0;
        let futexid = futex_key(guest, uaddr, private, KeyAccess::Write).await?;
        if futex_word_is_file_backed(guest, uaddr) {
            return self
                .refuse_futex_command(guest, "FUTEX_UNLOCK_PI", FILE_BACKED_WORD_REFUSAL)
                .await;
        }
        let Some(state) = self.pi_futex_state(guest, &futexid, word).await else {
            return Err(Error::Errno(Errno::ERESTARTNOINTR));
        };
        let step = pi_futex::unlock_pi_step(dettid, state);
        trace!(
            "[detcore, dtid {}] FUTEX_UNLOCK_PI on the word at {:#x}, holding {:#x}, with {:?}: {:?}",
            dettid, uaddr, word, state, step
        );
        match step {
            UnlockPiStep::Fail(errno) => Err(Error::Errno(errno)),
            UnlockPiStep::Release => write_futex_word(guest, uaddr, 0).map(|()| 0),
            UnlockPiStep::HandOff { write, .. } => {
                write_futex_word(guest, uaddr, write)?;
                // The state was read in this turn, so its next owner is still
                // queued; a logically killed caller is answered EINTR instead.
                let woken = match futex_action(guest, FutexAction::PiHandOff, &futexid, 0, u32::MAX)
                    .await
                {
                    Some(SchedValue::Value(1)) => 1,
                    Some(SchedValue::Value(e)) if e == nix::errno::Errno::EINTR as u64 => 0,
                    other => panic!("impossible answer to a PI futex hand-over: {:?}", other),
                };
                if self.cfg.yields_after_futex_wake(woken) {
                    guest.thread_state_mut().yield_after_futex_wake = true;
                }
                Ok(0)
            }
        }
    }

    /// FUTEX_WAKE and FUTEX_WAKE_BITSET, as Linux's `futex_wake`
    /// (kernel/futex/waitwake.c): `-EINVAL` for a zero bitset, then the word is
    /// keyed for reading (`futex_key`) and never read, and up to `val` modeled
    /// waiters whose bitset matches are woken (a count of 0 or below wakes one).
    async fn handle_futex_wake<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        command: i32,
    ) -> Result<i64, Error> {
        let bitset = if command == libc::FUTEX_WAKE_BITSET {
            call.val3() as u32
        } else {
            u32::MAX
        };
        if bitset == 0 {
            return Err(Error::Errno(Errno::EINVAL));
        }
        let private = call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0;
        let futexid = futex_key(guest, futex_uaddr(&call), private, KeyAccess::Read).await?;
        let num = match futex_action(
            guest,
            FutexAction::WakeRequest(call.val()),
            &futexid,
            0,
            bitset,
        )
        .await
        .expect("futex wake must return value")
        {
            SchedValue::Value(num) => num,
            // `futex_wake` stops with EINVAL at a PI waiter, after waking those
            // before it (kernel/futex/waitwake.c:180-199).
            SchedValue::PiWaiterReached { woken } => {
                if self.cfg.yields_after_futex_wake(woken) {
                    guest.thread_state_mut().yield_after_futex_wake = true;
                }
                return Err(Error::Errno(Errno::EINVAL));
            }
            other => panic!("impossible answer to a futex wake: {:?}", other),
        };
        let _ = futex_action(guest, FutexAction::WakeFinished(0), &futexid, 0, bitset).await;
        if self.cfg.yields_after_futex_wake(num) {
            guest.thread_state_mut().yield_after_futex_wake = true;
        }
        Ok(num as i64)
    }

    /// FUTEX_REQUEUE and FUTEX_CMP_REQUEUE on plain futexes, as Linux's
    /// `futex_requeue` (kernel/futex/requeue.c) with `requeue_pi == 0`, in its
    /// order:
    /// - `-EINVAL` if `nr_wake` (`val`) or `nr_requeue` (`val2`, passed in the
    ///   timeout slot) is negative as an `int`, before any address is looked at;
    /// - both words keyed (`futex_key`): `-EINVAL` if misaligned, `-EFAULT` if
    ///   outside the user address range or, for a shared key, unmapped;
    /// - for FUTEX_CMP_REQUEUE only, the `uaddr` word read with the guest's own
    ///   permissions (`-EFAULT`), then `-EAGAIN` if it differs from `val3`.
    ///   Plain FUTEX_REQUEUE never reads either word;
    /// - wake the first `nr_wake` waiters, move up to `nr_requeue` more onto
    ///   `uaddr2` (`Scheduler::requeue_futex_waiters`), and return how many were
    ///   woken plus moved.
    // TODO-HUMAN-REVIEW(https://github.com/rrnewton/hermit/pull/4020): Review the
    // emulated futex requeue and its waiter ordering.
    async fn handle_futex_requeue<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        command: i32,
    ) -> Result<i64, Error> {
        let nr_wake = call.val();
        let nr_requeue = futex_val2(&call) as i32;
        if nr_wake < 0 || nr_requeue < 0 {
            return Err(Error::Errno(Errno::EINVAL));
        }
        let private = call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0;
        let uaddr = futex_uaddr(&call);
        let futexid = futex_key(guest, uaddr, private, KeyAccess::Read).await?;
        let futexid2 = futex_key(guest, futex_uaddr2(&call), private, KeyAccess::Read).await?;
        let mut current = 0;
        if command == libc::FUTEX_CMP_REQUEUE {
            current = read_futex_word(guest, uaddr)?;
            if current != call.val3() {
                return Err(Error::Errno(Errno::EAGAIN));
            }
        }
        let woken_and_moved = match futex_action(
            guest,
            FutexAction::RequeueRequest(futexid2, nr_wake as u32, nr_requeue as u32),
            &futexid,
            current,
            u32::MAX,
        )
        .await
        {
            Some(SchedValue::Requeued { woken, moved }) => {
                if self.cfg.yields_after_futex_wake(woken) {
                    guest.thread_state_mut().yield_after_futex_wake = true;
                }
                woken + moved
            }
            // A logically killed or replaced caller is answered with a plain value, as
            // its wakes are; it never returns to the guest.
            Some(SchedValue::Value(num)) => num,
            // `futex_requeue` stops with EINVAL at a PI waiter, keeping what it
            // woke and moved before it (kernel/futex/requeue.c:585-603).
            Some(SchedValue::PiWaiterReached { woken }) => {
                if self.cfg.yields_after_futex_wake(woken) {
                    guest.thread_state_mut().yield_after_futex_wake = true;
                }
                return Err(Error::Errno(Errno::EINVAL));
            }
            other => panic!("impossible answer to a futex requeue: {:?}", other),
        };
        let _ = futex_action(
            guest,
            FutexAction::WakeFinished(0),
            &futexid,
            current,
            u32::MAX,
        )
        .await;
        Ok(woken_and_moved as i64)
    }

    /// FUTEX_WAKE_OP, as Linux's `futex_wake_op` (kernel/futex/waitwake.c), in
    /// its order: key both words (`futex_key`; the `uaddr` word is never read);
    /// apply the operation encoded in `val3` to the word at `uaddr2`
    /// (`futex_atomic_op_inuser`); wake up to `nr_wake` (`val`) waiters on
    /// `uaddr` and, if the encoded comparison of the old value holds, up to
    /// `nr_wake2` (`val2`, in the timeout slot) waiters on `uaddr2`. Returns the
    /// total woken.
    /// - An unknown operation is `-ENOSYS` before the word is touched; an
    ///   unknown comparison is `-ENOSYS` after it was written, and nobody is
    ///   woken. So a private NULL `uaddr2` (a valid key) with an unknown
    ///   operation is `-ENOSYS`.
    /// - The word is read and written as exactly four bytes with the guest's own
    ///   permissions, so an unreadable or unwritable word is `-EFAULT` and a word
    ///   at the end of a page next to a hole is fine.
    ///
    /// Both wakes count a waiter before comparing, so a count of 0 or below wakes
    /// one, and neither looks at the waiters' bitsets, as `futex_wake_op` does not.
    /// The read-modify-write is atomic with respect to the guest because Detcore
    /// runs one guest thread at a time and this one holds the turn, and only
    /// guest threads can reach a private or anonymous shared word. A word in a
    /// file-backed shared mapping can also be written by a process outside
    /// Hermit, which Linux's locked instruction would not lose, so that case is
    /// refused by name before any side effect.
    // TODO-HUMAN-REVIEW(https://github.com/rrnewton/hermit/pull/4020): Review the
    // emulated FUTEX_WAKE_OP and its read-modify-write of the guest word.
    async fn handle_futex_wake_op<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
    ) -> Result<i64, Error> {
        let nr_wake = call.val();
        let nr_wake2 = futex_val2(&call) as i32;
        let private = call.futex_op() & libc::FUTEX_PRIVATE_FLAG != 0;
        let uaddr2 = futex_uaddr2(&call);
        let futexid = futex_key(guest, futex_uaddr(&call), private, KeyAccess::Read).await?;
        let futexid2 = futex_key(guest, uaddr2, private, KeyAccess::Write).await?;
        let op = FutexWakeOp::decode(call.val3() as u32);
        if !op.has_known_operation() {
            return Err(Error::Errno(Errno::ENOSYS));
        }
        if futex_word_is_file_backed(guest, uaddr2) {
            return self
                .refuse_futex_command(guest, "FUTEX_WAKE_OP", FILE_BACKED_WORD_REFUSAL)
                .await;
        }
        let old = read_futex_word(guest, uaddr2)?;
        let new = op.apply(old).expect("operation was checked to be known");
        write_futex_word(guest, uaddr2, new as u32)?;
        let Some(wake2) = op.compare(old) else {
            return Err(Error::Errno(Errno::ENOSYS));
        };
        let mut woken = 0;
        for (futex, count, wake) in [(futexid, nr_wake, true), (futexid2, nr_wake2, wake2)] {
            if !wake {
                continue;
            }
            woken += match futex_action(guest, FutexAction::WakeRequest(count), &futex, 0, u32::MAX)
                .await
            {
                Some(SchedValue::Value(num)) => num,
                // `futex_wake_op` stops with EINVAL at a PI waiter, after the
                // operation (kernel/futex/waitwake.c:301-303, 315-317).
                Some(SchedValue::PiWaiterReached { woken: num }) => {
                    if self.cfg.yields_after_futex_wake(woken + num) {
                        guest.thread_state_mut().yield_after_futex_wake = true;
                    }
                    return Err(Error::Errno(Errno::EINVAL));
                }
                other => panic!("impossible answer to a futex wake: {:?}", other),
            };
            let _ = futex_action(guest, FutexAction::WakeFinished(0), &futex, 0, u32::MAX).await;
        }
        if self.cfg.yields_after_futex_wake(woken) {
            guest.thread_state_mut().yield_after_futex_wake = true;
        }
        Ok(woken as i64)
    }

    /// Refuse a futex command Detcore cannot serve deterministically, naming it,
    /// through the unsupported-syscall policy (`refuse_unserviceable_operation`).
    /// A run that is not fail-closed gets `-ENOSYS`, which is what Linux returns
    /// for every priority-inheritance command when built without CONFIG_FUTEX_PI
    /// (kernel/futex/pi.c, kernel/futex/requeue.c).
    async fn refuse_futex_command<G: Guest<Self>>(
        &self,
        guest: &mut G,
        name: &'static str,
        reason: &'static str,
    ) -> Result<i64, Error> {
        tracing::error!(
            "[detcore, dtid {}] futex command {} is not supported: {}",
            guest.thread_state().dettid,
            name,
            reason,
        );
        self.refuse_unserviceable_operation(guest, reverie::syscalls::Sysno::futex, Errno::ENOSYS)
            .await
    }

    /// Futex system call, alternative implemenattion where we treat futexes as InternalIOPolling
    /// operations.
    pub(crate) async fn handle_futex_polling<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Futex,
        init_val: i32,
        deadline: FutexDeadline,
    ) -> Result<i64, Error> {
        fn make_futex_wake_request(dettid: DetTid) -> Resources {
            let mut rsrc = Resources::new(dettid);
            rsrc.fyi("futex_wake");
            rsrc
        }

        fn make_futex_wait_request(dettid: DetTid) -> Resources {
            let mut rsrc = Resources::new(dettid);
            rsrc.insert(ResourceID::InternalIOPolling, Permission::W);
            rsrc.fyi("futex_wait");
            rsrc
        }

        let dettid = guest.thread_state().dettid;
        let futex_op = call.futex_op() & libc::FUTEX_CMD_MASK;
        match futex_op {
            libc::FUTEX_WAKE | libc::FUTEX_WAKE_BITSET => {
                let rsrc = make_futex_wake_request(dettid);
                resource_request(guest, rsrc.clone()).await; // Linearize this operation as a separate COMMIT.
                let res = guest.inject(call).await;
                // FIXME: With the non-blocking version of futex_wait, `res` will always be 0.  It
                // is quite difficult to tell how many polling waiters we unblocked with a given
                // wake, without going back to modeling futexes like `handle_futex_blocking` does.
                Ok(res?)
            }
            libc::FUTEX_WAIT | libc::FUTEX_WAIT_BITSET => {
                if init_val != call.val() {
                    info!(
                        "[detcore, dtid {}] Futex wait running immediately because it will fizzle ({} != {}).",
                        dettid,
                        init_val,
                        call.val()
                    );
                    let res = guest.inject(call).await;
                    Ok(res?)
                } else {
                    let rsrc = make_futex_wait_request(dettid);
                    let deadline = self.futex_deadline(guest, call, deadline).await?;
                    let res =
                        retry_nonblocking_syscall_with_timeout(guest, call, rsrc, deadline).await;
                    keep_restart_block(guest, &res, RestartCall::Futex(call), deadline).await;
                    let res = res?;
                    trace!(
                        "[detcore, dtid {}] after futex wait, memory value is {}",
                        &dettid,
                        guest.memory().read_value(call.uaddr().unwrap()).unwrap()
                    );
                    Ok(res)
                }
            }
            // `classify_futex_command` already answered every other command.
            _ => Err(Error::Errno(Errno::ENOSYS)),
        }
    }

    /// The image `call` runs if it succeeds
    /// ([`crate::exec_record::ExecRecord::resolve`]), looked up as the kernel
    /// will look it up: through the calling thread's root and working
    /// directory, or the directory descriptor, or with `AT_EMPTY_PATH` the
    /// descriptor itself. `None` where Detcore cannot see the thread's
    /// filesystem ([`Self::guest_task_directory`]) or the kernel would
    /// refuse the exec; the new image's `/proc/<pid>/exe` link is then the
    /// kernel's.
    fn exec_image<G: Guest<Self>>(
        &self,
        guest: &G,
        call: &syscalls::Execveat,
    ) -> Option<crate::exec_record::ExecRecord> {
        let path: std::path::PathBuf = call.path()?.read(&guest.memory()).ok()?;
        self.exec_image_at(guest, call.dirfd(), &path)
    }

    /// The image this one's exec ran, from the pathname the exec was given
    /// (`AT_EXECFN`), resolved as [`Self::exec_image`] resolves an `execve`'s
    /// from the working directory, which an exec keeps. For an exec Detcore
    /// did not prepare: a backend's copied vfork child runs its `execve`
    /// without Detcore. `None` where the auxiliary vector has no such entry
    /// or its string cannot be read.
    pub(crate) fn exec_image_from_execfn<G: Guest<Self>>(
        &self,
        guest: &G,
    ) -> Option<crate::exec_record::ExecRecord> {
        use reverie::syscalls::FromToRaw;
        let address = guest.auxv().at_execfn()?.as_raw();
        let path: std::path::PathBuf = Option::<syscalls::PathPtr>::from_raw(address)?
            .read(&guest.memory())
            .ok()?;
        self.exec_image_at(guest, libc::AT_FDCWD, &path)
    }

    /// The name this image's exec gave it as Linux names it from the
    /// filename the exec was given (`kbasename(bprm->filename)`,
    /// `procfs::task_stat::TaskComm::of_exec_filename`), read from the
    /// image's `AT_EXECFN`, which points at a copy of that filename on its
    /// initial stack (`create_elf_tables`). `None` where the auxiliary vector
    /// has no such entry or its string cannot be read.
    pub(crate) fn execfn_comm<G: Guest<Self>>(
        &self,
        guest: &G,
    ) -> Option<crate::procfs::task_stat::TaskComm> {
        use std::os::unix::ffi::OsStrExt;

        use reverie::syscalls::FromToRaw;
        let address = guest.auxv().at_execfn()?.as_raw();
        let path: std::path::PathBuf = Option::<syscalls::PathPtr>::from_raw(address)?
            .read(&guest.memory())
            .ok()?;
        Some(crate::procfs::task_stat::TaskComm::of_exec_filename(
            path.as_os_str().as_bytes(),
        ))
    }

    /// `Self::exec_image` for a `path` the caller already read from the
    /// guest: public for a backend that runs the native `execve` outside
    /// Detcore's handler, prepares the exec itself (`crate::prepare_exec`)
    /// and reads guest memory its own way.
    pub fn exec_image_at<G: Guest<Self>>(
        &self,
        guest: &G,
        dirfd: i32,
        path: &std::path::Path,
    ) -> Option<crate::exec_record::ExecRecord> {
        let task = self.guest_task_directory(guest)?;
        let root = std::fs::read_link(task.join("root")).ok()?;
        let inside = |link: std::path::PathBuf| {
            Some(std::path::Path::new("/").join(link.strip_prefix(&root).ok()?))
        };
        let cwd = inside(std::fs::read_link(task.join("cwd")).ok()?)?;
        let spelled = if path.is_absolute() || dirfd == libc::AT_FDCWD {
            cwd.join(path)
        } else {
            let descriptor = task.join("fd").join(dirfd.to_string());
            let directory = inside(std::fs::read_link(descriptor).ok()?)?;
            // An empty path names the descriptor itself; without
            // `AT_EMPTY_PATH` the exec fails, and the record with it.
            if path.as_os_str().is_empty() {
                directory
            } else {
                directory.join(path)
            }
        };
        // An exec of the caller's own `exe` link runs the image it executes,
        // which the link names, also where the kernel's link names the
        // guest's launcher (SaBRe's loader).
        match self.resolve_exe_subject(guest, &spelled, true) {
            Some(crate::syscalls::namespace::ExeLinkSubject::Own) => {
                return guest.thread_state().exe.as_deref().cloned();
            }
            // Another process's image, which only the coordinator records.
            Some(crate::syscalls::namespace::ExeLinkSubject::Other(_)) => return None,
            None => {}
        }
        crate::exec_record::ExecRecord::resolve(&root, &cwd, &spelled)
    }

    /// [`Self::exec_image`] where the tool cannot read the guest's procfs
    /// directory but sees the guest's files in its own filesystem view
    /// (`Detcore::exec_record_root` is `/`: KVM, whose executor opens every
    /// absolute guest path in the tool's own view), resolved as that
    /// executor resolves the exec (reverie-linuxemu's
    /// `resolve_guest_exec_image`): an absolute path as it is, a relative one
    /// with a slash from the working directory the calling thread's own
    /// `getcwd` gives, and an exec of the caller's own `exe` link spelled
    /// under `/proc` the image it executes. Only an ELF image is recorded:
    /// `None` for a script (the executor reads its interpreter its own way),
    /// for a name without a slash (which the executor, as Linux does, also
    /// resolves from the working directory, but which this record leaves to
    /// the executor), for a path relative to a directory descriptor
    /// or empty (`AT_EMPTY_PATH`), for any other path under `/proc` (the
    /// tool's `/proc` is not the guest's), in a nested PID namespace, and for
    /// the tool's own image, which a path through the tool's `/proc` could
    /// have led to. Without a record the new image's `exe` link is the
    /// executor's, as before (`Detcore::readlink_own_task_link`); with one,
    /// Detcore answers only while it names the image exactly, and the
    /// executor holds the image open, so its inode cannot be reused meanwhile.
    async fn exec_image_without_procfs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &syscalls::Execveat,
    ) -> Option<crate::exec_record::ExecRecord> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        if crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend)
            || guest.thread_state().nested_pid_namespace
        {
            return None;
        }
        let root = self.exec_record_root(guest)?;
        let path: std::path::PathBuf = call.path()?.read(&guest.memory()).ok()?;
        if path.as_os_str().is_empty()
            || (!path.is_absolute() && call.dirfd() != libc::AT_FDCWD)
            || (!path.is_absolute() && path.components().count() < 2)
        {
            return None;
        }
        let cwd = if path.is_absolute() {
            None
        } else {
            let directory = self.injected_working_directory(guest, None, 0).await.ok()?;
            Some(std::path::PathBuf::from(
                <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(directory),
            ))
            .filter(|directory| directory.is_absolute())
        };
        let spelled = match &cwd {
            Some(cwd) => cwd.join(&path),
            None => path.clone(),
        };
        let own_pid = self.own_detpid(guest).as_raw();
        if spelled.starts_with("/proc") {
            return match crate::syscalls::namespace::exe_link_subject(
                spelled.as_os_str().as_bytes(),
                own_pid,
            ) {
                Some(crate::syscalls::namespace::ExeLinkSubject::Own) => {
                    guest.thread_state().exe.as_deref().cloned()
                }
                _ => None,
            };
        }
        let record = crate::exec_record::ExecRecord::resolve_from(&root, cwd.as_deref(), &path)?;
        // The file the path names itself, which the record is only where it
        // is no script (a script's record is its interpreter's).
        let named = std::fs::metadata(root.join(spelled.strip_prefix("/").ok()?))
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        let tool_image = std::fs::metadata("/proc/self/exe")
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        (Some(record.identity()) == named && Some(record.identity()) != tool_image)
            .then_some(record)
    }

    /// The effective user and group ids Linux gives the guest at an exec of
    /// `record` (`crate::secure_exec::effective_ids_for_virtual_root`;
    /// anything but (0, 0) runs in secure-execution mode), from the image's
    /// set-id bits as the guest's namespaces show them and the task's
    /// `no_new_privs`. The flag is the kernel's, read from the task's status,
    /// where guest threads are host tasks the tool can name; otherwise it is
    /// Detcore's own record, in which no guest sets it (Detcore answers
    /// `PR_SET_NO_NEW_PRIVS` with ENOSYS, `handle_prctl`). `None` where the
    /// image or the flag cannot be read, as after a guest `chroot`
    /// (`Self::exec_record_root`).
    fn exec_effective_ids<G: Guest<Self>>(
        &self,
        guest: &G,
        record: Option<&crate::exec_record::ExecRecord>,
    ) -> Option<(u32, u32)> {
        let record = record?;
        let root = self.exec_record_root(guest)?;
        let image =
            crate::secure_exec::set_id_image(&root.join(record.exe.strip_prefix("/").ok()?))?;
        if !image.has_set_id_bits() {
            return Some((0, 0));
        }
        let no_new_privs =
            if crate::procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend) {
                let status =
                    crate::util::raw_read_file(&self.guest_task_directory(guest)?.join("status"))
                        .ok()?;
                crate::secure_exec::no_new_privs(&status)?
            } else {
                false
            };
        Some(crate::secure_exec::effective_ids_for_virtual_root(
            &image,
            no_new_privs,
        ))
    }

    /// m1 and m3 at the old cut (attach-around-exec): bind the exec to the
    /// thread that runs it and to the state it leaves, and check that the
    /// snapshot can carry that state.
    ///
    /// The binding takes every field from the live exec: the thread's own IDs,
    /// the physical task the backend names through its trusted gate (`site`;
    /// on a direct-ID backend the guest's ID, which the cut's identity rule
    /// checks), the old memory and descriptor-table incarnations, and the
    /// digest of this Tool's own Config. The native exec control
    /// (`crate::tool_global::native_exec`) is not used: it serves one watched
    /// process with catalogued targets, and an exec here comes from any
    /// process of the run; the coordinator checks the successor's claim of
    /// this binding at its `MarkPastFirstExecve` edge instead.
    ///
    /// A serialized ThreadState never carries another process's
    /// accounting Arc (<https://github.com/rrnewton/hermit/issues/4266>), so
    /// the parent's process CPU time is taken aside here and put back if the
    /// exec fails. The new image runs without it: its CPU time does not reach
    /// the parent's `times()` (a tracked gap).
    ///
    /// The caller obligations of the snapshot module (`crate::native_exec`)
    /// hold here: the exec caller holds its turn from this point through the
    /// exec, so no other guest thread of the run changes this state; the
    /// payload is bounded and decoded exactly by the successor
    /// (`crate::native_exec::restore_exec_handoff`); and serde-skipped
    /// capabilities are refused by the cut's own checks before preparation.
    fn begin_exec_handoff<G: Guest<Self>>(
        &self,
        guest: &mut G,
        site: reverie::ExecHandoffSite,
    ) -> Result<ExecHandoffCut, String> {
        let refused = |error: &dyn std::fmt::Display| {
            format!(
                "execveat: the exec cannot hand its Detcore state to the new image ({error}), so \
                 the new image would run without it"
            )
        };
        let thread = guest.thread_state();
        let detpid = thread
            .detpid
            .ok_or_else(|| refused(&"the thread has no process"))?;
        let old_files = thread
            .file_metadata
            .lock()
            .map_err(|_| refused(&"the descriptor table is poisoned"))?
            .files_id;
        let binding = crate::native_exec::NativeExecCutBinding {
            dettid: thread.dettid,
            detpid,
            physical_tid: site.physical_tid.as_raw(),
            old_mm: thread.mm_id,
            old_files,
            config_digest: crate::native_exec::native_exec_config_digest(&self.cfg)
                .map_err(|error| refused(&error))?,
        };
        let parent_process_cpu_time = guest.thread_state_mut().parent_process_cpu_time.take();
        match crate::native_exec::validate_old_native_exec_cut(self, guest.thread_state(), &binding)
        {
            Ok(receipt) => Ok(ExecHandoffCut {
                binding,
                receipt,
                parent_process_cpu_time,
            }),
            Err(error) => {
                guest.thread_state_mut().parent_process_cpu_time = parent_process_cpu_time;
                Err(refused(&error))
            }
        }
    }

    /// Execveat system call.  Doesn't return if successful.
    pub async fn handle_execveat<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Execveat,
    ) -> Result<i64, Error> {
        self.promote_before_native_lifecycle(guest);
        let (old_metadata, old_memory_metadata, table_is_shared, dettid, detpid, old_mm_id) = {
            let thread_state = guest.thread_state();
            (
                Arc::clone(&thread_state.file_metadata),
                Arc::clone(&thread_state.memory_metadata),
                Arc::strong_count(&thread_state.file_metadata) > 1,
                thread_state.dettid,
                thread_state.detpid.expect("detpid unset"),
                thread_state.mm_id,
            )
        };
        let (mut new_metadata, closed_open_files, exec_fd_blocking) = {
            let metadata = old_metadata.lock().unwrap();
            // The exec'ing thread leads its process from here, alone.
            let mut new_metadata = metadata.for_exec(dettid);
            new_metadata.hold_alone(detpid);
            (
                new_metadata.clone(),
                metadata.open_files_closed_on_exec(table_is_shared),
                new_metadata.exec_blocking_overrides(),
            )
        };
        // The permitted set before the exec, for `commit_creds`'s comparison
        // at the new image's first callback (`Detcore::handle_post_exec`):
        // read only where Detcore holds a parent-death signal for this task,
        // the one thing the comparison can clear, and before anything
        // prepares the exec, so that a refusal leaves it as it was. A set
        // that cannot be read is refused by name
        // (`commit_creds::UNREADABLE_PERMITTED_SET`). A borrowed scratch that
        // could not be put back has had the failure policy applied already
        // (`Detcore::inject_capget`), and its error returns as it is.
        let permitted_before = if guest.thread_state().holds_parent_death_signal {
            match Self::inject_permitted_capabilities(guest).await? {
                Some(permitted) => Some(permitted),
                None => {
                    let reason = crate::commit_creds::UNREADABLE_PERMITTED_SET;
                    crate::syscalls::helpers::report_refusal_reason(
                        self.cfg.panic_on_unsupported_syscalls,
                        &format!("[dtid {dettid}] execveat refused: {reason}"),
                    );
                    if !self.cfg.panic_on_unsupported_syscalls {
                        crate::tool_global::report_unsupported_syscall(
                            guest,
                            syscalls::Sysno::execveat,
                        )
                        .await;
                    }
                    return self
                        .refuse_unserviceable_operation_because(
                            guest,
                            syscalls::Sysno::execveat,
                            Errno::EOPNOTSUPP,
                            reason,
                        )
                        .await;
                }
            }
        } else {
            None
        };
        // Where the backend can hand this exec's state to the new image
        // (`Guest::exec_handoff_supported`), the state is checked now, before
        // anything prepares the exec, so that a state the snapshot cannot
        // carry refuses by name and changes nothing. This is the last check
        // that can return early: it takes the parent's CPU accounting out of
        // the thread's state, and only the rollback below puts that back.
        let handoff = match guest.exec_handoff_supported() {
            None => None,
            Some(site) => match self.begin_exec_handoff(guest, site) {
                Ok(cut) => Some(cut),
                Err(reason) => {
                    return self
                        .refuse_unserviceable_operation_because(
                            guest,
                            call.number(),
                            Errno::EOPNOTSUPP,
                            &reason,
                        )
                        .await;
                }
            },
        };
        // The close-on-exec descriptors this exec drops from the old table go
        // at the new image's first callback, if the exec succeeds
        // (`Detcore::release_exec_dropped_descriptors`).
        self.keep_table_for_exec(guest, &old_metadata, &mut new_metadata, detpid);
        let preserve_exec_fd_status = guest.config().backend.rediscovers_descriptors_after_exec;
        let exe = match self.exec_image(guest, &call) {
            Some(exe) => Some(exe),
            None => self.exec_image_without_procfs(guest, &call).await,
        };
        // Decided before the exec, from the image as it is now, and compared
        // with the new image's own `AT_SECURE` at its first callback.
        guest.thread_state_mut().exec_effective_ids = self.exec_effective_ids(guest, exe.as_ref());
        guest.thread_state_mut().exec_permitted_before = permitted_before;

        prepare_exec(
            guest,
            old_mm_id,
            if preserve_exec_fd_status {
                exec_fd_blocking
            } else {
                Default::default()
            },
            // This handler stages the exec's owner-death wakes itself, below.
            Vec::new(),
            exe,
        )
        .await;

        let mut released_ports = Vec::new();
        for open_file_id in closed_open_files {
            if let Some(port) = self.release_port_for_open_file(guest, open_file_id).await {
                released_ports.push((open_file_id, port));
            }
        }

        // A successful execve walks every robust list in the thread group
        // before it replaces the address space (see
        // `ThreadState::stage_robust_list_wakes_for_exec`), then clears
        // `task->robust_list`; the new image re-registers its own. Read the
        // lists while the old image is still mapped.
        // Linux marks the owner words itself at a successful exec, and a failed
        // exec must leave them alone, so Detcore only reads them here. Only
        // where Linux's exec runs under this handler ([`OwnerDeathPath::Kernel`]):
        // on DBT Detcore never sees the execve, and a word the native client
        // does not rewrite to a TID Linux knows is never marked
        // (https://github.com/rrnewton/hermit/issues/4268).
        //
        // Where no Linux exec walks the lists at all ([`OwnerDeathPath::Detcore`],
        // KVM), Detcore walks them itself, and only where Linux does: at the
        // exec's point of no return, which the backend reports through
        // `Tool::handle_exec_commit` after it has read the strings the exec
        // copies, with the old image still mapped
        // (`Self::commit_exec_robust_lists`). Here, at the entry, it only
        // keeps what that walk needs from the old image
        // (`Self::plan_exec_robust_lists`). This thread holds its turn from
        // here through the exec, so no other guest thread runs in between.
        let exec_robust_wakes = match self.robust_owner_death_path() {
            Some(OwnerDeathPath::Kernel) => Some(
                self.read_thread_group_robust_list_wakes(guest, OwnerDeath::Exec)
                    .await,
            ),
            Some(OwnerDeathPath::Detcore) => {
                self.plan_exec_robust_lists(guest, &old_memory_metadata, old_mm_id);
                None
            }
            Some(OwnerDeathPath::Barrier) | None => None,
        };
        let exec_walk_planned = guest.thread_state().exec_robust_commit.is_some();
        let old_robust_list_head;
        // The exec'ing thread leads its process after a successful exec, so
        // the table exec gives it is the process's (`process_files`), also
        // for a thread that did not lead it before.
        let old_process_files = guest.thread_state().process_files;

        {
            let thread_state = guest.thread_state_mut();
            thread_state.file_metadata = Arc::new(Mutex::new(new_metadata));
            thread_state.adopt_process_files();
            thread_state.memory_metadata = Arc::new(Mutex::new(MemoryMetadata::new()));
            thread_state.mm_id = old_mm_id.for_exec(detpid);
            old_robust_list_head = thread_state.take_robust_list_for_exec();
            if let Some(wakes) = exec_robust_wakes {
                thread_state.stage_robust_list_wakes_for_exec(wakes);
            }
        }

        // Preserve a replay tool's survivor associations at this
        // authoritative boundary, while this thread still holds
        // its turn: after a successful exec, another holder of
        // the old shared table may run before the survivor's
        // post-exec continuation and mutate that table. The
        // failed-exec restore below abandons the preparation.
        // Ordinary runs take no survivor snapshot for this.
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(6805): descriptor-table lifecycle bridge.
        if self.cfg.replaying {
            let (surviving_fds, _, unaccounted_receipts) = guest.thread_state().descriptor_table();
            self.record_or_replay.on_descriptor_table_exec_prepare(
                reverie::DescriptorTableExecPrepare {
                    former: guest.tid(),
                    surviving_fds: &surviving_fds,
                    unaccounted_receipts,
                },
            );
        }

        // The replay bridge above and the handoff below cannot both be live:
        // the handoff domain refuses record and replay configurations
        // (`validate_native_exec_common_configuration`), so a replaying run
        // never holds a cut here.
        // The prepared state, complete now, goes to the
        // backend before the exec. The old image records nothing after this
        // (its last counted request was prepare_exec's): a record now would
        // reach no count, as the exec does not return.
        let handoff_refusal = handoff.as_ref().and_then(|cut| {
            match crate::native_exec::encode_exec_handoff(
                self,
                guest.thread_state(),
                &cut.binding,
                &cut.receipt,
            ) {
                Ok(bytes) => guest
                    .set_exec_handoff(bytes)
                    .and_then(|()| {
                        guest.set_exec_filter_install_answer(
                            crate::syscalls::misc::exec_filter_install_answer(),
                        )
                    })
                    .err()
                    .map(|errno| {
                        format!(
                            "execveat: the backend did not take the exec's Detcore state \
                             ({errno}), so the new image would run without it"
                        )
                    }),
                Err(error) => Some(format!(
                    "execveat: the exec cannot hand its Detcore state to the new image \
                     ({error}), so the new image would run without it"
                )),
            }
        });
        // execve(2) doesn't return upon success.
        let errno = if handoff_refusal.is_some() {
            Errno::EOPNOTSUPP
        } else {
            self.record_or_replay(guest, call).await.unwrap_err()
        };
        // Ask before anything else is injected: the next injection replaces
        // the backend's record.
        let refusal = if handoff_refusal.is_some() {
            None
        } else {
            guest.take_unsupported_refusal()
        };

        {
            let thread_state = guest.thread_state_mut();
            thread_state.file_metadata = old_metadata;
            thread_state.process_files = old_process_files;
            thread_state.memory_metadata = old_memory_metadata;
            thread_state.mm_id = old_mm_id;
            thread_state.restore_robust_list_after_failed_exec(old_robust_list_head);
            // The old image runs on, and so do its robust-mutex owners.
            thread_state.take_robust_list_wakes_for_exec();
            // The parent's CPU accounting, taken aside at the cut, goes
            // back with the rest of the old image.
            if let Some(cut) = handoff {
                thread_state.parent_process_cpu_time = cut.parent_process_cpu_time;
            }
        }
        if self.cfg.replaying {
            self.record_or_replay
                .on_descriptor_table_exec_abandon(Pid::from_raw(dettid.as_raw()));
        }
        // A failed exec never reached its point of no return, so the walk it
        // would have owed is dropped unmade, as Linux makes none. One that is
        // gone was made: the backend reported the point of no return, and
        // then the exec failed.
        if exec_walk_planned && guest.thread_state_mut().exec_robust_commit.take().is_none() {
            self.refuse_failed_committed_exec(guest, errno).await;
        }

        cancel_exec(guest).await;
        // The old image runs on: no new image will compare the decision.
        guest.thread_state_mut().exec_effective_ids = None;
        guest.thread_state_mut().exec_permitted_before = None;
        for (open_file_id, port) in released_ports {
            self.restore_port_for_open_file(guest, open_file_id, port)
                .await;
        }

        // A prepared state the handoff could not carry: refused by name after
        // the rollback, and no exec was attempted.
        if let Some(reason) = handoff_refusal {
            return self
                .refuse_unserviceable_operation_because(guest, call.number(), errno, &reason)
                .await;
        }

        // A backend that cannot perform this exec says so with a typed
        // refusal: for example one that cannot promote a worker thread to
        // group leader, which refuses after validating the replacement image,
        // and also when a host syscall its exec preflight makes (such as the
        // KVM backend's faccessat2 permission check) fails with ENOSYS.
        // Diagnose it only after normal failed-exec rollback. Any other
        // failure, including an ENOSYS the backend did not report as a
        // refusal, is the guest's ordinary exec error.
        if let Some(refusal) = refusal {
            tracing::error!(
                "[detcore, dtid {dettid}] {}; the replacement image did not run",
                refusal.diagnostic
            );
            if !self.cfg.panic_on_unsupported_syscalls {
                crate::tool_global::report_unsupported_syscall(guest, call.number()).await;
            }
            return self
                .refuse_unserviceable_operation_because(
                    guest,
                    call.number(),
                    errno,
                    refusal.diagnostic,
                )
                .await;
        }

        Err(errno.into())
    }

    /// The priority change request of a `sched_yield` that redraws its
    /// thread's priority (`SchedYieldRoute::ChaosReprioritize`), at the
    /// thread's logical time, with the drawn `priority`. The draw does not
    /// move that time, so reading it after the draw reads what it was before.
    ///
    /// Not inlined: the request is built in this function's result, in the
    /// handler's stack, and moved into the resource request's future by one
    /// copy, as the yield's request was before its draw went through the
    /// choice boundary.
    #[inline(never)]
    fn yield_priority_change_request<G: Guest<Self>>(
        guest: &mut G,
        priority: crate::scheduler::Priority,
    ) -> Resources {
        let change_time = guest.thread_state().thread_logical_time.as_nanos();
        Self::priority_changepoint_request(guest, change_time, priority)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#258): Confirm one-turn exclusion semantics across scheduler modes.
    /// End the current logical timeslice for a sequentialized sched_yield.
    ///
    /// A function returning an async block rather than an `async fn`, so that
    /// the block uses `guest` where its future already holds it. An
    /// `async fn` moves each argument into a variable of its own, which its
    /// future keeps in a second place when the variable is held across an
    /// await. The route that redraws the priority holds `guest` across the
    /// choice boundary's await (which a boundary that draws at once never
    /// takes), so as an `async fn` every redrawing yield would store `guest`
    /// in its future once more.
    #[allow(clippy::manual_async_fn)] // an async fn would keep `guest` twice (above)
    pub fn handle_sched_yield<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedYield,
    ) -> impl Future<Output = Result<i64, Error>> {
        async move {
            if self.cfg.sequentialize_threads {
                match sched_yield_route(&self.cfg) {
                    SchedYieldRoute::ChaosReprioritize => {
                        let priority = crate::run_mode::choose!(
                            T,
                            G,
                            guest,
                            crate::choice::ChoiceSite::Priority,
                            crate::tool_local::PriorityDraw(crate::choice::ChoiceSite::Priority),
                        );
                        let request = Self::yield_priority_change_request(guest, priority);
                        resource_request(guest, request).await;
                    }
                    SchedYieldRoute::ReplayStrongYield => {
                        if self.cfg.max_timeslice.is_some() {
                            guest
                                .thread_state_mut()
                                .reset_timeslice_for_explicit_yield();
                        }
                        let request = Self::sched_yield_request(guest);
                        resource_request(guest, request).await;
                    }
                    SchedYieldRoute::ChaosYieldEpoch => {
                        let request = Self::sched_yield_request(guest);
                        resource_request(guest, request).await;
                    }
                    SchedYieldRoute::WeakYield
                        if !self.cfg.chaos && guest.thread_state().slice_boundary.is_some() =>
                    {
                        // Typed replay must observe this actual syscall's boundary,
                        // even if its expected marker is missing. The existing
                        // replay close still posts the weak-yield resource.
                        self.end_timeslice_for_sched_yield(guest).await;
                    }
                    SchedYieldRoute::WeakYield => {
                        let request = Self::yield_request(guest);
                        resource_request(guest, request).await;
                    }
                    SchedYieldRoute::EndTimeslice => {
                        self.end_timeslice_for_sched_yield(guest).await
                    }
                }
                trace!("sched_yield yielded to the scheduler; NOT performing actual syscall");
                Ok(0)
            } else {
                Ok(self.record_or_replay(guest, call).await?)
            }
        }
    }

    /// `child`'s pid as the calling thread names it: its DetTid at depth 0,
    /// its pid in the caller's namespace below that
    /// (https://github.com/rrnewton/hermit/issues/4090). Detcore picks the
    /// child of a wait itself and injects the exact wait, which the kernel
    /// reads in the caller's namespace.
    async fn guest_visible_pid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        child: DetPid,
    ) -> Result<i32, Error> {
        if !guest.thread_state().nested_pid_namespace {
            return Ok(child.as_raw());
        }
        let refusal = match crate::tool_global::local_pid(guest, child).await {
            Ok(Some(local)) => return Ok(local),
            Ok(None) => format!("child {child} is not visible in the caller's namespace"),
            Err(reason) => reason,
        };
        Err(self.refuse_nested_pid(guest, sysno, &refusal).await)
    }

    /// The task a pid the kernel answered the calling thread with names: the
    /// pid itself at depth 0, translated from the caller's namespace below
    /// that, before it enters Detcore's bookkeeping
    /// (https://github.com/rrnewton/hermit/issues/4090).
    async fn task_of_guest_pid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        pid: i32,
    ) -> Result<DetPid, Error> {
        if !guest.thread_state().nested_pid_namespace || pid <= 0 {
            return Ok(DetPid::from_raw(pid));
        }
        let refusal = match crate::tool_global::guest_pid(guest, pid).await {
            GuestPidAnswer::Task { task, .. } => return Ok(task),
            GuestPidAnswer::NoSuchPid => {
                format!("the kernel answered pid {pid}, which no recorded task has")
            }
            GuestPidAnswer::Untranslatable(reason) => reason,
        };
        Err(self.refuse_nested_pid(guest, sysno, &refusal).await)
    }

    /// Track the pidfd a `CLONE_PIDFD` clone wrote at `address` as
    /// `pidfd_open`'s is tracked: a close-on-exec pidfd naming the new
    /// process, `child`, so that `pidfd_send_signal`, `waitid(P_PIDFD)` and
    /// the descriptor calls know it. Before, Detcore did not know the
    /// descriptor, and `pidfd_send_signal` on it failed with EBADF
    /// (https://github.com/rrnewton/hermit/issues/4430). The kernel installs it
    /// in the caller's descriptor table after copying that table for the
    /// child, so the child does not have it; the child's Detcore table was
    /// copied while the clone ran, so the same holds there.
    ///
    /// Only a child that shares neither the caller's memory nor its
    /// descriptor table, and is no vfork child, gets here
    /// (`clone_pidfd_address`), and only with sequentialized threads: no other
    /// task can then run between the kernel's clone and this, in the caller's
    /// own turn, so neither the clone's arguments nor the word nor the
    /// descriptor can change in between. The clone has
    /// succeeded whatever happens here, so nothing here fails it: a pidfd
    /// that cannot be tracked stays open and unknown to Detcore (EBADF through
    /// it, as before), and the reason is logged.
    async fn register_clone_pidfd<G: Guest<Self>>(
        &self,
        guest: &mut G,
        address: usize,
        child: DetTid,
    ) {
        let dettid = guest.thread_state().dettid;
        let skip = |reason: String| {
            tracing::error!(
                "[detcore, dtid {}] the pidfd of CLONE_PIDFD child {} is not tracked: {}; pidfd \
                 calls through it answer EBADF (https://github.com/rrnewton/hermit/issues/4430)",
                dettid,
                child,
                reason,
            );
        };
        let fd: libc::c_int = match Addr::<libc::c_int>::from_raw(address)
            .map(|address| guest.memory().read_value(address))
        {
            Some(Ok(fd)) => fd,
            // The kernel wrote it, or the clone would have failed with EFAULT;
            // a task sharing the memory may have unmapped it since.
            _ => return skip(format!("its word at {address:#x} cannot be read back")),
        };
        // The kernel has just allocated it, so a number Detcore already
        // tracks means another thread of the caller rewrote the word.
        if guest.thread_state().with_detfd(fd, |_| ()).is_ok() {
            return skip(format!(
                "its word names descriptor {fd}, which Detcore already tracks"
            ));
        }
        if let Err(errno) = self
            .track_held_fd(
                guest,
                fd,
                nix::fcntl::OFlag::O_CLOEXEC,
                crate::fd::FdType::Pidfd,
            )
            .await
        {
            return skip(format!("tracking descriptor {fd} failed with {errno}"));
        }
        // The clone registered the child before calling this
        // (`create_child_thread`), so the scheduler knows it and its
        // number's incarnation is counted.
        if let Err(error) = self
            .record_pidfd_target(guest, fd, DetPid::from_raw(child.as_raw()))
            .await
        {
            skip(format!("descriptor {fd} has no Detcore entry: {error}"));
        }
    }

    /// Refuse, by name and through the unsupported-operation policy, a
    /// `clone3` whose `set_tid` asks for an id that a task of this run had
    /// (`thread_id_refused`): a reaped child's pid or an exited thread's tid,
    /// which Linux would give out again, or a live task's id, whose release
    /// can race the call (https://github.com/rrnewton/hermit/issues/4370).
    /// Detcore keeps per-task state by that id (the task's clock, its
    /// recorded schedule and preemptions, its priority), and a new task given
    /// it took over the old one's: the run crashed with "thread time should
    /// never go down", or recorded two tasks as one. `None` lets the call go
    /// ahead, and the kernel's own answer stands, whenever the call cannot
    /// reuse such an id or the kernel would fail it first: no `set_tid`; a
    /// `clone_args` size, nonzero tail, shape, flags, exit signal or `set_tid`
    /// array the kernel rejects (E2BIG, EINVAL, EFAULT: before the id policy,
    /// whatever ids the array names); a caller without the capability to
    /// choose a pid (EPERM), for an array that Detcore read; an id never used;
    /// or the pid of a zombie child of the caller's process (EEXIST).
    ///
    /// The entry that names Detcore's id is `set_tid[0]`, or `set_tid[1]`
    /// with `CLONE_NEWPID`, whose `set_tid[0]` is the pid inside the new
    /// namespace; any later entries name pids in the namespaces holding
    /// Hermit's container. Where those would make Linux fail the call, with
    /// EINVAL for more levels than exist or EPERM for a level the caller has
    /// no capability over, the refusal is given instead: the conservative
    /// side, since the id is not handed out either way. A nonzero tail past
    /// the fields this code knows (E2BIG), and the shapes, exit signals and
    /// fields that Linux refuses before it copies the array, go to the kernel
    /// first, whatever the array holds (`clone3_reads_the_guests_array`). So
    /// do the flags, the stack and the exit signal that Linux refuses once it
    /// has copied the array, whatever ids the array names, where the array was
    /// read. An array that Detcore could not read and the kernel may, which
    /// Linux reads before it tests the flags, is refused by name, whatever the
    /// caller's privilege, namespace or flags: what the kernel would answer a
    /// caller
    /// without the capability (EPERM) depends on an array that Detcore never
    /// saw. From a nested PID namespace, whose pids Detcore does not translate
    /// for this, any `set_tid` the checks above let through is refused (issue
    /// 4155).
    ///
    /// `read` is the call's one read of its `struct clone_args`, and
    /// `set_tid_read` the one read of the `set_tid` array it names, made right
    /// after it (`handle_clone_family`). Nothing of the guest's is read here:
    /// the id checked is the id of the array the call runs
    /// (`stage_clone3`), whatever a sibling thread stores in the guest's own
    /// meanwhile.
    async fn clone3_set_tid_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clone: &syscalls::Clone3,
        read: &super::chosen_ids::Clone3Read,
        set_tid_read: Option<&super::chosen_ids::SetTidRead>,
    ) -> Option<Result<i64, Error>> {
        // Refuse only a call the kernel would accept as far as `set_tid` goes:
        // any other shape goes to the kernel, whose own error stands. The
        // exceptions are deliberate, on the conservative side: a struct or
        // array Detcore cannot read although the kernel may is refused before
        // the kernel's later checks are known (EFAULT under
        // --allow-unsupported-syscalls), and so is CLONE_NEWTIME on a kernel
        // before 6.3, which refuses it with EINVAL. `struct clone_args`
        // carries `set_tid` at offset 64 and `set_tid_size` at offset 72.
        // The kernel zero-extends a shorter struct, so one of 73 bytes or
        // more can name a set_tid; a shorter one names none or is EINVAL.
        const SET_TID_SIZE_OFFSET: usize = 72;
        // The kernel's limit on PID namespace nesting (MAX_PID_NS_LEVEL).
        const MAX_SET_TID: u64 = 32;
        let size = clone.size();
        // The size bound is the fixed guest page size (`GUEST_PAGE_SIZE`),
        // Linux's `PAGE_SIZE` bound on `struct clone_args`, not a host
        // `sysconf` query.
        if size <= SET_TID_SIZE_OFFSET || size > GUEST_PAGE_SIZE {
            return None;
        }
        // The kernel copies all `size` bytes first: a fault there is its
        // EFAULT. A nonzero tail beyond the fields this code knows is not
        // read as a reason to let the call through, since a newer kernel may
        // accept it.
        // `read` took them as copy_from_user does, with the guest's own
        // access (`chosen_ids::read_clone_args`). A struct every kernel
        // refuses (proved to fault included) goes to the kernel. One Detcore
        // cannot read although the kernel may (a page mapped writable, not
        // readable, or a mapped page 0) cannot be checked, so it is refused
        // below.
        let witness = super::chosen_ids::FaultWitness::for_backend(
            &guest.config().backend,
            guest.tid().as_raw(),
        );
        let mut raw = match read {
            super::chosen_ids::Clone3Read::Bytes(bytes) => bytes.clone(),
            super::chosen_ids::Clone3Read::Refused(_) => return None,
            super::chosen_ids::Clone3Read::Unreadable { .. } => {
                return Some(
                    self.refuse_unchecked_set_tid(
                        guest,
                        "clone3's struct clone_args cannot be read with the guest's own access",
                    )
                    .await,
                );
            }
        };
        // Zero-extended, as the kernel extends a shorter struct.
        if raw.len() < super::chosen_ids::CLONE_ARGS_SIZE_VER2 {
            raw.resize(super::chosen_ids::CLONE_ARGS_SIZE_VER2, 0);
        }
        let field = |offset: usize| u64::from_ne_bytes(raw[offset..offset + 8].try_into().unwrap());
        let flags = field(0);
        let set_tid = field(64);
        let set_tid_size = field(72);
        // A call that Linux fails before it copies the array, for a nonzero
        // byte past the 88 bytes of its struct (E2BIG) or a shape, exit signal
        // or cgroup field that `copy_clone_args_from_user` refuses (EINVAL),
        // keeps that failure whatever its array holds and whether it can be
        // read: the kernel's answer comes first, and the call goes on to it,
        // from the copy of the one read (`clone3_reads_the_guests_array`).
        if clone3_tail_e2big(&raw) || clone3_shape_einval(&raw) {
            return None;
        }
        if set_tid_size == 0 || set_tid_size > MAX_SET_TID {
            return None;
        }
        // The kernel copies the whole array next (EFAULT) and takes no entry
        // below 1 (EINVAL).
        if !super::chosen_ids::within_user_memory(
            set_tid as usize,
            set_tid_size as usize * std::mem::size_of::<libc::pid_t>(),
        ) {
            return None;
        }
        if set_tid == 0 {
            // Linux: EINVAL, before reading anything.
            return None;
        }
        // The array is the one `set_tid_read` holds, read with the struct,
        // with the guest's own access as copy_from_user reads it. A fault the
        // kernel must take too is its EFAULT. Otherwise an array Detcore
        // cannot read (a page mapped writable, not readable) may still be
        // read by the kernel, which would take ids that Detcore never saw and
        // cannot check: it is refused by name, whatever the caller's
        // privilege or namespace, before any check that needs an entry. A read
        // that was not made is one of a struct that was not read whole, which
        // returned above.
        let tids = match set_tid_read {
            Some(Ok(tids)) => tids.as_slice(),
            Some(Err(super::chosen_ids::SetTidUnread::Refused)) => return None,
            Some(Err(super::chosen_ids::SetTidUnread::Unreadable)) | None => {
                return Some(
                    self.refuse_unchecked_set_tid(
                        guest,
                        "clone3 set_tid's array cannot be read with the guest's own access",
                    )
                    .await,
                );
            }
        };
        // A call that Linux fails only after it has copied the array, by its
        // flags, its stack or the validity of its exit signal (EINVAL), keeps
        // that failure whatever ids the array names: the ids are used later,
        // by `copy_process` and `alloc_pid`, and the kernel's answer comes
        // first. The array was read above, as Linux reads it before it tests
        // them, so that an array that cannot be read is refused first.
        if clone3_flags_einval(&raw, None) {
            return None;
        }
        // With CLONE_NEWPID the first entry is the pid in the new namespace,
        // which must be 1 since that namespace has no init yet (EINVAL).
        let newpid = flags & libc::CLONE_NEWPID as u64 != 0;
        if tids.iter().any(|tid| *tid < 1) || (newpid && tids[0] != 1) {
            return None;
        }
        // Choosing a pid takes CAP_SYS_ADMIN or CAP_CHECKPOINT_RESTORE over
        // the namespace, and a caller with neither in its effective set gets
        // EPERM. A set that cannot be read counts as privileged, so the
        // refusal below still guards Detcore's state.
        const CAP_SYS_ADMIN: u32 = 21;
        const CAP_CHECKPOINT_RESTORE: u32 = 40;
        let thread = guest.thread_state();
        let status = format!(
            "/proc/{}/task/{}/status",
            thread.detpid.expect("detpid unset"),
            thread.dettid
        );
        // Only where host tasks describe guest threads: elsewhere (KVM) that
        // file is an unrelated host task's, so the set counts as unread.
        let host_readable = matches!(witness, super::chosen_ids::FaultWitness::HostMaps(_));
        let capabilities = host_readable
            .then(|| std::fs::read_to_string(status).ok())
            .flatten()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("CapEff:"))
                    .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            });
        let pid_capabilities = (1u64 << CAP_SYS_ADMIN) | (1u64 << CAP_CHECKPOINT_RESTORE);
        if capabilities.is_some_and(|mask| mask & pid_capabilities == 0) {
            return None;
        }
        // From a nested PID namespace the array names pids at several levels,
        // which Detcore does not translate for this: refuse any such call.
        if guest.thread_state().nested_pid_namespace {
            return Some(Err(self
                .refuse_nested_pid(
                    guest,
                    reverie::syscalls::Sysno::clone3,
                    "clone3 set_tid names pids in a namespace Detcore does not translate",
                )
                .await));
        }
        // The array runs from the new task's namespace outwards, so the
        // caller's (the container's) pid is entry 0, or entry 1 with
        // CLONE_NEWPID. Entries after it name pids in the namespaces holding
        // Hermit's container, which Detcore does not track.
        if set_tid_size <= u64::from(newpid) {
            return None;
        }
        let tid = tids[usize::from(newpid)];
        if !crate::tool_global::thread_id_refused(guest, DetTid::from_raw(tid)).await {
            return None;
        }
        let message = format!(
            "hermit: clone3 set_tid asks for id {tid}, which an earlier task of this run had; \
             Detcore keeps per-task state by that id and cannot give it to a new task \
             (https://github.com/rrnewton/hermit/issues/4370)"
        );
        tracing::error!(
            "[detcore, dtid {}] {}",
            guest.thread_state().dettid,
            message
        );
        if guest.config().panic_on_unsupported_syscalls {
            use std::io::Write as _;
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
        }
        Some(
            self.refuse_unserviceable_operation(
                guest,
                reverie::syscalls::Sysno::clone3,
                Errno::EEXIST,
            )
            .await,
        )
    }

    /// Refuse a `clone3` whose `set_tid` Detcore cannot check against the
    /// run's earlier tasks, because `what` cannot be read with the guest's own
    /// access while the kernel may read it: the conservative side, since a
    /// reused id would merge two tasks' state in Detcore. With
    /// `--allow-unsupported-syscalls` the call fails with `EFAULT`.
    async fn refuse_unchecked_set_tid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        what: &str,
    ) -> Result<i64, Error> {
        let message = format!(
            "hermit: {what}, so Detcore cannot check its set_tid against the run's earlier tasks \
             (https://github.com/rrnewton/hermit/issues/4370)"
        );
        tracing::error!(
            "[detcore, dtid {}] {}",
            guest.thread_state().dettid,
            message
        );
        if guest.config().panic_on_unsupported_syscalls {
            use std::io::Write as _;
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
        }
        self.refuse_unserviceable_operation(guest, reverie::syscalls::Sysno::clone3, Errno::EFAULT)
            .await
    }

    /// A child that does not share the memory of the thread that made it (no
    /// `CLONE_VM`) started from a private copy of it, taken while the copies of
    /// the `clone3` that made it ([`stage_clone3`]) lay where the guest's own
    /// bytes were. Its creator left those bytes in `staged_clone3_under`; they
    /// are put back here, before the child runs a guest instruction, as its
    /// creator puts its own back when the call returns. Where a write fails the
    /// run ends by policy, by name ([`refuse_lost_restore`]).
    pub(crate) async fn restore_under_staged_clone3<G: Guest<Self>>(&self, guest: &mut G) {
        let Some(under) = guest.thread_state_mut().staged_clone3_under.take() else {
            return;
        };
        let regions: Vec<(usize, &[u8])> = under
            .iter()
            .map(|(address, bytes)| (*address, bytes.as_slice()))
            .collect();
        if let Err(lost) = restore_staged_regions(guest, &regions) {
            refuse_lost_restore(guest, &lost).await;
        }
    }

    /// Refuse by name a call from a nested PID namespace whose pids Detcore
    /// cannot translate (https://github.com/rrnewton/hermit/issues/4155).
    async fn refuse_nested_pid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        reason: &str,
    ) -> Error {
        tracing::error!(
            "[detcore, dtid {}] {} from a nested PID namespace is not supported: {} (https://github.com/rrnewton/hermit/issues/4155)",
            guest.thread_state().dettid,
            sysno,
            reason,
        );
        match self
            .refuse_unserviceable_operation(guest, sysno, Errno::ENOSYS)
            .await
        {
            Err(error) => error,
            Ok(_) => Errno::ENOSYS.into(),
        }
    }

    /// wait4 system call
    /// This is handled by the scheduler and not passed to the record/replay layer.
    // TODO-HUMAN-REVIEW(PR-587): Confirm wait4 rusage canonicalization boundaries.
    pub async fn handle_wait4<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Wait4,
    ) -> Result<i64, Error> {
        let serial_emulated_wait =
            guest.config().backend.emulates_child_waits && guest.config().sequentialize_threads;
        let mut emulated_wait_consumed = false;
        let dettid = guest.thread_state().dettid;
        let mut rsrc = Resources::new(dettid);
        rsrc.insert(ResourceID::InternalIOPolling, Permission::W);
        rsrc.fyi("wait4");

        validate_wait4_arguments(call.pid(), call.options())?;

        let parent = guest.thread_state().detpid.expect("detpid unset");
        // A nested caller names its children by its own namespace's pids
        // (https://github.com/rrnewton/hermit/issues/4090). Its process-group
        // ids are not translated yet, nor are emulated waits.
        let nested = guest.thread_state().nested_pid_namespace;
        if nested && (call.pid() == 0 || call.pid() < -1 || serial_emulated_wait) {
            return Err(self
                .refuse_nested_pid(
                    guest,
                    reverie::syscalls::Sysno::wait4,
                    "a process-group wait, or a wait on a backend that emulates child waits",
                )
                .await);
        }
        let named_child = if call.pid() > 0 && nested {
            match crate::tool_global::guest_pid(guest, call.pid()).await {
                GuestPidAnswer::Task { task, .. } => task,
                // No task of the caller's namespace has that pid, so it is
                // not a child: Linux answers ECHILD.
                GuestPidAnswer::NoSuchPid => return Err(Errno::ECHILD.into()),
                GuestPidAnswer::Untranslatable(reason) => {
                    return Err(self
                        .refuse_nested_pid(guest, reverie::syscalls::Sysno::wait4, &reason)
                        .await);
                }
            }
        } else {
            DetPid::from_raw(call.pid())
        };
        // Stop/continue events need a backend waitability callback. Non-SIGCHLD
        // process clones also remain legacy until backends distinguish
        // PTRACE_EVENT_CLONE from CLONE_THREAD. The common matcher already
        // carries those filters so activation does not require another model.
        let selector = if !wait4_uses_terminal_selector(call.options(), serial_emulated_wait) {
            None
        } else {
            match call.pid() {
                pid if pid > 0 => Some(ChildWaitSelector::Exact(named_child)),
                -1 => Some(ChildWaitSelector::Any),
                0 => process_group(guest, parent)
                    .await
                    .map(ChildWaitSelector::ProcessGroup),
                pid if pid < -1 => Some(ChildWaitSelector::ProcessGroup(DetPid::from_raw(-pid))),
                _ => unreachable!(),
            }
        };
        let spec = selector
            .map(|selector| terminal_child_wait_spec(selector, dettid, call.options().bits()));
        let complete_lineage = guest.config().backend.tracks_process_children;
        let managed_spec = if let Some(spec) = spec {
            let ChildWaitSnapshot { has_child, .. } = ready_child_wait(guest, spec).await;
            (has_child || complete_lineage).then_some(spec)
        } else {
            None
        };

        let value = if call.options().contains(WaitPidFlag::WNOHANG) {
            resource_request(guest, rsrc.clone()).await;
            info!(
                "[dtid {}] Executing non-blocking wait4 in one shot.",
                dettid
            );
            if let Some(spec) = spec {
                'select_child: loop {
                    let ChildWaitSnapshot {
                        ready, has_child, ..
                    } = ready_child_wait(guest, spec).await;
                    let Some(child) = ready else {
                        break if has_child {
                            0
                        } else if complete_lineage {
                            return Err(Errno::ECHILD.into());
                        } else {
                            guest.inject_with_retry(call).await?
                        };
                    };
                    let _ = await_exact_child_physical_exit(guest, child).await;
                    let exact_call = call.with_pid(
                        self.guest_visible_pid(guest, reverie::syscalls::Sysno::wait4, child)
                            .await?,
                    );
                    loop {
                        let result = if serial_emulated_wait {
                            complete_selected_emulated_wait4(guest, exact_call, child).await
                        } else {
                            guest
                                .inject_with_retry(exact_call)
                                .await
                                .map_err(Error::from)
                        };
                        emulated_wait_consumed =
                            serial_emulated_wait && matches!(result, Ok(value) if value > 0);
                        match result {
                            Ok(value) if value != 0 => break 'select_child value,
                            Ok(_) => yield_once().await,
                            Err(Error::Errno(Errno::ECHILD)) => {
                                let _ = consume_child_wait(guest, child).await;
                                if child_wait_can_retry_after_stale(spec) {
                                    continue 'select_child;
                                }
                                return Err(Errno::ECHILD.into());
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            } else {
                guest.inject_with_retry(call).await?
            }
        } else if let Some(spec) = managed_spec {
            {
                // The ptrace backend must block ordinary signals until child
                // readiness is resolved. DBT already delays application signal
                // delivery while this callback is active, and replacing its
                // application mask here also hides those signals from
                // rt_sigpending. Read that mask without changing it instead.
                let blocked_mask = blocked_signal_mask();
                let mut stack = guest.stack().await;
                // Reserve panics on overflow, and an outer frame can leave
                // less than this wait needs.
                if stack.capacity().saturating_sub(stack.size())
                    < 2 * size_of::<KernelSigset>() + size_of::<KernelSigaction>()
                {
                    drop(stack);
                    return self
                        .refuse_wait(guest, syscalls::Sysno::wait4, WAIT4_SCRATCH)
                        .await;
                }
                let blocked_mask_addr = stack.push(blocked_mask);
                let old_mask_addr = stack.reserve::<KernelSigset>();
                let action_addr = stack.reserve::<KernelSigaction>();
                // Wait4 copies nothing out for its errors, but the kernel
                // writes its status and rusage where the guest says, so
                // its mask restore needs the same free slot waitid's does.
                let scratch = scratch_range(&[
                    (blocked_mask_addr.as_raw(), size_of::<KernelSigset>()),
                    (old_mask_addr.as_raw(), size_of::<KernelSigset>()),
                    (action_addr.as_raw(), size_of::<KernelSigaction>()),
                ]);
                let Some(scratch) =
                    scratch_with_restore_slot(&mut stack, scratch, &wait4_output_spans(call))
                else {
                    drop(stack);
                    return self
                        .refuse_wait(guest, syscalls::Sysno::wait4, WAIT4_SCRATCH)
                        .await;
                };
                // This one a guest can reach with valid pointers, from a
                // small stack near its guard page, so it refuses as itself
                // rather than wearing the commit's EFAULT.
                let Ok(_mask_guard) = stack.commit() else {
                    return self
                        .refuse_wait(guest, syscalls::Sysno::wait4, WAIT4_SCRATCH)
                        .await;
                };
                let guest_signal_mask =
                    block_signals_for_disposition(guest, blocked_mask_addr, old_mask_addr).await?;
                let inspect_signal_action = guest
                    .config()
                    .backend
                    .requires_thread_directed_process_signals;

                let poll_call = call.with_options(call.options() | WaitPidFlag::WNOHANG);
                let mut pending_signal = None;
                let result: Result<i64, Error> = loop {
                    let status = wait_for_child_lifecycle(guest, spec).await;
                    if pending_signal.is_none() {
                        pending_signal = match wait_signal_disposition(
                            guest,
                            status,
                            &guest_signal_mask,
                            action_addr,
                            inspect_signal_action,
                        )
                        .await
                        {
                            Ok(disposition) => disposition,
                            Err(error) => break Err(error),
                        };
                    }
                    let ChildWaitSnapshot {
                        ready, has_child, ..
                    } = ready_child_wait(guest, spec).await;
                    if let Some(child) = ready {
                        let _ = await_exact_child_physical_exit(guest, child).await;
                        let result = if serial_emulated_wait {
                            complete_selected_emulated_wait4(guest, call, child).await
                        } else {
                            match self
                                .guest_visible_pid(guest, reverie::syscalls::Sysno::wait4, child)
                                .await
                            {
                                Ok(pid) => guest
                                    .inject_with_retry(call.with_pid(pid))
                                    .await
                                    .map_err(Error::from),
                                Err(error) => Err(error),
                            }
                        };
                        emulated_wait_consumed =
                            serial_emulated_wait && matches!(result, Ok(value) if value > 0);
                        match result {
                            Ok(value) => break Ok(value),
                            Err(Error::Errno(Errno::ECHILD)) => {
                                let _ = consume_child_wait(guest, child).await;
                                if child_wait_can_retry_after_stale(spec) {
                                    // A terminal wait takes the snapshot's
                                    // `has_child`: `has_live_child` answers
                                    // stop- or continue-only waits, where a
                                    // zombie isn't eligible at all.
                                    let ChildWaitSnapshot {
                                        ready: next_ready,
                                        has_child: still_has_child,
                                        ..
                                    } = ready_child_wait(guest, spec).await;
                                    // No child left beats a pending signal,
                                    // as it does everywhere else in the loop.
                                    if !still_has_child {
                                        break Err(Errno::ECHILD.into());
                                    }
                                    if stale_any_wait_must_interrupt(
                                        pending_signal.is_some(),
                                        next_ready,
                                        still_has_child,
                                    ) {
                                        break interrupted_child_wait_result(
                                            guest,
                                            call,
                                            pending_signal.expect("signal checked above"),
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                                break Err(Errno::ECHILD.into());
                            }
                            Err(error) => break Err(error),
                        }
                    }
                    if !has_child {
                        break Err(Errno::ECHILD.into());
                    }
                    if serial_emulated_wait {
                        // A broad backend poll can become consuming while the
                        // owner callback is still publishing logical/CPU state.
                        // Only a selected exact identity may cross that boundary.
                        if let Some(disposition) = pending_signal {
                            break interrupted_child_wait_result(guest, call, disposition).await;
                        }
                        continue;
                    }
                    match guest.inject(poll_call).await {
                        Ok(value) => {
                            if value > 0 {
                                break Ok(value);
                            }
                            if let Some(disposition) = pending_signal {
                                break interrupted_child_wait_result(guest, call, disposition)
                                    .await;
                            }
                        }
                        Err(errno) => break Err(errno.into()),
                    }
                };

                restore_signals_after_disposition(
                    guest,
                    guest_signal_mask,
                    scratch,
                    &wait4_output_spans(call),
                )
                .await?;
                result?
            }
        } else {
            // wait4 is a scheduler poll, not a record/replay data read (see doc above),
            // so it is not routed through the record/replay subtool.
            retry_nonblocking_syscall(guest, call, rsrc, None).await?
        };
        // The kernel answered in the caller's namespace; the guest gets that
        // pid, and Detcore's bookkeeping the task it names.
        let reaped = if value > 0 {
            self.task_of_guest_pid(guest, reverie::syscalls::Sysno::wait4, value as i32)
                .await?
        } else {
            DetPid::from_raw(value as i32)
        };
        let consumed_termination = if emulated_wait_consumed || value <= 0 {
            false
        } else if let Some(status) = call.wstatus() {
            wait_status_is_termination(guest.memory().read_value(status)?)
        } else if !call
            .options()
            .intersects(WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED)
        {
            // Without them, wait4 reports only a child that terminated. (The
            // exited child's CPU time is recorded where its own Tool runs,
            // which on the in-guest backends is not the parent's, so it
            // cannot tell; https://github.com/rrnewton/hermit/issues/4266.)
            true
        } else {
            // A stop or continue report leaves the child running; once it
            // has exited, the report was its termination.
            guest
                .thread_state()
                .has_exited_child_process_cpu_time(reaped)
                || matches!(
                    crate::tool_global::exact_child_wait_state(guest, reaped).await,
                    ExactChildWaitState::LogicallyExited
                        | ExactChildWaitState::PhysicalExitPending
                        | ExactChildWaitState::PhysicallyExited
                )
        };
        if consumed_termination {
            guest.thread_state_mut().reap_child_process_cpu_time(reaped);
            let _ = consume_child_wait(guest, reaped).await;
        }
        if value > 0
            && let Some(rusage) = call.rusage()
        {
            // Host CPU and scheduling counters are not deterministic.
            write_rusage(&mut guest.memory(), rusage, &ReportedUsage::ZERO)?;
        }
        Ok(value)
    }

    /// A wait Hermit cannot service, refused as itself. A tool-internal
    /// limit must not reach the guest wearing a kernel errno for valid
    /// pointers, so both waits share this rather than inventing one.
    async fn refuse_wait<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: syscalls::Sysno,
        reason: &str,
    ) -> Result<i64, Error> {
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            reason,
        );
        if !self.cfg.panic_on_unsupported_syscalls {
            crate::tool_global::report_unsupported_syscall(guest, sysno).await;
        }
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::EOPNOTSUPP, reason)
            .await
    }

    async fn refuse_waitid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        reason: &str,
    ) -> Result<i64, Error> {
        self.refuse_wait(guest, syscalls::Sysno::waitid, reason)
            .await
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#274): Review waitid polling and compatibility boundaries.
    // TODO-HUMAN-REVIEW(#2246): Review waitid progress and child-ready signal precedence.
    /// waitid system call
    /// This is handled by the scheduler and not passed to the record/replay layer.
    pub async fn handle_waitid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        mut call: syscalls::Waitid,
    ) -> Result<i64, Error> {
        // A backend that emulates child waits (today KVM) can delegate ordered
        // user copyout to itself on the serial path.
        if guest.config().backend.emulates_child_waits && guest.config().sequentialize_threads {
            // Its selector reads the guest's pid as a DetPid
            // (`emulated_waitid::handle`), so a nested caller is refused by name
            // (https://github.com/rrnewton/hermit/issues/4155).
            if guest.thread_state().nested_pid_namespace {
                return Err(self
                    .refuse_nested_pid(
                        guest,
                        reverie::syscalls::Sysno::waitid,
                        "a wait on a backend that emulates child waits",
                    )
                    .await);
            }
            return emulated_waitid::handle(guest, call).await;
        }
        // Linux's own entry answers come first, with their copyout, before
        // any translation Hermit may refuse or any child it may not find.
        if let Err(errno) = validate_waitid_arguments(call) {
            return Err(waitid_error(&mut guest.memory(), call, errno));
        }
        // A nested caller names its children by its own namespace's pids
        // (https://github.com/rrnewton/hermit/issues/4090); its process-group
        // ids are not translated yet.
        let nested = guest.thread_state().nested_pid_namespace;
        if nested && call.which() == libc::P_PGID as i32 {
            return Err(self
                .refuse_nested_pid(
                    guest,
                    reverie::syscalls::Sysno::waitid,
                    "a process-group wait",
                )
                .await);
        }
        let named_child = if nested && call.which() == libc::P_PID as i32 {
            match crate::tool_global::guest_pid(guest, call.pid()).await {
                GuestPidAnswer::Task { task, .. } => task,
                GuestPidAnswer::NoSuchPid => {
                    return Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD));
                }
                GuestPidAnswer::Untranslatable(reason) => {
                    return Err(self
                        .refuse_nested_pid(guest, reverie::syscalls::Sysno::waitid, &reason)
                        .await);
                }
            }
        } else {
            DetPid::from_raw(call.pid())
        };
        let dettid = guest.thread_state().dettid;
        let mut rsrc = Resources::new(dettid);
        rsrc.insert(ResourceID::InternalIOPolling, Permission::W);
        rsrc.fyi("waitid");

        // Keep clone-class waits on the legacy path until ptrace and KVM both
        // register non-SIGCHLD clone children as processes rather than threads.
        let terminal_events_only = call.options() & libc::WEXITED != 0
            && call.options() & (libc::WSTOPPED | libc::WCONTINUED | libc::__WCLONE | libc::__WALL)
                == 0;

        // The parked nonterminal path still uses kernel polling. Preserve its
        // P_PGID(0) entry snapshot until backend lifecycle events replace it.
        if !terminal_events_only && call.which() == libc::P_PGID as i32 && call.pid() == 0 {
            call = call.with_pid(match snapshot_process_group(guest.pid()) {
                Ok(group) => group,
                // A guest-visible errno on a wait Linux would have
                // answered, so it carries the zeroed fields too.
                Err(errno) => return Err(waitid_error(&mut guest.memory(), call, errno)),
            });
        }

        // Resolve a pidfd descriptor to the process it names at entry and
        // retain that identity for the wait (`retained_pidfd_wait`): Linux
        // holds a struct pid reference taken at entry (`pidfd_get_pid`,
        // kernel/pid.c), so closing or reusing the descriptor number during
        // a blocking wait cannot change its target. A descriptor Detcore
        // cannot classify, or one missing from its model, is resolved
        // against the host kernel below where the wait needs an identity:
        // missing is no proof that the number is closed, as Detcore leaves
        // some real pidfds out of its model (`clone_pidfd_address`), and
        // Go's os/exec waits on exactly such a vfork pidfd. A polled wait
        // keeps the numeric-descriptor path, where the kernel's own
        // one-shot answer is the strongest evidence there is.
        let mut retained_pidfd: Option<(DetPid, u32)> = None;
        let mut pidfd_retained_nonblocking = false;
        if call.which() == libc::P_PIDFD as i32 {
            match guest.thread_state().with_detfd(call.pid(), |detfd| {
                retained_pidfd_wait(
                    detfd.ty(),
                    detfd.pidfd_identity(),
                    detfd.status_flags(),
                    detfd.blocking_mode_unknown(),
                )
            }) {
                Ok(RetainedPidfdWait::Process {
                    target,
                    incarnation,
                    nonblocking,
                }) => {
                    retained_pidfd = Some((target, incarnation));
                    pidfd_retained_nonblocking = nonblocking;
                }
                Ok(RetainedPidfdWait::NotPidfd) => {
                    return Err(waitid_error(&mut guest.memory(), call, Errno::EBADF));
                }
                Ok(RetainedPidfdWait::Unknown(_)) | Err(_) => {}
            }
        }
        // A pidfd whose process has been reaped answers ECHILD at once,
        // blocking or not, even where a new task holds the number: what a
        // number names after a reap is no proof of what the pidfd holds.
        // Checked here, before anything can yield, then after every
        // hand-off below, so before every scheduler question, pid lookup and
        // injection that names the number (`check_retained_pidfd`).
        check_retained_pidfd(guest, retained_pidfd, call).await?;
        // A blocking waitid on an O_NONBLOCK pidfd must return EAGAIN rather
        // than being converted to WNOHANG. Acquire the scheduler resource first,
        // then snapshot the flags and issue the one-shot wait without another
        // yield. A retained pidfd's flags come from Detcore's descriptor
        // model, read at entry above; only an unclassified descriptor still
        // reads the host's fdinfo, and that read, taken in the caller's
        // turn, is also what classifies it below.
        let mut host_retention: Option<HostPidfdRetention> = None;
        let pidfd_nonblocking = if call.which() == libc::P_PIDFD as i32
            && call.options() & libc::WNOHANG == 0
        {
            resource_request(guest, rsrc.clone()).await;
            // A hand-off: what follows asks the scheduler about the number.
            check_retained_pidfd(guest, retained_pidfd, call).await?;
            if retained_pidfd.is_some() {
                pidfd_retained_nonblocking
            } else if !tracer_can_read_guest_fd_table(
                guest.config().backend,
                guest.thread_state().physical_tid,
            ) {
                // No host read can name this descriptor here, so none is
                // taken. WNOHANG keeps the kernel's own answer, while an
                // unclassified wait without it keeps the refusal below
                // until an in-guest mechanism is designed.
                false
            } else {
                match host_descriptor(guest.tid(), call.pid()) {
                    Err(HostDescriptorError::Closed) => {
                        return Err(waitid_error(&mut guest.memory(), call, Errno::EBADF));
                    }
                    Err(HostDescriptorError::Unreadable) => {
                        host_retention = Some(HostPidfdRetention::Unknown);
                        false
                    }
                    Ok(descriptor) => {
                        let nonblocking = descriptor.flags() & libc::O_NONBLOCK != 0;
                        // Only a blocking wait needs an identity, and only
                        // where the stronger gate holds. A nonblocking one
                        // keeps the kernel's one-shot answer on the number,
                        // in a nested namespace or after a chroot too,
                        // because the flags don't interpret any pid.
                        if !nonblocking
                            && host_pidfd_identity_is_proven(
                                guest.config().backend,
                                guest.thread_state().physical_tid,
                                guest.thread_state().nested_pid_namespace,
                                guest
                                    .thread_state()
                                    .changed_root
                                    .load(std::sync::atomic::Ordering::SeqCst),
                                guest.config().sequentialize_threads,
                            )
                        {
                            let retention = retain_host_pidfd(guest, call.pid(), descriptor).await;
                            if let HostPidfdRetention::Retained(target, incarnation) = retention {
                                retained_pidfd = Some((target, incarnation));
                            }
                            host_retention = Some(retention);
                        }
                        nonblocking
                    }
                }
            }
        } else {
            false
        };
        let retained_pidfd_target = retained_pidfd.map(|(target, _)| target);
        if call.which() == libc::P_PIDFD as i32
            && retained_pidfd_target.is_none()
            && call.options() & libc::WNOHANG == 0
            && !pidfd_nonblocking
        {
            // Polling a numeric pidfd cannot preserve Linux's held file
            // reference if another thread closes and reuses the descriptor,
            // so a blocking wait that retained no process does not poll.
            // Each errno has the reason `HostPidfdRetention` names. A file
            // that is not a pidfd and a pidfd with no task behind it get
            // Linux's own EBADF and ECHILD, and so does a thread pidfd,
            // since no thread is a waitable child. Only a stable pidfd
            // for a process Detcore never knew is genuinely unsupported,
            // and the guest gets EOPNOTSUPP under the narrow
            // rule-6 exception in docs/ARCHITECTURE.md: Go's os/exec is
            // why, since a guest with a wait4 fallback needs an answer to
            // fall back from. Disagreement, unreadable evidence, and every
            // run the gate excludes keep the typed refusal.
            let proven = host_retention.and_then(host_pidfd_errno);
            if let Some(errno) = proven {
                return Err(waitid_error(&mut guest.memory(), call, errno));
            }
            return match self
                .refuse_waitid(
                    guest,
                    "waitid cannot retain a blocking descriptor it cannot classify",
                )
                .await
            {
                Err(Error::Errno(errno)) => Err(waitid_error(&mut guest.memory(), call, errno)),
                other => other,
            };
        }
        let mut consumed = None;

        // Unlike wait4, waitid returns zero both when it reports a child event and
        // when WNOHANG finds nothing. Polling must inspect si_pid to distinguish
        // those cases.
        // Terminal children can be selected by exact pid, by group or
        // across all children. Stops and continuations still use kernel polls.
        let terminal_spec = if terminal_events_only {
            let selector = match call.which() {
                which if which == libc::P_PID as i32 => Some(ChildWaitSelector::Exact(named_child)),
                // A retained pidfd names one exact child, as `P_PID` on its
                // process does; the scheduler parks and wakes on it alike.
                which if which == libc::P_PIDFD as i32 => {
                    retained_pidfd_target.map(ChildWaitSelector::Exact)
                }
                which if which == libc::P_ALL as i32 => Some(ChildWaitSelector::Any),
                which if which == libc::P_PGID as i32 => {
                    let group = if call.pid() == 0 {
                        process_group(guest, guest.thread_state().detpid.expect("detpid unset"))
                            .await
                    } else {
                        Some(DetPid::from_raw(call.pid()))
                    };
                    group.map(ChildWaitSelector::ProcessGroup)
                }
                _ => None,
            };
            selector.map(|selector| terminal_child_wait_spec(selector, dettid, call.options()))
        } else {
            None
        };
        let complete_lineage = guest.config().backend.tracks_process_children;
        let managed_terminal_spec = if let Some(spec) = terminal_spec {
            let ChildWaitSnapshot { has_child, .. } = ready_child_wait(guest, spec).await;
            (has_child || complete_lineage).then_some(spec)
        } else {
            None
        };

        if call.options() & libc::WNOHANG != 0 || pidfd_nonblocking {
            if !pidfd_nonblocking {
                resource_request(guest, rsrc).await;
            }
            let mut stack = guest.stack().await;
            if !waitid_fits(&stack, false) {
                drop(stack);
                return self.refuse_waitid(guest, WAITID_SCRATCH).await;
            }
            let info = stack.reserve::<GuestSiginfo>();
            let Ok(_guard) = stack.commit() else {
                return self.refuse_waitid(guest, WAITID_SCRATCH).await;
            };
            info!(
                "[dtid {}] Executing non-blocking waitid in one shot.",
                dettid
            );
            'select_child: loop {
                // After the hand-off above, or a stale child below: the
                // scheduler is asked about the retained pidfd's process by
                // number next.
                check_retained_pidfd(guest, retained_pidfd, call).await?;
                let selected = if let Some(spec) = terminal_spec {
                    let ChildWaitSnapshot {
                        ready, has_child, ..
                    } = ready_child_wait(guest, spec).await;
                    if ready.is_none() && has_child {
                        // A nonsequential physical wait can already have reported
                        // a child in WNOWAIT while this snapshot still says live.
                        // A null consuming poll would silently report success.
                        if !guest.config().sequentialize_threads
                            && !guest.config().backend.emulates_child_waits
                            && call.info().is_none()
                            && call.options() & (libc::WNOHANG | libc::WNOWAIT) == libc::WNOHANG
                        {
                            return self.refuse_waitid(guest, WAITID_UNORDERED_POLL).await;
                        }
                        if pidfd_nonblocking {
                            // An O_NONBLOCK pidfd whose wait did not ask for
                            // WNOHANG answers EAGAIN, not the WNOHANG zero
                            // (kernel_waitid, kernel/exit.c).
                            return Err(waitid_error(&mut guest.memory(), call, Errno::EAGAIN));
                        }
                        copy_waitid_info(&mut guest.memory(), call, &GuestSiginfo::zeroed())?;
                        return Ok(0);
                    }
                    if ready.is_none() && complete_lineage {
                        return Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD));
                    }
                    ready
                } else {
                    None
                };
                if let Some(child) = selected {
                    let _ = await_exact_child_physical_exit(guest, child).await;
                    // That wait can hand off; the child's pid lookup and its
                    // wait name the number next.
                    check_retained_pidfd(guest, retained_pidfd, call).await?;
                }
                let effective_call = match (selected, retained_pidfd_target) {
                    // A ready child's wait is `WNOHANG` too. The one-shot path
                    // runs only with `WNOHANG` or for an `O_NONBLOCK` pidfd,
                    // and the kernel takes a pidfd's `O_NONBLOCK` only through
                    // the descriptor, not through this `P_PID` rewrite. Without
                    // it the kernel could block in the call, inside the turn,
                    // until the child's physical exit, which can lag its
                    // logical exit (a SIGKILL retired at the kill turn on
                    // ptrace). A child not yet waitable answers 0, which yields
                    // and retries below.
                    (Some(child), _) => call
                        .with_which(libc::P_PID as i32)
                        .with_pid(
                            self.guest_visible_pid(guest, reverie::syscalls::Sysno::waitid, child)
                                .await?,
                        )
                        .with_options(call.options() | libc::WNOHANG),
                    // A retained pidfd's probe names its process by its pid,
                    // never by the guest's descriptor number, which another
                    // thread may have closed and reused during the resource
                    // request above. It is `WNOHANG` even for an
                    // `O_NONBLOCK` pidfd whose wait did not ask for it: the
                    // kernel would block in it otherwise, as only a wait
                    // through the descriptor takes its `O_NONBLOCK`. Its
                    // no-event answer becomes EAGAIN below.
                    (None, Some(target)) => call
                        .with_which(libc::P_PID as i32)
                        .with_pid(
                            self.guest_visible_pid(guest, reverie::syscalls::Sysno::waitid, target)
                                .await?,
                        )
                        .with_options(call.options() | libc::WNOHANG),
                    (None, None) => call,
                };
                let effective_call = waitid_probe(effective_call, info);
                loop {
                    GuestSiginfo::write_zeroed(&mut guest.memory(), info)?;
                    let value = match guest.inject_with_retry(effective_call).await {
                        Ok(value) => value,
                        Err(Errno::ECHILD) if selected.is_some() => {
                            let child = selected.expect("selected child checked above");
                            let _ = consume_child_wait(guest, child).await;
                            if terminal_spec.is_some_and(child_wait_can_retry_after_stale) {
                                continue 'select_child;
                            }
                            return Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD));
                        }
                        // The probe ran into scratch, so Linux's answer
                        // still owes the guest its own zeroed fields.
                        // `inject_with_retry` has already rerun a probe a
                        // signal stopped before it ran.
                        Err(errno) => {
                            return Err(waitid_error(&mut guest.memory(), call, errno));
                        }
                    };
                    let info_value = GuestSiginfo::read(&guest.memory(), info)?;
                    let child_pid = info_value.pid();
                    if child_pid == 0 && selected.is_some() {
                        yield_once().await;
                        // A hand-off; the child's wait is injected again next.
                        check_retained_pidfd(guest, retained_pidfd, call).await?;
                        continue;
                    }
                    if child_pid == 0 && pidfd_nonblocking {
                        // An O_NONBLOCK pidfd whose wait did not ask for
                        // WNOHANG answers EAGAIN, not the WNOHANG zero, with
                        // the info zeroed (kernel_waitid, kernel/exit.c).
                        return Err(waitid_error(&mut guest.memory(), call, Errno::EAGAIN));
                    }
                    let child = self
                        .task_of_guest_pid(guest, reverie::syscalls::Sysno::waitid, child_pid)
                        .await?;
                    let result =
                        finish_waitid_result(guest, call, value, info_value, child, &mut consumed);
                    if let Some(child) = consumed {
                        let _ = consume_child_wait(guest, child).await;
                    }
                    return result;
                }
            }
        }

        {
            // A signal can arrive after the scheduler wakes this logical wait but
            // before the zero-timeout kernel probe that resolves Linux's
            // child-ready-versus-interrupt precedence. The ptrace backend blocks
            // ordinary signals across that probe, then restores the guest's exact
            // mask before returning. DBT reads the mask without replacing it because
            // DynamoRIO already delays application delivery while this callback runs.
            // The tracer's private preemption signal must remain unblocked.
            let blocked_mask = blocked_signal_mask();
            let mut stack = guest.stack().await;
            if !waitid_fits(&stack, true) {
                drop(stack);
                return self.refuse_waitid(guest, WAITID_SCRATCH).await;
            }
            let blocked_mask_addr = stack.push(blocked_mask);
            let old_mask_addr = stack.reserve::<KernelSigset>();
            let action_addr = stack.reserve::<KernelSigaction>();
            let info = stack.reserve::<GuestSiginfo>();
            // The whole frame, whichever way this backend's scratch grows.
            // Its contents are the wait's own until the result is decided,
            // and the mask restore then picks a slot the guest's outputs
            // do not cover.
            let scratch = scratch_range(&[
                (blocked_mask_addr.as_raw(), size_of::<KernelSigset>()),
                (old_mask_addr.as_raw(), size_of::<KernelSigset>()),
                (action_addr.as_raw(), size_of::<KernelSigaction>()),
                (info.as_raw(), size_of::<GuestSiginfo>()),
            ]);
            let Some(scratch) =
                scratch_with_restore_slot(&mut stack, scratch, &waitid_output_spans(call))
            else {
                drop(stack);
                return self.refuse_waitid(guest, WAITID_SCRATCH).await;
            };
            let Ok(_mask_guard) = stack.commit() else {
                return self.refuse_waitid(guest, WAITID_SCRATCH).await;
            };
            let guest_signal_mask =
                block_signals_for_disposition(guest, blocked_mask_addr, old_mask_addr).await?;
            let inspect_signal_action = guest
                .config()
                .backend
                .requires_thread_directed_process_signals;

            // A retained pidfd's kernel probe names its process directly,
            // never the guest's descriptor number, which another thread may
            // close and reuse while this wait polls for a non-terminal
            // (stopped/continued) state the scheduler does not yet model.
            // Its pid is resolved only when the probe is first reached,
            // below: where the scheduler tracks every child, a target that is
            // not the caller's child leaves through the managed wait's ECHILD
            // before that, and a target the caller's namespace cannot name
            // breaks out of the loop, so the guest's signal mask is restored
            // on every path.
            let probe = waitid_probe(call, info);
            let mut poll_call = probe.with_options(call.options() | libc::WNOHANG);
            let mut unresolved_poll_target = retained_pidfd_target;
            let mut pending_signal = None;
            let result: Result<i64, Error> = loop {
                // Match the polling protocol used by wait4: the first request with
                // poll_attempt zero establishes an ordinary runnable turn, while later
                // nonzero attempts receive the scheduler's poller backoff. Omitting the
                // first request starts directly as a poller and can keep the run queue
                // nonempty forever, preventing logical time from reaching a pending
                // signal's deadline.
                //
                // Do not return on Signaled yet. Linux lets an already-waitable child
                // status win over an interrupt, so the zero-timeout kernel probe below
                // remains authoritative when readiness and a signal coincide.
                let managed_spec = managed_terminal_spec;
                // The park below is a hand-off, and the managed one waits on
                // the retained pidfd's process by number: check that process
                // before parking and again on waking.
                if let Err(error) = check_retained_pidfd(guest, retained_pidfd, call).await {
                    break Err(error);
                }
                // Both ways of parking inside waitid -- the scheduler-managed child
                // wait and the legacy kernel-polling loop -- can now be resumed with
                // the signals that woke the thread, so both consult the guest mask.
                let status = if let Some(spec) = managed_spec {
                    wait_for_child_lifecycle(guest, spec).await
                } else {
                    resource_request(guest, rsrc.clone()).await
                };
                if let Err(error) = check_retained_pidfd(guest, retained_pidfd, call).await {
                    break Err(error);
                }
                if pending_signal.is_none() {
                    // A failure here breaks like every other one, so the
                    // guest's mask is restored below rather than left as
                    // Detcore's private one.
                    pending_signal = match wait_signal_disposition(
                        guest,
                        status,
                        &guest_signal_mask,
                        action_addr,
                        inspect_signal_action,
                    )
                    .await
                    {
                        Ok(disposition) => disposition,
                        Err(error) => break Err(error),
                    };
                }
                let ChildWaitSnapshot {
                    ready, has_child, ..
                } = if let Some(spec) = managed_spec {
                    ready_child_wait(guest, spec).await
                } else {
                    ChildWaitSnapshot {
                        ready: None,
                        has_child: true,
                        has_live_child: true,
                    }
                };
                if let Some(child) = ready {
                    let _ = await_exact_child_physical_exit(guest, child).await;
                    // Through a retained pidfd, the ready child is its
                    // process, readied by number, and that wait can hand
                    // off; the child's pid lookup and its wait come next.
                    if let Err(error) = check_retained_pidfd(guest, retained_pidfd, call).await {
                        break Err(error);
                    }
                    if let Err(error) = GuestSiginfo::write_zeroed(&mut guest.memory(), info) {
                        break Err(error.into());
                    }
                    let pid = match self
                        .guest_visible_pid(guest, reverie::syscalls::Sysno::waitid, child)
                        .await
                    {
                        Ok(pid) => pid,
                        Err(error) => break Err(error),
                    };
                    let exact_call = probe.with_which(libc::P_PID as i32).with_pid(pid);
                    match guest.inject_with_retry(exact_call).await {
                        Ok(value) => {
                            let info_value = match GuestSiginfo::read(&guest.memory(), info) {
                                Ok(value) => value,
                                Err(error) => break Err(error.into()),
                            };
                            let reported = match self
                                .task_of_guest_pid(
                                    guest,
                                    reverie::syscalls::Sysno::waitid,
                                    info_value.pid(),
                                )
                                .await
                            {
                                Ok(task) => task,
                                Err(error) => break Err(error),
                            };
                            break finish_waitid_result(
                                guest,
                                call,
                                value,
                                info_value,
                                reported,
                                &mut consumed,
                            );
                        }
                        Err(Errno::ECHILD) => {
                            let _ = consume_child_wait(guest, child).await;
                            if managed_spec.is_some_and(child_wait_can_retry_after_stale) {
                                // `managed_spec` is the managed terminal
                                // spec, so ECHILD follows `has_child` here
                                // too, as it does in `emulated_waitid`'s
                                // terminal decision.
                                let ChildWaitSnapshot {
                                    ready: next_ready,
                                    has_child: still_has_child,
                                    ..
                                } = ready_child_wait(guest, managed_spec.expect("managed spec"))
                                    .await;
                                if !still_has_child {
                                    break Err(waitid_error(
                                        &mut guest.memory(),
                                        call,
                                        Errno::ECHILD,
                                    ));
                                }
                                if stale_any_wait_must_interrupt(
                                    pending_signal.is_some(),
                                    next_ready,
                                    still_has_child,
                                ) {
                                    break interrupted_waitid_result(
                                        guest,
                                        call,
                                        pending_signal.expect("signal checked above"),
                                    )
                                    .await;
                                }
                                continue;
                            }
                            break Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD));
                        }
                        Err(errno) => {
                            break Err(waitid_error(&mut guest.memory(), call, errno));
                        }
                    }
                }
                if managed_spec.is_some() && !has_child {
                    break Err(waitid_error(&mut guest.memory(), call, Errno::ECHILD));
                }
                // Through a retained pidfd, every poll names its process by
                // number: the pid lookup below and the probe.
                if let Err(error) = check_retained_pidfd(guest, retained_pidfd, call).await {
                    break Err(error);
                }
                if let Some(target) = unresolved_poll_target.take() {
                    match self
                        .guest_visible_pid(guest, reverie::syscalls::Sysno::waitid, target)
                        .await
                    {
                        Ok(pid) => {
                            poll_call = poll_call.with_which(libc::P_PID as i32).with_pid(pid);
                        }
                        Err(error) => break Err(error),
                    }
                }

                if let Err(error) = GuestSiginfo::write_zeroed(&mut guest.memory(), info) {
                    break Err(error.into());
                }
                // The probe is WNOHANG, so the kernel cannot interrupt
                // it: an ERESTARTSYS here can only mean a signal stopped
                // the injection before the probe ran, which shows nothing
                // about whether a child was ready. Rerunning it, as the
                // other probes do, is what resolves child-ready against
                // the pending signal; the unexecuted probe authorizes
                // neither an interruption nor a copyout.
                let result = guest.inject_with_retry(poll_call).await;
                match result {
                    Ok(value) => {
                        let info_value = match GuestSiginfo::read(&guest.memory(), info) {
                            Ok(value) => value,
                            Err(error) => break Err(error.into()),
                        };
                        // waitid writes the SIGCHLD variant of siginfo_t. A zeroed
                        // structure is used only for the no-event WNOHANG result.
                        let child_pid = info_value.pid();
                        match exact_wait_poll_decision(
                            child_pid != 0,
                            pending_signal.is_some(),
                            None,
                        ) {
                            ExactWaitPollDecision::ChildReady => {
                                let reported = match self
                                    .task_of_guest_pid(
                                        guest,
                                        reverie::syscalls::Sysno::waitid,
                                        child_pid,
                                    )
                                    .await
                                {
                                    Ok(task) => task,
                                    Err(error) => break Err(error),
                                };
                                break finish_waitid_result(
                                    guest,
                                    call,
                                    value,
                                    info_value,
                                    reported,
                                    &mut consumed,
                                );
                            }
                            ExactWaitPollDecision::Interrupted => {
                                break interrupted_waitid_result(
                                    guest,
                                    call,
                                    pending_signal.expect("signal checked above"),
                                )
                                .await;
                            }
                            ExactWaitPollDecision::Retry => {}
                            ExactWaitPollDecision::AwaitPhysicalExit
                            | ExactWaitPollDecision::ReapAfterLogicalExit => unreachable!(),
                        }
                        if managed_spec.is_some() {
                            if !has_child {
                                break Ok(value);
                            }
                            continue;
                        }
                        rsrc.poll_attempt += 1;
                        trace!(
                            "Retry #{} for waitid because no child state is ready",
                            rsrc.poll_attempt
                        );
                        record_retry_event(guest, poll_call).await;
                    }
                    Err(errno) => {
                        break Err(waitid_error(&mut guest.memory(), call, errno));
                    }
                }
            };

            restore_signals_after_disposition(
                guest,
                guest_signal_mask,
                scratch,
                &waitid_output_spans(call),
            )
            .await?;
            if let Some(child) = consumed {
                let _ = consume_child_wait(guest, child).await;
            }
            result
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#546)
    /// Accept valid affinity masks without changing the host scheduler.
    /// Under `--virtual-cpus` the mask is checked and kept as Linux does
    /// (`virtual_sched_setaffinity`); Hermit's historical single CPU accepts
    /// any readable mask and stays CPU 0.
    pub async fn handle_sched_setaffinity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedSetaffinity,
    ) -> Result<i64, Error> {
        if let Some(cpus) = self.cfg.virtual_cpus {
            return self
                .virtual_sched_setaffinity(guest, call, cpus.get())
                .await;
        }
        let size_bytes = call.len() as usize;
        if size_bytes == 0 {
            return Err(Errno::EINVAL.into());
        }

        let mask = call.mask().ok_or(Errno::EFAULT)?;
        let mask: Addr<u8> = mask.cast();
        let mut requested = [0u8; VIRTUAL_CPUSET_BYTES];
        let bytes_to_read = size_bytes.min(VIRTUAL_CPUSET_BYTES);
        guest
            .memory()
            .read_exact(mask, &mut requested[..bytes_to_read])?;
        info!(
            "Suppressing sched_setaffinity mask {:?}; affinity remains virtual CPU 0",
            requested
        );
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#546)
    /// Report that we are on cpu 0, irrespective of what physical CPU we are on.
    ///
    /// Linux's `sched_getaffinity` accepts any length whose bits cover
    /// `nr_cpu_ids` (one, for Hermit's single virtual CPU) and that is a
    /// multiple of `sizeof(long)`, copies `min(len, cpumask_size())` bytes and
    /// returns that count. Detcore's mask is `VIRTUAL_CPUSET_BYTES` long
    /// (`kernel_max` 127), so an 8-byte set, which `CPU_ALLOC` gives for the
    /// one CPU that `sysconf(_SC_NPROCESSORS_CONF)` reports, receives its
    /// first 8 bytes (<https://github.com/rrnewton/hermit/issues/4160>).
    /// Under `--virtual-cpus` it is the named task's mask over the machine's
    /// CPUs (`virtual_sched_getaffinity`).
    pub async fn handle_sched_getaffinity<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedGetaffinity,
    ) -> Result<i64, Error> {
        if let Some(cpus) = self.cfg.virtual_cpus {
            return self
                .virtual_sched_getaffinity(guest, call, cpus.get())
                .await;
        }
        let size_bytes: usize = call.len() as usize;
        if size_bytes == 0 || !size_bytes.is_multiple_of(std::mem::size_of::<libc::c_ulong>()) {
            return Err(Errno::EINVAL.into());
        }
        let copied = size_bytes.min(VIRTUAL_CPUSET_BYTES);

        // N.B. we can't use an opaque, type-safe representation such as
        // nix::sched::CpuSet currently.  The problem is that the
        // SchedGetAffinity syscall treats this field as a u64.
        let mut cpu_set = [0u8; VIRTUAL_CPUSET_BYTES];
        cpu_set[0] = 1;

        info!(
            "Suppressing sched_getaffinity and returning {}-byte virtualized result, {:?}",
            copied,
            &cpu_set[..copied]
        );
        if let Some(mask) = call.mask() {
            let mask: AddrMut<u8> = mask.cast();
            guest.memory().write_exact(mask, &cpu_set[..copied])?;
            // From the man page:
            // > On success, the raw sched_getaffinity() system call returns the size (in bytes) of
            // > the cpumask_t data type that is used internally by the kernel to represent the CPU
            // > set bit mask.
            // Linux returns the bytes it copied, the smaller of that size and the caller's.
            Ok(copied as i64)
        } else {
            Err(Error::Errno(Errno::EFAULT))
        }
    }

    /// sched_getparam under Hermit. Detcore replaces the Linux scheduler with its
    /// own deterministic one, so a thread's Linux scheduling parameters are
    /// inert. Report a fixed SCHED_OTHER priority of 0. The value is emulated
    /// (never injected), so it is identical across --verify runs and
    /// record/replay.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#720)
    pub async fn handle_sched_getparam<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedGetparam,
    ) -> Result<i64, Error> {
        if let Some(param) = call.param() {
            write_sched_getparam(&mut guest.memory(), param)?;
        }
        Ok(0)
    }

    /// sched_rr_get_interval under Hermit. The round-robin quantum is a property
    /// of the Linux scheduler, which Detcore does not use, so report a fixed zero
    /// interval. Being a constant, it is deterministic across --verify and
    /// record/replay.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#720)
    pub async fn handle_sched_rr_get_interval<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedRrGetInterval,
    ) -> Result<i64, Error> {
        if let Some(tp) = call.tp() {
            let t = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            guest.memory().write_value(tp, &t)?;
        }
        Ok(0)
    }

    /// sched_getattr under Hermit. Detcore replaces the Linux scheduler with its
    /// own deterministic one, so a thread's Linux scheduling attributes are inert.
    /// Report a fixed SCHED_OTHER policy with zeroed nice/priority/flags. The
    /// value is emulated (never injected), so it is identical across --verify runs
    /// and record/replay. Re-enables `chrt` under --strict.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#791)
    pub async fn handle_sched_getattr<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedGetattr,
    ) -> Result<i64, Error> {
        // `flags` is reserved and must be zero; the kernel rejects anything else.
        if call.flags() != 0 {
            return Err(Errno::EINVAL.into());
        }
        // The caller must provide room for at least the base sched_attr (VER0).
        let attr_size = std::mem::size_of::<libc::sched_attr>();
        if (call.size() as usize) < attr_size {
            return Err(Errno::EINVAL.into());
        }
        let attr = call.attr().ok_or(Errno::EINVAL)?;
        // SAFETY: sched_attr is a plain-old-data struct; an all-zero bit pattern is
        // a valid SCHED_OTHER descriptor (nice/priority/flags/runtime/... all 0).
        let mut sa: libc::sched_attr = unsafe { std::mem::zeroed() };
        sa.size = attr_size as u32;
        sa.sched_policy = libc::SCHED_OTHER as u32;
        // SAFETY: reinterpret the POD struct as its raw bytes to copy it into the
        // guest's buffer.
        let bytes = unsafe {
            std::slice::from_raw_parts(&sa as *const libc::sched_attr as *const u8, attr_size)
        };
        let dst: AddrMut<u8> = attr.cast();
        guest.memory().write_exact(dst, bytes)?;
        info!(
            "Emulating sched_getattr(pid={}): fixed SCHED_OTHER, nice 0, priority 0",
            call.pid()
        );
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-841): Review virtual sched_setattr no-op policy.
    /// Linux scheduler attributes cannot affect Detcore's replacement
    /// scheduler, so a *well-formed* request is accepted as a deterministic
    /// no-op, matching the existing sched_setscheduler and sched_setparam
    /// policy.
    ///
    /// Suppressing the effect is not the same as accepting arguments Linux
    /// refuses, nor as refusing arguments Linux accepts. Both directions are
    /// guest-visible: a probe that expects EINVAL and sees success takes the
    /// wrong branch, and so does one that expects success and sees E2BIG.
    ///
    /// The order below is the kernel's, and it is guest-visible when two
    /// arguments are wrong at once, because the kernel returns the *first*
    /// applicable error. `sched_setattr()` screens `uattr`, `pid` and `flags`
    /// together; `sched_copy_attr()` then handles the size, the trailing bytes
    /// and the util-clamp size rule; the signed-policy test follows; the target
    /// pid is resolved *there*, in the middle; and only then does
    /// `__sched_setscheduler()` judge the policy, the flags, the priority and
    /// the deadline parameters. Putting any of that last group before the pid
    /// lookup makes a request against a nonexistent pid report EINVAL where
    /// Linux reports ESRCH.
    ///
    /// # Determinism
    ///
    /// Every check is a pure function of the guest's own arguments. The one
    /// piece of state consulted is the pid lookup, which asks the scheduler's
    /// own task table via `thread_is_live` -- Detcore state, replayed
    /// identically -- rather than the host's process table, which would leak
    /// unrelated host processes into a guest-visible answer.
    ///
    /// Specifically NOT `tool_global::resolve_kill_targets`, which
    /// models `kill(2)` and so recognises only thread-group leaders; asking it
    /// this question reports ESRCH for a live non-leader thread.
    ///
    /// # Deliberately not emulated
    ///
    /// Three behaviours are excluded, under one rule: **an answer that depends
    /// on the host's kernel configuration or the caller's privileges is not
    /// reproduced, because a deterministic sandbox must not vary with the
    /// machine underneath it.** Each was measured natively and would differ on
    /// a differently-built or differently-privileged host:
    ///
    /// * EPERM for a real-time priority, a SCHED_DEADLINE admission, or a
    ///   negative nice, which depends on `CAP_SYS_NICE` and `RLIMIT_RTPRIO`.
    /// * EOPNOTSUPP for util-clamp on a VER1 buffer, which depends on
    ///   `CONFIG_UCLAMP_TASK`.
    /// * The `sysctl_sched_dl_period_{min,max}` bound on SCHED_DEADLINE
    ///   periods, which is runtime-tunable.
    ///
    /// In all three Hermit accepts the request as the same no-op as any other
    /// well-formed one. The same rule is why SCHED_EXT (policy 7) is accepted
    /// unconditionally even though `valid_policy()` admits it only with
    /// `CONFIG_SCHED_CLASS_EXT`: picking one answer keeps the sandbox stable
    /// across hosts, and accepting is the choice consistent with suppressing
    /// the effect rather than refusing the request.
    ///
    /// The bracketed regression test in `hermit-cli/tests/sched_setattr_abi.rs`
    /// compares Hermit against the running kernel case by case, and therefore
    /// deliberately omits exactly these cases -- including them would make its
    /// verdict depend on the host it runs on.
    pub async fn handle_sched_setattr<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::SchedSetattr,
    ) -> Result<i64, Error> {
        // `if (!uattr || pid < 0 || flags)` -- one clause in the kernel, so all
        // three are EINVAL and none of them is ordered against the others. A
        // null pointer is EINVAL rather than EFAULT because it is refused
        // before any access is attempted.
        if call.flags() != 0 || call.pid() < 0 {
            return Err(Errno::EINVAL.into());
        }
        let attr = call.attr().ok_or(Errno::EINVAL)?;

        // `get_user(size, &uattr->size)` -- the declared size is read before
        // anything else, and a fault here is EFAULT with no store back.
        // `AddrMut` is not `Copy` and `cast` consumes it, so each access below
        // re-derives the address from the syscall argument.
        // A fault reading guest memory is EFAULT for this syscall. The
        // backend's memory layer reports a failed peek as EIO, which is not an
        // errno `sched_setattr` can return, so it is mapped here; measured
        // native, an unmapped `uattr` gives EFAULT.
        let declared: u32 = guest
            .memory()
            .read_value(attr.cast())
            .map_err(|_| Errno::EFAULT)?;

        // Both E2BIG exits below run the kernel's `err_size` path, which stores
        // the kernel's own struct size into `uattr->size` before returning. A
        // guest that reads the field back learns the size it should have sent,
        // which is the entire point of the store; the kernel ignores whether it
        // succeeds, and so do we.
        fn refuse_too_big<S: MemoryAccess>(mut memory: S, attr: AddrMut<libc::c_void>) -> Error {
            let _ = memory.write_value(attr.cast::<u32>(), &SCHED_ATTR_KERNEL_SIZE);
            Errno::E2BIG.into()
        }

        let size = match sched_attr_effective_size(declared) {
            Ok(size) => size,
            Err(()) => {
                let back = call.attr().ok_or(Errno::EINVAL)?;
                return Err(refuse_too_big(guest.memory(), back));
            }
        };

        // `copy_struct_from_user` with a user size past the kernel's struct:
        // every trailing byte must be zero, or the guest is sending a field
        // this kernel does not know and must not silently drop. A fault while
        // scanning is EFAULT and skips the store back -- only the not-all-zero
        // verdict is E2BIG.
        if size > SCHED_ATTR_KERNEL_SIZE {
            let base: AddrMut<u8> = call.attr().ok_or(Errno::EINVAL)?.cast();
            match scan_tail_is_zeroed(
                &guest.memory(),
                base,
                SCHED_ATTR_KERNEL_SIZE as usize,
                (size - SCHED_ATTR_KERNEL_SIZE) as usize,
            ) {
                TailVerdict::AllZero => {}
                TailVerdict::NotZeroed => {
                    let back = call.attr().ok_or(Errno::EINVAL)?;
                    return Err(refuse_too_big(guest.memory(), back));
                }
                TailVerdict::Faulted => return Err(Errno::EFAULT.into()),
            }
        }

        // Copy the interoperable prefix, zero-filling anything the guest's
        // buffer is too short to carry, exactly as `copy_struct_from_user`
        // does for a short read.
        let copied = std::cmp::min(size, SCHED_ATTR_KERNEL_SIZE) as usize;
        let mut raw = [0u8; SCHED_ATTR_KERNEL_SIZE as usize];
        let base: AddrMut<u8> = call.attr().ok_or(Errno::EINVAL)?.cast();
        guest
            .memory()
            .read_exact(base, &mut raw[..copied])
            .map_err(|_| Errno::EFAULT)?;
        let field32 = |offset: usize| -> u32 {
            u32::from_ne_bytes(raw[offset..offset + 4].try_into().expect("4 bytes"))
        };
        let field64 = |offset: usize| -> u64 {
            u64::from_ne_bytes(raw[offset..offset + 8].try_into().expect("8 bytes"))
        };
        let fields = SchedAttrFields {
            policy: field32(SCHED_ATTR_OFF_POLICY),
            sched_flags: field64(SCHED_ATTR_OFF_FLAGS),
            priority: field32(SCHED_ATTR_OFF_PRIORITY),
            runtime: field64(SCHED_ATTR_OFF_RUNTIME),
            deadline: field64(SCHED_ATTR_OFF_DEADLINE),
            period: field64(SCHED_ATTR_OFF_PERIOD),
        };

        // Everything the kernel decides before it resolves the pid.
        validate_sched_attr_before_lookup(size, &fields)?;

        // `find_process_by_pid()` sits here, between the two groups of checks,
        // and the position is guest-visible: a request that is malformed only
        // in a way judged below reports ESRCH rather than EINVAL when the pid
        // does not exist. pid 0 means the calling thread, which always exists;
        // otherwise ask the scheduler's own task table, so the answer comes
        // from Detcore's state rather than from the host's process table.
        // `find_task_by_vpid` resolves ANY LIVE TASK, not just a thread-group
        // leader. The kill-target resolver is the wrong question here: it
        // models `kill(2)`, whose first act is to refuse anything that is not a
        // leader, so a perfectly live non-leader thread's tid reported ESRCH.
        // A nested caller names the thread by its own namespace's tid
        // (https://github.com/rrnewton/hermit/issues/4155).
        let named = if call.pid() > 0 && guest.thread_state().nested_pid_namespace {
            match crate::tool_global::guest_pid(guest, call.pid()).await {
                GuestPidAnswer::Task { task, .. } => Some(task),
                GuestPidAnswer::NoSuchPid => None,
                GuestPidAnswer::Untranslatable(reason) => {
                    return Err(self
                        .refuse_nested_pid(guest, reverie::syscalls::Sysno::sched_setattr, &reason)
                        .await);
                }
            }
        } else {
            Some(DetTid::from_raw(call.pid()))
        };
        if call.pid() != 0 {
            match named {
                Some(task) if thread_is_live(guest, task).await => {}
                _ => return Err(Errno::ESRCH.into()),
            }
        }

        // And everything `__sched_setscheduler` decides after it.
        validate_sched_attr_after_lookup(&fields)?;

        info!(
            "Suppressing sched_setattr(pid={}, flags={}); Linux scheduler attributes are virtual",
            call.pid(),
            call.flags()
        );
        Ok(0)
    }

    /// ioprio_set under Hermit. Detcore serializes guest threads onto one virtual
    /// CPU, so the block-layer I/O scheduling class and priority cannot change
    /// guest-visible computation. Accept and suppress the request as a
    /// deterministic no-op success, mirroring how sched_setaffinity is handled.
    /// Re-enables `ionice` under --strict.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#791)
    pub async fn handle_ioprio_set<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: syscalls::IoprioSet,
    ) -> Result<i64, Error> {
        info!(
            "Suppressing ioprio_set(which={}, who={}, priority={}); I/O priority is virtual",
            call.which(),
            call.who(),
            call.priority()
        );
        Ok(0)
    }

    /// ioprio_get under Hermit. I/O priority is inert under Detcore's serialized
    /// scheduler, so process queries observe the fixed raw IOPRIO_CLASS_NONE
    /// value while group/user queries observe the effective SCHED_OTHER default
    /// of IOPRIO_CLASS_BE/4, without consulting host block-scheduler state.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-881)
    pub async fn handle_ioprio_get<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: syscalls::IoprioGet,
    ) -> Result<i64, Error> {
        let priority = virtual_ioprio(call.which())?;

        info!(
            "Emulating ioprio_get(which={}, who={}): fixed priority {}",
            call.which(),
            call.who(),
            priority
        );
        Ok(priority)
    }
}

/// Whether the robust list registered at `head` holds an entry or a pending
/// entry, as the first reads of Linux's `exit_robust_list` find it: false for
/// an empty list with no pending entry, whose walk changes nothing, and for a
/// head that cannot be read, whose walk stops before any change.
fn robust_list_holds_an_entry<G, T>(guest: &G, head: usize) -> bool
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let read = |offset: usize| {
        head.checked_add(offset)
            .and_then(Addr::<u64>::from_raw)
            .and_then(|at| guest.memory().read_value::<_, u64>(at).ok())
    };
    match (
        read(robust_list::HEAD_LIST_OFFSET),
        read(robust_list::HEAD_FUTEX_OFFSET_OFFSET),
        read(robust_list::HEAD_LIST_OP_PENDING_OFFSET),
    ) {
        (Some(first), Some(_), Some(pending)) => {
            robust_list::RobustEntry::decode(first).address != head
                || !robust_list::RobustEntry::decode(pending).is_null()
        }
        _ => false,
    }
}

/// Who makes the owner-word transition `handle_futex_death` performs.
enum OwnerWordTransition<'a> {
    /// The backend's native task exit ([`OwnerDeathPath::Kernel`],
    /// [`OwnerDeathPath::Barrier`]): Detcore only reads the words.
    Linux,
    /// Detcore itself, with the guest's atomic compare-and-exchange
    /// ([`OwnerDeathPath::Detcore`]), only ever where Linux would have made
    /// it: at a death, or at an exec that can no longer fail.
    Detcore {
        /// What the guest compare-and-exchange answered when it could not
        /// make an exchange Linux would have made
        /// ([`robust_list::FutexCasOutcome::Unsupported`]).
        unsupported: &'a mut Option<Errno>,
    },
}

/// The one real implementation of [`robust_list::RobustDeathEffects`]: guest
/// memory plus a wake against Detcore's modeled futex waiter pool.
///
/// It exists so the walk itself never mentions `Guest`, and can therefore be
/// unit-tested against fake memory.
struct GuestRobustEffects<'a, G, T> {
    guest: &'a mut G,
    dettid: DetTid,
    staged_wakes: Option<&'a mut Vec<RobustListWake>>,
    /// The words this exit's walks found owned by their dying owner, keyed as
    /// futexes (so two mappings of one shared page are one word), with the
    /// value Linux's walk stores there. Where Linux makes the transition
    /// Detcore does not store it, so a later read of the same word, through
    /// another entry or another owner's list in the same group exit, sees this
    /// value, as it would after Linux's store. Where Detcore stores it
    /// ([`OwnerWordTransition::Detcore`]), memory holds it, and this is not
    /// consulted.
    marked: &'a mut HashMap<FutexID, u32>,
    transition: OwnerWordTransition<'a>,
    tool: PhantomData<T>,
}

impl<G, T> robust_list::RobustDeathEffects for GuestRobustEffects<'_, G, T>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    fn read_u64(&mut self, address: usize) -> Option<u64> {
        let at = Addr::<u64>::from_raw(address)?;
        self.guest.memory().read_value::<_, u64>(at).ok()
    }

    fn read_u32(&mut self, address: usize) -> Option<u32> {
        let at = Addr::<u32>::from_raw(address)?;
        let value = self.guest.memory().read_value::<_, u32>(at).ok()?;
        if matches!(self.transition, OwnerWordTransition::Detcore { .. }) {
            // Detcore's own stores are in memory already.
            return Some(value);
        }
        let futexid = self.guest.thread_state().futex_id(address, false);
        Some(self.marked.get(&futexid).copied().unwrap_or(value))
    }

    fn compare_and_swap(
        &mut self,
        address: usize,
        expected: u32,
        desired: u32,
    ) -> robust_list::FutexCasOutcome {
        use robust_list::FutexCasOutcome;

        if let OwnerWordTransition::Detcore { unsupported } = &mut self.transition {
            // No Linux exit or exec will make this transition, so Detcore makes
            // it, in the dying or exec'ing thread's turn, with the guest's
            // atomic exchange: Linux's `futex_cmpxchg_value_locked`. Never a
            // separate read and write, which a process sharing the mapping
            // outside Hermit's scheduler could interleave.
            let Some(at) = AddrMut::<u32>::from_raw(address) else {
                return FutexCasOutcome::Faulted;
            };
            return match self
                .guest
                .memory()
                .compare_exchange_u32(at, expected, desired)
            {
                Ok(observed) if observed == expected => {
                    // Deliberately DEBUG, not INFO: this line carries a raw
                    // guest address, and INFO is the surface `--verify-strict`
                    // compares.
                    debug!(
                        "[detcore, dtid {}] robust-list owner death: marked futex word {:#x} {:#x} -> {:#x}",
                        self.dettid, address, expected, desired,
                    );
                    FutexCasOutcome::Matched
                }
                Ok(observed) => FutexCasOutcome::Changed(observed),
                // `fault_in_user_writeable()` fails: `return -1`. (A misaligned
                // word, EINVAL, was refused before any access.)
                Err(Errno::EFAULT | Errno::EINVAL) => FutexCasOutcome::Faulted,
                Err(errno) => {
                    **unsupported = Some(errno);
                    FutexCasOutcome::Unsupported
                }
            };
        }

        let Some(read_at) = Addr::<u32>::from_raw(address) else {
            return FutexCasOutcome::Faulted;
        };
        // Detcore never stores the owner word itself. It re-reads the word to
        // decide whether the kernel's retry loop would take another pass, then
        // leaves the replacement to the native task exit, which every
        // [`OwnerDeathPath`] completes before another modeled thread runs.
        let observed = match self.guest.memory().read_value::<_, u32>(read_at) {
            Ok(value) => value,
            Err(_) => return FutexCasOutcome::Faulted,
        };
        let futexid = self.guest.thread_state().futex_id(address, false);
        let observed = self.marked.get(&futexid).copied().unwrap_or(observed);
        if observed != expected {
            return FutexCasOutcome::Changed(observed);
        }
        self.marked.insert(futexid, desired);
        // No other scheduler turn runs until Linux has repeated the owner
        // check and changed the word atomically. Do not perform a separate
        // write here: a process outside Hermit's scheduler can share the
        // mapping and acquire the mutex between this read and that write.
        // Deliberately DEBUG, not INFO: this line carries a raw guest address,
        // and INFO is the surface `--verify-strict` compares.
        debug!(
            "[detcore, dtid {}] robust-list owner death: leaving futex word {:#x} for backend exit cleanup",
            self.dettid, address,
        );
        FutexCasOutcome::Matched
    }

    async fn wake_one(&mut self, address: usize, observed: u32) {
        // glibc always issues robust-mutex futex operations with the shared
        // flag, and so does the kernel's owner-death wake; resolve the same key.
        let futexid = self.guest.thread_state().futex_id(address, false);
        if let Some(wakes) = self.staged_wakes.as_mut() {
            wakes.push(RobustListWake { futex: futexid });
            debug!(
                "[detcore, dtid {}] staged robust-list owner-death wake until physical exit",
                self.dettid,
            );
            return;
        }
        let woken = match futex_action(
            self.guest,
            FutexAction::WakeRequest(1),
            &futexid,
            observed as i32,
            u32::MAX,
        )
        .await
        {
            Some(SchedValue::Value(count)) => count,
            // A FUTEX_LOCK_PI waiter first in the queue stops the wake: Linux's
            // `futex_wake` answers EINVAL, which `handle_futex_death` ignores.
            Some(SchedValue::PiWaiterReached { woken }) => woken,
            // A wake never carries a timeout, and a cancelled RPC wakes nobody.
            Some(SchedValue::TimeOut)
            | Some(SchedValue::Signaled(_))
            | Some(SchedValue::Requeued { .. })
            | Some(SchedValue::PiFutex(_))
            | Some(SchedValue::PiTaken(_))
            | None => 0,
        };
        // Guest-level identities only: dettid, the modeled futex key, and a
        // count. No host pointers and no iteration order leak into this line,
        // which is compared exactly under `--verify-strict`.
        info!(
            "[detcore, dtid {}] robust-list owner death woke {} waiter(s) on futex {:?}",
            self.dettid, woken, futexid,
        );
        let _ = futex_action(
            self.guest,
            FutexAction::WakeFinished(0),
            &futexid,
            observed as i32,
            u32::MAX,
        )
        .await;
    }
}

/// How a thread group's robust-mutex owners die, for
/// `Detcore::read_thread_group_robust_list_wakes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerDeath {
    /// exit_group or a fatal signal: every thread exits with its own TID.
    Exit,
    /// A successful execve: the other threads exit with their own TIDs, and the
    /// caller's list is walked under the TID it holds after `de_thread`.
    Exec,
}

/// `Detcore::robust_owner_death_path` for `cfg`.
///
/// The Barrier path needs three properties of a backend: an exit callback that
/// runs before the native exit, a native exit that runs Linux's own robust
/// walk, and a registered host pidfd for every thread, which the scheduler's
/// exited-thread hold polls. `requires_thread_directed_process_signals` is
/// the flag that makes Detcore refuse a thread without host IDs, so it implies
/// the third; today only DBT sets it, and DBT has the other two.
/// `owner_death_path_is_tied_to_the_backends_that_have_its_properties` fails
/// if another backend starts to set it (Claude review of
/// https://github.com/rrnewton/hermit/pull/4277 at 65138a17, N4).
///
/// The Detcore path is checked last: a backend whose native exit runs Linux's
/// walk, through either of the first two, never gets it, even if it also set
/// `kernel_never_walks_robust_lists`, so a word is never marked twice (the
/// same test pins that too).
fn owner_death_path(cfg: &Config) -> Option<OwnerDeathPath> {
    if !cfg.sequentialize_threads || cfg.debug_futex_mode != BlockingMode::Precise {
        return None;
    }
    if cfg.backend.runs_exit_robust_list {
        Some(OwnerDeathPath::Kernel)
    } else if cfg.backend.requires_thread_directed_process_signals {
        Some(OwnerDeathPath::Barrier)
    } else if cfg.backend.kernel_never_walks_robust_lists {
        Some(OwnerDeathPath::Detcore)
    } else {
        None
    }
}

/// How Detcore orders its modeled owner-death wakes against the owner-word
/// transitions. In the first two, Linux changes each owner word to
/// `FUTEX_OWNER_DIED` in the native exit, and Detcore only reads the words; in
/// the third no native exit walks the list, and Detcore changes them itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerDeathPath {
    /// The backend's exit callback comes after the native exit
    /// (`BackendCapabilities::runs_exit_robust_list`, ptrace). Wakes for a
    /// whole group's death wait for the owners' exit callbacks.
    Kernel,
    /// The backend reports a thread's exit before the native exit runs, and
    /// registers a pidfd for every host thread
    /// (`BackendCapabilities::requires_thread_directed_process_signals`, DBT).
    /// The scheduler then commits no turn until the kernel has ended a thread
    /// that exited by its own grant, or any thread of a group whose exit_group
    /// was granted (`Scheduler::exited_thread_barriers`). An exit_group's
    /// killed threads also hold their native exits until the group's walk is
    /// done (`ThreadState::wait_for_exit_group_robust_walk`), so that walk reads
    /// every word as the guest left it.
    Barrier,
    /// No Linux task exits for a guest thread
    /// (`BackendCapabilities::kernel_never_walks_robust_lists`, KVM), so no
    /// kernel walk ever marks a word. Detcore makes Linux's whole walk itself,
    /// in the dying thread's own turn: each transition with the guest's
    /// atomic compare-and-exchange, and each wake at once, against its
    /// modeled waiter pool, before any other thread can run. An exec walks
    /// once it can no longer fail, at the point the backend reports through
    /// `Tool::handle_exec_commit`, and holds its wakes until the new image's
    /// first callback; an exec that fails walks nothing. An exit_group and a
    /// SIGKILL of the caller's own process are filed first, as on
    /// [`Self::Barrier`], so the threads the grant kills keep their
    /// registrations for its walk; a delivery whose default action ends the
    /// group walks in its own turn and returns without the post-handler hook.
    Detcore,
}

/// How precise and polling futex modes answer a futex command, decided as
/// Linux's `do_futex` (kernel/futex/syscalls.c) decides it, before the futex
/// address is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FutexCommand {
    /// Emulated: FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX_WAKE_BITSET,
    /// FUTEX_REQUEUE, FUTEX_CMP_REQUEUE, FUTEX_WAKE_OP, and the
    /// priority-inheritance lock commands FUTEX_LOCK_PI, FUTEX_LOCK_PI2,
    /// FUTEX_TRYLOCK_PI and FUTEX_UNLOCK_PI (`Detcore::handle_futex_lock_pi`,
    /// `Detcore::handle_futex_unlock_pi`).
    Served,
    /// `-ENOSYS`, exactly as Linux: FUTEX_CLOCK_REALTIME with any command but
    /// FUTEX_WAIT_BITSET, FUTEX_WAIT_REQUEUE_PI or FUTEX_LOCK_PI2; the removed
    /// FUTEX_FD; and any unknown command.
    NoSys,
    /// FUTEX_WAIT_REQUEUE_PI or FUTEX_CMP_REQUEUE_PI, the requeue-PI pair that
    /// moves a condition variable's waiters onto a PI mutex. Detcore does not
    /// emulate it; refused by name (`Detcore::refuse_futex_command`). glibc's
    /// condition variables have not issued it since glibc 2.25: they wait on
    /// their own words and then lock the mutex.
    RequeuePi(&'static str),
}

/// [`FutexCommand`] for a raw `futex_op`.
// AUTONOMOUS-BOT-IMPLEMENTED
pub(crate) fn classify_futex_command(futex_op: i32) -> FutexCommand {
    let cmd = futex_op & libc::FUTEX_CMD_MASK;
    if futex_op & libc::FUTEX_CLOCK_REALTIME != 0
        && !matches!(
            cmd,
            libc::FUTEX_WAIT_BITSET | libc::FUTEX_WAIT_REQUEUE_PI | libc::FUTEX_LOCK_PI2
        )
    {
        return FutexCommand::NoSys;
    }
    match cmd {
        libc::FUTEX_WAIT
        | libc::FUTEX_WAIT_BITSET
        | libc::FUTEX_WAKE
        | libc::FUTEX_WAKE_BITSET
        | libc::FUTEX_REQUEUE
        | libc::FUTEX_CMP_REQUEUE
        | libc::FUTEX_WAKE_OP
        // AUTONOMOUS-BOT-IMPLEMENTED
        | libc::FUTEX_LOCK_PI
        | libc::FUTEX_LOCK_PI2
        | libc::FUTEX_TRYLOCK_PI
        | libc::FUTEX_UNLOCK_PI => FutexCommand::Served,
        libc::FUTEX_WAIT_REQUEUE_PI => FutexCommand::RequeuePi("FUTEX_WAIT_REQUEUE_PI"),
        libc::FUTEX_CMP_REQUEUE_PI => FutexCommand::RequeuePi("FUTEX_CMP_REQUEUE_PI"),
        _ => FutexCommand::NoSys,
    }
}

/// Why `--debug-futex-mode polling` refuses FUTEX_REQUEUE, FUTEX_CMP_REQUEUE,
/// FUTEX_WAKE_OP and the priority-inheritance lock commands.
const POLLING_REFUSAL: &str = "--debug-futex-mode polling does not model futex waiter lists";

/// The name of a priority-inheritance lock command (FUTEX_LOCK_PI,
/// FUTEX_LOCK_PI2, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI), or `None` for any other.
fn pi_lock_command_name(command: i32) -> Option<&'static str> {
    match command {
        libc::FUTEX_LOCK_PI => Some("FUTEX_LOCK_PI"),
        libc::FUTEX_LOCK_PI2 => Some("FUTEX_LOCK_PI2"),
        libc::FUTEX_TRYLOCK_PI => Some("FUTEX_TRYLOCK_PI"),
        libc::FUTEX_UNLOCK_PI => Some("FUTEX_UNLOCK_PI"),
        _ => None,
    }
}

/// Whether the futex word at `address` lies in a file-backed shared mapping,
/// which a process outside Hermit can update concurrently. Detcore changes a
/// word with a separate read and write, which Linux's locked instruction does
/// not, so the commands that change their word refuse such a one.
fn futex_word_is_file_backed<T: RunMode, G: Guest<Detcore<T>>>(guest: &G, address: usize) -> bool {
    matches!(
        guest.thread_state().futex_id(address, false),
        FutexID::Shared {
            object: SharedMemoryObjectId::File { .. } | SharedMemoryObjectId::OpenFile { .. },
            ..
        }
    )
}

/// Write a futex word as a user-mode store does, which is what Linux's
/// `futex_cmpxchg_value_locked` and `futex_atomic_op_inuser` do: exactly four
/// bytes with the guest's own permissions, `-EFAULT` if the word cannot be
/// written.
fn write_futex_word<T: RunMode, G: Guest<Detcore<T>>>(
    guest: &mut G,
    address: usize,
    value: u32,
) -> Result<(), Error> {
    let word = AddrMut::<u32>::from_raw(address).ok_or(Errno::EFAULT)?;
    guest
        .memory()
        .write_value(word, &value)
        .map_err(|_| Error::Errno(Errno::EFAULT))
}

/// Why the priority-inheritance lock commands refuse a caller in a nested PID
/// namespace, whose futex words hold TIDs Detcore does not translate.
const NESTED_PID_NAMESPACE_REFUSAL: &str = "the caller is in a nested PID namespace, whose \
     priority-inheritance futex words hold TIDs Detcore does not translate";

/// Why a command that changes its futex word refuses a word in a file-backed
/// shared mapping (`futex_word_is_file_backed`).
const FILE_BACKED_WORD_REFUSAL: &str = "its word is in a file-backed shared mapping that a process \
     outside Hermit could update concurrently, and Detcore cannot apply the operation atomically";

/// The `val2` of FUTEX_REQUEUE, FUTEX_CMP_REQUEUE and FUTEX_WAKE_OP, which the
/// syscall passes in the timeout argument: `sys_futex` hands
/// `(unsigned long)utime` to `do_futex` as a `u32`, and the commands read it as
/// an `int`.
fn futex_val2(call: &syscalls::Futex) -> u32 {
    call.timeout().map_or(0, Addr::as_raw) as u32
}

/// The raw `uaddr2` argument; NULL is address 0, as Linux keys it.
fn futex_uaddr2(call: &syscalls::Futex) -> usize {
    call.uaddr2().map_or(0, AddrMut::as_raw)
}

/// The raw `uaddr` of a futex call; NULL is a valid private key for the
/// commands that only key their words.
fn futex_uaddr(call: &syscalls::Futex) -> usize {
    call.uaddr().map_or(0, AddrMut::as_raw)
}

/// How a command acquires a futex key: Linux's `enum futex_access`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAccess {
    /// `FUTEX_READ`: the word is only compared or woken.
    Read,
    /// `FUTEX_WRITE`: the word is changed (WAKE_OP's second word).
    Write,
}

/// The highest address `access_ok` accepts for a futex word on this host,
/// `USER_PTR_MAX` (arch/x86/include/asm/uaccess_64.h). It depends on the
/// paging mode the kernel booted with, so it is measured once from the host
/// kernel, which is also the guest's kernel: a private FUTEX_WAKE with count 0
/// keys the word without touching it and fails with EFAULT exactly when
/// `access_ok` refuses it.
pub(crate) fn user_ptr_max() -> usize {
    static MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        let accepted = |address: usize| {
            // SAFETY: a private FUTEX_WAKE with count 0 never accesses `address`.
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    address,
                    libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
                    0,
                    0,
                    0,
                    0,
                )
            };
            ret >= 0
        };
        // Binary search over 4-aligned addresses: 0 is accepted, and an address
        // past the largest user address space never is. The bound stays below
        // any tag bits (arm64's top byte, x86's bits 57 to 62), so the search
        // stays monotone even if Hermit itself ran with tagging enabled.
        let bad_start = if cfg!(target_arch = "aarch64") {
            1usize << 55
        } else {
            1usize << 57
        };
        let (mut ok, mut bad) = (0usize, bad_start);
        while bad - ok > 4 {
            let mid = (ok + (bad - ok) / 2) & !3;
            if accepted(mid) { ok = mid } else { bad = mid }
        }
        ok
    })
}

/// The futex key of a word that a command keys, as Linux's `get_futex_key`
/// (kernel/futex/core.c) admits it, without reading the word:
/// - `-EINVAL` if it is not 4-aligned;
/// - `-EFAULT` if `access_ok` refuses it (`user_ptr_max`);
/// - a private key needs nothing more, so NULL is a valid one;
/// - a shared key needs its backing page, acquired for reading or writing.
///   Which pages the kernel can acquire (a copy-on-write page made read-only, a
///   page past the end of a truncated file, a read-only anonymous page) is not
///   visible in `/proc` metadata, so the kernel is asked with an effect-free
///   probe on the guest's own address (`probe_shared_futex_key`).
async fn futex_key<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    address: usize,
    private: bool,
    access: KeyAccess,
) -> Result<FutexID, Error> {
    if !address.is_multiple_of(std::mem::size_of::<u32>()) {
        return Err(Error::Errno(Errno::EINVAL));
    }
    if address > user_ptr_max() {
        return Err(Error::Errno(Errno::EFAULT));
    }
    if !private {
        probe_shared_futex_key(guest, address, access).await?;
    }
    Ok(guest.thread_state().futex_id(address, private))
}

/// Whether the kernel admits `address` as a shared futex key with `access`,
/// asked with a futex call injected into the guest that runs `get_futex_key`
/// and has no other effect, even on a waiter outside Hermit:
/// - a READ key: a non-private FUTEX_REQUEUE from the word to itself with both
///   counts 0. `futex_requeue` acquires both keys for reading, and its loop
///   then stops before the first waiter (`task_count - nr_wake >= nr_requeue`).
///   A FUTEX_WAKE with count 0 would not do: it still wakes one waiter;
/// - a WRITE key: a non-private FUTEX_WAKE_OP from the word to itself with an
///   unknown operation. `futex_wake_op` acquires the first key for reading and
///   the second for writing, then `futex_atomic_op_inuser` returns -ENOSYS for
///   the unknown operation before it touches the word or wakes anyone.
///
/// Linux's refusal (-EFAULT, or -EINVAL) is returned as is.
async fn probe_shared_futex_key<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    address: usize,
    access: KeyAccess,
) -> Result<(), Error> {
    let probe = shared_futex_key_probe(address, access);
    match run_shared_futex_key_probe(guest, probe, access, |guest, probe| guest.inject(probe)).await
    {
        SharedKeyProbe::Admitted => Ok(()),
        SharedKeyProbe::Refused(errno) => Err(Error::Errno(errno)),
        SharedKeyProbe::Interrupted(errno) => {
            refuse_interrupted_shared_key_probe(guest, address, errno).await
        }
    }
}

/// The effect-free futex call that asks the kernel whether `address` is a
/// shared key with `access` (see `probe_shared_futex_key`).
fn shared_futex_key_probe(address: usize, access: KeyAccess) -> syscalls::Futex {
    let word = AddrMut::<libc::c_int>::from_raw(address);
    match access {
        KeyAccess::Read => syscalls::Futex::new()
            .with_uaddr(word)
            .with_futex_op(libc::FUTEX_REQUEUE)
            .with_val(0)
            .with_uaddr2(word),
        KeyAccess::Write => syscalls::Futex::new()
            .with_uaddr(word)
            .with_futex_op(libc::FUTEX_WAKE_OP)
            .with_val(0)
            .with_uaddr2(word)
            .with_val3((7 << 28) | (1 << 12)),
    }
}

/// The pending answer to one injected shared-key probe.
type KeyProbeAnswer<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<i64, Errno>> + Send + 'a>>;

/// What one injected shared-key probe answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedKeyProbe {
    /// The kernel admitted the key: 0, or ENOSYS for a WRITE key (the unknown
    /// WAKE_OP operation is rejected only after both keys are acquired).
    Admitted,
    /// The kernel refused the key with this errno, which is the guest's.
    Refused(Errno),
    /// A signal stopped the probe's instruction before it ran (Reverie's
    /// `Guest::inject` returns ERESTARTSYS; EINTR is never a key answer either,
    /// since neither probe sleeps). The kernel answered nothing.
    Interrupted(Errno),
}

/// Inject a shared-key `probe` once with `inject` and classify the answer.
///
/// The probe is never injected again: Reverie holds the signal that stopped
/// it in a single slot, and a second interrupted injection would replace that
/// signal, losing one the kernel already dequeued (Codex re-check #4 of
/// https://github.com/rrnewton/hermit/pull/4020). An interruption is returned
/// as such, never as an admission or as the guest's errno.
async fn run_shared_futex_key_probe<C>(
    context: &mut C,
    probe: syscalls::Futex,
    access: KeyAccess,
    inject: for<'a> fn(&'a mut C, syscalls::Futex) -> KeyProbeAnswer<'a>,
) -> SharedKeyProbe {
    match inject(context, probe).await {
        Ok(_) => SharedKeyProbe::Admitted,
        Err(errno @ (Errno::ERESTARTSYS | Errno::EINTR)) => SharedKeyProbe::Interrupted(errno),
        Err(Errno::ENOSYS) if access == KeyAccess::Write => SharedKeyProbe::Admitted,
        Err(errno) => SharedKeyProbe::Refused(errno),
    }
}

/// Stop the run by name because a signal interrupted the shared-key probe for
/// the futex word at `address`.
///
/// The original call has no answer to return: the interruption token is not a
/// Linux result for it, retrying could lose the held signal
/// (`run_shared_futex_key_probe`), and admitting the key unchecked could be a
/// silent wrong answer. The run ends with the policy-refusal status whatever
/// the unsupported-operation policy, since `--allow-unsupported-syscalls` has
/// no errno to offer here either. A signal must arrive at exactly that
/// instruction, which is rare.
async fn refuse_interrupted_shared_key_probe<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    address: usize,
    errno: Errno,
) -> ! {
    {
        use std::io::Write;
        let _ = writeln!(
            crate::util::RetryingStderr,
            "hermit: a signal interrupted Detcore's shared futex key check for word {:#x} in thread {} ({}); \
             refusing the run rather than retrying it, which could lose that signal \
             (https://github.com/rrnewton/hermit/pull/4020)",
            address,
            guest.thread_state().dettid,
            errno,
        );
    }
    crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
        .await
}

/// A futex word's value as a user-mode access reads it, which is what Linux's
/// `futex_get_value_locked`/`get_user` and `futex_atomic_op_inuser` do:
/// `-EFAULT` if the word cannot be read.
///
/// The word is read as exactly four bytes with the guest's own permissions. On
/// x86 a writable page is also readable from user mode, but that read refuses a
/// mapping without `PROT_READ`, so for a writable one the 8-byte-aligned word
/// containing it is read instead. That cannot cross into the next page, unlike a
/// debugger read at the word's own address. A debugger read alone would also
/// ignore `PROT_NONE`.
fn read_futex_word<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    address: usize,
) -> Result<i32, Error> {
    let word = Addr::<u8>::from_raw(address).ok_or(Errno::EFAULT)?;
    let mut bytes = [0u8; 4];
    if guest
        .memory()
        .read_exact_with_user_access(word, &mut bytes)
        .is_ok()
    {
        return Ok(i32::from_ne_bytes(bytes));
    }
    // Only a backend that runs the guest as real host threads has a host
    // `/proc/<pid>/maps` describing the guest; elsewhere (KVM's guest pid is
    // virtual) the user-access read above is the backend's whole answer.
    if !guest.config().backend.host_task_reads_reach_guest_threads
        || !mapping_is_writable(guest.pid().as_raw(), address)
    {
        return Err(Error::Errno(Errno::EFAULT));
    }
    let aligned = address & !(std::mem::size_of::<u64>() - 1);
    let pair: u64 = guest
        .memory()
        .read_value(Addr::<u64>::from_raw(aligned).ok_or(Errno::EFAULT)?)
        .map_err(|_| Error::Errno(Errno::EFAULT))?;
    let offset = address - aligned;
    let pair = pair.to_ne_bytes();
    bytes.copy_from_slice(&pair[offset..offset + 4]);
    Ok(i32::from_ne_bytes(bytes))
}

/// Write only Linux's sched_param word, never an extended target-libc wrapper.
fn write_sched_getparam<M: MemoryAccess>(
    memory: &mut M,
    param: AddrMut<'_, syscalls::linux_abi::SchedParam>,
) -> Result<(), Errno> {
    // Linux's `struct sched_param` is one `int`; write that word, never a
    // libc type, whose size is target-specific.
    memory.write_value(param.cast::<libc::c_int>(), &0)
}

/// Whether the guest mapping containing `address` is writable, from
/// `/proc/<pid>/maps`. False if no mapping contains it or the file cannot be
/// read.
fn mapping_is_writable(pid: i32, address: usize) -> bool {
    mapping_permissions(pid, address).is_some_and(|perms| perms[1] == b'w')
}

/// The `rwxp` permissions of the guest mapping containing `address`, from
/// `/proc/<pid>/maps`, or `None` if no mapping contains it or the file cannot be
/// read.
fn mapping_permissions(pid: i32, address: usize) -> Option<[u8; 4]> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    maps.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(perms)) = (fields.next(), fields.next()) else {
            return None;
        };
        let (start, end) = range.split_once('-')?;
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start, 16),
            usize::from_str_radix(end, 16),
        ) else {
            return None;
        };
        if !(start..end).contains(&address) {
            return None;
        }
        perms.as_bytes().get(..4)?.try_into().ok()
    })
}

/// A `struct timespec` copied from the guest as Linux's `get_timespec64`
/// (`copy_from_user`) copies it: every byte must lie in a mapping user mode can
/// read, which on x86 includes a write-only one, or the copy is EFAULT, with no
/// partial result. On a backend whose guest is real host threads, the guest's
/// host `/proc/<pid>/maps` decides; elsewhere the backend's user-access read. The bytes are then read through the tracer, which is only
/// safe because every page they span was checked first: the tracer's own read
/// would force its way through a PROT_NONE page.
fn read_user_timespec<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    address: usize,
) -> Result<Timespec, Error> {
    let size = std::mem::size_of::<Timespec>();
    let last = address.checked_add(size - 1).ok_or(Errno::EFAULT)?;
    if last > user_ptr_max() {
        return Err(Error::Errno(Errno::EFAULT));
    }
    if !guest.config().backend.host_task_reads_reach_guest_threads {
        // No host `/proc` describes this guest (KVM's guest pid is virtual), so
        // the backend's own user-access read decides, all or nothing.
        let mut bytes = [0u8; std::mem::size_of::<Timespec>()];
        guest
            .memory()
            .read_exact_with_user_access(
                Addr::<u8>::from_raw(address).ok_or(Errno::EFAULT)?,
                &mut bytes,
            )
            .map_err(|_| Error::Errno(Errno::EFAULT))?;
        let field = |at: usize| -> i64 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&bytes[at..at + 8]);
            i64::from_ne_bytes(raw)
        };
        return Ok(Timespec {
            tv_sec: field(0) as libc::time_t,
            tv_nsec: field(8) as libc::c_long,
        });
    }
    // 4096 divides every page size, so probing each 4 KiB step checks every page.
    let page = 4096;
    let pid = guest.pid().as_raw();
    let mut cursor = address & !(page - 1);
    while cursor <= last {
        let probe = cursor.max(address);
        let readable = mapping_permissions(pid, probe)
            .is_some_and(|perms| perms[0] == b'r' || perms[1] == b'w');
        if !readable {
            return Err(Error::Errno(Errno::EFAULT));
        }
        cursor += page;
    }
    // Read the bytes as aligned 8-byte words, which the tracer reads one at a
    // time even from a write-only page; a larger read goes through
    // `process_vm_readv`, which needs the page to be readable.
    let start = address & !7;
    let mut bytes = Vec::with_capacity(last + 1 - start);
    let mut word = start;
    while word <= last {
        let value: u64 = guest
            .memory()
            .read_value(Addr::<u64>::from_raw(word).ok_or(Errno::EFAULT)?)
            .map_err(|_| Error::Errno(Errno::EFAULT))?;
        bytes.extend_from_slice(&value.to_ne_bytes());
        word += 8;
    }
    let field = |at: usize| -> i64 {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&bytes[address - start + at..address - start + at + 8]);
        i64::from_ne_bytes(raw)
    };
    Ok(Timespec {
        tv_sec: field(0) as libc::time_t,
        tv_nsec: field(8) as libc::c_long,
    })
}

// FUTEX_WAKE_OP operations and comparisons (include/uapi/linux/futex.h).
const FUTEX_OP_SET: u32 = 0;
const FUTEX_OP_ADD: u32 = 1;
const FUTEX_OP_OR: u32 = 2;
const FUTEX_OP_ANDN: u32 = 3;
const FUTEX_OP_XOR: u32 = 4;
const FUTEX_OP_OPARG_SHIFT: u32 = 8;
const FUTEX_OP_CMP_EQ: u32 = 0;
const FUTEX_OP_CMP_NE: u32 = 1;
const FUTEX_OP_CMP_LT: u32 = 2;
const FUTEX_OP_CMP_GE: u32 = 3;
const FUTEX_OP_CMP_LE: u32 = 4;
const FUTEX_OP_CMP_GT: u32 = 5;

/// FUTEX_WAKE_OP's encoded operation, decoded as Linux's
/// `futex_atomic_op_inuser` (kernel/futex/waitwake.c) decodes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FutexWakeOp {
    op: u32,
    cmp: u32,
    oparg: i32,
    cmparg: i32,
}

impl FutexWakeOp {
    pub(crate) fn decode(encoded: u32) -> Self {
        let sign_extend_12 = |v: u32| ((v << 20) as i32) >> 20;
        let op = (encoded & 0x7000_0000) >> 28;
        let cmp = (encoded & 0x0f00_0000) >> 24;
        let mut oparg = sign_extend_12((encoded & 0x00ff_f000) >> 12);
        let cmparg = sign_extend_12(encoded & 0x0000_0fff);
        if encoded & (FUTEX_OP_OPARG_SHIFT << 28) != 0 {
            // Linux masks an out-of-range shift (and logs "fix this program").
            if !(0..=31).contains(&oparg) {
                oparg &= 31;
            }
            oparg = 1i32.wrapping_shl(oparg as u32);
        }
        FutexWakeOp {
            op,
            cmp,
            oparg,
            cmparg,
        }
    }

    /// Whether the operation is one x86's `arch_futex_atomic_op_inuser` knows;
    /// it returns `-ENOSYS` for any other before touching the word.
    pub(crate) fn has_known_operation(&self) -> bool {
        self.apply(0).is_some()
    }

    /// The new value of the word, from its old value.
    pub(crate) fn apply(&self, old: i32) -> Option<i32> {
        Some(match self.op {
            FUTEX_OP_SET => self.oparg,
            FUTEX_OP_ADD => old.wrapping_add(self.oparg),
            FUTEX_OP_OR => old | self.oparg,
            FUTEX_OP_ANDN => old & !self.oparg,
            FUTEX_OP_XOR => old ^ self.oparg,
            _ => return None,
        })
    }

    /// Whether to wake on `uaddr2`, from the word's old value; `None` (`-ENOSYS`)
    /// for an unknown comparison.
    pub(crate) fn compare(&self, old: i32) -> Option<bool> {
        Some(match self.cmp {
            FUTEX_OP_CMP_EQ => old == self.cmparg,
            FUTEX_OP_CMP_NE => old != self.cmparg,
            FUTEX_OP_CMP_LT => old < self.cmparg,
            FUTEX_OP_CMP_GE => old >= self.cmparg,
            FUTEX_OP_CMP_LE => old <= self.cmparg,
            FUTEX_OP_CMP_GT => old > self.cmparg,
            _ => return None,
        })
    }
}

/// An exec's checked old cut (attach-around-exec), from m1 at the start of
/// `handle_execveat` to the handoff before the exec, or to the rollback.
struct ExecHandoffCut {
    binding: crate::native_exec::NativeExecCutBinding,
    /// Holds the old descriptor table alive and checked until the capture.
    receipt: crate::native_exec::NativeExecPreparationReceipt,
    /// The parent's CPU accounting, taken aside at the cut.
    parent_process_cpu_time: Option<Arc<Mutex<crate::tool_local::ProcessCpuTime>>>,
}

#[cfg(test)]
mod tests {

    #[test]
    fn retained_pidfd_wait_classifies_descriptors() {
        use super::RetainedPidfdWait;
        use super::retained_pidfd_wait;
        use crate::fd::FdType;
        let target = DetPid::from_raw(42);
        let identity = Some((target, 3));
        assert_eq!(
            retained_pidfd_wait(FdType::Pidfd, identity, 0, false),
            RetainedPidfdWait::Process {
                target,
                incarnation: 3,
                nonblocking: false
            }
        );
        assert_eq!(
            retained_pidfd_wait(FdType::Pidfd, identity, libc::O_NONBLOCK, false),
            RetainedPidfdWait::Process {
                target,
                incarnation: 3,
                nonblocking: true
            }
        );
        assert!(matches!(
            retained_pidfd_wait(FdType::Pidfd, None, 0, false),
            RetainedPidfdWait::Unknown(_)
        ));
        assert!(matches!(
            retained_pidfd_wait(FdType::Pidfd, identity, 0, true),
            RetainedPidfdWait::Unknown(_)
        ));
        assert!(matches!(
            retained_pidfd_wait(FdType::Regular, None, 0, false),
            RetainedPidfdWait::Unknown(_)
        ));
        assert_eq!(
            retained_pidfd_wait(FdType::Regular, None, libc::O_PATH, false),
            RetainedPidfdWait::NotPidfd
        );
    }

    #[test]
    fn host_descriptor_proves_only_what_linux_printed() {
        use super::HostDescriptor;
        use super::parse_host_descriptor;
        // Linux's own text for a blocking clone pidfd, and the same file
        // after its process was reaped (measured against a live kernel).
        let pidfd = "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nino:\t2767673145\nPid:\t9\nNSpid:\t9\n";
        let reaped =
            "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nino:\t2767673145\nPid:\t-1\nNSpid:\t-1\n";
        let flags = libc::O_CLOEXEC | libc::O_RDWR;
        assert_eq!(
            parse_host_descriptor(pidfd, Some(std::ffi::OsStr::new("anon_inode:[pidfd]"))),
            Ok(HostDescriptor::Pidfd {
                target: Some(DetPid::from_raw(9)),
                ino: 2767673145,
                flags,
            })
        );
        assert_eq!(
            parse_host_descriptor(reaped, Some(std::ffi::OsStr::new("anon_inode:[pidfd]"))),
            Ok(HostDescriptor::Pidfd {
                target: None,
                ino: 2767673145,
                flags,
            })
        );
        // The link decides the kind: a regular file whose fdinfo grew a
        // Pid line is still no pidfd, and so is an O_PATH descriptor.
        assert_eq!(
            parse_host_descriptor(pidfd, Some(std::ffi::OsStr::new("/tmp/regular"))),
            Ok(HostDescriptor::NotPidfd { flags })
        );
        let path = "pos:\t0\nflags:\t010000000\nmnt_id:\t5\nino:\t7\n";
        assert_eq!(
            parse_host_descriptor(path, Some(std::ffi::OsStr::new("anon_inode:[pidfd]"))),
            Ok(HostDescriptor::NotPidfd {
                flags: libc::O_PATH
            })
        );
        // Nothing unproven names a process: no link, no Pid or ino line,
        // a pid Linux never prints, and flags that are not octal.
        for fdinfo in [
            "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nino:\t7\n",
            "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nPid:\t9\n",
            "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nino:\t7\nPid:\t0\n",
            "pos:\t0\nflags:\t02000002\nmnt_id:\t5\nino:\t7\nPid:\t-2\n",
        ] {
            assert_eq!(
                parse_host_descriptor(fdinfo, Some(std::ffi::OsStr::new("anon_inode:[pidfd]"))),
                Ok(HostDescriptor::Unknown { flags }),
                "{fdinfo:?}"
            );
        }
        // A name that isn't UTF-8 is ordinary Linux, and still no pidfd.
        assert_eq!(
            parse_host_descriptor(
                pidfd,
                Some(std::os::unix::ffi::OsStrExt::from_bytes(b"/tmp/bad-\xff"))
            ),
            Ok(HostDescriptor::NotPidfd { flags })
        );
        assert_eq!(
            parse_host_descriptor(pidfd, None),
            Ok(HostDescriptor::Unknown { flags })
        );
        assert_eq!(
            parse_host_descriptor(
                "flags:\t9\n",
                Some(std::ffi::OsStr::new("anon_inode:[pidfd]"))
            ),
            Err(super::HostDescriptorError::Unreadable)
        );
        assert_eq!(
            parse_host_descriptor("", None),
            Err(super::HostDescriptorError::Unreadable)
        );
    }

    #[test]
    fn host_pidfd_identity_needs_every_clause() {
        use super::host_pidfd_identity_is_proven;
        // Ptrace and e9patch sequentialized are the runs a host read can
        // speak for. Each other backend fails on its own clause, and so
        // does ptrace in a nested namespace, under a changed root, or
        // without the turn discipline.
        for backend in [BackendCapabilities::PTRACE, BackendCapabilities::E9PATCH] {
            assert!(host_pidfd_identity_is_proven(
                backend, None, false, false, true
            ));
        }
        for backend in [
            BackendCapabilities::LITEINST_IN_GUEST,
            BackendCapabilities::SABRE,
            BackendCapabilities::DBT,
            BackendCapabilities::KVM,
        ] {
            assert!(!host_pidfd_identity_is_proven(
                backend, None, false, false, true
            ));
        }
        let ptrace = BackendCapabilities::PTRACE;
        assert!(!host_pidfd_identity_is_proven(
            ptrace, None, true, false, true
        ));
        assert!(!host_pidfd_identity_is_proven(
            ptrace, None, false, true, true
        ));
        assert!(!host_pidfd_identity_is_proven(
            ptrace, None, false, false, false
        ));
        // Each mechanism clause on its own, flipped off ptrace, plus a
        // physical tid beside the guest's own.
        assert!(!host_pidfd_identity_is_proven(
            ptrace,
            Some(42),
            false,
            false,
            true
        ));
        for flip in [
            (|b: &mut BackendCapabilities| b.host_task_reads_reach_guest_threads = false)
                as fn(&mut BackendCapabilities),
            |b| b.tool_shares_guest_descriptor_table = true,
            |b| b.provides_process_signal_control = true,
        ] {
            let mut backend = ptrace;
            flip(&mut backend);
            assert!(!super::tracer_can_read_guest_fd_table(backend, None));
            assert!(!host_pidfd_identity_is_proven(
                backend, None, false, false, true
            ));
        }
        // Flags need less than identity: a nested namespace, a changed
        // root and unsequentialized threads still leave the table readable.
        assert!(super::tracer_can_read_guest_fd_table(ptrace, None));
    }

    #[test]
    fn host_pidfd_retention_names_every_answer() {
        use super::HostDescriptor;
        use super::HostDescriptorError;
        use super::HostPidfdRetention;
        use super::host_pidfd_retention;
        use crate::scheduler::HostPidfdTarget;
        let named = DetPid::from_raw(9);
        let pidfd = |target, ino, flags| HostDescriptor::Pidfd { target, ino, flags };
        let first = pidfd(Some(named), 7, libc::O_RDWR);
        let same = Some(Ok(first));
        assert_eq!(
            host_pidfd_retention(
                first,
                Some(HostPidfdTarget::Process { incarnation: 3 }),
                same
            ),
            HostPidfdRetention::Retained(named, 3)
        );
        // A flag flip isn't an identity change.
        assert_eq!(
            host_pidfd_retention(
                first,
                Some(HostPidfdTarget::Process { incarnation: 3 }),
                Some(Ok(pidfd(Some(named), 7, libc::O_RDWR | libc::O_NONBLOCK)))
            ),
            HostPidfdRetention::Retained(named, 3)
        );
        // Gone holds whether the host teardown has printed -1 yet, as
        // long as the inode is the same task's.
        for second in [same, Some(Ok(pidfd(None, 7, libc::O_RDWR)))] {
            assert_eq!(
                host_pidfd_retention(first, Some(HostPidfdTarget::Gone), second),
                HostPidfdRetention::Gone
            );
        }
        for second in [same, Some(Ok(pidfd(None, 7, libc::O_RDWR)))] {
            assert_eq!(
                host_pidfd_retention(first, Some(HostPidfdTarget::Thread), second),
                HostPidfdRetention::Thread,
                "host teardown between the reads is still ECHILD"
            );
        }
        assert_eq!(
            host_pidfd_retention(first, Some(HostPidfdTarget::Unknown), same),
            HostPidfdRetention::Outside
        );
        // Disagreement never becomes an errno. A reused number, another
        // task's pidfd, a regular file, a closed number, an unreadable
        // table, and a process turned -1 with no gone record all refuse,
        // whatever the scheduler said.
        for target in [
            HostPidfdTarget::Process { incarnation: 3 },
            HostPidfdTarget::Gone,
            HostPidfdTarget::Thread,
            HostPidfdTarget::Unknown,
        ] {
            for second in [
                Some(Ok(pidfd(Some(named), 8, libc::O_RDWR))),
                Some(Ok(HostDescriptor::NotPidfd { flags: 0 })),
                Some(Ok(HostDescriptor::Unknown { flags: 0 })),
                Some(Err(HostDescriptorError::Closed)),
                Some(Err(HostDescriptorError::Unreadable)),
                None,
            ] {
                assert_eq!(
                    host_pidfd_retention(first, Some(target), second),
                    HostPidfdRetention::Unstable,
                    "{target:?} {second:?}"
                );
            }
        }
        assert_eq!(
            host_pidfd_retention(
                first,
                Some(HostPidfdTarget::Process { incarnation: 3 }),
                Some(Ok(pidfd(None, 7, libc::O_RDWR)))
            ),
            HostPidfdRetention::Unstable
        );
        assert_eq!(
            host_pidfd_retention(
                first,
                Some(HostPidfdTarget::Unknown),
                Some(Ok(pidfd(Some(DetPid::from_raw(10)), 7, libc::O_RDWR)))
            ),
            HostPidfdRetention::Unstable
        );
        // Single-read answers need no lookup and no second read.
        assert_eq!(
            host_pidfd_retention(pidfd(None, 7, 0), None, None),
            HostPidfdRetention::Gone
        );
        assert_eq!(
            host_pidfd_retention(HostDescriptor::NotPidfd { flags: 0 }, None, None),
            HostPidfdRetention::NotPidfd
        );
        assert_eq!(
            host_pidfd_retention(HostDescriptor::Unknown { flags: 0 }, None, None),
            HostPidfdRetention::Unknown
        );
        // Which errno each answer becomes, pinned rather than left in the
        // handler. Only the outside process is unsupported.
        for (retention, errno) in [
            (HostPidfdRetention::NotPidfd, Some(Errno::EBADF)),
            (HostPidfdRetention::Gone, Some(Errno::ECHILD)),
            (HostPidfdRetention::Thread, Some(Errno::ECHILD)),
            (HostPidfdRetention::Outside, Some(Errno::EOPNOTSUPP)),
            (HostPidfdRetention::Unstable, None),
            (HostPidfdRetention::Unknown, None),
            (HostPidfdRetention::Retained(named, 3), None),
        ] {
            assert_eq!(super::host_pidfd_errno(retention), errno, "{retention:?}");
        }
    }

    struct SchedParamMemory {
        bytes: [u8; 16],
        writable_end: usize,
        requested: Vec<usize>,
    }
    impl MemoryAccess for SchedParamMemory {
        const NUMERIC_VECTORED: bool = true;

        fn read_vectored(
            &self,
            read_from: &[std::io::IoSlice<'_>],
            write_to: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            reverie::syscalls::read_vectored_by_number(self, read_from, write_to)
        }

        fn write_vectored(
            &mut self,
            read_from: &[std::io::IoSlice<'_>],
            write_to: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            reverie::syscalls::write_vectored_by_number(self, read_from, write_to)
        }

        fn read_remote_vectored(
            &self,
            _: &[RemoteIoVec],
            _: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            panic!("sched_getparam must not read guest memory")
        }
        fn write_remote_vectored(
            &mut self,
            _: &[std::io::IoSlice<'_>],
            _: &[RemoteIoVec],
        ) -> Result<usize, Errno> {
            panic!("the offset-based mock must use write directly")
        }
        fn write(&mut self, address: AddrMut<u8>, source: &[u8]) -> Result<usize, Errno> {
            // The address is an offset into this mock, not a live pointer. Do
            // not construct a slice from it through the default write method.
            let start = address.as_raw();
            let want = source.len();
            self.requested.push(want);
            if start
                .checked_add(want)
                .is_none_or(|end| end > self.writable_end)
            {
                return Err(Errno::EFAULT);
            }
            self.bytes[start..start + want].copy_from_slice(source);
            Ok(want)
        }
    }

    #[test]
    fn sched_getparam_writes_only_kernel_priority_before_guard() {
        let mut memory = SchedParamMemory {
            bytes: [0xA5; 16],
            writable_end: 5,
            requested: Vec::new(),
        };
        let param = AddrMut::<syscalls::linux_abi::SchedParam>::from_raw(1).unwrap();
        assert_eq!(write_sched_getparam(&mut memory, param), Ok(()));
        assert_eq!(memory.requested, vec![4]);
        assert_eq!(&memory.bytes[1..5], &0i32.to_ne_bytes());
        assert_eq!(memory.bytes[0], 0xA5);
        assert_eq!(&memory.bytes[5..], &[0xA5; 11]);
    }

    #[test]
    fn sched_getparam_short_writable_kernel_word_remains_efault() {
        let mut memory = SchedParamMemory {
            bytes: [0xA5; 16],
            writable_end: 4,
            requested: Vec::new(),
        };
        let param = AddrMut::<syscalls::linux_abi::SchedParam>::from_raw(1).unwrap();
        assert_eq!(write_sched_getparam(&mut memory, param), Err(Errno::EFAULT));
        assert_eq!(memory.requested, vec![4]);
        assert_eq!(memory.bytes, [0xA5; 16]);
    }

    /// A copy the record marks as discarded at send is left out even when the
    /// wake's answer names its signal (`committed`), as for a drain batch's
    /// copy that was flushed and sent again, discarded (R4-1 of the R2b-1
    /// design re-checks, https://github.com/rrnewton/hermit/issues/4273; arm
    /// A9). A kept copy in either queue stays.
    #[test]
    fn a_discarded_copy_is_left_out_even_when_committed() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let state = KernelSignalState {
            pending: chld | usr1,
            thread_pending: chld,
            shared_pending: usr1,
            ..Default::default()
        };
        assert_eq!(with_kept_copies(&state, chld, 0, chld | usr1, chld), usr1);
        assert_eq!(with_kept_copies(&state, 0, usr1, chld | usr1, usr1), chld);
        assert_eq!(with_kept_copies(&state, 0, 0, chld | usr1, 0), chld | usr1);
    }
    use std::io::Read;
    use std::io::Seek;
    use std::os::fd::AsRawFd;

    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Tid;
    use reverie::Tool;
    use reverie::syscalls::RemoteIoVec;

    use super::*;

    /// The Kernel path is ptrace's, the Barrier path is DBT's alone, and the
    /// Detcore path is KVM's alone: a backend gets the Barrier path only by
    /// setting a flag whose other properties it must then have, and the
    /// Detcore path only by stating that no kernel walk runs
    /// (`owner_death_path`). A backend whose native exit does run Linux's walk
    /// keeps its path even if it also claimed that none runs, so a word is
    /// never marked by Detcore and by Linux both.
    #[test]
    fn owner_death_path_is_tied_to_the_backends_that_have_its_properties() {
        let path = |backend: reverie::BackendCapabilities| {
            let mut cfg = Config::default().with_backend(|capabilities| *capabilities = backend);
            cfg.sequentialize_threads = true;
            cfg.debug_futex_mode = BlockingMode::Precise;
            owner_death_path(&cfg)
        };
        assert_eq!(
            path(reverie::BackendCapabilities::PTRACE),
            Some(OwnerDeathPath::Kernel)
        );
        assert_eq!(
            path(reverie::BackendCapabilities::DBT),
            Some(OwnerDeathPath::Barrier)
        );
        assert_eq!(
            path(reverie::BackendCapabilities::KVM),
            Some(OwnerDeathPath::Detcore)
        );
        for backend in [
            reverie::BackendCapabilities::SABRE,
            reverie::BackendCapabilities::LITEINST_IN_GUEST,
        ] {
            assert_eq!(path(backend), None, "{backend:?}");
        }
        for (backend, kept) in [
            (reverie::BackendCapabilities::PTRACE, OwnerDeathPath::Kernel),
            (
                reverie::BackendCapabilities::E9PATCH,
                OwnerDeathPath::Kernel,
            ),
            (reverie::BackendCapabilities::DBT, OwnerDeathPath::Barrier),
        ] {
            let mut claimed = backend;
            claimed.kernel_never_walks_robust_lists = true;
            assert_eq!(path(claimed), Some(kept), "{backend:?}");
        }
    }

    /// Each configuration takes its own `sched_yield` route; only chaos with
    /// the timer on and delivered, no schedule replay, and a heuristic other
    /// than `Random` takes the yield epoch, and an ordinary run still ends its
    /// timeslice (https://github.com/rrnewton/hermit/issues/4068,
    /// https://github.com/rrnewton/hermit/issues/4150).
    #[test]
    fn each_configuration_takes_its_sched_yield_route() {
        let path = || Some(std::path::PathBuf::from("record.json"));
        let cases = [
            (Config::default(), SchedYieldRoute::EndTimeslice),
            // The ordinary ptrace run: timers delivered, no chaos.
            (
                Config {
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::EndTimeslice,
            ),
            (
                Config {
                    chaos: true,
                    replay_schedule_from: path(),
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::WeakYield,
            ),
            (
                Config {
                    chaos: true,
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::ChaosYieldEpoch,
            ),
            (
                Config {
                    chaos: true,
                    sched_heuristic: SchedHeuristic::Random,
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::WeakYield,
            ),
            (
                Config {
                    chaos: true,
                    sched_heuristic: SchedHeuristic::StickyRandom,
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::ChaosYieldEpoch,
            ),
            (
                Config {
                    chaos: true,
                    sched_heuristic: SchedHeuristic::ConnectBind,
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::ChaosYieldEpoch,
            ),
            (
                Config {
                    chaos: true,
                    max_timeslice: None,
                    sched_heuristic: SchedHeuristic::Random,
                    ..Config::default()
                },
                SchedYieldRoute::ChaosReprioritize,
            ),
            // A backend that delivers no preemption timer events.
            (
                Config {
                    chaos: true,
                    ..Config::default()
                }
                .with_backend(|backend| backend.delivers_preemption_timer_events = false),
                SchedYieldRoute::WeakYield,
            ),
            (
                Config {
                    chaos: true,
                    max_timeslice: None,
                    ..Config::default()
                },
                SchedYieldRoute::ChaosReprioritize,
            ),
            (
                Config {
                    chaos: true,
                    replay_preemptions_from: path(),
                    ..Config::default()
                }
                .with_backend(|backend| {
                    backend.delivers_preemption_timer_events = true;
                    backend.runs_guest_code_between_injections = false;
                }),
                SchedYieldRoute::ChaosYieldEpoch,
            ),
            (
                Config {
                    chaos: true,
                    replay_schedule_from: path(),
                    ..Config::default()
                },
                SchedYieldRoute::WeakYield,
            ),
            // A schedule replay draws no priority, even with the timer off.
            (
                Config {
                    chaos: true,
                    max_timeslice: None,
                    replay_schedule_from: path(),
                    ..Config::default()
                },
                SchedYieldRoute::WeakYield,
            ),
            (
                Config {
                    replay_schedule_from: path(),
                    ..Config::default()
                },
                SchedYieldRoute::WeakYield,
            ),
            (
                Config {
                    replay_preemptions_from: path(),
                    ..Config::default()
                },
                SchedYieldRoute::ReplayStrongYield,
            ),
        ];
        for (cfg, route) in cases {
            assert_eq!(
                sched_yield_route(&cfg),
                route,
                "chaos={} timer delivered={} heuristic={:?} max_timeslice={:?} preemptions={:?} schedule={:?}",
                cfg.chaos,
                cfg.backend.delivers_preemption_timer_events,
                cfg.sched_heuristic,
                cfg.max_timeslice,
                cfg.replay_preemptions_from,
                cfg.replay_schedule_from
            );
        }
    }

    /// A thread whose reported pid is not its thread group, as Reverie
    /// reports for a process that a raw `clone` without `CLONE_THREAD` made,
    /// still has a readable signal state and is not taken to be gone
    /// (https://github.com/rrnewton/hermit/issues/3982). The test's own thread
    /// stands in for it, with this process's parent as the wrong pid.
    #[test]
    fn a_thread_reported_under_another_pid_is_read_and_alive() {
        let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
        let wrong = Pid::from_raw(unsafe { libc::getppid() });
        assert_ne!(wrong, tid);
        assert!(read_kernel_signal_state(wrong, tid).is_err());
        assert!(read_thread_signal_state(wrong, tid).is_ok());
        assert!(!thread_is_gone(wrong, tid));
        assert!(read_thread_wait_signal_state(wrong, tid).is_ok());
    }

    /// Host `/proc` signal state reads are forbidden exactly where guest
    /// thread IDs do not name host tasks: KVM, and no other backend today.
    #[test]
    fn host_signal_state_reads_are_refused_only_where_guest_tids_are_not_host_tasks() {
        assert!(refuses_host_signal_state_reads(&BackendCapabilities::KVM));
        for backend in [
            BackendCapabilities::PTRACE,
            BackendCapabilities::E9PATCH,
            BackendCapabilities::SABRE,
            BackendCapabilities::DBT,
            BackendCapabilities::LITEINST_IN_GUEST,
        ] {
            assert!(!refuses_host_signal_state_reads(&backend));
        }
    }

    /// Once the refusal is latched for a backend whose guest thread IDs are
    /// not host tasks, a signal state read never reaches `/proc`: the test's
    /// own live thread, whose state is readable before, is refused after.
    #[test]
    fn a_latched_refusal_never_reads_a_host_task_signal_state() {
        let pid = Pid::from_raw(unsafe { libc::getpid() });
        let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
        refuse_host_signal_state_reads(&BackendCapabilities::PTRACE);
        assert!(!host_signal_state_reads_refused());
        assert!(read_kernel_signal_state(pid, tid).is_ok());
        refuse_host_signal_state_reads(&BackendCapabilities::KVM);
        assert!(host_signal_state_reads_refused());
        assert_eq!(read_kernel_signal_state(pid, tid), Err(Errno::ENOSYS));
        assert_eq!(read_thread_signal_state(pid, tid), Err(Errno::ENOSYS));
    }

    /// SIGSHARE S3a-2's send latch: a host signal send to a guest thread ID
    /// is allowed where guest thread IDs name host tasks, and refused, by
    /// name, once the refusal is latched for a backend whose do not (KVM,
    /// https://github.com/rrnewton/hermit/issues/4950). Every guarded send
    /// (the unignore re-queue, the host-timed parent-death kill,
    /// `--stacktrace-signal` and the two fault hooks) asks this before it
    /// sends.
    #[test]
    fn a_latched_refusal_refuses_every_host_signal_send() {
        refuse_host_signal_state_reads(&BackendCapabilities::PTRACE);
        assert!(!host_signal_send_refused("a test", 1, 1, libc::SIGUSR1));
        refuse_host_signal_state_reads(&BackendCapabilities::KVM);
        assert!(host_signal_send_refused("a test", 1, 1, libc::SIGUSR1));
        assert!(host_signal_send_refused("a test", 1, 2, libc::SIGKILL));
    }

    /// A kept status file is read afresh each time: a signal blocked after
    /// the first read shows in the second, which reuses the kept file, and the
    /// thread's exit hook drops it (`forget_thread_status`).
    #[test]
    fn a_kept_status_file_reads_the_current_state_until_its_thread_is_forgotten() {
        std::thread::spawn(|| {
            status_files::enable();
            let pid = Pid::from_raw(unsafe { libc::getpid() });
            let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
            let usr2 = crate::scheduler::kernel_signal_bit(libc::SIGUSR2);
            let before = read_kernel_signal_state(pid, tid).unwrap();
            assert_eq!(before.blocked & usr2, 0);
            assert!(status_files::keeps(pid, tid));
            // SAFETY: changes only this spawned thread's own mask.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR2);
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()),
                    0
                );
            }
            let after = read_kernel_signal_state(pid, tid).unwrap();
            assert_eq!(after.blocked & usr2, usr2);
            assert!(status_files::keeps(pid, tid));
            forget_thread_status(tid);
            assert!(!status_files::keeps(pid, tid));
        })
        .join()
        .unwrap();
    }

    /// A thread may name itself with bytes that are not UTF-8
    /// (`PR_SET_NAME` accepts any bytes): the `Name:` line of its status
    /// then is not UTF-8, but its signal state must still be read, both
    /// through the path read used before files are kept and through a
    /// kept file read afresh.
    #[test]
    fn a_thread_with_a_non_utf8_name_still_has_a_readable_signal_state() {
        std::thread::spawn(|| {
            // SAFETY: names only this spawned thread, with a
            // NUL-terminated byte string that outlives the call.
            let name = b"\xff\xfeprobe\0";
            let name_arg = name.as_ptr() as libc::c_ulong;
            let named = unsafe { libc::prctl(libc::PR_SET_NAME, name_arg, 0, 0, 0) };
            assert_eq!(named, 0);
            let pid = Pid::from_raw(unsafe { libc::getpid() });
            let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
            // The path read, before keeping is enabled for this thread.
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            status_files::enable();
            // A fresh kept file, then the kept file read again.
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            assert!(status_files::keeps(pid, tid));
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            forget_thread_status(tid);
        })
        .join()
        .unwrap();
    }

    /// `real_uid` of a thread that named itself with non-UTF-8 bytes:
    /// the `Uid:` line after the non-UTF-8 `Name:` line still reads.
    #[test]
    fn a_thread_with_a_non_utf8_name_still_has_a_readable_uid() {
        std::thread::spawn(|| {
            // SAFETY: names only this spawned thread, as in
            // `a_thread_with_a_non_utf8_name_still_has_a_readable_signal_state`.
            let name = b"\xff\xfeprobe\0";
            let name_arg = name.as_ptr() as libc::c_ulong;
            let named = unsafe { libc::prctl(libc::PR_SET_NAME, name_arg, 0, 0, 0) };
            assert_eq!(named, 0);
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
            let own = unsafe { libc::getuid() };
            assert_eq!(real_uid(tid), Some(own));
        })
        .join()
        .unwrap();
    }

    /// The uid byte parser: a non-UTF-8 name is skipped, and a missing
    /// or malformed `Uid:` line gives no uid.
    #[test]
    fn uid_from_status_bytes_reads_only_the_uid_line() {
        let status: &[u8] = b"Name:\t\xff\xfeprobe\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(uid_from_status_bytes(status), Some(1000));
        assert_eq!(uid_from_status_bytes(b"Name:\tguest\n"), None);
        let malformed: &[u8] = b"Name:\t\xff\xfeprobe\nUid:\trecent\n";
        assert_eq!(uid_from_status_bytes(malformed), None);
    }

    /// Until keeping is enabled, which only Hermit's own process does, a read
    /// keeps no file: no descriptor of this process names the thread's status
    /// file afterwards. Detcore linked into a guest is in this state, so its
    /// reads leave nothing in the guest's descriptor table.
    #[test]
    #[allow(clippy::disallowed_methods)] // a host unit test lists its own descriptors
    fn without_keeping_a_read_leaves_no_descriptor_open() {
        std::thread::spawn(|| {
            let pid = Pid::from_raw(unsafe { libc::getpid() });
            let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            assert!(status_files::kept_file(pid, tid).is_none());
            let status = format!("/proc/{}/task/{}/status", pid.as_raw(), tid.as_raw());
            for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
                let target = std::fs::read_link(entry.unwrap().path()).unwrap_or_default();
                assert_ne!(target.to_str(), Some(status.as_str()));
            }
            forget_thread_status(tid);
        })
        .join()
        .unwrap();
    }

    /// A kept status file stays bound to the thread it was opened for: once
    /// that thread has exited, the kept file is unreadable (`ESRCH`), so a
    /// read never takes a later thread's state from it. The read then drops
    /// the file and reads the path, as it did before files were kept: `ESRCH`
    /// while the TID is free, or the state of a thread that reused it (other
    /// tests in this process start threads concurrently).
    #[test]
    fn a_kept_status_file_of_an_exited_thread_is_unreadable_and_dropped() {
        status_files::enable();
        let pid = Pid::from_raw(unsafe { libc::getpid() });
        let (tid, kept) = std::thread::spawn(move || {
            status_files::enable();
            let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
            assert!(read_kernel_signal_state(pid, tid).is_ok());
            let kept = status_files::kept_file(pid, tid).expect("the read keeps its file");
            (tid, kept)
        })
        .join()
        .unwrap();
        // join() returns before the kernel has finished tearing the thread
        // down; until then the kept file still reads it (as its path would).
        // Every read names that thread, and the file becomes unreadable.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let error = loop {
            match status_files::read_kept(&kept) {
                Ok(bytes) => {
                    let own = format!("\nPid:\t{}\n", tid.as_raw());
                    assert!(
                        bytes
                            .windows(own.len())
                            .any(|window| window == own.as_bytes()),
                        "kept file no longer shows its own thread"
                    );
                    assert!(
                        std::time::Instant::now() < deadline,
                        "thread still listed 5 s after it was joined"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => break error,
            }
        };
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
        match read_kernel_signal_state(pid, tid) {
            Err(errno) => {
                assert_eq!(errno, Errno::ESRCH);
                assert!(!status_files::keeps(pid, tid));
            }
            // A thread of another test took the TID: the read is the path's.
            Ok(_) => {
                // The kept file, if any, is the reopened one (the cache may be
                // full of other tests' threads, which never run the exit hook).
                if let Some(now) = status_files::kept_file(pid, tid) {
                    assert!(!Arc::ptr_eq(&now, &kept));
                }
            }
        }
        assert!(status_files::kept() <= status_files::CAPACITY);
    }

    /// A process status file is kept under the sentinel tid 0, reads the
    /// leader's current state, and the leader's exit hook
    /// (`forget_thread_status` with the leader's own tid) drops it, so a
    /// de_thread takeover reopens the new leader's file instead of
    /// reading the dead leader's held one.
    #[test]
    fn a_kept_process_status_file_reads_the_leader_and_is_forgotten_with_it() {
        std::thread::spawn(|| {
            status_files::enable();
            let pid = Pid::from_raw(unsafe { libc::getpid() });
            let bytes = read_proc_status(pid, None).expect("own process status reads");
            let state = KernelSignalState::parse_bytes(&bytes).expect("status parses");
            let leader = read_kernel_signal_state(pid, pid).unwrap();
            assert_eq!(state.blocked, leader.blocked);
            assert!(
                status_files::kept_file(pid, Pid::from_raw(0)).is_some(),
                "the process read keeps its file under the sentinel tid"
            );
            forget_thread_status(pid);
            assert!(
                status_files::kept_file(pid, Pid::from_raw(0)).is_none(),
                "the leader's forget drops the process entry"
            );
        })
        .join()
        .unwrap();
    }

    /// Pipe ends for the de_thread takeover child below: the worker
    /// reports that it exists on `TAKEOVER_READY_W`, then waits for one
    /// byte on `TAKEOVER_GO_R` before it execs.
    static TAKEOVER_READY_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    static TAKEOVER_GO_R: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    extern "C" fn takeover_worker(_: *mut libc::c_void) -> *mut libc::c_void {
        // SAFETY: the child stored both descriptors before
        // pthread_create; this worker blocks SIGUSR1 (so its mask is
        // distinguishable from the leader's), reports, waits, and execs.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            let ready: u8 = b'R';
            let _ = libc::write(
                TAKEOVER_READY_W.load(std::sync::atomic::Ordering::SeqCst),
                &ready as *const u8 as *const libc::c_void,
                1,
            );
            let mut go: u8 = 0;
            let _ = libc::read(
                TAKEOVER_GO_R.load(std::sync::atomic::Ordering::SeqCst),
                &mut go as *mut u8 as *mut libc::c_void,
                1,
            );
            let arg0 = b"sleep\0";
            let arg1 = b"30\0";
            let argv: [*const libc::c_char; 3] = [
                arg0.as_ptr() as *const libc::c_char,
                arg1.as_ptr() as *const libc::c_char,
                std::ptr::null(),
            ];
            let envp: [*const libc::c_char; 1] = [std::ptr::null()];
            libc::execve(c"/usr/bin/sleep".as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::execve(c"/bin/sleep".as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(6);
        }
    }

    fn status_name_and_blocked(bytes: &[u8]) -> Option<(Vec<u8>, u64)> {
        let text = String::from_utf8_lossy(bytes);
        let name = text
            .lines()
            .find_map(|line| line.strip_prefix("Name:"))
            .unwrap_or("")
            .trim()
            .as_bytes()
            .to_vec();
        KernelSignalState::parse_bytes(bytes).map(|state| (name, state.blocked))
    }

    /// Across a real nonleader exec (de_thread), the original held
    /// descriptors themselves and a fresh open agree: this test
    /// retains the three pre-exec `Arc<File>` handles and reads
    /// them directly through `read_kept`, bypassing the cache's
    /// reopen fallback, before any post-exec cache-API read.
    /// `exchange_tids` moves the leader's `struct pid` to the
    /// exec'ing thread, so the held process and leader-thread
    /// files read the new leader (here `sleep`, with the exec'ing
    /// thread's SIGUSR1-blocked mask) exactly as the path does,
    /// while the held file for the exec'ing thread's old tid
    /// follows that struct pid to the released old leader and
    /// reads as gone, like a fresh open.
    #[test]
    fn a_kept_process_status_file_follows_a_de_thread_takeover() {
        std::thread::spawn(|| {
            status_files::enable();
            let mut ready = [0; 2];
            let mut go = [0; 2];
            assert_eq!(
                unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) },
                0
            );
            assert_eq!(unsafe { libc::pipe2(go.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: the child only creates one worker thread, which
            // reports, waits for the go byte, and execs sleep; the
            // parent kills and reaps it on every path below.
            let child = unsafe { libc::fork() };
            assert!(child >= 0);
            if child == 0 {
                unsafe {
                    TAKEOVER_READY_W.store(ready[1], std::sync::atomic::Ordering::SeqCst);
                    TAKEOVER_GO_R.store(go[0], std::sync::atomic::Ordering::SeqCst);
                    let mut worker: libc::pthread_t = std::mem::zeroed();
                    if libc::pthread_create(
                        &mut worker,
                        std::ptr::null(),
                        takeover_worker,
                        std::ptr::null_mut(),
                    ) != 0
                    {
                        libc::_exit(5);
                    }
                    loop {
                        libc::pause();
                    }
                }
            }
            let child_pid = Pid::from_raw(child);
            let mut byte: u8 = 0;
            let read = unsafe {
                libc::close(ready[1]);
                libc::close(go[0]);
                libc::read(ready[0], &mut byte as *mut u8 as *mut libc::c_void, 1)
            };
            let outcome = (|| -> Result<(), String> {
                if read != 1 || byte != b'R' {
                    return Err("the takeover worker never reported ready".into());
                }
                let usr1 = 1u64 << (libc::SIGUSR1 - 1);
                let before = read_proc_status(child_pid, None)
                    .ok_or("held process status unreadable before exec")?;
                let (before_name, before_blocked) = status_name_and_blocked(&before)
                    .ok_or("held process status unparseable before exec")?;
                if before_name == b"sleep" {
                    return Err("the child exec'd before the held read".into());
                }
                if before_blocked & usr1 != 0 {
                    return Err("the old leader already blocks SIGUSR1".into());
                }
                if !status_files::keeps(child_pid, Pid::from_raw(0)) {
                    return Err("the process status file was not kept".into());
                }
                // The worker's tid is the child's other task entry.
                let worker = crate::util::find_in_directory(
                    std::path::Path::new(&format!("/proc/{child}/task")),
                    |name| {
                        name.to_str()
                            .and_then(|name| name.parse::<i32>().ok())
                            .filter(|tid| *tid != child)
                            .map(Pid::from_raw)
                    },
                )
                .map_err(|e| format!("task listing failed: {e}"))?
                .ok_or("no worker tid beside the leader")?;
                let worker_before = read_proc_status(child_pid, Some(worker))
                    .ok_or("held worker status unreadable before exec")?;
                let worker_before = status_name_and_blocked(&worker_before)
                    .ok_or("held worker status unparseable before exec")?;
                if worker_before.1 & usr1 == 0 {
                    return Err("the worker did not block SIGUSR1".into());
                }
                let _ = read_proc_status(child_pid, Some(child_pid))
                    .ok_or("held leader-thread status unreadable before exec")?;
                // Retain the three original descriptors themselves, so
                // the post-exec reads below cannot be satisfied by
                // the cache discarding a dead entry and reopening.
                let held_process_file =
                    status_files::kept_file(child_pid, Pid::from_raw(0))
                        .ok_or("the process status file was not kept")?;
                let held_leader_file = status_files::kept_file(child_pid, child_pid)
                    .ok_or("the leader-thread status file was not kept")?;
                let held_worker_file = status_files::kept_file(child_pid, worker)
                    .ok_or("the worker status file was not kept")?;
                if unsafe { libc::write(go[1], b"G".as_ptr() as *const libc::c_void, 1) } != 1 {
                    return Err("the go byte was not written".into());
                }
                let path = format!("/proc/{child}/status");
                let mut fresh = Vec::new();
                for _ in 0..500 {
                    fresh = std::fs::read(&path).map_err(|e| format!("fresh read failed: {e}"))?;
                    let parsed = status_name_and_blocked(&fresh)
                        .ok_or("fresh process status unparseable during takeover polling")?;
                    if parsed.0 == b"sleep" {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let (fresh_name, fresh_blocked) = status_name_and_blocked(&fresh)
                    .ok_or("fresh process status unparseable after takeover")?;
                if fresh_name != b"sleep" {
                    return Err("the takeover never became sleep".into());
                }
                if fresh_blocked & usr1 == 0 {
                    return Err("the new leader lost the exec'ing mask".into());
                }
                // First, the original descriptors directly, with no
                // cache fallback in between: read_kept on the very
                // Arc<File> handles retained before the exec.
                let direct_process = status_files::read_kept(&held_process_file)
                    .map_err(|e| format!("direct process descriptor read failed: {e}"))?;
                let direct_process = status_name_and_blocked(&direct_process)
                    .ok_or("direct process descriptor read unparseable")?;
                if direct_process != (fresh_name.clone(), fresh_blocked) {
                    return Err(format!(
                        "direct process descriptor {direct_process:?} != fresh {fresh_name:?}/{fresh_blocked:#x}"
                    ));
                }
                let direct_leader = status_files::read_kept(&held_leader_file)
                    .map_err(|e| format!("direct leader descriptor read failed: {e}"))?;
                let direct_leader = status_name_and_blocked(&direct_leader)
                    .ok_or("direct leader descriptor read unparseable")?;
                if direct_leader != direct_process {
                    return Err("direct leader descriptor disagrees after takeover".into());
                }
                match status_files::read_kept(&held_worker_file) {
                    Ok(bytes) if bytes.is_empty() => {}
                    Ok(bytes) => {
                        return Err(format!(
                            "direct old-worker descriptor reads {} bytes after takeover",
                            bytes.len()
                        ));
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(error) => {
                        return Err(format!(
                            "direct old-worker descriptor failed otherwise: {error}"
                        ));
                    }
                }
                let fresh_worker_path =
                    format!("/proc/{child}/task/{}/status", worker.as_raw());
                if std::fs::File::open(&fresh_worker_path).is_ok() {
                    return Err("fresh old-worker pathname still opens after takeover".into());
                }
                // The cache entries are still the retained handles:
                // nothing was dropped and reopened to satisfy this.
                for (tid, held_file) in [
                    (Pid::from_raw(0), &held_process_file),
                    (child_pid, &held_leader_file),
                ] {
                    match status_files::kept_file(child_pid, tid) {
                        Some(now) if std::sync::Arc::ptr_eq(&now, held_file) => {}
                        _ => return Err("a kept entry was replaced after takeover".into()),
                    }
                }
                // Then the cache API agrees, as callers see it.
                let held = read_proc_status(child_pid, None)
                    .ok_or("held process status unreadable after takeover")?;
                let (held_name, held_blocked) = status_name_and_blocked(&held)
                    .ok_or("held process status unparseable after takeover")?;
                if held_name != b"sleep" || held_blocked != fresh_blocked {
                    return Err(format!(
                        "held {held_name:?}/{held_blocked:#x} != fresh {fresh_name:?}/{fresh_blocked:#x}"
                    ));
                }
                let held_leader_thread = read_proc_status(child_pid, Some(child_pid))
                    .ok_or("held leader-thread status unreadable after takeover")?;
                if status_name_and_blocked(&held_leader_thread)
                    != Some((held_name, held_blocked))
                {
                    return Err("held leader-thread file disagrees after takeover".into());
                }
                if read_proc_status(child_pid, Some(worker)).is_some() {
                    return Err("held old-worker-tid file still reads after takeover".into());
                }
                forget_thread_status(worker);
                Ok(())
            })();
            // Forget while the child is still unreaped: its pid
            // cannot be reused until the wait below, so this cannot
            // drop a reused pid's entries from another test.
            forget_thread_status(child_pid);
            unsafe {
                libc::kill(child, libc::SIGKILL);
                libc::waitpid(child, std::ptr::null_mut(), 0);
                libc::close(ready[0]);
                libc::close(go[1]);
            }
            outcome.unwrap();
        })
        .join()
        .unwrap();
    }

    /// Beyond the cache's capacity (here a test cap of zero), a read
    /// falls back to the plain path read: it still reads the current
    /// state correctly and retains no descriptor in the map. This
    /// proves only non-retention at capacity, within the bounded
    /// resource contract the cache module states (at most
    /// `CAPACITY` map-owned files, resting on descriptor-limit
    /// headroom); it is not protection against EMFILE from the
    /// fallback open itself or from concurrent temporary opens.
    #[test]
    fn a_status_read_beyond_the_cap_falls_back_to_the_path() {
        std::thread::spawn(|| {
            status_files::enable();
            status_files::set_capacity_for_test(Some(0));
            let pid = Pid::from_raw(unsafe { libc::getpid() });
            let tid = Pid::from_raw(unsafe { libc::syscall(libc::SYS_gettid) } as i32);
            let state = read_kernel_signal_state(pid, tid).unwrap();
            let own = read_proc_status(pid, Some(tid)).expect("fallback path read succeeds");
            assert_eq!(
                KernelSignalState::parse_bytes(&own).unwrap().blocked,
                state.blocked
            );
            assert!(
                !status_files::keeps(pid, tid),
                "a beyond-capacity read keeps no file"
            );
            status_files::set_capacity_for_test(None);
            forget_thread_status(tid);
        })
        .join()
        .unwrap();
    }
    use crate::config::Config;
    use crate::tool_global::GlobalRequest;
    use crate::tool_global::GlobalState;
    use crate::types::MmId;

    /// A new process whose exit signal is not SIGCHLD makes its creator hold
    /// that signal; a thread, a `CLONE_PARENT` child, a SIGCHLD child, and an
    /// out-of-range signal add nothing
    /// (https://github.com/rrnewton/hermit/issues/3146).
    #[test]
    fn a_child_exit_signal_other_than_sigchld_is_host_timed_for_its_creator() {
        let usr1 = 1_u64 << (libc::SIGUSR1 - 1);
        let none = CloneFlags::empty();
        assert_eq!(clone_host_timed_signals(none, libc::SIGUSR1), usr1);
        assert_eq!(
            clone_host_timed_signals(CloneFlags::CLONE_VFORK, libc::SIGUSR1),
            usr1
        );
        assert_eq!(clone_host_timed_signals(none, libc::SIGCHLD), 0);
        assert_eq!(clone_host_timed_signals(none, 0), 0);
        assert_eq!(clone_host_timed_signals(none, 65), 0);
        let thread = CloneFlags::CLONE_THREAD | CloneFlags::CLONE_SIGHAND | CloneFlags::CLONE_VM;
        assert_eq!(clone_host_timed_signals(thread, libc::SIGUSR1), 0);
        assert_eq!(
            clone_host_timed_signals(CloneFlags::CLONE_PARENT, libc::SIGUSR1),
            0
        );
    }

    /// A guest stack that no failed exec may touch, or, with `scratch`, one
    /// whose bytes at that address can be reserved and not committed.
    struct FailedExecStack {
        scratch: Option<usize>,
    }
    struct FailedExecStackGuard;

    impl Drop for FailedExecStackGuard {
        fn drop(&mut self) {}
    }

    impl reverie::Stack for FailedExecStack {
        type StackGuard = FailedExecStackGuard;

        fn size(&self) -> usize {
            panic!("failed exec must not use the guest stack")
        }
        fn capacity(&self) -> usize {
            panic!("failed exec must not use the guest stack")
        }
        fn push<'stack, T>(&mut self, _: T) -> Addr<'stack, T> {
            panic!("failed exec must not use the guest stack")
        }
        fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
            let scratch = self
                .scratch
                .expect("failed exec must not use the guest stack");
            AddrMut::from_raw(scratch).unwrap()
        }
        fn commit(self) -> Result<Self::StackGuard, Errno> {
            assert!(
                self.scratch.is_some(),
                "failed exec must not use the guest stack"
            );
            Err(Errno::EFAULT)
        }
    }

    // Inject only the backend's errno and, when the backend refuses the exec
    // as unsupported, its typed refusal. Preparation, rollback, cancellation,
    // unsupported reporting and the configured refusal policy are real code.
    struct FailedExecGuest<'a> {
        config: &'a Config,
        global: &'a GlobalState,
        thread: crate::ThreadState<crate::SeededMode>,
        sender: Tid,
        process: Tid,
        old_mm: MmId,
        errno: Errno,
        backend_refuses: bool,
        refusal: Option<reverie::UnsupportedRefusal>,
        refusal_takes: usize,
        injections: usize,
        requests: Mutex<Vec<GlobalRequest>>,
        /// The exec handoff site the backend offers (attach-around-exec);
        /// `None` is the default every other backend gives.
        handoff_site: Option<reverie::ExecHandoffSite>,
        /// Every handoff Detcore set, in order.
        handoffs: Vec<Vec<u8>>,
        /// The address of stack bytes that can be reserved and not committed, for an exec
        /// that must read the caller's capabilities first; `None` for one
        /// that must not touch the stack.
        scratch: Option<usize>,
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for FailedExecGuest<'_> {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            assert_eq!(message.1, self.old_mm, "RPC follows restored exec identity");
            self.requests.lock().unwrap().push(message.2.clone());
            self.global.receive_rpc(self.sender, message).await
        }
        fn config(&self) -> &Config {
            self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for FailedExecGuest<'_> {
        type Memory = reverie::syscalls::LocalMemory;
        type Stack = FailedExecStack;

        fn tid(&self) -> Tid {
            self.sender
        }
        fn pid(&self) -> Tid {
            self.process
        }
        fn ppid(&self) -> Option<Tid> {
            None
        }
        fn memory(&self) -> Self::Memory {
            assert!(
                self.scratch.is_some(),
                "failed exec rollback must not read guest memory"
            );
            reverie::syscalls::LocalMemory::new()
        }
        fn thread_state(&self) -> &crate::ThreadState<crate::SeededMode> {
            &self.thread
        }
        fn thread_state_mut(&mut self) -> &mut crate::ThreadState<crate::SeededMode> {
            &mut self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("failed exec rollback must not read registers")
        }
        async fn stack(&mut self) -> Self::Stack {
            FailedExecStack {
                scratch: self.scratch,
            }
        }
        async fn daemonize(&mut self) {
            panic!("failed exec rollback must not daemonize")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            assert_eq!(call.number(), syscalls::Sysno::execveat);
            assert_eq!(
                self.thread.mm_id,
                self.old_mm.for_exec(self.thread.detpid.unwrap())
            );
            assert_eq!(self.thread.robust_list_head, None);
            if self.handoff_site.is_some() {
                // The prepared state was handed over before the exec, without
                // the parent's accounting.
                assert_eq!(self.handoffs.len(), self.injections + 1);
                assert!(self.thread.parent_process_cpu_time.is_none());
            }
            self.injections += 1;
            // As reverie-kvm does, every injection replaces the record.
            self.refusal = self.backend_refuses.then(|| {
                reverie::UnsupportedRefusal::new(
                    reverie::UnsupportedOperation::NonLeaderExec,
                    self.errno,
                    "KVM nonleader exec is unsupported",
                )
            });
            Err(self.errno)
        }
        fn take_unsupported_refusal(&mut self) -> Option<reverie::UnsupportedRefusal> {
            assert_eq!(
                self.thread.mm_id,
                self.old_mm.for_exec(self.thread.detpid.unwrap()),
                "the refusal is taken before the failed exec is rolled back"
            );
            self.refusal_takes += 1;
            self.refusal.take()
        }
        fn exec_handoff_supported(&self) -> Option<reverie::ExecHandoffSite> {
            self.handoff_site
        }
        fn set_exec_handoff(&mut self, bytes: Vec<u8>) -> Result<(), Errno> {
            assert!(
                self.handoff_site.is_some(),
                "no handoff where none is offered"
            );
            self.handoffs.push(bytes);
            Ok(())
        }
        fn set_exec_filter_install_answer(
            &mut self,
            _answer: reverie::FilterInstallAnswer,
        ) -> Result<(), Errno> {
            assert!(self.handoff_site.is_some());
            Ok(())
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("failed exec must not retire a live guest")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("failed exec rollback must not replace the timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("failed exec rollback must not replace the timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("failed exec rollback must not sample the clock")
        }
    }

    #[tokio::test]
    async fn backend_exec_refusal_preserves_failed_exec_rollback_and_policy() {
        let process = DetPid::from_raw(17);
        let worker = DetTid::from_raw(18);
        // `backend_refuses` is whether the backend reports a typed refusal for
        // the exec. reverie-kvm reports one for every worker exec that returns
        // ENOSYS, whether its own refusal after preflight or an ENOSYS from a
        // host syscall the preflight makes: the first two rows. The last row
        // is a worker ENOSYS for which a backend with KVM's other behaviours
        // reports no refusal (as KvmGuest::inject's early admission refusals
        // do); Detcore must not infer a refusal from the errno, so it is an
        // ordinary exec failure.
        for (kvm_behaviours, caller, errno, backend_refuses, fail_closed, refused, reported) in [
            (true, worker, Errno::ENOSYS, true, true, true, false),
            (true, worker, Errno::ENOSYS, true, false, false, true),
            (true, worker, Errno::ENOENT, false, true, false, false),
            (true, worker, Errno::ENOEXEC, false, true, false, false),
            (true, worker, Errno::EFAULT, false, true, false, false),
            (true, worker, Errno::EACCES, false, true, false, false),
            (true, worker, Errno::EOPNOTSUPP, false, true, false, false),
            (true, process, Errno::ENOSYS, false, true, false, false),
            (false, worker, Errno::ENOSYS, false, true, false, false),
            (true, worker, Errno::ENOSYS, false, true, false, false),
        ] {
            let mut report = tempfile::tempfile().unwrap();
            let config = Config {
                sequentialize_threads: false,
                panic_on_unsupported_syscalls: fail_closed,
                exit_on_unsupported_syscall: true,
                shutdown_on_unsupported_syscall: false,
                unsupported_syscall_report_fd: Some(report.as_raw_fd()),
                ..Config::default().with_backend(|backend| {
                    if kvm_behaviours {
                        // The behaviours the old `backend_is_kvm` identity flag
                        // selected, other than the exec refusal, which the
                        // backend now reports per exec (`backend_refuses`), and
                        // the user address limit, which it reports per guest.
                        backend.provides_process_signal_control = true;
                        backend.emulates_child_waits = true;
                    }
                })
            };
            let global = GlobalState::init_global_state(&config).await;
            let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
            let mut thread = crate::ThreadState::<crate::SeededMode>::new(caller, &config, ());
            thread.detpid = Some(process);
            thread.mm_id = MmId::initial(process);
            thread.record_robust_list_head(Some(0x12340));
            thread.thread_logical_time.add_syscall_with_cost(123);
            let old_time = thread.thread_logical_time.as_nanos();
            let old_files = Arc::clone(&thread.file_metadata);
            let old_memory = Arc::clone(&thread.memory_metadata);
            let old_mm = thread.mm_id;
            let mut guest = FailedExecGuest {
                config: &config,
                global: &global,
                thread,
                sender: Tid::from_raw(caller.as_raw()),
                process: Tid::from_raw(process.as_raw()),
                old_mm,
                errno,
                backend_refuses,
                refusal: None,
                refusal_takes: 0,
                injections: 0,
                requests: Mutex::new(Vec::new()),
                handoff_site: None,
                handoffs: Vec::new(),
                scratch: None,
            };
            let result = tool
                .handle_execveat(&mut guest, syscalls::Execveat::new())
                .await;
            assert!(
                guest.handoffs.is_empty(),
                "no handoff where none is offered"
            );
            match result {
                Err(Error::Tool(error)) if refused => assert_eq!(
                    error
                        .downcast_ref::<crate::UnsupportedSyscallError>()
                        .unwrap()
                        .0,
                    syscalls::Sysno::execveat
                ),
                Err(Error::Errno(actual)) if !refused => assert_eq!(actual, errno),
                result => panic!("wrong failed-exec policy: {result:?}"),
            }
            assert_eq!(guest.injections, 1, "backend preflight must run first");
            assert_eq!(guest.refusal_takes, 1, "the refusal must be asked for once");
            assert_eq!(guest.refusal, None, "a reported refusal must be taken");
            assert_eq!(guest.thread.dettid, caller);
            assert_eq!(guest.thread.detpid, Some(process));
            assert_eq!(guest.thread.mm_id, old_mm);
            assert_eq!(guest.thread.robust_list_head, Some(0x12340));
            assert_eq!(guest.thread.thread_logical_time.as_nanos(), old_time);
            assert!(Arc::ptr_eq(&guest.thread.file_metadata, &old_files));
            assert!(Arc::ptr_eq(&guest.thread.memory_metadata, &old_memory));
            let requests = guest.requests.lock().unwrap();
            assert!(matches!(requests[0], GlobalRequest::PrepareExec(..)));
            assert!(matches!(requests[1], GlobalRequest::CancelExec(..)));
            assert_eq!(requests.len(), if reported { 3 } else { 2 });
            if reported {
                assert!(
                    matches!(&requests[2], GlobalRequest::ReportUnsupportedSyscall(name) if name == "execveat")
                );
            }
            report.rewind().unwrap();
            let mut aggregate = String::new();
            report.read_to_string(&mut aggregate).unwrap();
            assert_eq!(aggregate, if reported { "execveat\n" } else { "" });
        }
    }

    /// With the exec failing in the backend: where the backend offers the handoff, Detcore checks the cut, takes
    /// the parent's CPU accounting out, hands the prepared state over once
    /// before the exec (a state the successor restores exactly), and on the
    /// failure puts the accounting back with the rest of the rollback.
    #[tokio::test]
    async fn exec_handoff_is_handed_over_before_the_exec_and_rolled_back_after_a_failure() {
        let process = DetPid::from_raw(17);
        let config = Config {
            sequentialize_threads: false,
            no_rcb_time: true,
            max_timeslice: None,
            target_timeslice: None,
            ..Config::default()
        };
        let global = GlobalState::init_global_state(&config).await;
        let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
        let mut thread = crate::ThreadState::new(process, &config, ());
        thread.detpid = Some(process);
        thread.mm_id = MmId::initial(process);
        thread.thread_start_entered = true;
        thread.past_global_first_execve = true;
        thread.uncharged_bootstrap_syscalls = 0;
        let parent = Arc::new(Mutex::new(crate::tool_local::ProcessCpuTime::default()));
        thread.parent_process_cpu_time = Some(Arc::clone(&parent));
        let old_files = Arc::clone(&thread.file_metadata);
        let old_mm = thread.mm_id;
        let mut guest = FailedExecGuest {
            config: &config,
            global: &global,
            thread,
            sender: Tid::from_raw(process.as_raw()),
            process: Tid::from_raw(process.as_raw()),
            old_mm,
            errno: Errno::ENOENT,
            backend_refuses: false,
            refusal: None,
            refusal_takes: 0,
            injections: 0,
            requests: Mutex::new(Vec::new()),
            handoff_site: Some(reverie::ExecHandoffSite::new(Pid::from_raw(
                process.as_raw(),
            ))),
            handoffs: Vec::new(),
            scratch: None,
        };
        let result = tool
            .handle_execveat(&mut guest, syscalls::Execveat::new())
            .await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ENOENT))),
            "{result:?}"
        );
        assert_eq!(guest.injections, 1);
        assert_eq!(guest.handoffs.len(), 1);
        // The rollback restored the old image, the parent's accounting too.
        assert_eq!(guest.thread.mm_id, old_mm);
        assert!(Arc::ptr_eq(&guest.thread.file_metadata, &old_files));
        assert!(
            guest
                .thread
                .parent_process_cpu_time
                .as_ref()
                .is_some_and(|restored| Arc::ptr_eq(restored, &parent))
        );
        // The handoff is the prepared state, which a successor of this task
        // restores, claiming the old incarnations.
        let mut successor = crate::ThreadState::new(process, &config, ());
        let claim = crate::native_exec::restore_exec_handoff(
            &guest.handoffs[0],
            &config,
            process.as_raw(),
            process.as_raw(),
            &mut successor,
        )
        .unwrap();
        assert_eq!(claim.old_mm, old_mm);
        assert_eq!(successor.mm_id, old_mm.for_exec(process));
        assert!(successor.parent_process_cpu_time.is_none());
    }

    /// An exec refused before it is prepared keeps the parent's CPU
    /// accounting, which the handoff takes out of the thread's state: here
    /// Detcore holds a parent-death signal for the task and cannot read its
    /// permitted set, so the old image runs on with the state it had.
    #[tokio::test]
    async fn an_exec_refused_before_it_is_prepared_keeps_the_parents_cpu_accounting() {
        let process = DetPid::from_raw(17);
        let config = Config {
            sequentialize_threads: false,
            no_rcb_time: true,
            max_timeslice: None,
            target_timeslice: None,
            panic_on_unsupported_syscalls: false,
            ..Config::default()
        };
        let global = GlobalState::init_global_state(&config).await;
        let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
        let mut thread = crate::ThreadState::new(process, &config, ());
        thread.detpid = Some(process);
        thread.mm_id = MmId::initial(process);
        thread.thread_start_entered = true;
        thread.past_global_first_execve = true;
        thread.uncharged_bootstrap_syscalls = 0;
        thread.holds_parent_death_signal = true;
        let parent = Arc::new(Mutex::new(crate::tool_local::ProcessCpuTime::default()));
        thread.parent_process_cpu_time = Some(Arc::clone(&parent));
        let old_mm = thread.mm_id;
        let scratch = Box::leak(Box::new([0_u8; 64]));
        let mut guest = FailedExecGuest {
            config: &config,
            global: &global,
            thread,
            sender: Tid::from_raw(process.as_raw()),
            process: Tid::from_raw(process.as_raw()),
            old_mm,
            errno: Errno::ENOENT,
            backend_refuses: false,
            refusal: None,
            refusal_takes: 0,
            injections: 0,
            requests: Mutex::new(Vec::new()),
            handoff_site: Some(reverie::ExecHandoffSite::new(Pid::from_raw(
                process.as_raw(),
            ))),
            handoffs: Vec::new(),
            scratch: Some(scratch.as_mut_ptr() as usize),
        };
        let result = tool
            .handle_execveat(&mut guest, syscalls::Execveat::new())
            .await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::EOPNOTSUPP))),
            "{result:?}"
        );
        assert_eq!(guest.injections, 0, "no exec was attempted");
        assert!(guest.handoffs.is_empty());
        assert_eq!(guest.thread.mm_id, old_mm);
        assert!(
            guest
                .thread
                .parent_process_cpu_time
                .as_ref()
                .is_some_and(|kept| Arc::ptr_eq(kept, &parent)),
            "the old image runs on without its parent's accounting"
        );
    }

    /// A guest whose backend fails every clone with `errno`, recording a typed
    /// refusal when `backend_refuses`, as an in-guest backend does for a
    /// thread it cannot create.
    struct FailedCloneGuest<'a> {
        config: &'a Config,
        global: &'a GlobalState,
        thread: crate::ThreadState<crate::SeededMode>,
        sender: Tid,
        errno: Errno,
        backend_refuses: bool,
        refusal: Option<reverie::UnsupportedRefusal>,
        refusal_takes: usize,
        injections: usize,
        requests: Mutex<Vec<GlobalRequest>>,
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for FailedCloneGuest<'_> {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            self.requests.lock().unwrap().push(message.2.clone());
            self.global.receive_rpc(self.sender, message).await
        }
        fn config(&self) -> &Config {
            self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for FailedCloneGuest<'_> {
        type Memory = reverie::syscalls::LocalMemory;
        type Stack = FailedExecStack;

        fn tid(&self) -> Tid {
            self.sender
        }
        fn pid(&self) -> Tid {
            self.sender
        }
        fn ppid(&self) -> Option<Tid> {
            None
        }
        fn memory(&self) -> Self::Memory {
            reverie::syscalls::LocalMemory::new()
        }
        fn thread_state(&self) -> &crate::ThreadState<crate::SeededMode> {
            &self.thread
        }
        fn thread_state_mut(&mut self) -> &mut crate::ThreadState<crate::SeededMode> {
            &mut self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("a failed clone must not read registers")
        }
        async fn stack(&mut self) -> Self::Stack {
            panic!("a failed clone must not use a guest stack")
        }
        async fn daemonize(&mut self) {
            panic!("a failed clone must not daemonize")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            assert_eq!(call.number(), syscalls::Sysno::clone);
            self.injections += 1;
            self.refusal = self.backend_refuses.then(|| {
                reverie::UnsupportedRefusal::new(
                    reverie::UnsupportedOperation::NativeExec,
                    self.errno,
                    "this backend cannot create a thread",
                )
            });
            Err(self.errno)
        }
        fn take_unsupported_refusal(&mut self) -> Option<reverie::UnsupportedRefusal> {
            self.refusal_takes += 1;
            self.refusal.take()
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("a failed clone must not retire a live guest")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("a failed clone must not replace the timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("a failed clone must not replace the timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("a failed clone must not sample the clock")
        }
    }

    /// A clone the backend refuses with a typed refusal is refused by the
    /// unsupported-operation policy, never answered with the refusal's errno in
    /// a fail-closed run; a clone that merely fails keeps its errno.
    #[tokio::test]
    async fn backend_clone_refusal_follows_the_unsupported_operation_policy() {
        let process = DetPid::from_raw(23);
        for (errno, backend_refuses, fail_closed, refused, reported) in [
            (Errno::EOPNOTSUPP, true, true, true, false),
            (Errno::EOPNOTSUPP, true, false, false, true),
            (Errno::EAGAIN, false, true, false, false),
            (Errno::EOPNOTSUPP, false, true, false, false),
        ] {
            let mut report = tempfile::tempfile().unwrap();
            let config = Config {
                sequentialize_threads: false,
                panic_on_unsupported_syscalls: fail_closed,
                exit_on_unsupported_syscall: true,
                shutdown_on_unsupported_syscall: false,
                unsupported_syscall_report_fd: Some(report.as_raw_fd()),
                ..Config::default()
            };
            let global = GlobalState::init_global_state(&config).await;
            let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
            let mut thread = crate::ThreadState::<crate::SeededMode>::new(process, &config, ());
            thread.detpid = Some(process);
            let mut guest = FailedCloneGuest {
                config: &config,
                global: &global,
                thread,
                sender: Tid::from_raw(process.as_raw()),
                errno,
                backend_refuses,
                refusal: None,
                refusal_takes: 0,
                injections: 0,
                requests: Mutex::new(Vec::new()),
            };
            let flags = (libc::CLONE_VM
                | libc::CLONE_FS
                | libc::CLONE_FILES
                | libc::CLONE_SIGHAND
                | libc::CLONE_THREAD
                | libc::CLONE_SYSVSEM) as u64;
            let clone = syscalls::Clone::new()
                .with_flags(nix::sched::CloneFlags::from_bits_truncate(flags as _));
            let result = tool
                .handle_clone_family(&mut guest, syscalls::family::CloneFamily::Clone(clone))
                .await;
            match result {
                Err(Error::Tool(error)) if refused => assert_eq!(
                    error
                        .downcast_ref::<crate::UnsupportedSyscallError>()
                        .unwrap()
                        .0,
                    syscalls::Sysno::clone
                ),
                Err(Error::Errno(actual)) if !refused => assert_eq!(actual, errno),
                result => panic!("wrong failed-clone policy: {result:?}"),
            }
            assert_eq!(guest.injections, 1);
            assert_eq!(guest.refusal_takes, 1, "the refusal must be asked for once");
            assert_eq!(guest.refusal, None, "a reported refusal must be taken");
            assert_eq!(guest.thread.clone_flags, None);
            let requests = guest.requests.lock().unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| matches!(request, GlobalRequest::ReportUnsupportedSyscall(name) if name == "clone"))
                    .count(),
                usize::from(reported)
            );
            report.rewind().unwrap();
            let mut aggregate = String::new();
            report.read_to_string(&mut aggregate).unwrap();
            assert_eq!(aggregate, if reported { "clone\n" } else { "" });
        }
    }

    fn bits(signals: &[i32]) -> KernelSigset {
        signals
            .iter()
            .fold(0, |set, &signal| set | kernel_sigset_bit(signal))
    }

    #[test]
    fn a_precise_futex_wait_holds_a_committed_signal_only_if_a_host_timed_source_can_post_it() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        // Nothing committed: SIGCHLD and the host-timed signals are held.
        assert_eq!(futex_wait_held_after_wake(0, 0), chld);
        assert_eq!(futex_wait_held_after_wake(usr1, 0), chld | usr1);
        // A committed SIGCHLD is not held (https://github.com/rrnewton/hermit/issues/4005).
        assert_eq!(futex_wait_held_after_wake(0, chld), 0);
        assert_eq!(futex_wait_held_after_wake(usr1, chld), usr1);
        // Unless a host-timed source can post it too, and a committed
        // host-timed signal stays held.
        assert_eq!(futex_wait_held_after_wake(chld, chld), chld);
        assert_eq!(futex_wait_held_after_wake(usr1, usr1 | chld), usr1);
    }

    #[test]
    fn kernel_signal_state_parses_proc_status() {
        let status = "Name:\tguest\nSigQ:\t1/1024\nSigPnd:\t0000000000000200\n\
                      ShdPnd:\t0000000000000400\nSigBlk:\t0000000000000800\n\
                      SigIgn:\t0000000000001000\nSigCgt:\t0000000000000400\n";
        assert_eq!(
            KernelSignalState::parse_bytes(status.as_bytes()),
            Some(KernelSignalState {
                pending: bits(&[libc::SIGUSR1, libc::SIGSEGV]),
                thread_pending: bits(&[libc::SIGUSR1]),
                shared_pending: bits(&[libc::SIGSEGV]),
                blocked: bits(&[libc::SIGUSR2]),
                ignored: bits(&[libc::SIGPIPE]),
                caught: bits(&[libc::SIGSEGV]),
            })
        );
        // Every line is required: a missing one is not an empty set.
        assert_eq!(
            KernelSignalState::parse_bytes(b"SigPnd:\t0\nShdPnd:\t0\nSigBlk:\t0\nSigIgn:\t0\n"),
            None
        );
        assert_eq!(
            KernelSignalState::parse_bytes(
                b"SigPnd:\tzz\nShdPnd:\t0\nSigBlk:\t0\nSigIgn:\t0\nSigCgt:\t0\n"
            ),
            None
        );
    }

    /// The status of a thread whose name is not UTF-8: `Name:` carries the
    /// raw `comm` bytes, and the ASCII signal lines after it still parse.
    #[test]
    fn kernel_signal_state_parses_a_status_whose_name_is_not_utf8() {
        let status: &[u8] = b"Name:\t\xff\xfeprobe\nSigQ:\t1/1024\n\
                              SigPnd:\t0000000000000200\nShdPnd:\t0000000000000400\n\
                              SigBlk:\t0000000000000800\nSigIgn:\t0000000000001000\n\
                              SigCgt:\t0000000000000400\n";
        assert_eq!(
            KernelSignalState::parse_bytes(status),
            Some(KernelSignalState {
                pending: bits(&[libc::SIGUSR1, libc::SIGSEGV]),
                thread_pending: bits(&[libc::SIGUSR1]),
                shared_pending: bits(&[libc::SIGSEGV]),
                blocked: bits(&[libc::SIGUSR2]),
                ignored: bits(&[libc::SIGPIPE]),
                caught: bits(&[libc::SIGSEGV]),
            })
        );
    }

    #[test]
    fn only_unblocked_caught_or_fatal_signals_interrupt_a_wait() {
        let state = KernelSignalState {
            pending: bits(&[
                libc::SIGUSR1,
                libc::SIGUSR2,
                libc::SIGPIPE,
                libc::SIGTERM,
                libc::SIGCHLD,
                libc::SIGWINCH,
                libc::SIGURG,
                libc::SIGCONT,
            ]),
            blocked: bits(&[libc::SIGUSR2]),
            ignored: bits(&[libc::SIGPIPE]),
            caught: bits(&[libc::SIGUSR1, libc::SIGUSR2, libc::SIGWINCH]),
            ..Default::default()
        };
        // Caught and unblocked (SIGUSR1, SIGWINCH) and default-fatal (SIGTERM) end the
        // wait; blocked (SIGUSR2), ignored (SIGPIPE), and default-ignored ones do not.
        assert_eq!(
            state.pending_interrupting(state.blocked, false),
            bits(&[libc::SIGUSR1, libc::SIGWINCH, libc::SIGTERM])
        );
        // The mask the guest had when the wait began decides, not the current one.
        assert_eq!(
            state.pending_interrupting(0, false),
            bits(&[libc::SIGUSR1, libc::SIGUSR2, libc::SIGWINCH, libc::SIGTERM])
        );
        let interrupting = state.interrupting(state.blocked);
        assert_ne!(interrupting & kernel_sigset_bit(libc::SIGKILL), 0);
        assert_ne!(interrupting & kernel_sigset_bit(libc::SIGSTOP), 0);
        assert_eq!(
            interrupting & kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32),
            0
        );
        assert_eq!(kernel_sigset_bit(0), 0);
        assert_eq!(kernel_sigset_bit(65), 0);
    }

    /// A wait whose restart starts its relative timeout again does not end for a
    /// default `SIGTSTP`, `SIGTTIN`, or `SIGTTOU`, which Linux discards in an
    /// orphaned process group; every other wait still does. `SIGSTOP`, a caught
    /// stop signal, and a fatal signal end both kinds, and an ignored stop signal
    /// ends neither (review of https://github.com/rrnewton/hermit/pull/3361 at
    /// `cbb36408`, finding 4).
    #[test]
    fn a_rearming_wait_is_not_ended_by_a_default_job_control_stop() {
        let stops = bits(&[libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU]);
        let state = KernelSignalState {
            pending: stops | bits(&[libc::SIGSTOP, libc::SIGTERM]),
            ..Default::default()
        };
        assert_eq!(state.default_job_control_stops(), stops);
        assert_eq!(state.pending_interrupting(0, false), state.pending);
        assert_eq!(
            state.pending_interrupting(0, true),
            bits(&[libc::SIGSTOP, libc::SIGTERM])
        );
        let rearming = state.interrupting_wait(0, true);
        assert_eq!(rearming & stops, 0);
        assert_eq!(rearming, state.interrupting(0) & !stops);

        // A handler makes SIGTSTP an ordinary caught signal, and SIG_IGN takes
        // SIGTTIN out of every wait; SIGTTOU keeps its default action.
        let state = KernelSignalState {
            pending: stops,
            caught: bits(&[libc::SIGTSTP]),
            ignored: bits(&[libc::SIGTTIN]),
            ..Default::default()
        };
        assert_eq!(state.default_job_control_stops(), bits(&[libc::SIGTTOU]));
        assert_eq!(state.pending_interrupting(0, true), bits(&[libc::SIGTSTP]));
        assert_eq!(
            state.pending_interrupting(0, false),
            bits(&[libc::SIGTSTP, libc::SIGTTOU])
        );
        // The mask still decides first.
        assert_eq!(state.pending_interrupting(bits(&[libc::SIGTSTP]), true), 0);
    }

    #[test]
    fn kernel_blocked_mask_preserves_libc_signal_membership() {
        let mask = blocked_signal_mask();
        let mut libc_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigfillset(&mut libc_mask);
            libc::sigdelset(&mut libc_mask, reverie::PERF_EVENT_SIGNAL as i32);
        }
        for raw_signal in 1..=KernelSigset::BITS as i32 {
            assert_eq!(
                signal_is_blocked(&mask, SigWrapper(raw_signal)),
                unsafe { libc::sigismember(&libc_mask, raw_signal) == 1 },
                "signal {raw_signal} membership changed while converting to the kernel ABI"
            );
        }
    }

    #[test]
    fn clone_without_child_cleartid_does_not_register_the_pointer() {
        assert_eq!(
            child_tid_clear_address(CloneFlags::CLONE_CHILD_SETTID, 0x1234),
            0
        );
    }

    #[test]
    fn clone_with_child_cleartid_registers_the_pointer() {
        assert_eq!(
            child_tid_clear_address(CloneFlags::CLONE_CHILD_CLEARTID, 0x1234),
            0x1234
        );
    }

    #[test]
    fn linux_default_dispositions_that_do_not_interrupt_child_waits() {
        for signal in [libc::SIGCHLD, libc::SIGCONT, libc::SIGURG, libc::SIGWINCH] {
            assert!(signal_default_disposition_does_not_interrupt_child_wait(
                SigWrapper(signal)
            ));
        }
        for signal in [libc::SIGALRM, libc::SIGSTOP, libc::SIGUSR1] {
            assert!(!signal_default_disposition_does_not_interrupt_child_wait(
                SigWrapper(signal)
            ));
        }
    }

    /// Only a serialized run on a backend whose kernel signal state is the
    /// guest's own, with no gdbserver attached, retires threads at a fatal
    /// delivery.
    #[test]
    fn only_serialized_ptrace_runs_without_a_gdbserver_retire_at_a_fatal_delivery() {
        let ptrace = Config {
            sequentialize_threads: true,
            ..Config::default()
        }
        .with_backend(|backend| *backend = reverie::BackendCapabilities::PTRACE);
        assert!(retires_others_at_fatal_delivery(&ptrace));
        for (case, cfg) in [
            (
                "gdbserver",
                Config {
                    gdbserver: true,
                    ..ptrace.clone()
                },
            ),
            (
                "unserialized",
                Config {
                    sequentialize_threads: false,
                    ..ptrace.clone()
                },
            ),
            (
                "DBT",
                ptrace
                    .clone()
                    .with_backend(|backend| *backend = reverie::BackendCapabilities::DBT),
            ),
        ] {
            assert!(!retires_others_at_fatal_delivery(&cfg), "{case}");
        }
    }

    /// A delivery stop's signal ends the process only when it is unblocked
    /// and left at a default that terminates or dumps core.
    #[test]
    fn only_an_unblocked_default_fatal_delivery_ends_the_process() {
        let abrt = kernel_sigset_bit(libc::SIGABRT);
        let default = KernelSignalState::default();
        assert!(default.delivery_carries_out_a_fatal_default(libc::SIGABRT));
        assert!(default.delivery_carries_out_a_fatal_default(libc::SIGSEGV));
        for signal in [libc::SIGCHLD, libc::SIGWINCH, libc::SIGTSTP, libc::SIGCONT] {
            assert!(
                !default.delivery_carries_out_a_fatal_default(signal),
                "{signal}"
            );
        }
        for state in [
            KernelSignalState {
                blocked: abrt,
                ..Default::default()
            },
            KernelSignalState {
                caught: abrt,
                ..Default::default()
            },
            KernelSignalState {
                ignored: abrt,
                ..Default::default()
            },
        ] {
            assert!(
                !state.delivery_carries_out_a_fatal_default(libc::SIGABRT),
                "{state:?}"
            );
        }
    }

    /// signal(7): the signals whose default action is to terminate or dump
    /// core end the process; those ignored, stopping or continuing by
    /// default do not, and SIGKILL never reaches a delivery callback
    /// (https://github.com/rrnewton/hermit/issues/4278).
    #[test]
    fn default_actions_that_end_the_process() {
        for signal in [
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGABRT,
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGFPE,
            libc::SIGILL,
            libc::SIGPIPE,
            libc::SIGALRM,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGRTMIN(),
            libc::SIGRTMAX(),
        ] {
            assert!(
                signal_default_action_ends_the_process(SigWrapper(signal)),
                "{signal}"
            );
        }
        for signal in [
            libc::SIGCHLD,
            libc::SIGCONT,
            libc::SIGURG,
            libc::SIGWINCH,
            libc::SIGSTOP,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGKILL,
        ] {
            assert!(
                !signal_default_action_ends_the_process(SigWrapper(signal)),
                "{signal}"
            );
        }
    }

    #[test]
    fn uncatchable_signals_do_not_require_a_sigaction_query() {
        assert!(signal_has_uncatchable_default_disposition(SigWrapper(
            libc::SIGKILL
        )));
        assert!(signal_has_uncatchable_default_disposition(SigWrapper(
            libc::SIGSTOP
        )));
        assert!(!signal_has_uncatchable_default_disposition(SigWrapper(
            libc::SIGUSR1
        )));
    }

    #[test]
    fn waitid_ready_child_wins_when_scheduler_also_reports_a_signal() {
        assert_eq!(
            exact_wait_poll_decision(true, true, Some(ExactChildWaitState::Running)),
            ExactWaitPollDecision::ChildReady
        );
        assert_eq!(
            exact_wait_poll_decision(false, true, Some(ExactChildWaitState::LogicallyExited)),
            ExactWaitPollDecision::ReapAfterLogicalExit
        );
        assert_eq!(
            exact_wait_poll_decision(false, true, Some(ExactChildWaitState::PhysicalExitPending)),
            ExactWaitPollDecision::AwaitPhysicalExit
        );
        assert_eq!(
            exact_wait_poll_decision(false, true, Some(ExactChildWaitState::Running)),
            ExactWaitPollDecision::Interrupted
        );
        assert_eq!(
            exact_wait_poll_decision(false, false, Some(ExactChildWaitState::Running)),
            ExactWaitPollDecision::Retry
        );
    }

    #[test]
    fn wait4_argument_validation_follows_linux_precedence() {
        let valid_bits = [0, 1, 3, 29, 30, 31];
        for bit in valid_bits {
            let options = WaitPidFlag::from_bits_retain((1_u32 << bit) as libc::c_int);
            assert_eq!(validate_wait4_arguments(-1, options), Ok(()), "bit {bit}");
        }

        for bit in (0..u32::BITS).filter(|bit| !valid_bits.contains(bit)) {
            let options = WaitPidFlag::from_bits_retain((1_u32 << bit) as libc::c_int);
            assert_eq!(
                validate_wait4_arguments(-1, options),
                Err(Errno::EINVAL),
                "bit {bit}"
            );
        }

        // Only INT_MIN is refused: every other pid, including the nearest
        // process-group selector, must still reach the wait.
        for pid in [libc::pid_t::MIN + 1, -2, 0, 1, libc::pid_t::MAX] {
            assert_eq!(
                validate_wait4_arguments(pid, WaitPidFlag::empty()),
                Ok(()),
                "pid {pid}"
            );
        }
        assert_eq!(
            validate_wait4_arguments(libc::pid_t::MIN, WaitPidFlag::empty()),
            Err(Errno::ESRCH)
        );
        assert_eq!(
            validate_wait4_arguments(libc::pid_t::MIN, WaitPidFlag::from_bits_retain(0x10)),
            Err(Errno::EINVAL),
            "invalid options must win over the INT_MIN selector"
        );
    }

    #[test]
    fn stale_any_child_preserves_interrupt_until_no_ready_child_remains() {
        let next_child = DetPid::from_raw(200);

        assert!(
            !stale_any_wait_must_interrupt(true, Some(next_child), true),
            "another ready child must retain child-ready precedence"
        );
        assert!(
            stale_any_wait_must_interrupt(true, None, true),
            "a pending signal must interrupt before the wait parks again"
        );
        assert!(!stale_any_wait_must_interrupt(false, None, true));
        assert!(
            !stale_any_wait_must_interrupt(true, None, false),
            "the last child already reaped answers ECHILD, not an interrupt"
        );
    }

    #[test]
    fn ioprio_query_reports_fixed_raw_and_effective_defaults() {
        assert_eq!(virtual_ioprio(IOPRIO_WHO_PROCESS), Ok(0));
        assert_eq!(
            virtual_ioprio(IOPRIO_WHO_PGRP),
            Ok(i64::from(IOPRIO_DEFAULT_EFFECTIVE))
        );
        assert_eq!(
            virtual_ioprio(IOPRIO_WHO_USER),
            Ok(i64::from(IOPRIO_DEFAULT_EFFECTIVE))
        );
        assert_eq!(virtual_ioprio(0), Err(Errno::EINVAL));
        assert_eq!(virtual_ioprio(4), Err(Errno::EINVAL));
    }

    #[test]
    fn waitid_siginfo_canonicalization_clears_only_cpu_accounting() {
        let mut info = GuestSiginfo::sigchld_for_test(libc::CLD_EXITED, 123, 456, 7, [8, 9]);
        let before = *info.bytes();

        info.clear_cpu_accounting();

        assert_eq!(info.signo(), libc::SIGCHLD);
        assert_eq!(info.code(), libc::CLD_EXITED);
        assert_eq!(info.pid(), 123);
        let changed: Vec<u8> = (0..before.len())
            .filter(|&byte| before[byte] != info.bytes()[byte])
            .map(|byte| before[byte])
            .collect();
        // Only the two eight-byte CPU-time fields change: utime held 8 and
        // stime 9, one nonzero byte each.
        assert_eq!(changed, [8, 9], "the low bytes of utime and stime");
    }

    #[test]
    fn wait_status_rollup_only_accepts_process_termination() {
        assert!(wait_status_is_termination(0));
        assert!(wait_status_is_termination(libc::SIGTERM));
        assert!(!wait_status_is_termination((libc::SIGSTOP << 8) | 0x7f));
        assert!(!wait_status_is_termination(0xffff));

        assert!(waitid_code_is_termination(libc::CLD_EXITED));
        assert!(waitid_code_is_termination(libc::CLD_KILLED));
        assert!(waitid_code_is_termination(libc::CLD_DUMPED));
        assert!(!waitid_code_is_termination(libc::CLD_STOPPED));
        assert!(!waitid_code_is_termination(libc::CLD_CONTINUED));
        assert!(!waitid_code_is_termination(libc::CLD_TRAPPED));
    }

    /// `do_futex` (kernel/futex/syscalls.c): FUTEX_CLOCK_REALTIME only with
    /// FUTEX_WAIT_BITSET, FUTEX_WAIT_REQUEUE_PI or FUTEX_LOCK_PI2, else -ENOSYS;
    /// the removed FUTEX_FD and unknown commands are -ENOSYS; the requeue-PI
    /// commands are refused by name; the rest, the PI lock commands included,
    /// are emulated (https://github.com/rrnewton/hermit/issues/3958).
    #[test]
    fn futex_commands_are_classified_as_linux_dispatches_them() {
        use FutexCommand::*;
        let private = libc::FUTEX_PRIVATE_FLAG;
        let realtime = libc::FUTEX_CLOCK_REALTIME;
        for cmd in [
            libc::FUTEX_WAIT,
            libc::FUTEX_WAIT_BITSET,
            libc::FUTEX_WAKE,
            libc::FUTEX_WAKE_BITSET,
            libc::FUTEX_REQUEUE,
            libc::FUTEX_CMP_REQUEUE,
            libc::FUTEX_WAKE_OP,
        ] {
            assert_eq!(classify_futex_command(cmd), Served, "cmd {cmd}");
            assert_eq!(classify_futex_command(cmd | private), Served, "cmd {cmd}");
        }
        assert_eq!(
            classify_futex_command(libc::FUTEX_WAIT_BITSET | realtime),
            Served
        );
        for cmd in [
            libc::FUTEX_WAIT,
            libc::FUTEX_WAKE,
            libc::FUTEX_REQUEUE,
            libc::FUTEX_WAKE_OP,
        ] {
            assert_eq!(classify_futex_command(cmd | realtime), NoSys, "cmd {cmd}");
        }
        for cmd in [libc::FUTEX_FD, 14, 99, libc::FUTEX_CMD_MASK] {
            assert_eq!(classify_futex_command(cmd), NoSys, "cmd {cmd}");
        }
        for cmd in [
            libc::FUTEX_LOCK_PI,
            libc::FUTEX_LOCK_PI2,
            libc::FUTEX_TRYLOCK_PI,
            libc::FUTEX_UNLOCK_PI,
        ] {
            assert_eq!(classify_futex_command(cmd), Served, "cmd {cmd}");
            assert_eq!(classify_futex_command(cmd | private), Served, "cmd {cmd}");
        }
        assert_eq!(
            classify_futex_command(libc::FUTEX_LOCK_PI2 | realtime),
            Served
        );
        for cmd in [
            libc::FUTEX_LOCK_PI,
            libc::FUTEX_TRYLOCK_PI,
            libc::FUTEX_UNLOCK_PI,
        ] {
            assert_eq!(classify_futex_command(cmd | realtime), NoSys, "cmd {cmd}");
        }
        assert_eq!(
            classify_futex_command(libc::FUTEX_WAIT_REQUEUE_PI | realtime),
            RequeuePi("FUTEX_WAIT_REQUEUE_PI")
        );
        for (cmd, name) in [
            (libc::FUTEX_WAIT_REQUEUE_PI, "FUTEX_WAIT_REQUEUE_PI"),
            (libc::FUTEX_CMP_REQUEUE_PI, "FUTEX_CMP_REQUEUE_PI"),
        ] {
            assert_eq!(classify_futex_command(cmd), RequeuePi(name));
        }
        assert_eq!(
            classify_futex_command(libc::FUTEX_CMP_REQUEUE_PI | realtime),
            NoSys
        );
    }

    /// `futex_init_timeout` and `do_futex` (kernel/futex/syscalls.c:114-116,
    /// 147-157 at v6.16): FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's,
    /// FUTEX_LOCK_PI's and FUTEX_LOCK_PI2's are absolute. FUTEX_LOCK_PI's is
    /// always on CLOCK_REALTIME, the others' only with FUTEX_CLOCK_REALTIME.
    #[test]
    fn futex_deadlines_are_measured_as_linux_measures_them() {
        let one_second = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        let realtime = libc::FUTEX_CLOCK_REALTIME;
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT, one_second),
            Ok(FutexTimeout::Relative(1_000_000_000))
        );
        for cmd in [
            libc::FUTEX_WAIT_BITSET,
            libc::FUTEX_LOCK_PI,
            libc::FUTEX_LOCK_PI2,
            libc::FUTEX_LOCK_PI | libc::FUTEX_PRIVATE_FLAG,
        ] {
            assert_eq!(
                parse_futex_timeout(cmd, one_second),
                Ok(FutexTimeout::Absolute(LogicalTime::from_nanos(
                    1_000_000_000
                ))),
                "cmd {cmd}"
            );
        }
        assert_eq!(
            futex_deadline_clock(libc::FUTEX_LOCK_PI),
            syscalls::ClockId::CLOCK_REALTIME
        );
        assert_eq!(
            futex_deadline_clock(libc::FUTEX_LOCK_PI2),
            syscalls::ClockId::CLOCK_MONOTONIC
        );
        assert_eq!(
            futex_deadline_clock(libc::FUTEX_LOCK_PI2 | realtime),
            syscalls::ClockId::CLOCK_REALTIME
        );
        assert_eq!(
            futex_deadline_clock(libc::FUTEX_WAIT_BITSET),
            syscalls::ClockId::CLOCK_MONOTONIC
        );
    }

    /// FUTEX_WAKE_OP's encoding, as `futex_atomic_op_inuser` decodes it: 12-bit
    /// signed arguments, the shift flag (with an out-of-range shift masked to
    /// 0..31), and -ENOSYS for an unknown operation or comparison.
    /// An injected probe's futex op, uaddr, uaddr2, val and val3.
    type ProbeArgs = (i32, usize, usize, i32, i32);

    /// A guest standing in for the kernel: each injected probe is recorded and
    /// answered with the next scripted result.
    struct ScriptedProbes {
        answers: std::collections::VecDeque<Result<i64, Errno>>,
        probes: Vec<ProbeArgs>,
    }

    impl ScriptedProbes {
        fn inject(&mut self, probe: syscalls::Futex) -> KeyProbeAnswer<'_> {
            self.probes.push((
                probe.futex_op(),
                probe.uaddr().map_or(0, AddrMut::as_raw),
                probe.uaddr2().map_or(0, AddrMut::as_raw),
                probe.val(),
                probe.val3(),
            ));
            let answer = self
                .answers
                .pop_front()
                .expect("the probe was injected more often than scripted");
            Box::pin(async move { answer })
        }
    }

    fn run_scripted(
        access: KeyAccess,
        answer: Result<i64, Errno>,
    ) -> (SharedKeyProbe, Vec<ProbeArgs>) {
        let mut guest = ScriptedProbes {
            answers: [answer].into_iter().collect(),
            probes: Vec::new(),
        };
        let result = futures::executor::block_on(run_shared_futex_key_probe(
            &mut guest,
            shared_futex_key_probe(0x1000, access),
            access,
            |guest, probe| guest.inject(probe),
        ));
        (result, guest.probes)
    }

    /// The shared-key admission probe is injected exactly once
    /// (https://github.com/rrnewton/hermit/pull/4020). When a signal stops it
    /// before it runs (`Guest::inject` returns ERESTARTSYS, or EINTR), it is not
    /// injected again, because Reverie holds that signal in a single slot that a
    /// second interruption would overwrite, and the interruption is reported as
    /// such: never as an admitted key and never as the guest's errno. The
    /// caller stops the run by name on it. The kernel's own answers keep their
    /// meaning: 0 admits, ENOSYS admits only a WRITE key, EFAULT is the
    /// guest's.
    #[test]
    fn an_interrupted_shared_key_probe_is_never_retried_or_taken_as_an_answer() {
        let read = (libc::FUTEX_REQUEUE, 0x1000, 0x1000, 0, 0);
        let write = (
            libc::FUTEX_WAKE_OP,
            0x1000,
            0x1000,
            0,
            (7 << 28) | (1 << 12),
        );
        for (access, args) in [(KeyAccess::Read, read), (KeyAccess::Write, write)] {
            for errno in [Errno::ERESTARTSYS, Errno::EINTR] {
                assert_eq!(
                    run_scripted(access, Err(errno)),
                    (SharedKeyProbe::Interrupted(errno), vec![args]),
                    "{access:?} {errno}"
                );
            }
            assert_eq!(
                run_scripted(access, Ok(0)),
                (SharedKeyProbe::Admitted, vec![args])
            );
            assert_eq!(
                run_scripted(access, Err(Errno::EFAULT)),
                (SharedKeyProbe::Refused(Errno::EFAULT), vec![args])
            );
        }
        assert_eq!(
            run_scripted(KeyAccess::Read, Err(Errno::ENOSYS)),
            (SharedKeyProbe::Refused(Errno::ENOSYS), vec![read])
        );
        assert_eq!(
            run_scripted(KeyAccess::Write, Err(Errno::ENOSYS)),
            (SharedKeyProbe::Admitted, vec![write])
        );
    }

    #[test]
    fn futex_wake_op_decodes_and_applies_as_linux() {
        let encode = |op: u32, cmp: u32, oparg: u32, cmparg: u32| {
            ((op & 0xf) << 28) | ((cmp & 0xf) << 24) | ((oparg & 0xfff) << 12) | (cmparg & 0xfff)
        };
        let set5_eq0 = FutexWakeOp::decode(encode(FUTEX_OP_SET, FUTEX_OP_CMP_EQ, 5, 0));
        assert_eq!(set5_eq0.apply(0), Some(5));
        assert_eq!(set5_eq0.compare(0), Some(true));
        assert_eq!(set5_eq0.compare(1), Some(false));
        let add_minus1 = FutexWakeOp::decode(encode(FUTEX_OP_ADD, FUTEX_OP_CMP_LT, 0xfff, 0x800));
        assert_eq!(add_minus1.apply(10), Some(9));
        assert_eq!(add_minus1.apply(i32::MIN), Some(i32::MAX));
        assert_eq!(add_minus1.compare(-2048), Some(false));
        assert_eq!(add_minus1.compare(-2049), Some(true));
        let or = FutexWakeOp::decode(encode(FUTEX_OP_OR, FUTEX_OP_CMP_NE, 0b100, 7));
        assert_eq!(or.apply(0b011), Some(0b111));
        assert_eq!(or.compare(7), Some(false));
        let andn = FutexWakeOp::decode(encode(FUTEX_OP_ANDN, FUTEX_OP_CMP_GE, 0b110, 3));
        assert_eq!(andn.apply(0b111), Some(0b001));
        assert_eq!(andn.compare(3), Some(true));
        let xor = FutexWakeOp::decode(encode(FUTEX_OP_XOR, FUTEX_OP_CMP_LE, 0xff, 0));
        assert_eq!(xor.apply(0x0f), Some(0xf0));
        assert_eq!(xor.compare(1), Some(false));
        let shift = FutexWakeOp::decode(encode(
            FUTEX_OP_OPARG_SHIFT | FUTEX_OP_OR,
            FUTEX_OP_CMP_GT,
            3,
            0,
        ));
        assert_eq!(shift.apply(0), Some(8));
        assert_eq!(shift.compare(1), Some(true));
        // A shift of -1 (0xfff) is masked to 31, as Linux does.
        let masked = FutexWakeOp::decode(encode(FUTEX_OP_OPARG_SHIFT | FUTEX_OP_SET, 0, 0xfff, 0));
        assert_eq!(masked.apply(0), Some(i32::MIN));
        let unknown_op = FutexWakeOp::decode(encode(7, FUTEX_OP_CMP_EQ, 1, 0));
        assert!(!unknown_op.has_known_operation());
        assert_eq!(unknown_op.apply(0), None);
        let unknown_cmp = FutexWakeOp::decode(encode(FUTEX_OP_SET, 6, 1, 0));
        assert!(unknown_cmp.has_known_operation());
        assert_eq!(unknown_cmp.compare(0), None);
    }

    #[test]
    fn futex_timeout_units_and_modes_match_linux() {
        let timeout = Timespec {
            tv_sec: 2,
            tv_nsec: 3,
        };
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT, timeout),
            Ok(FutexTimeout::Relative(2_000_000_003))
        );
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT_BITSET, timeout),
            Ok(FutexTimeout::Absolute(LogicalTime::from_nanos(
                2_000_000_003
            )))
        );
        // The command bits must be matched after masking off FUTEX_PRIVATE_FLAG
        // (and FUTEX_CLOCK_REALTIME): a private FUTEX_WAIT_BITSET still uses an
        // absolute deadline, and a private FUTEX_WAIT still uses a relative one.
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT_BITSET | libc::FUTEX_PRIVATE_FLAG, timeout),
            Ok(FutexTimeout::Absolute(LogicalTime::from_nanos(
                2_000_000_003
            )))
        );
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG, timeout),
            Ok(FutexTimeout::Relative(2_000_000_003))
        );
    }

    #[test]
    fn absolute_futex_timeout_is_rebased_to_logical_time() {
        let logical_now = LogicalTime::from_secs(100);
        let clock_now = LogicalTime::from_secs(5_000);
        let deadline = clock_now + Duration::from_millis(100);
        assert_eq!(
            rebase_absolute_timeout(deadline, clock_now, logical_now),
            logical_now + Duration::from_millis(100)
        );
        assert_eq!(
            rebase_absolute_timeout(
                clock_now - LogicalTime::from_nanos(1),
                clock_now,
                logical_now
            ),
            logical_now
        );
    }

    #[test]
    fn absolute_futex_timeout_detects_host_and_logical_clock_domains() {
        let host_monotonic_now = LogicalTime::from_secs(374_766);
        let logical_now = LogicalTime::from_secs(1_640_995_199);
        let delta = Duration::from_millis(100);

        assert!(absolute_timeout_uses_host_clock(
            host_monotonic_now + delta,
            host_monotonic_now,
            logical_now
        ));
        assert!(!absolute_timeout_uses_host_clock(
            logical_now + delta,
            host_monotonic_now,
            logical_now
        ));

        let host_realtime_now = LogicalTime::from_secs(1_785_142_800);
        assert!(absolute_timeout_uses_host_clock(
            host_realtime_now + delta,
            host_realtime_now,
            logical_now
        ));
    }

    /// Linux's `futex_init_timeout` refuses only an invalid timespec, and
    /// `timespec64_to_ktime` clamps a valid one beyond `KTIME_MAX` instead of
    /// refusing it (Codex re-check of https://github.com/rrnewton/hermit/pull/4061).
    #[test]
    fn futex_timeout_clamps_a_huge_valid_timespec_like_ktime() {
        let huge = Timespec {
            tv_sec: libc::time_t::MAX,
            tv_nsec: 0,
        };
        assert!(futex_timespec_is_valid(huge));
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT, huge),
            Ok(FutexTimeout::Relative(FUTEX_KTIME_MAX_NANOS))
        );
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT_BITSET, huge),
            Ok(FutexTimeout::Absolute(LogicalTime::from_nanos(
                FUTEX_KTIME_MAX_NANOS
            )))
        );
        let at_ktime_sec_max = Timespec {
            tv_sec: (FUTEX_KTIME_MAX_NANOS / 1_000_000_000) as libc::time_t,
            tv_nsec: 0,
        };
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT, at_ktime_sec_max),
            Ok(FutexTimeout::Relative(FUTEX_KTIME_MAX_NANOS))
        );
        let just_below = Timespec {
            tv_sec: (FUTEX_KTIME_MAX_NANOS / 1_000_000_000 - 1) as libc::time_t,
            tv_nsec: 999_999_999,
        };
        assert_eq!(
            parse_futex_timeout(libc::FUTEX_WAIT, just_below),
            Ok(FutexTimeout::Relative(
                (FUTEX_KTIME_MAX_NANOS / 1_000_000_000) * 1_000_000_000 - 1
            ))
        );
        for invalid in [(-1, 0), (0, -1), (0, 1_000_000_000)] {
            assert!(!futex_timespec_is_valid(Timespec {
                tv_sec: invalid.0,
                tv_nsec: invalid.1,
            }));
        }
    }

    #[test]
    fn futex_timeout_rejects_invalid_timespecs() {
        assert_eq!(
            parse_futex_timeout(
                libc::FUTEX_WAIT,
                Timespec {
                    tv_sec: -1,
                    tv_nsec: 0,
                },
            ),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            parse_futex_timeout(
                libc::FUTEX_WAIT_BITSET,
                Timespec {
                    tv_sec: 0,
                    tv_nsec: 1_000_000_000,
                },
            ),
            Err(Errno::EINVAL)
        );
    }

    /// Under `hermit record` with real time, the host deadline of an absolute
    /// `CLOCK_REALTIME` futex timeout is never early: when `CLOCK_MONOTONIC`
    /// reaches it, `CLOCK_REALTIME` has reached the guest's absolute
    /// deadline. Linux never ends such a wait before its deadline on its own
    /// clock. Fake host clocks, realtime a fixed offset ahead of monotonic,
    /// share one tick of 1 ms that passes at every read, and the reads are
    /// made in the order `futex_host_deadline_reads` gives, as
    /// `Detcore::futex_host_deadline` makes them. Monotonic read first and
    /// realtime second puts the deadline one tick early, so this fails on
    /// that order; realtime read first puts it one tick late, which Linux
    /// allows.
    #[test]
    fn absolute_realtime_futex_host_deadline_is_never_early() {
        const TICK_NS: u64 = 1_000_000;
        const REALTIME_AHEAD_NS: u64 = 1_700_000_000_000_000_000;
        let clock = syscalls::ClockId::CLOCK_REALTIME;
        let mut monotonic: u64 = 5_000_000_000;
        // Ten seconds ahead on the realtime clock.
        let absolute = REALTIME_AHEAD_NS + monotonic + 10_000_000_000;
        let timeout = FutexTimeout::Absolute(LogicalTime::from_nanos(absolute));
        let mut readings = HostClockReadings::default();
        for &read in futex_host_deadline_reads(timeout, clock) {
            monotonic += TICK_NS;
            let value = match read {
                HostClock::Monotonic => monotonic,
                HostClock::Realtime => monotonic + REALTIME_AHEAD_NS,
            };
            readings.set(read, value);
        }
        assert!(
            readings.monotonic.is_some() && readings.realtime.is_some(),
            "an absolute realtime deadline reads both clocks: {readings:?}"
        );
        let host_deadline = futex_host_deadline_from(timeout, clock, readings);
        let realtime_at_host_deadline = host_deadline + REALTIME_AHEAD_NS;
        assert!(
            realtime_at_host_deadline >= absolute,
            "the host deadline is {} ns early: CLOCK_REALTIME reads {realtime_at_host_deadline} \
             when CLOCK_MONOTONIC reaches it, before the absolute deadline {absolute}",
            absolute - realtime_at_host_deadline
        );
    }

    /// `futex_host_deadline_from` keeps the arithmetic each timeout kind had
    /// before the reads were split from it, and the single-clock kinds keep
    /// their one `CLOCK_MONOTONIC` read: a relative timeout adds its duration
    /// to it; an absolute `CLOCK_MONOTONIC` one is its own deadline; an
    /// absolute `CLOCK_REALTIME` one adds the time to its deadline from the
    /// realtime reading, none for a deadline already past.
    #[test]
    fn futex_host_deadline_arithmetic_per_timeout_kind() {
        let monotonic = syscalls::ClockId::CLOCK_MONOTONIC;
        let realtime = syscalls::ClockId::CLOCK_REALTIME;
        let readings = HostClockReadings {
            monotonic: Some(7_000),
            realtime: Some(1_000_000),
        };
        let relative = FutexTimeout::Relative(500);
        let absolute = |ns| FutexTimeout::Absolute(LogicalTime::from_nanos(ns));
        for clock in [monotonic, realtime] {
            assert_eq!(
                futex_host_deadline_reads(relative, clock),
                &[HostClock::Monotonic][..]
            );
            assert_eq!(futex_host_deadline_from(relative, clock, readings), 7_500);
        }
        assert_eq!(
            futex_host_deadline_reads(absolute(9_000), monotonic),
            &[HostClock::Monotonic][..]
        );
        assert_eq!(
            futex_host_deadline_from(absolute(9_000), monotonic, readings),
            9_000
        );
        assert_eq!(
            futex_host_deadline_from(absolute(1_002_000), realtime, readings),
            9_000
        );
        assert_eq!(
            futex_host_deadline_from(absolute(999_000), realtime, readings),
            7_000
        );
    }

    // The expectations below are not guesses at the kernel's behaviour: each is
    // a row measured natively on this host (Linux 6.19, x86-64) with a raw
    // `sched_setattr` probe. Where a row differs from what the handler used to
    // do, the difference is called out.

    /// A well-formed VER0 SCHED_OTHER descriptor, as the decoded fields.
    fn plain_attr() -> SchedAttrFields {
        SchedAttrFields {
            policy: 0,
            sched_flags: 0,
            priority: 0,
            runtime: 0,
            deadline: 0,
            period: 0,
        }
    }

    #[test]
    fn size_zero_is_a_well_formed_ver0_request() {
        // ABI compatibility quirk: `if (!size) size = SCHED_ATTR_SIZE_VER0;`.
        // Measured native: ret 0. PR #2288 returned E2BIG.
        assert_eq!(sched_attr_effective_size(0), Ok(SCHED_ATTR_SIZE_VER0));
    }

    #[test]
    fn size_below_ver0_or_past_a_page_is_too_big() {
        // Measured native: size 1, 47 and 4097 all give E2BIG.
        assert_eq!(sched_attr_effective_size(1), Err(()));
        assert_eq!(sched_attr_effective_size(SCHED_ATTR_SIZE_VER0 - 1), Err(()));
        assert_eq!(
            sched_attr_effective_size(sched_attr_max_size() + 1),
            Err(())
        );
    }

    #[test]
    fn size_from_ver0_through_one_page_is_accepted_unchanged() {
        // Measured native: 48, 56, 57 and 4096 all give ret 0.
        for size in [
            SCHED_ATTR_SIZE_VER0,
            SCHED_ATTR_SIZE_VER1,
            SCHED_ATTR_SIZE_VER1 + 1,
            sched_attr_max_size(),
        ] {
            assert_eq!(sched_attr_effective_size(size), Ok(size), "size {}", size);
        }
    }

    #[test]
    fn sched_ext_is_a_valid_policy_and_sched_iso_is_not() {
        // Measured native: policy 7 gives ret 0; policy 4 gives EINVAL. PR
        // #2288 refused 7.
        assert!(is_valid_sched_policy(SCHED_EXT), "SCHED_EXT is accepted");
        assert!(!is_valid_sched_policy(4), "SCHED_ISO is reserved");
        for policy in [0, 1, 2, 3, 5, 6] {
            assert!(is_valid_sched_policy(policy), "policy {}", policy);
        }
        // Measured native: policy 8 and 99 both give EINVAL.
        for policy in [8, 99] {
            assert!(!is_valid_sched_policy(policy), "policy {}", policy);
        }
    }

    // ---- which side of the pid lookup each rule falls on --------------------
    // The kernel resolves the pid between `sched_setattr()` and
    // `__sched_setscheduler()`, so a request naming a nonexistent pid reports
    // ESRCH for every rule on the far side and its own errno for every rule on
    // the near side. Measured natively with pid 0x3fffffff:
    //     bad sched_flags    -> ESRCH    (far side)
    //     bad priority       -> ESRCH    (far side)
    //     negative policy    -> EINVAL   (near side)
    //     util-clamp size 48 -> EINVAL   (near side)
    // The split between the two functions below is exactly that boundary.

    #[test]
    fn util_clamp_size_rule_is_decided_before_the_pid_lookup() {
        // Measured native: EINVAL even with a nonexistent pid.
        let mut attr = plain_attr();
        attr.sched_flags = SCHED_FLAG_UTIL_CLAMP_MIN;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &attr),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER1, &attr),
            Ok(())
        );
        // ...and it is not re-decided on the far side.
        assert_eq!(validate_sched_attr_after_lookup(&attr), Ok(()));
    }

    #[test]
    fn a_negative_policy_is_decided_before_the_pid_lookup() {
        // Measured native: EINVAL even with a nonexistent pid, and EINVAL with
        // KEEP_POLICY too -- the signed test sits above the substitution.
        let mut attr = plain_attr();
        attr.policy = 0x8000_0000;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &attr),
            Err(Errno::EINVAL)
        );
        attr.sched_flags = SCHED_FLAG_KEEP_POLICY;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &attr),
            Err(Errno::EINVAL),
            "KEEP_POLICY must not hide a negative policy"
        );
    }

    #[test]
    fn policy_and_flag_rules_are_decided_after_the_pid_lookup() {
        // Measured native: with a nonexistent pid both of these report ESRCH,
        // so neither may be decided on the near side.
        let mut bad_policy = plain_attr();
        bad_policy.policy = 99;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &bad_policy),
            Ok(()),
            "an undefined policy must survive the near side so ESRCH can win"
        );
        assert_eq!(
            validate_sched_attr_after_lookup(&bad_policy),
            Err(Errno::EINVAL)
        );

        let mut bad_flag = plain_attr();
        bad_flag.sched_flags = 0x80;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &bad_flag),
            Ok(()),
            "an undefined sched_flags bit must survive the near side"
        );
        assert_eq!(
            validate_sched_attr_after_lookup(&bad_flag),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn keep_policy_makes_the_policy_field_irrelevant() {
        // Measured native: policy 99 alone is EINVAL, but policy 99 with
        // SCHED_FLAG_KEEP_POLICY is ret 0 -- the kernel overwrites the field
        // with SETPARAM_POLICY and never runs valid_policy(). PR #2288 refused
        // it.
        let mut attr = plain_attr();
        attr.policy = 99;
        assert_eq!(validate_sched_attr_after_lookup(&attr), Err(Errno::EINVAL));
        attr.sched_flags = SCHED_FLAG_KEEP_POLICY;
        assert_eq!(validate_sched_attr_after_lookup(&attr), Ok(()));
    }

    #[test]
    fn defined_sched_flags_bits_are_accepted_and_undefined_ones_are_not() {
        // Measured native: sched_flags 0x80 gives EINVAL; RESET_ON_FORK,
        // KEEP_PARAMS, KEEP_ALL, RECLAIM and DL_OVERRUN are all ret 0 at
        // size 48. PR #2288 ignored sched_flags entirely.
        let mut attr = plain_attr();
        attr.sched_flags = 0x80;
        assert_eq!(validate_sched_attr_after_lookup(&attr), Err(Errno::EINVAL));
        for flag in [
            SCHED_FLAG_RESET_ON_FORK,
            SCHED_FLAG_RECLAIM,
            SCHED_FLAG_DL_OVERRUN,
            SCHED_FLAG_KEEP_PARAMS,
            SCHED_FLAG_KEEP_POLICY,
        ] {
            let mut ok = plain_attr();
            ok.sched_flags = flag;
            assert_eq!(
                validate_sched_attr_after_lookup(&ok),
                Ok(()),
                "flag {:#x}",
                flag
            );
        }
        // The whole mask at once is refused on the NEAR side, and for the
        // util-clamp size reason rather than the flag-validity one: measured
        // native EINVAL at size 48.
        let mut all = plain_attr();
        all.sched_flags = SCHED_FLAG_ALL;
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER0, &all),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            validate_sched_attr_before_lookup(SCHED_ATTR_SIZE_VER1, &all),
            Ok(())
        );
        assert_eq!(validate_sched_attr_after_lookup(&all), Ok(()));
    }

    #[test]
    fn priority_must_agree_with_the_policy() {
        // The kernel states this as `rt_policy(policy) != (prio != 0)`.
        // Measured native, all EINVAL: OTHER/BATCH/IDLE with priority 1, and
        // FIFO/RR with priority 0. PR #2288 accepted every one of them.
        for policy in [0u32, 3, 5] {
            let mut attr = plain_attr();
            attr.policy = policy;
            attr.priority = 1;
            assert_eq!(
                validate_sched_attr_after_lookup(&attr),
                Err(Errno::EINVAL),
                "policy {} with priority 1",
                policy
            );
            attr.priority = 0;
            assert_eq!(
                validate_sched_attr_after_lookup(&attr),
                Ok(()),
                "policy {} with priority 0",
                policy
            );
        }
        for policy in [SCHED_FIFO, SCHED_RR] {
            let mut attr = plain_attr();
            attr.policy = policy;
            attr.priority = 0;
            assert_eq!(
                validate_sched_attr_after_lookup(&attr),
                Err(Errno::EINVAL),
                "rt policy {} with priority 0",
                policy
            );
            // A real-time priority is accepted here; whether the *caller* may
            // ask for it is EPERM, which depends on privilege and is not
            // emulated.
            attr.priority = 1;
            assert_eq!(validate_sched_attr_after_lookup(&attr), Ok(()));
        }
    }

    #[test]
    fn a_priority_past_max_rt_prio_is_refused() {
        // Measured native: FIFO with priority 100 is EINVAL rather than the
        // EPERM that priorities 1..=99 give, so the range test runs first.
        let mut attr = plain_attr();
        attr.policy = SCHED_FIFO;
        attr.priority = MAX_RT_PRIO;
        assert_eq!(validate_sched_attr_after_lookup(&attr), Err(Errno::EINVAL));
        attr.priority = MAX_RT_PRIO - 1;
        assert_eq!(validate_sched_attr_after_lookup(&attr), Ok(()));
    }

    #[test]
    fn deadline_parameters_are_checked() {
        // Measured native: SCHED_DEADLINE with all-zero parameters is EINVAL,
        // and with runtime > deadline is EINVAL. PR #2288 accepted both.
        let mut zeroed = plain_attr();
        zeroed.policy = SCHED_DEADLINE;
        assert_eq!(
            validate_sched_attr_after_lookup(&zeroed),
            Err(Errno::EINVAL),
            "all-zero deadline parameters"
        );

        let mut inverted = plain_attr();
        inverted.policy = SCHED_DEADLINE;
        inverted.runtime = 90_000_000;
        inverted.deadline = 30_000_000;
        inverted.period = 30_000_000;
        assert_eq!(
            validate_sched_attr_after_lookup(&inverted),
            Err(Errno::EINVAL),
            "runtime > deadline"
        );

        // Sane parameters pass the ABI rules. Natively this host answers EPERM,
        // which is a privilege question rather than an ABI one.
        let mut sane = plain_attr();
        sane.policy = SCHED_DEADLINE;
        sane.runtime = 10_000_000;
        sane.deadline = 30_000_000;
        sane.period = 30_000_000;
        assert_eq!(validate_sched_attr_after_lookup(&sane), Ok(()));
    }

    #[test]
    fn deadline_parameter_edges_follow_checkparam_dl() {
        // deadline == 0 is refused whatever else is set.
        assert!(!deadline_params_are_valid(1 << 20, 0, 0));
        // runtime below the DL_SCALE truncation floor (1 << 10) is refused.
        assert!(!deadline_params_are_valid((1 << 10) - 1, 1 << 20, 1 << 20));
        assert!(deadline_params_are_valid(1 << 10, 1 << 20, 1 << 20));
        // The MSB is reserved on both deadline and period.
        assert!(!deadline_params_are_valid(1 << 20, 1 << 63, 0));
        assert!(!deadline_params_are_valid(1 << 20, 1 << 20, 1 << 63));
        // A zero period means "same as the deadline", so this is runtime <=
        // deadline <= deadline and is accepted.
        assert!(deadline_params_are_valid(1 << 20, 1 << 21, 0));
        // deadline > period is refused.
        assert!(!deadline_params_are_valid(1 << 20, 1 << 22, 1 << 21));
    }

    #[test]
    fn the_size_written_back_on_refusal_is_the_kernel_struct_not_the_libc_mirror() {
        // Measured native: every E2BIG row leaves uattr->size holding 56, not
        // 48. Deriving that from the libc crate's `sched_attr` would report 48
        // and tell the guest to retry with a size the kernel already accepted.
        assert_eq!(SCHED_ATTR_KERNEL_SIZE, 56);
        assert_eq!(std::mem::size_of::<libc::sched_attr>(), 48);
        assert_ne!(
            SCHED_ATTR_KERNEL_SIZE as usize,
            std::mem::size_of::<libc::sched_attr>()
        );
    }

    /// A `MemoryAccess` whose readable region ends at `readable_len`, recording
    /// every read length it is asked for.
    struct BoundedMemory {
        bytes: Vec<u8>,
        readable_len: usize,
        reads: std::cell::RefCell<Vec<usize>>,
    }

    impl reverie::syscalls::MemoryAccess for BoundedMemory {
        const NUMERIC_VECTORED: bool = true;

        fn read_vectored(
            &self,
            read_from: &[std::io::IoSlice<'_>],
            write_to: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            reverie::syscalls::read_vectored_by_number(self, read_from, write_to)
        }

        fn write_vectored(
            &mut self,
            read_from: &[std::io::IoSlice<'_>],
            write_to: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            reverie::syscalls::write_vectored_by_number(self, read_from, write_to)
        }

        fn read_remote_vectored(
            &self,
            read_from: &[RemoteIoVec],
            write_to: &mut [std::io::IoSliceMut<'_>],
        ) -> Result<usize, Errno> {
            let start = read_from[0].address();
            let want = read_from.iter().map(|range| range.length()).sum::<usize>();
            self.reads.borrow_mut().push(want);
            if start >= self.readable_len {
                return Err(Errno::EFAULT);
            }
            let avail = (self.readable_len - start).min(want);
            let mut copied = 0;
            for out in write_to.iter_mut() {
                if copied == avail {
                    break;
                }
                let take = out.len().min(avail - copied);
                out[..take].copy_from_slice(&self.bytes[start + copied..start + copied + take]);
                copied += take;
            }
            Ok(copied)
        }

        fn write_remote_vectored(
            &mut self,
            _read_from: &[std::io::IoSlice<'_>],
            _write_to: &[RemoteIoVec],
        ) -> Result<usize, Errno> {
            unimplemented!("this fixture never writes")
        }
    }

    fn bounded(bytes: Vec<u8>, readable_len: usize) -> BoundedMemory {
        BoundedMemory {
            bytes,
            readable_len,
            reads: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn tail_base() -> AddrMut<'static, u8> {
        AddrMut::<u8>::from_raw(1).expect("nonzero base")
    }

    /// ITEM 2 REGRESSION, ORDERING HALF: a non-zero byte BEFORE an unreadable
    /// page is E2BIG, not EFAULT.
    ///
    /// `check_zeroed_user` scans forward and stops at the first thing it finds,
    /// so it never reaches the fault. Reading the whole tail up front and
    /// judging afterwards turns this into EFAULT and changes the errno the
    /// guest sees.
    #[test]
    fn a_nonzero_byte_before_a_fault_is_e2big_not_efault() {
        let off = SCHED_ATTR_KERNEL_SIZE as usize;
        let mut bytes = vec![0u8; off + 4096];
        bytes[off + 1] = 0xAA; // non-zero, well before the boundary
        let readable = off + 512; // everything past this faults
        let memory = bounded(bytes, readable);
        assert_eq!(
            scan_tail_is_zeroed(&memory, tail_base(), off, 4096),
            TailVerdict::NotZeroed,
            "a non-zero byte the scan reaches first must win over a later fault"
        );
    }

    /// ITEM 2 REGRESSION, the other side of the same order: a fault with
    /// nothing non-zero before it is EFAULT.
    #[test]
    fn a_fault_before_any_nonzero_byte_is_efault() {
        let off = SCHED_ATTR_KERNEL_SIZE as usize;
        let bytes = vec![0u8; off + 4096];
        let memory = bounded(bytes, off + 512);
        assert_eq!(
            scan_tail_is_zeroed(&memory, tail_base(), off, 4096),
            TailVerdict::Faulted,
            "an unreadable byte reached before anything non-zero must be EFAULT"
        );
    }

    /// ITEM 2 REGRESSION, PROTECTION HALF: never issue a read of eight bytes or
    /// fewer.
    ///
    /// safeptrace serves those through `PTRACE_PEEKDATA`, which reads a whole
    /// aligned word and bypasses guest page protections, so a small tail would
    /// be readable under Hermit where Linux reports EFAULT. The assertion is on
    /// the READ LENGTHS ASKED FOR, because that is the mechanism; the returned
    /// verdict cannot show it.
    #[test]
    fn tail_reads_are_never_small_enough_to_bypass_guest_protection() {
        let off = SCHED_ATTR_KERNEL_SIZE as usize;
        for tail_len in 1..=16usize {
            let bytes = vec![0u8; off + tail_len + 64];
            let memory = bounded(bytes, off + tail_len + 64);
            assert_eq!(
                scan_tail_is_zeroed(&memory, tail_base(), off, tail_len),
                TailVerdict::AllZero
            );
            let reads = memory.reads.borrow().clone();
            assert!(!reads.is_empty(), "tail_len {tail_len} issued no read");
            for length in reads {
                assert!(
                    length > std::mem::size_of::<u64>(),
                    "tail_len {tail_len} issued a {length}-byte read, which safeptrace \
                     serves with PTRACE_PEEKDATA and which therefore bypasses guest \
                     page protections"
                );
            }
        }
    }

    /// ITEM 3 REGRESSION: KEEP_POLICY reuses the CURRENT policy; it does not
    /// switch the policy-dependent rules off.
    ///
    /// Detcore's current policy is the one `handle_sched_getattr` reports for
    /// every thread, SCHED_OTHER, and a non-real-time policy requires priority
    /// 0. Skipping the rules accepted this.
    #[test]
    fn keep_policy_validates_against_the_virtual_current_policy() {
        let attr = SchedAttrFields {
            policy: 99, // ignored under KEEP_POLICY, and deliberately invalid
            sched_flags: SCHED_FLAG_KEEP_POLICY,
            priority: 1,
            runtime: 0,
            deadline: 0,
            period: 0,
        };
        assert_eq!(
            validate_sched_attr_after_lookup(&attr),
            Err(Errno::EINVAL),
            "priority 1 under the virtual SCHED_OTHER current policy must be refused"
        );

        // The companion that must keep passing: the ignored policy field really
        // is ignored, so the same request at priority 0 is accepted.
        let ok = SchedAttrFields {
            priority: 0,
            ..attr
        };
        assert_eq!(
            validate_sched_attr_after_lookup(&ok),
            Ok(()),
            "KEEP_POLICY must still ignore the policy field itself"
        );
    }

    /// ITEM 3 COHERENCE: the substituted policy is the one the guest can
    /// actually observe, so the two sites cannot drift apart silently.
    #[test]
    fn the_virtual_current_policy_is_what_sched_getattr_reports() {
        assert_eq!(
            VIRTUAL_CURRENT_POLICY,
            libc::SCHED_OTHER as u32,
            "handle_sched_getattr writes SCHED_OTHER into sched_policy for every thread; \
             KEEP_POLICY must substitute that same value"
        );
    }
}

/// The real uid of thread `tid`, from `/proc/<tid>/status`. The file is
/// read as bytes: its `Name:` line is the thread's `comm`, which need
/// not be UTF-8, and only the ASCII `Uid:` field is decoded.
pub(crate) fn real_uid(tid: i32) -> Option<u32> {
    let status = std::fs::read(format!("/proc/{tid}/status")).ok()?;
    uid_from_status_bytes(&status)
}

/// The first (real) uid of a status file's `Uid:` line, from its raw
/// bytes; `None` when the line is missing or its value is not a decimal
/// uid.
fn uid_from_status_bytes(status: &[u8]) -> Option<u32> {
    for line in status.split(|byte| *byte == b'\n') {
        let Some(value) = line.strip_prefix(b"Uid:") else {
            continue;
        };
        let value = std::str::from_utf8(value).ok()?.trim_start();
        return value
            .split(|byte: char| byte.is_whitespace())
            .next()?
            .parse()
            .ok();
    }
    None
}

/// The size of the last version of `struct clone_args` that Linux v6.16 reads
/// (`CLONE_ARGS_SIZE_VER2`, include/uapi/linux/sched.h): the one with
/// `set_tid` and `cgroup`.
const CLONE_ARGS_SIZE_VER2: usize = 88;

/// The most bytes of a `struct clone_args` [`stage_clone3`] stages, within the
/// guest stack scratch's capacity. The kernel's struct is 88 bytes
/// (`CLONE_ARGS_SIZE_VER2`) and it fails a nonzero byte beyond them with E2BIG
/// (`copy_struct_from_user`); a copy that reaches this far lets the kernel
/// itself judge a tail up to here, so that a later kernel with a larger struct
/// accepts what it knows. A nonzero byte past here is E2BIG on every kernel
/// that exists, and [`stage_clone3`] answers so.
const CLONE3_STAGED_MAX: usize = 512;

/// The bytes of the `set_tid` array [`stage_clone3`] stages beside the struct,
/// the most entries `clone3` takes (`MAX_PID_NS_LEVEL`). The smallest scratch
/// of a backend (ptrace's, 896 bytes) holds both.
const CLONE3_STAGED_SET_TID: usize =
    super::chosen_ids::MAX_SET_TID * std::mem::size_of::<libc::pid_t>();

/// An address no mapping covers: the first of the kernel's half of the address
/// space on x86-64 and arm64, which no user access reaches on any kernel, so a
/// read of it through `copy_from_user` fails (`access_ok`). A `set_tid` array
/// that Detcore proved unreadable is staged as an array at this address.
const CLONE3_UNREADABLE_ARRAY: u64 = 0xffff_8000_0000_0000;

/// What [`Detcore::inject_clone_family`] did with a clone-family call.
#[derive(Debug)]
enum CloneInjection {
    /// The call ran, with this result.
    Ran(Result<i64, Errno>),
    /// The call did not run: Linux's answer to it is this errno, which
    /// Detcore decided from its one read of the call's arguments.
    Answered(Errno),
    /// The call did not run, and the guest's own arguments were not issued in
    /// the place of the copies Detcore could not stage, or could not vouch
    /// for: the backend would read them a second time. `errno` is what the
    /// guest gets when the run allows unsupported operations, and `reason`
    /// names why, for the run that does not.
    Refused { errno: Errno, reason: String },
    /// The call did not run, and none can be issued from copies that no thread
    /// of the guest can write while it runs: where threads are not
    /// sequentialized the copies would lie in guest memory, and nothing read
    /// after the call can see a store that a sibling put back. The guest is
    /// answered `errno` (ENOSYS, as a kernel without `clone3` answers, on which
    /// a C library calls `clone`, whose arguments are in registers), and
    /// `reason` names why in the log. The run goes on.
    Unavailable { errno: Errno, reason: String },
}

/// What [`Detcore::handle_clone_family`] read of a clone-family call's
/// arguments, once for the whole call: every check, record and plan of the
/// call, and the copies it is issued from, are made from these reads.
#[derive(Clone, Copy)]
struct CloneReads<'a> {
    /// A `clone3`'s `struct clone_args`; `None` for any other call.
    clone3: Option<&'a super::chosen_ids::Clone3Read>,
    /// The `set_tid` array that struct names, where it was read whole.
    set_tid: Option<&'a super::chosen_ids::SetTidRead>,
}

/// The guard of the stack scratch of the guest `G`, which keeps the space of
/// the copies reserved until the guest's own bytes are put back.
type StackGuardOf<T, G> = <<G as Guest<Detcore<T>>>::Stack as Stack>::StackGuard;

impl<T: RunMode> Detcore<T> {
    /// Issues the guest's `clone_family` call as `plan` says
    /// ([`Detcore::plan_clone_id`]), with `CLONE_UNTRACED` cleared for a
    /// tracing backend: that flag keeps a tracer from attaching to the child
    /// (`kernel_clone`, kernel/fork.c). No guest task has a tracer of its own:
    /// Detcore answers every guest `ptrace` with `EPERM`
    /// (`is_privileged_observation_refused_syscall`), and natively an untraced
    /// program has none either, so for the guest the flag changes nothing.
    /// Under a tracing backend every guest task must be traced: Detcore
    /// admits the child to its scheduler as the clone returns and waits for it
    /// to take its first turn, which an untraced child never does, so the run
    /// waited forever. Cleared, the child is traced like every other and runs
    /// as it would natively. A backend that does not trace children ignores
    /// the flag, so the call is the same there. `flags` are the call's, as
    /// [`Detcore::handle_clone_family`] read them, and `reads` its one read of
    /// the call's arguments.
    ///
    /// The calls that hold their arguments in registers (`clone`, `fork`,
    /// `vfork`) are issued as the plan says: registers cannot change under the
    /// call. A `clone3` is issued from copies of what `reads` holds
    /// ([`Self::inject_clone3`]).
    async fn inject_clone_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clone_family: syscalls::family::CloneFamily,
        flags: CloneFlags,
        reads: CloneReads<'_>,
        plan: super::chosen_ids::ClonePlan,
    ) -> CloneInjection {
        use syscalls::family::CloneFamily;

        use super::chosen_ids::ClonePlan;
        let vfork = flags.contains(CloneFlags::CLONE_VFORK);
        // Nothing below clears a flag of fork or vfork, which take none: a
        // flags word that says otherwise is a fault of Detcore's, whatever the
        // build.
        #[cfg(not(target_arch = "aarch64"))]
        assert!(
            !matches!(clone_family, CloneFamily::Fork(_) | CloneFamily::Vfork(_))
                || !flags.contains(CloneFlags::CLONE_UNTRACED),
            "fork and vfork take no flags"
        );
        match clone_family {
            CloneFamily::Clone3(clone) => {
                self.inject_clone3(guest, clone, reads, plan, vfork).await
            }
            CloneFamily::Clone(clone)
                if matches!(plan, ClonePlan::Kernel | ClonePlan::GuestChosen)
                    && flags.contains(CloneFlags::CLONE_UNTRACED) =>
            {
                let traced =
                    clone.with_flags(clone.flags() - nix::sched::CloneFlags::CLONE_UNTRACED);
                CloneInjection::Ran(
                    crate::reserved_input::inject_original_clone(guest, Syscall::Clone(traced))
                        .await,
                )
            }
            // No flag to clear: fork and vfork take none, and every other
            // plan issues the call itself, as `inject_clone_planned` says.
            other => CloneInjection::Ran(
                self.inject_clone_planned(guest, Syscall::from(other), plan, vfork)
                    .await,
            ),
        }
    }

    /// [`Self::inject_clone_family`] of a `clone3` call, issued, whatever the
    /// plan, from private copies of the `struct clone_args` that Detcore read
    /// (`reads.clone3`) and of the `set_tid` array it names
    /// (`reads.set_tid`), not from the guest's own.
    ///
    /// Linux reads that struct once, and the array right after it
    /// (`copy_clone_args_from_user`, kernel/fork.c), and acts on the copies
    /// alone. Everything Detcore records and checks for the child is taken from
    /// one read of each too ([`Detcore::handle_clone_family`]): the flags its
    /// initialization consumes (`CLONE_NEWPID` among them), its exit signal, its
    /// tid addresses, and the id the reused-id refusal asks about. A backend
    /// that read the guest's struct or array afresh would read whatever a
    /// sibling thread wrote there since, whenever threads are not
    /// sequentialized: run a call without `CLONE_NEWPID` for a child that
    /// Detcore recorded as the first task of a new PID namespace, or give the
    /// child an id that the refusal never saw. What the backend runs is the
    /// bytes that were read, less `CLONE_UNTRACED` ([`stage_clone3`]).
    ///
    /// No `clone3` is issued from the guest's own struct: the backend would read
    /// it a second time, which is the race the copies close. That holds for
    /// every plan: the call a plan makes, the guest's own call that a chosen-ID
    /// plan falls back to when it cannot be given its ID, and the sample of the
    /// call that plan takes as evidence all name the copy, so they see the
    /// image Detcore read and no other. Every call is issued from a copy, or
    /// not issued, and then it is answered or refused from what Detcore read.
    ///
    /// Where the copies are staged depends on the run. A run that chooses the
    /// guest's IDs, on a backend that has the reserved-input page, issues a
    /// call planned for a chosen ID from an image in that page, and so the
    /// guest's own call where its chosen ID cannot be used
    /// ([`Detcore::issue_chosen_clone3_from_page`]): the page is memory the
    /// guest can neither write nor unmap, and no byte of the guest's stack is
    /// touched. Every other call is issued from copies staged on the guest's
    /// stack, below its stack pointer ([`stage_clone3`]):
    ///
    /// - A struct that every kernel fails before it creates anything
    ///   (`Clone3Read::Refused`) is answered with Linux's errno, decided from the
    ///   size alone (E2BIG over a page, EINVAL below the first version) or from a
    ///   read that is proved to fault (EFAULT).
    /// - A struct Detcore could not read with the guest's own access, which the
    ///   kernel may still read (`Clone3Read::Unreadable`), cannot be recorded or
    ///   checked: it is refused by name, with EFAULT for a run that allows
    ///   unsupported operations, in every mode.
    /// - A struct that was read is issued from its copy, or is answered E2BIG,
    ///   or refused by name, where the copies cannot be staged
    ///   ([`stage_clone3`]).
    ///
    /// Where Detcore holds no array (`SetTidRead::Err`) the copy of the struct
    /// names the guest's own, which the kernel reads in no call that creates a
    /// task: it fails the call on the shape of the array, a nonzero tail or the
    /// exit signal's bits before it reads one, or fails the read, or
    /// `clone3_set_tid_refusal` or `stage_clone3` has refused by name a call
    /// whose array the kernel may read and Detcore could not (one that could
    /// create a task under an id that Detcore could not check, or that Linux
    /// fails by its flags after it has read the array). An array that Detcore
    /// proved unreadable is staged as one
    /// that cannot be read, so that no store or mapping of a sibling thread can
    /// make the kernel read an array that Detcore never saw ([`stage_clone3`]).
    ///
    /// The copies on the stack lie in memory the guest can write, so a call is
    /// issued from them only where threads are sequentialized. There no
    /// sibling thread runs between the commit of the copies and the kernel's
    /// read of them: the caller holds its turn, and a `CLONE_VFORK` parent,
    /// which gives its turn up before it issues the call, waits in the
    /// scheduler's vfork barrier, which commits no turn until the child has
    /// registered (`Scheduler::step2a_wait_for_vfork_barrier`), and the child
    /// is created after the kernel's read. Where threads are not sequentialized
    /// (`--no-sequentialize-threads`, which `--strace-only` lowers to) a
    /// sibling's store can land between the commit and the kernel's read, and
    /// a sibling can put the old bytes back before the call returns, which
    /// nothing read after the call can see, so no call is issued from the
    /// stack there: it is answered ENOSYS and named
    /// ([`CloneInjection::Unavailable`]). A `CLONE_VFORK` call of a
    /// sequentialized run is still read back after the call, as a check on the
    /// barrier: one that changed is not vouched for, a call that failed is
    /// refused by name, and a call that created a task ends the run by policy,
    /// since what Detcore recorded for that task is not known to be what the
    /// backend ran ([`finish_clone3`]).
    ///
    /// A child that runs on the copies writes them itself: it shares the
    /// caller's own stack (`CLONE_VM` with no stack of its own) and the copies
    /// are staged on it, as ptrace stages them. Once the call has created it, a
    /// change of the copies cannot be told from a sibling's, so none is looked
    /// for. A vfork that failed created no child, and is read back. The one
    /// case is a vfork of a sequentialized run, as ordinary Linux makes it,
    /// which runs on its parent's stack. What it writes to the copies after the
    /// kernel has read them cannot be told from a sibling's store, so a call
    /// that created it is not read back; and no sibling's store can precede
    /// that read, since only one task runs at a time and the kernel reads the
    /// copies before the child runs. On a backend that lends an arena of its
    /// own the child does not reach the copies, and they are read back whatever
    /// the child shares.
    ///
    /// Limits of the stack remain, named, besides that one. A child that does
    /// not share the caller's memory starts from a private copy of it with the
    /// copies in it, and puts the guest's bytes back before it runs a guest
    /// instruction ([`Detcore::restore_under_staged_clone3`]). Both go where
    /// the copies lie in storage that is the tool's own, in every mode; the
    /// reserved-input page is such storage, and a run that chooses the guest's
    /// IDs on a backend that has it already issues the calls of its chosen-ID
    /// plan from it, with or without sequentialized threads. The calls that run
    /// issues as made from the start (a call that names its own IDs, one whose
    /// task takes a host ID), a `CLONE_VFORK` call that falls back to its own,
    /// and a call the page cannot hold, keep the stack, as does every call of a
    /// run that has no page; where threads are not sequentialized they are
    /// answered ENOSYS.
    async fn inject_clone3<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clone: syscalls::Clone3,
        reads: CloneReads<'_>,
        plan: super::chosen_ids::ClonePlan,
        vfork: bool,
    ) -> CloneInjection {
        use super::chosen_ids::Clone3Read;
        let bytes = match reads.clone3 {
            Some(Clone3Read::Bytes(bytes)) => bytes,
            Some(Clone3Read::Refused(errno)) => return CloneInjection::Answered(*errno),
            Some(Clone3Read::Unreadable { .. }) => {
                return CloneInjection::Refused {
                    errno: Errno::EFAULT,
                    reason: "clone3: its struct clone_args cannot be read with the guest's own \
                             access, so hermit cannot take the call's flags, exit signal and tid \
                             addresses from one read of it; it does not issue the guest's own \
                             struct instead, which the backend would read a second time"
                        .to_owned(),
                };
            }
            None => {
                return CloneInjection::Refused {
                    errno: Errno::ENOMEM,
                    reason: "clone3: reached injection without a read of its arguments".to_owned(),
                };
            }
        };
        // A call planned for a chosen ID, in a run that has the reserved-input
        // page, is issued from the page, as is the guest's own call where its
        // chosen ID cannot be used: no byte of the guest's stack is written
        // for it. Only a call that cannot be issued from the page goes on,
        // as made, from the copies staged below.
        let plan = match plan {
            super::chosen_ids::ClonePlan::Chosen(chosen)
                if crate::reserved_input::capability(guest).is_some() =>
            {
                match self
                    .issue_chosen_clone3_from_page(guest, clone, chosen, vfork)
                    .await
                {
                    super::chosen_ids::ChosenFromPage::Issued(result) => {
                        return CloneInjection::Ran(result);
                    }
                    super::chosen_ids::ChosenFromPage::AsMadeOnStack { reason } => {
                        super::chosen_ids::ClonePlan::AsMade { reason }
                    }
                }
            }
            plan => plan,
        };
        // The copies would lie in memory a thread of the guest can write: its
        // own stack (ptrace), or the scratch a backend lends, which is guest
        // memory too (KVM's reserved page). With sequentialized threads no
        // thread of the guest runs from the commit of the copies to the
        // kernel's read of them, so the copies are protected through the call
        // by the scheduler. Without, a sibling can store into a copy before
        // the kernel reads it and put the old bytes back before the call
        // returns, which nothing read after the call can see: no call is issued
        // from there. The call is not refused by the policy that ends a run (a
        // run of that kind would end at the first thread its guest makes, since
        // a C library makes every thread with `clone3`); it is answered as a
        // kernel without `clone3` answers, and named.
        if !self.cfg.sequentialize_threads {
            return clone3_not_sequentialized();
        }
        let staged = match stage_clone3(guest, clone, bytes, reads.set_tid).await {
            Ok(staged) => staged,
            Err(injection) => return injection,
        };
        // A child that does not share this thread's memory gets a private copy
        // of it with the staged copies where the guest's own bytes were: they
        // are left for it in the thread state, for the child to put back before
        // it runs ([`Detcore::restore_under_staged_clone3`]), as they are put
        // back here once the call returns.
        guest.thread_state_mut().staged_clone3_under = staged.private_child.then(|| staged.under());
        let result = self
            .inject_clone_planned(guest, Syscall::Clone3(staged.call), plan, vfork)
            .await;
        guest.thread_state_mut().staged_clone3_under = None;
        // No sibling runs from the commit of the copies to the kernel's read of
        // them (a call is issued from the stack only where threads are
        // sequentialized, above), a vfork parent's turn given up included (the
        // scheduler's vfork barrier commits no turn until the child has
        // registered), so only a vfork is read back, as a check on that.
        let watch = vfork;
        let created = result.is_ok();
        let finish = finish_clone3(guest, staged, watch, created);
        if let Some(lost) = &finish.lost {
            refuse_lost_restore(guest, lost).await;
        }
        match (finish.changed, result) {
            (None, result) => CloneInjection::Ran(result),
            (Some(changed), Ok(child)) => refuse_changed_clone3(guest, child, &changed).await,
            (Some(changed), Err(errno)) => CloneInjection::Refused {
                errno: Errno::ENOMEM,
                reason: format!(
                    "clone3: hermit issues it from copies of its arguments, which it stages in \
                     the guest stack scratch, and {changed} while the call ran (a task of the \
                     guest wrote or unmapped it), so the call is not known to have run what \
                     hermit read, and its failure ({errno}) is not given to the guest as its own"
                ),
            },
        }
    }
}

/// The copies of a `clone3`'s arguments that [`stage_clone3`] wrote to the
/// guest's stack scratch, and what [`finish_clone3`] needs to put the guest's
/// own bytes back under them.
struct StagedClone3<S> {
    /// The call, naming the copy of the struct and its length.
    call: syscalls::Clone3,
    /// The copy of the struct as written, all `CLONE3_STAGED_MAX` bytes of it,
    /// and where it is staged. The call is given the first `len` of them; the
    /// rest is read back too, since a kernel output that a mapping installed
    /// after the check redirected into it would be undone by the restore
    /// unseen.
    copy: Vec<u8>,
    scratch: usize,
    /// The guest's bytes under it.
    saved: [u8; CLONE3_STAGED_MAX],
    /// The copy of the `set_tid` array, where one is staged.
    array: Option<StagedArray>,
    /// The child runs on the copies: it shares the caller's own stack
    /// (`CLONE_VM` with no stack of its own), the copies are staged on that
    /// stack, and it writes below its stack pointer, where they are, as it
    /// runs. Once the call has created it, a change to the copies cannot be
    /// told from a sibling's.
    child_on_copies: bool,
    /// The child does not share the caller's memory (no `CLONE_VM`) and the
    /// copies are staged on the guest's own stack: it starts from a private
    /// copy of that memory with the copies in it, and puts the guest's bytes
    /// back before it runs ([`Detcore::restore_under_staged_clone3`]).
    private_child: bool,
    /// Keeps the space of the copies reserved from the scratch.
    guard: S,
}

impl<S> StagedClone3<S> {
    /// The guest's bytes under the copies, with the addresses they lie at.
    fn under(&self) -> Vec<(usize, Vec<u8>)> {
        let mut regions = vec![(self.scratch, self.saved.to_vec())];
        if let Some(array) = &self.array {
            regions.push((array.address, array.saved.to_vec()));
        }
        regions
    }
}

/// The copy of a `clone3`'s `set_tid` array: where it is staged, the bytes as
/// written (padded with zeros to the most entries `clone3` takes), and the
/// guest's bytes under it.
struct StagedArray {
    address: usize,
    copy: [u8; CLONE3_STAGED_SET_TID],
    saved: [u8; CLONE3_STAGED_SET_TID],
}

/// A place a `clone3` reads or writes through a pointer of its struct: the
/// field that holds the pointer, the address, and how many bytes the kernel
/// takes there.
type Pointee = (&'static str, usize, usize);

/// Stages the copies a `clone3` is issued from: a copy of the struct `bytes`,
/// as Detcore read it, with `CLONE_UNTRACED` cleared, and, where Detcore read
/// the `set_tid` array the struct names (`set_tid`), a copy of that array
/// too, which the copy of the struct names. The guest's own struct and array
/// are left as they are: the copies are staged in the backend's stack
/// scratch, with the bytes under them saved to be put back after the call
/// ([`finish_clone3`]), as Detcore stages a pre-call lookup buffer there. On
/// ptrace that is below the red zone of the guest's own stack; a child that
/// does not share the caller's memory starts from a private copy of it with
/// the copies there, and puts the guest's bytes back before it runs
/// ([`Detcore::restore_under_staged_clone3`]). Other backends lend an arena of
/// their own.
///
/// The copy holds every byte up to the last nonzero one, and at least those
/// the kernel reads, so the kernel judges it as it would the guest's struct
/// (`copy_clone_args_from_user`, kernel/fork.c).
///
/// An array that Detcore proved unreadable (`SetTidUnread::Refused` for a
/// pointer and a count that pass the kernel's shape checks) is staged as one
/// that cannot be read: the copy of the struct names an address in the kernel's
/// half of the address space, which no mapping covers, so the kernel's own
/// read of it fails with EFAULT, at its place among the kernel's checks, as
/// its read of the guest's own array would have. A mapping that a task sharing
/// the caller's memory installs at the guest's array meanwhile cannot make the
/// kernel read an array that Detcore never saw. Where the kernel fails the call
/// before it reads any array (`copy_clone_args_from_user` refuses a nonzero
/// tail, the shape of the array, the exit signal's bits or the cgroup field
/// first) the copy names the guest's own, which the kernel does not read. Flags,
/// a stack or an exit
/// signal that only `clone3_args_valid`, `copy_process` or `kernel_clone`
/// refuse come after the copy of the array, so the array is staged, or refused,
/// for those calls too ([`clone3_reads_the_guests_array`]).
///
/// Where no copy can be staged nothing is injected, and the guest's own
/// arguments are not issued in their place (the backend would read them a
/// second time). A nonzero byte past [`CLONE3_STAGED_MAX`] is answered E2BIG,
/// as Linux does: `copy_struct_from_user` fails a nonzero byte past the 88
/// bytes of the kernel's struct with E2BIG, as the first check after the two
/// on the size, and no kernel's struct reaches the bytes that are staged. A
/// call that only Detcore's staging stops is refused by name: the stack
/// pointer is too low (where the scratch is the guest's own stack), the stack
/// below it cannot be read or written, the backend's scratch states a
/// capacity below what the copies take, or one of the struct's pointers that
/// its flags make the kernel use leads to the copies (`CLONE_PIDFD` for
/// pidfd, `CLONE_CHILD_SETTID` or `CLONE_CHILD_CLEARTID` for child_tid,
/// `CLONE_PARENT_SETTID` for parent_tid: [`clone3_pointees`]; the guest's own
/// array is none, a copy of it is staged), or the stack of a child that
/// shares the caller's memory reaches them. A pointer
/// leads there directly, by
/// an address within them, or through a second mapping of the same shared
/// memory (a memfd mapped twice, say): the kernel would write through it, and
/// the restore of the guest's bytes under the copies would undo that write, or
/// the copies would have replaced bytes the kernel reads; a child that runs on
/// memory that holds the copies would have the restore undo what it writes.
/// The copies lie where
/// the backend's scratch puts them, which the addresses it returns say: no
/// place is presumed from the stack pointer. Where the backend's scratch is
/// the guest's own stack, which the host's mappings of its thread describe
/// (`FaultWitness::HostMaps`), the mappings are read to rule out a second
/// mapping, and the call is refused by name if they cannot be read; another
/// backend's scratch is an arena of its own, which no mapping of the guest
/// names.
async fn stage_clone3<T: RunMode, G: Guest<Detcore<T>>>(
    guest: &mut G,
    clone: syscalls::Clone3,
    bytes: &[u8],
    set_tid: Option<&super::chosen_ids::SetTidRead>,
) -> Result<StagedClone3<StackGuardOf<T, G>>, CloneInjection> {
    use super::chosen_ids::FaultWitness;
    use super::chosen_ids::MAX_SET_TID;
    use super::chosen_ids::SET_TID_OFFSET;
    use super::chosen_ids::SET_TID_SIZE_OFFSET;
    use super::chosen_ids::SetTidUnread;
    let entries = match set_tid {
        Some(Ok(entries)) => Some(entries.as_slice()),
        _ => None,
    };
    let size = bytes.len();
    let nonzero = bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |last| last + 1);
    let len = nonzero.max(size.min(CLONE_ARGS_SIZE_VER2));
    if len > CLONE3_STAGED_MAX {
        return Err(CloneInjection::Answered(Errno::E2BIG));
    }
    let mut copy = [0_u8; CLONE3_STAGED_MAX];
    copy[..len].copy_from_slice(&bytes[..len]);
    let field = |copy: &[u8], offset: usize| {
        u64::from_ne_bytes(copy[offset..offset + 8].try_into().unwrap())
    };
    let traced = field(&copy, 0) & !CloneFlags::CLONE_UNTRACED.bits();
    copy[..8].copy_from_slice(&traced.to_ne_bytes());
    // The host task whose stack the backend's scratch is, where it is the
    // guest's own, below its stack pointer, which the host's mappings of its
    // thread describe (`FaultWitness::HostMaps`: ptrace's `GuestStack`). Any
    // other backend lends an arena of its own.
    let own_stack = match FaultWitness::for_backend(&guest.config().backend, guest.tid().as_raw()) {
        FaultWitness::HostMaps(tid) => Some(tid),
        FaultWitness::Unproven => None,
    };
    // The child runs on the copies: it shares the caller's own stack
    // (`CLONE_VM` with no stack of its own), and they are staged on it.
    let child_on_copies =
        own_stack.is_some() && traced & libc::CLONE_VM as u64 != 0 && field(&copy, 40) == 0;
    // The child does not share the caller's memory: it starts from a private
    // copy of the guest's own stack with the copies in it.
    let private_child = own_stack.is_some() && traced & libc::CLONE_VM as u64 == 0;
    // An array that Detcore could not read with the guest's own access, with
    // no fault proved (a page mapped writable, not readable), may still be
    // read by the kernel, which would take ids from memory that Detcore never
    // saw and that a sibling thread can change. Unless Linux fails the call
    // before it reads the array, the call is refused by name, whatever the
    // caller's privilege or namespace, and not issued.
    if matches!(set_tid, Some(Err(SetTidUnread::Unreadable)))
        && clone3_reads_the_guests_array(&copy[..len])
    {
        return Err(CloneInjection::Refused {
            errno: Errno::EFAULT,
            reason: "clone3: its set_tid array cannot be read with the guest's own access, which \
                     the kernel may still read (a page mapped writable, not readable), so hermit \
                     cannot take the ids it names from one read of it; it does not issue a call \
                     that names it, which the backend would read afresh"
                .to_owned(),
        });
    }
    // An array proved unreadable, named by a pointer and a count that pass the
    // kernel's shape checks, is staged as one that cannot be read.
    if matches!(set_tid, Some(Err(SetTidUnread::Refused)))
        && field(&copy, SET_TID_OFFSET) != 0
        && (1..=MAX_SET_TID as u64).contains(&field(&copy, SET_TID_SIZE_OFFSET))
    {
        copy[SET_TID_OFFSET..SET_TID_OFFSET + 8]
            .copy_from_slice(&CLONE3_UNREADABLE_ARRAY.to_ne_bytes());
    }

    // The array is staged first, below the red zone, and the struct's copy
    // below it, so that the copy names the array.
    let array_len = if entries.is_some() {
        CLONE3_STAGED_SET_TID
    } else {
        0
    };
    let staged_len = array_len + CLONE3_STAGED_MAX;
    // The ptrace backend's scratch is the guest's own stack: it checks out
    // [`PTRACE_STACK_WINDOW`] bytes below the stack pointer (`GuestStack`),
    // whatever the copies take, and aborts the task where the stack pointer is
    // below that, since `Guest::stack` cannot fail. A stack pointer that low is
    // refused here, by name. A backend that lends an arena stages the copies
    // there, wherever the stack pointer is. Where the copies lie is not
    // presumed from it: the backend says, by the addresses it gives them
    // below.
    if own_stack.is_some() {
        let rsp = crate::arch::stack_pointer(&guest.regs().await) as usize;
        if stack_pointer_below_window(rsp) {
            return Err(clone3_not_staged(
                "the stack pointer is too low to stage them".to_owned(),
            ));
        }
    }
    // What the kernel writes through the struct's pointers that its flags use
    // (pidfd, child_tid, parent_tid), which the restore below would erase or
    // the copies have already overwritten. A pointer that its flags do not use
    // is never read or written, and where Linux fails the call before it uses
    // the pointers none is. The guest's own `set_tid` array is none: a copy of
    // it is staged, or the call names an address that no mapping covers, or it
    // was refused above.
    let pointees = clone3_pointees(&copy[..len]);

    let mut stack = guest.stack().await;
    // A backend's scratch has the size it states, and a push past it ends the
    // run: no call can be issued from copies that do not fit it.
    let capacity = stack.capacity();
    if capacity.saturating_sub(stack.size()) < staged_len {
        return Err(clone3_not_staged(format!(
            "the backend's stack scratch states a capacity of {capacity} bytes, below the \
             {staged_len} that the copies take"
        )));
    }
    let array_copy = entries.map(|entries| {
        let mut padded = [0 as libc::pid_t; MAX_SET_TID];
        for (slot, entry) in padded.iter_mut().zip(entries) {
            *slot = *entry;
        }
        let mut written = [0_u8; CLONE3_STAGED_SET_TID];
        for (chunk, entry) in written.as_chunks_mut::<4>().0.iter_mut().zip(padded) {
            *chunk = entry.to_ne_bytes();
        }
        (padded, written)
    });
    let array: Option<Addr<[libc::pid_t; MAX_SET_TID]>> =
        array_copy.as_ref().map(|(padded, _)| stack.push(*padded));
    if let Some(array) = array {
        copy[SET_TID_OFFSET..SET_TID_OFFSET + 8]
            .copy_from_slice(&(array.as_raw() as u64).to_ne_bytes());
    }
    let scratch: Addr<[u8; CLONE3_STAGED_MAX]> = stack.push(copy);
    // Where the backend put the copies: a pointer of the call that leads into
    // them is refused, whatever the backend, since the kernel would write
    // through it and the restore below would undo that write.
    let staged_at = [
        Some(scratch.as_raw()..scratch.as_raw() + CLONE3_STAGED_MAX),
        array.map(|array| array.as_raw()..array.as_raw() + CLONE3_STAGED_SET_TID),
    ];
    if pointees.iter().any(|&(_, address, bytes)| {
        bytes > 0
            && staged_at
                .iter()
                .flatten()
                .any(|at| address < at.end && address.saturating_add(bytes) > at.start)
    }) {
        return Err(clone3_not_staged(
            "one of its pointers leads into the staged copies".to_owned(),
        ));
    }
    // A second mapping of the memory the copies lie in, through which a
    // pointer of the call leads to them, which the addresses alone do not show.
    if let Some(tid) = own_stack {
        let lowest = array.map_or(scratch.as_raw(), |array| {
            array.as_raw().min(scratch.as_raw())
        });
        let highest = array.map_or(scratch.as_raw() + CLONE3_STAGED_MAX, |array| {
            (array.as_raw() + CLONE3_STAGED_SET_TID).max(scratch.as_raw() + CLONE3_STAGED_MAX)
        });
        if let Some(why) = alias_of_copies(tid, &(lowest..highest), &pointees) {
            return Err(clone3_not_staged(why));
        }
    }
    // The guest bytes under the copies, which are put back after the call.
    let mut saved = [0_u8; CLONE3_STAGED_MAX];
    let mut saved_array = [0_u8; CLONE3_STAGED_SET_TID];
    let not_readable =
        |errno| clone3_not_staged(format!("the stack below it cannot be read ({errno})"));
    if let Err(errno) = read_staged_bytes(guest, scratch.as_raw(), &mut saved) {
        return Err(not_readable(errno));
    }
    if let Some(array) = array
        && let Err(errno) = read_staged_bytes(guest, array.as_raw(), &mut saved_array)
    {
        return Err(not_readable(errno));
    }
    let guard = match stack.commit() {
        Ok(guard) => guard,
        Err(errno) => {
            // The commit may have written some of the copies: the guest's bytes
            // are put back, or the run ends where they cannot be.
            let mut regions = vec![(scratch.as_raw(), saved.as_slice())];
            if let Some(array) = array {
                regions.push((array.as_raw(), saved_array.as_slice()));
            }
            if let Err(lost) = restore_staged_regions(guest, &regions) {
                refuse_lost_restore(guest, &lost).await;
            }
            return Err(clone3_not_staged(format!(
                "the stack below it cannot be written ({errno})"
            )));
        }
    };
    Ok(StagedClone3 {
        call: clone
            .with_args(AddrMut::from_raw(scratch.as_raw()))
            .with_size(len),
        copy: copy.to_vec(),
        scratch: scratch.as_raw(),
        saved,
        array: array
            .zip(array_copy)
            .map(|(array, (_, written))| StagedArray {
                address: array.as_raw(),
                copy: written,
                saved: saved_array,
            }),
        child_on_copies,
        private_child,
        guard,
    })
}

/// What [`finish_clone3`] found: what changed in the copies, if anything, and
/// whether the guest's bytes under them could not be put back.
struct Clone3Finish {
    changed: Option<String>,
    lost: Option<String>,
}

/// What a `clone3` that ran from `staged` leaves to do: puts back the guest
/// bytes the copies were staged over and releases their space, and, for a
/// `CLONE_VFORK` call (`watch`), whose parent gave its turn up before it issued
/// the call, reports what changed in the copies, if anything
/// ([`changed_copy`]), as a check that no sibling ran. The copies are read
/// before the guest's bytes are put back over them, and where any changed
/// nothing is put back: what a sibling stored there, or the page it mapped in
/// their place, is left as it is, since the call is refused or the run ends
/// for the change anyway. A write that fails is reported as `lost`, which ends
/// the run ([`refuse_lost_restore`]). `created` is whether the call created a
/// task.
fn finish_clone3<T: RunMode, G: Guest<Detcore<T>>, S>(
    guest: &mut G,
    staged: StagedClone3<S>,
    watch: bool,
    created: bool,
) -> Clone3Finish {
    let changed = if watch {
        changed_copy(guest, &staged, created)
    } else {
        None
    };
    let lost = if changed.is_none() {
        let mut regions = vec![(staged.scratch, staged.saved.as_slice())];
        if let Some(array) = &staged.array {
            regions.push((array.address, array.saved.as_slice()));
        }
        restore_staged_regions(guest, &regions).err()
    } else {
        None
    };
    drop(staged.guard);
    Clone3Finish { changed, lost }
}

/// What is not as it was staged in the copies of `staged`, if anything: a
/// copy that is not the bytes written, or cannot be read back (a task unmapped
/// the page). A child that runs on the copies (it shares the caller's own
/// stack) writes below its stack pointer, where they are, as it runs: once the
/// call has created it (`created`) a change there may be its own, and none is
/// looked for. A call that failed created no child, and a change is another
/// task's: a sibling that ran where the scheduler's vfork barrier says none
/// does.
fn changed_copy<T: RunMode, G: Guest<Detcore<T>>, S>(
    guest: &G,
    staged: &StagedClone3<S>,
    created: bool,
) -> Option<String> {
    if staged.child_on_copies && created {
        return None;
    }
    let mut now = vec![0_u8; staged.copy.len()];
    match read_staged_bytes(guest, staged.scratch, &mut now) {
        Ok(()) if now == staged.copy => {}
        Ok(()) => return Some("its copy of the struct changed".to_owned()),
        Err(errno) => {
            return Some(format!(
                "its copy of the struct cannot be read back ({errno})"
            ));
        }
    }
    let array = staged.array.as_ref()?;
    let mut now = [0_u8; CLONE3_STAGED_SET_TID];
    match read_staged_bytes(guest, array.address, &mut now) {
        Ok(()) if now == array.copy => None,
        Ok(()) => Some("its copy of the set_tid array changed".to_owned()),
        Err(errno) => Some(format!(
            "its copy of the set_tid array cannot be read back ({errno})"
        )),
    }
}

/// Ends the run: the `clone3` that created task `child` ran from copies of its
/// arguments, and `changed` while it did (a task of the guest wrote them), so
/// the task is not known to be what Detcore recorded for it (its flags, exit
/// signal and tid addresses are those of the one read). The run ends with
/// Hermit's policy-refusal status.
async fn refuse_changed_clone3<T: RunMode, G: Guest<Detcore<T>>>(
    guest: &mut G,
    child: i64,
    changed: &str,
) -> ! {
    let reason = format!(
        "a clone3 created task {child} from copies of its arguments that hermit staged in the \
         guest stack scratch, and {changed} while the call ran (a task of the guest wrote or \
         unmapped it): the task is not known to be what hermit recorded for it from its one read \
         of the arguments, so the run ends rather than go on with it"
    );
    error!("[detcore, dtid {}] {reason}", guest.thread_state().dettid);
    crate::tool_global::report_policy_refusal(guest, reason).await;
    crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
        .await
}

/// Ends the run: the guest's bytes under the copies that a `clone3` staged
/// could not be put back (`lost` names the write that failed), so the guest's
/// stack is not as it was. The run ends with Hermit's policy-refusal status.
async fn refuse_lost_restore<T: RunMode, G: Guest<Detcore<T>>>(guest: &mut G, lost: &str) -> ! {
    let reason = format!(
        "a clone3 staged copies of its arguments in the guest stack scratch, and hermit could \
         not put back the guest's own bytes under them ({lost}): the guest's stack is not as it \
         was, so the run ends rather than go on with it"
    );
    error!("[detcore, dtid {}] {reason}", guest.thread_state().dettid);
    crate::tool_global::report_policy_refusal(guest, reason).await;
    crate::tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
        .await
}

/// A `clone3` that Detcore cannot issue from copies of its arguments, for the
/// reason `why`, is refused by name; the guest's own arguments are not issued
/// in their place, since the backend would read them a second time. With
/// `--allow-unsupported-syscalls` the guest gets ENOMEM, what a clone Linux
/// could not complete gets.
fn clone3_not_staged(why: String) -> CloneInjection {
    CloneInjection::Refused {
        errno: Errno::ENOMEM,
        reason: format!(
            "clone3: hermit issues it from copies of its arguments, which it stages in the \
             backend's stack scratch (on ptrace, below the guest's stack pointer), but {why}; \
             it does not issue the guest's own arguments instead, which the backend would \
             read a second time"
        ),
    }
}

/// A `clone3` that is not issued, because the copies of its arguments would lie
/// in memory that a thread of the guest can write while the call runs (threads
/// are not sequentialized), and nothing read after the call can see a store
/// that was put back. The guest is answered ENOSYS, as a kernel without
/// `clone3` answers, on which a C library calls `clone`; the reason names the
/// cause. A call planned for a chosen ID is issued from the reserved-input
/// page, which the guest cannot write, whatever the threads do.
fn clone3_not_sequentialized() -> CloneInjection {
    CloneInjection::Unavailable {
        errno: Errno::ENOSYS,
        reason: "clone3 is answered ENOSYS: threads are not sequentialized \
                 (--no-sequentialize-threads, or --strace-only, which turns \
                 sequentialization off), so a thread of the guest could store into the \
                 copies of the call's arguments that hermit would stage in guest memory \
                 for the kernel's one read of them, and put the old bytes back before \
                 the call returns, which nothing read after the call can see; no clone3 \
                 is issued from guest memory there, and a C library that gets ENOSYS \
                 calls clone, whose arguments are in registers (a call planned for a \
                 chosen ID is issued from the reserved-input page, which the guest \
                 cannot write, in any mode)"
            .to_owned(),
    }
}

/// Names a `clone3` that was answered as [`CloneInjection::Unavailable`] says:
/// at warn level for the first such call of the process, and at debug level
/// after, since a guest that makes many threads makes one such call for each.
fn note_clone3_unavailable(dettid: DetTid, reason: &str) {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    static NAMED: AtomicBool = AtomicBool::new(false);
    if NAMED.swap(true, Ordering::Relaxed) {
        debug!("[detcore, dtid {dettid}] {reason}");
    } else {
        tracing::warn!("[detcore, dtid {dettid}] {reason}");
    }
}

/// The bytes below the guest's stack pointer that the ptrace backend's stack
/// scratch checks out before it hands one out: the 128 bytes of the red zone it
/// skips and the 896 bytes of its capacity (`StackToken::acquire`,
/// reverie-ptrace/src/stack_frames.rs). `Guest::stack` cannot fail, so the task
/// ends where the stack pointer is below their sum, whatever the copies of a
/// call take.
const PTRACE_STACK_WINDOW: usize = 128 + 896;

/// Whether the stack pointer `rsp` is too low for the ptrace backend's stack
/// scratch to be checked out below it ([`PTRACE_STACK_WINDOW`]).
fn stack_pointer_below_window(rsp: usize) -> bool {
    rsp < PTRACE_STACK_WINDOW
}

/// The places Linux reads or writes through the pointers of a `clone3`'s
/// `struct clone_args` `args` (zero-extended, as the kernel extends a shorter
/// struct), which the restore of the guest's bytes under the copies would undo
/// or the copies would have replaced. Only a pointer that the flags make the
/// kernel use is one (`copy_process` and `kernel_clone`, kernel/fork.c):
/// `pidfd` is written for `CLONE_PIDFD`, `child_tid` is kept for
/// `CLONE_CHILD_SETTID` and `CLONE_CHILD_CLEARTID` (the child stores or clears
/// it), `parent_tid` is written for `CLONE_PARENT_SETTID`, and the stack of a
/// child that shares the caller's memory (`CLONE_VM`) is the child's from the
/// moment it exists. The guest's own `set_tid` array is none: a copy of it is
/// staged, or the staged struct names an address that no mapping covers, or the
/// call was refused for an array that the kernel may read and Detcore could
/// not ([`clone3_reads_the_guests_array`]). Where Linux fails the call before
/// it uses any pointer, none is one ([`clone3_fails_before_its_pointers`]).
fn clone3_pointees(args: &[u8]) -> Vec<Pointee> {
    if clone3_fails_before_its_pointers(args) {
        return Vec::new();
    }
    let field = |offset: usize| clone3_field(args, offset);
    let flags = CloneFlags::from_bits_retain(field(0));
    let mut pointees = Vec::new();
    if flags.contains(CloneFlags::CLONE_PIDFD) {
        pointees.push(("pidfd", field(8) as usize, 4));
    }
    if flags.intersects(CloneFlags::CLONE_CHILD_SETTID | CloneFlags::CLONE_CHILD_CLEARTID) {
        pointees.push(("child_tid", field(16) as usize, 4));
    }
    if flags.contains(CloneFlags::CLONE_PARENT_SETTID) {
        pointees.push(("parent_tid", field(24) as usize, 4));
    }
    if flags.contains(CloneFlags::CLONE_VM) && field(48) != 0 {
        pointees.push(("child stack", field(40) as usize, field(48) as usize));
    }
    pointees
}

/// Whether the kernel may read the guest's own `set_tid` array for the struct
/// `args`: it names one (a count that is not zero), and
/// `copy_clone_args_from_user` does not fail the struct before it copies the
/// array, for a nonzero byte past the 88 ([`clone3_tail_e2big`]) or a shape or
/// an exit signal that it refuses ([`clone3_shape_einval`]): such an array is
/// never read. The flags, the stack and the validity of the exit signal are
/// tested after the copy (kernel/fork.c at v7.1.3: the array at 2926, then
/// `clone3_args_valid` at 3022, `copy_process` at 1996 for `CLONE_THREAD`
/// without `CLONE_SIGHAND`, `kernel_clone` at 2702; v6.17 has the array at 2811
/// and `clone3_args_valid` at 2906), so a call that Linux fails by those has had
/// its array read, and an array that cannot be read gives it EFAULT, not
/// EINVAL. That the call fails anyway ([`clone3_flags_einval`]) is no reason
/// not to look at the array, though it is one not to use the ids it names.
fn clone3_reads_the_guests_array(args: &[u8]) -> bool {
    clone3_field(args, 72) != 0 && !clone3_tail_e2big(args) && !clone3_shape_einval(args)
}

/// Whether one of the `pointees` of a `clone3` leads to the `window` of staged
/// copies through a second mapping of the same shared memory, by the mappings
/// of the host task `tid` that stands for the guest's thread
/// ([`mapping_alias`]). The answer is the clause a refusal gives: mappings that
/// cannot be read leave the question open, and are refused too.
fn alias_of_copies(
    tid: i32,
    window: &std::ops::Range<usize>,
    pointees: &[Pointee],
) -> Option<String> {
    match std::fs::read_to_string(format!("/proc/{tid}/maps")) {
        Ok(maps) => mapping_alias(&maps, window, pointees),
        Err(error) => Some(format!(
            "its mappings cannot be read ({error}), so a pointer of the call that leads to the \
             staged copies through a second mapping of the same memory cannot be ruled out"
        )),
    }
}

/// Whether, by `maps` (a `/proc/<tid>/maps` text), one of the `pointees` the
/// kernel reads or writes lies in a second mapping of the shared memory the
/// `window` of staged copies lies in, though its addresses and the window's do
/// not meet. Two mappings show the same memory when both are shared (`s`: a
/// write through one is seen through the other) and name the same file (device
/// and inode) over file offsets that meet. A shared mapping with inode 0 names
/// no file, so it has no identity to compare, and is not shown to be the same
/// memory as another. A private mapping (`p`) shows pages of its own once
/// written, which no other mapping sees, so it cannot alias.
/// The answer is the clause a refusal gives. A line that does not parse is
/// refused too: what it maps is not known.
fn mapping_alias(
    maps: &str,
    window: &std::ops::Range<usize>,
    pointees: &[Pointee],
) -> Option<String> {
    struct Mapping<'a> {
        addresses: std::ops::Range<usize>,
        shared: bool,
        offset: u64,
        device: &'a str,
        inode: u64,
    }
    fn parse(line: &str) -> Option<Mapping<'_>> {
        let mut fields = line.split_whitespace();
        let (start, end) = fields.next()?.split_once('-')?;
        let permissions = fields.next()?;
        let offset = u64::from_str_radix(fields.next()?, 16).ok()?;
        let device = fields.next()?;
        let inode = fields.next()?.parse().ok()?;
        Some(Mapping {
            addresses: usize::from_str_radix(start, 16).ok()?
                ..usize::from_str_radix(end, 16).ok()?,
            shared: permissions.ends_with('s'),
            offset,
            device,
            inode,
        })
    }
    /// The shared files, and the offsets in them, that `range` lies over.
    fn backing<'a>(
        mappings: &[Mapping<'a>],
        range: &std::ops::Range<usize>,
    ) -> Vec<(&'a str, u64, std::ops::Range<u64>)> {
        mappings
            .iter()
            .filter(|mapping| {
                mapping.shared
                    && mapping.inode != 0
                    && mapping.addresses.start < range.end
                    && range.start < mapping.addresses.end
            })
            .map(|mapping| {
                let from = range.start.max(mapping.addresses.start);
                let to = range.end.min(mapping.addresses.end);
                let first = mapping
                    .offset
                    .saturating_add((from - mapping.addresses.start) as u64);
                (
                    mapping.device,
                    mapping.inode,
                    first..first.saturating_add((to - from) as u64),
                )
            })
            .collect()
    }
    let mut mappings = Vec::new();
    for line in maps.lines() {
        match parse(line) {
            Some(mapping) => mappings.push(mapping),
            None => {
                return Some(format!(
                    "a line of its mappings cannot be parsed ({line:?}), so a pointer of the call \
                     that leads to the staged copies through a second mapping of the same memory \
                     cannot be ruled out"
                ));
            }
        }
    }
    let ours = backing(&mappings, window);
    if ours.is_empty() {
        return None;
    }
    for &(name, address, bytes) in pointees {
        if bytes == 0 {
            continue;
        }
        let target = address..address.saturating_add(bytes);
        for (device, inode, offsets) in backing(&mappings, &target) {
            if ours.iter().any(|(other, same, mine)| {
                *other == device
                    && *same == inode
                    && mine.start < offsets.end
                    && offsets.start < mine.end
            }) {
                return Some(format!(
                    "its {name} pointer, {address:#x}, leads to them through a second mapping of \
                     the same shared memory (device {device}, inode {inode})"
                ));
            }
        }
    }
    None
}

/// Reads the guest bytes at `address` into `bytes`: those a copy is about to
/// be staged over, and a copy as it stands after the call.
fn read_staged_bytes<T: RunMode, G: Guest<Detcore<T>>>(
    guest: &G,
    address: usize,
    bytes: &mut [u8],
) -> Result<(), Errno> {
    crate::syscalls::read_guest_exact(
        &guest.memory(),
        AddrMut::from_raw(address).expect("a nonzero address"),
        bytes,
    )
}

/// Puts back, region by region, the guest bytes that [`stage_clone3`] staged
/// copies over: each `(address, saved)` is written. Every region is tried; the
/// first write that fails is named in the error.
fn restore_staged_regions<T: RunMode, G: Guest<Detcore<T>>>(
    guest: &mut G,
    regions: &[(usize, &[u8])],
) -> Result<(), String> {
    let mut lost = None;
    for &(address, saved) in regions {
        let restored = AddrMut::<u8>::from_raw(address)
            .ok_or(Errno::EFAULT)
            .and_then(|at| guest.memory().write_exact(at, saved));
        if let Err(errno) = restored
            && lost.is_none()
        {
            lost = Some(format!(
                "the {} guest bytes at {address:#x} could not be put back: {errno}",
                saved.len()
            ));
        }
    }
    lost.map_or(Ok(()), Err)
}

/// Whether a `clone3`'s exit signal and the low byte of its flags pass the
/// kernel's checks: the exit signal is a signal number, and the flags hold
/// nothing in `CSIGNAL` but `CLONE_NEWTIME`, which `clone3` accepts from
/// Linux 6.3 (`clone3_args_valid`). On an older kernel, which refuses
/// `CLONE_NEWTIME` with EINVAL, a refusal after this is the conservative
/// side.
fn clone3_signal_fields_valid(flags: u64, exit_signal: u64) -> bool {
    const CSIGNAL: u64 = 0xff;
    const CLONE_NEWTIME: u64 = 0x80;
    exit_signal <= 64 && flags & CSIGNAL & !CLONE_NEWTIME == 0
}

#[cfg(test)]
mod clone3_signal_fields_tests {
    /// CLONE_NEWTIME is the one CSIGNAL bit clone3 accepts in its flags;
    /// every other one, or an exit signal above 64, is the kernel's EINVAL.
    #[test]
    fn clone3_accepts_only_clone_newtime_among_the_csignal_bits() {
        assert!(super::clone3_signal_fields_valid(0x80, 17));
        assert!(super::clone3_signal_fields_valid(0, 64));
        for bit in 0..7 {
            assert!(!super::clone3_signal_fields_valid(1 << bit, 17), "{bit}");
        }
        assert!(!super::clone3_signal_fields_valid(0, 65));
    }
}

#[cfg(test)]
mod clone3_snapshot_tests;

#[cfg(test)]
mod clone3_pointees_tests {
    use super::Pointee;
    use super::clone3_pointees;
    use super::clone3_reads_the_guests_array;

    const VM: u64 = libc::CLONE_VM as u64;
    const THREAD: u64 = libc::CLONE_THREAD as u64;
    const PIDFD: u64 = libc::CLONE_PIDFD as u64;
    const CHILD_SETTID: u64 = libc::CLONE_CHILD_SETTID as u64;
    const CHILD_CLEARTID: u64 = libc::CLONE_CHILD_CLEARTID as u64;
    const PARENT_SETTID: u64 = libc::CLONE_PARENT_SETTID as u64;
    const INTO_CGROUP: u64 = 1 << 33;
    const SIGCHLD: u64 = libc::SIGCHLD as u64;

    /// A `struct clone_args` of `len` bytes with these words, the rest zero.
    fn args(len: usize, words: &[(usize, u64)]) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        for (offset, value) in words {
            bytes[*offset..*offset + 8].copy_from_slice(&value.to_ne_bytes());
        }
        bytes
    }

    fn names(pointees: &[Pointee]) -> Vec<&'static str> {
        pointees.iter().map(|&(name, _, _)| name).collect()
    }

    /// The three output pointers, at distinct addresses.
    const POINTERS: [(usize, u64); 3] = [(8, 0x1000), (16, 0x2000), (24, 0x3000)];

    /// Linux uses `pidfd` for `CLONE_PIDFD`, `child_tid` for either of
    /// `CLONE_CHILD_SETTID` and `CLONE_CHILD_CLEARTID`, and `parent_tid` for
    /// `CLONE_PARENT_SETTID`, and no pointer for a flag that is not set: flag by
    /// flag, whatever the pointers hold.
    #[test]
    fn a_pointer_is_used_only_where_its_flags_say_so() {
        for (flags, used) in [
            (0, vec![]),
            (PIDFD, vec!["pidfd"]),
            (CHILD_SETTID, vec!["child_tid"]),
            (CHILD_CLEARTID, vec!["child_tid"]),
            (CHILD_SETTID | CHILD_CLEARTID, vec!["child_tid"]),
            (PARENT_SETTID, vec!["parent_tid"]),
            (PIDFD | PARENT_SETTID, vec!["pidfd", "parent_tid"]),
            (
                PIDFD | CHILD_SETTID | PARENT_SETTID,
                vec!["pidfd", "child_tid", "parent_tid"],
            ),
            (VM, vec![]),
        ] {
            let mut words = vec![(0, flags), (32, SIGCHLD)];
            words.extend(POINTERS);
            let bytes = args(88, &words);
            let pointees = clone3_pointees(&bytes);
            assert_eq!(names(&pointees), used, "{flags:#x}");
            for (name, address, size) in pointees {
                let offset = match name {
                    "pidfd" => 8,
                    "child_tid" => 16,
                    _ => 24,
                };
                assert_eq!(
                    (address as u64, size),
                    (POINTERS.iter().find(|word| word.0 == offset).unwrap().1, 4),
                    "{flags:#x} {name}"
                );
            }
        }
    }

    /// The stack of a child is its own to use only where it shares the memory
    /// that holds the copies.
    #[test]
    fn the_stack_of_a_child_is_used_only_by_a_child_that_shares_memory() {
        let with = |flags| args(88, &[(0, flags), (32, SIGCHLD), (40, 0x7000), (48, 0x1000)]);
        assert_eq!(
            clone3_pointees(&with(VM)),
            [("child stack", 0x7000, 0x1000)]
        );
        assert!(clone3_pointees(&with(0)).is_empty());
    }

    /// The kernel may read the guest's own array only for a struct that names
    /// one (a count that is not zero) and that `copy_clone_args_from_user` does
    /// not fail before it copies the array: a nonzero byte past the struct, an
    /// array whose shape Linux refuses, or an exit signal it refuses there is
    /// never read. The flags, the stack and the validity of the signal are
    /// tested after the array is copied (kernel/fork.c at v7.1.3: the copy at
    /// 2926, then `clone3_args_valid` at 3022, `copy_process` at 1996 for
    /// `CLONE_THREAD` without `CLONE_SIGHAND`, `kernel_clone` at 2702), so a call
    /// that fails only by those has had its array read, and an array that cannot
    /// be read gives it EFAULT, not EINVAL. The array is no pointee either way:
    /// a staged copy replaces it, or the call is refused.
    #[test]
    fn the_guests_array_is_read_only_where_the_kernel_may_read_it() {
        let array = args(88, &[(32, SIGCHLD), (64, 0x4000), (72, 3)]);
        assert!(clone3_reads_the_guests_array(&array));
        assert!(clone3_pointees(&array).is_empty());
        for (what, words) in [
            (
                "more entries than namespaces nest",
                [(64, 0x4000), (72, 33)],
            ),
            ("an address and a count of zero", [(64, 0x4000), (72, 0)]),
            ("a count and no address", [(64, 0), (72, 3)]),
            ("no array", [(64, 0), (72, 0)]),
        ] {
            let mut all = vec![(32, SIGCHLD)];
            all.extend(words);
            assert!(!clone3_reads_the_guests_array(&args(88, &all)), "{what}");
        }
        // Linux fails these before it uses a pointer.
        let tail = vec![(32, SIGCHLD), (64, 0x4000), (72, 3), (152, 1)];
        assert!(
            !clone3_reads_the_guests_array(&args(200, &tail)),
            "a nonzero byte past the struct"
        );
        let signal = vec![(32, 65), (64, 0x4000), (72, 3)];
        assert!(
            !clone3_reads_the_guests_array(&args(88, &signal)),
            "an exit signal past the last signal"
        );
        // Linux refuses these only after it has copied the array: it is read.
        const NEWNS: u64 = libc::CLONE_NEWNS as u64;
        const FS: u64 = libc::CLONE_FS as u64;
        const DETACHED: u64 = libc::CLONE_DETACHED as u64;
        const SIGHAND: u64 = libc::CLONE_SIGHAND as u64;
        const CLEAR_SIGHAND: u64 = 1 << 32;
        for (what, words) in [
            ("CLONE_THREAD without CLONE_SIGHAND", vec![(0, THREAD)]),
            ("CLONE_NEWNS with CLONE_FS", vec![(0, NEWNS | FS)]),
            ("CLONE_DETACHED", vec![(0, DETACHED)]),
            (
                "CLONE_SIGHAND with CLONE_CLEAR_SIGHAND",
                vec![(0, SIGHAND | CLEAR_SIGHAND)],
            ),
            ("a flag that no kernel knows", vec![(0, 1 << 40)]),
            ("a stack address and no size", vec![(40, 0x7000)]),
            ("a stack size and no address", vec![(48, 0x1000)]),
        ] {
            let mut all = vec![(32, SIGCHLD), (64, 0x4000), (72, 3)];
            all.extend(words);
            let bytes = args(88, &all);
            assert!(clone3_reads_the_guests_array(&bytes), "{what}");
            assert!(clone3_pointees(&bytes).is_empty(), "{what}");
        }
    }

    /// The window that the ptrace backend's stack scratch needs below the stack
    /// pointer, to the byte: a stack pointer of 1023 is below it, one of 1024
    /// is not.
    #[test]
    fn the_scratch_window_is_one_thousand_and_twenty_four_bytes() {
        assert_eq!(super::PTRACE_STACK_WINDOW, 1024);
        assert!(super::stack_pointer_below_window(0));
        assert!(super::stack_pointer_below_window(1023));
        assert!(!super::stack_pointer_below_window(1024));
    }

    /// Where Linux fails the call before it uses any pointer, none is one: a
    /// nonzero byte past the struct (E2BIG), an exit signal or a flag word that
    /// it refuses, a `CLONE_INTO_CGROUP` with no room for its field (EINVAL).
    #[test]
    fn no_pointer_is_used_by_a_call_that_linux_fails_first() {
        let flagged = |flags: u64, exit_signal: u64| {
            vec![
                (0, flags),
                (8, 0x1000),
                (16, 0x2000),
                (24, 0x3000),
                (32, exit_signal),
            ]
        };
        let every = PIDFD | CHILD_SETTID | PARENT_SETTID;
        // The control: the same pointers are used where nothing fails.
        assert_eq!(
            names(&clone3_pointees(&args(88, &flagged(every, SIGCHLD)))),
            ["pidfd", "child_tid", "parent_tid"]
        );
        let mut tail = flagged(every, SIGCHLD);
        tail.push((152, 1));
        for (what, bytes) in [
            ("a nonzero byte past the struct", args(200, &tail)),
            (
                "a thread that shares no signal handlers",
                args(88, &flagged(THREAD | CHILD_SETTID, 0)),
            ),
            (
                "an exit signal past the last signal",
                args(88, &flagged(every, 65)),
            ),
            (
                "a field for CLONE_INTO_CGROUP in a struct without room",
                args(80, &flagged(every | INTO_CGROUP, SIGCHLD)),
            ),
        ] {
            assert!(clone3_pointees(&bytes).is_empty(), "{what}");
        }
    }
}

/// Whether Linux refuses `clone_family` with EINVAL, from its flags and its
/// `struct clone_args` alone, before it reads anything else or creates
/// anything. A `clone3` is decided only where no check the kernel makes first
/// could fail another way: its struct (`clone3_read`, the call's one read of
/// it), of a size the kernel takes, was read whole with the guest's own
/// access, as `copy_from_user` reads it, has no nonzero tail past the fields
/// known here (E2BIG), and names no `set_tid` array, whose copy could fault
/// (EFAULT). Linux's EINVALs that depend on the caller's state, `CLONE_PARENT`
/// from a namespace's init and a thread after `unshare(CLONE_NEWPID)`, are
/// left to the backend. `user_limit` is the guest's user address limit, as its
/// backend reports it (`Guest::user_address_limit`), if it does.
fn linux_refuses_clone_flags(
    clone_family: &syscalls::family::CloneFamily,
    clone3_read: Option<&super::chosen_ids::Clone3Read>,
    user_limit: Option<u64>,
) -> bool {
    match clone_family {
        // `clone` takes the low 32 bits of its argument, less the exit signal
        // in the low byte, and writes a pidfd where it writes the parent's tid.
        syscalls::family::CloneFamily::Clone(clone) => {
            clone_flags_einval(u64::from(clone.flags().bits() as u32) & !0xff, true)
        }
        syscalls::family::CloneFamily::Clone3(_) => matches!(
            clone3_read,
            Some(super::chosen_ids::Clone3Read::Bytes(bytes))
                if clone3_args_einval(bytes, user_limit)
        ),
        #[cfg(not(target_arch = "aarch64"))]
        _ => false,
    }
}

/// Whether Linux refuses a clone with these `flags` with EINVAL, whatever the
/// caller's state: the check of `kernel_clone` for a pidfd written where the
/// parent's tid goes (`pidfd_is_parent_tid`), and the checks `copy_process`
/// makes first, at Linux v6.17:
/// https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.17#n2582
/// https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.17#n1935
fn clone_flags_einval(flags: u64, pidfd_is_parent_tid: bool) -> bool {
    let flags = CloneFlags::from_bits_retain(flags);
    let thread = flags.contains(CloneFlags::CLONE_THREAD);
    (flags.contains(CloneFlags::CLONE_PIDFD | CloneFlags::CLONE_PARENT_SETTID)
        && pidfd_is_parent_tid)
        || flags.contains(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_FS)
        || flags.contains(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_FS)
        || (thread && !flags.contains(CloneFlags::CLONE_SIGHAND))
        || (flags.contains(CloneFlags::CLONE_SIGHAND) && !flags.contains(CloneFlags::CLONE_VM))
        || (thread && flags.intersects(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWPID))
        || flags.contains(CloneFlags::CLONE_PIDFD | CloneFlags::CLONE_DETACHED)
}

/// Whether Linux refuses a `clone3` whose `struct clone_args` is `bytes` with
/// EINVAL before it creates anything: the checks of
/// `copy_clone_args_from_user` and `clone3_args_valid`, then
/// [`clone_flags_einval`]. False wherever another error could come first, a
/// nonzero tail (E2BIG) or a `set_tid` copy (EFAULT):
/// https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.17#n2768
/// https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.17#n2849
///
/// `clone3_stack_valid` refuses a stack range that `access_ok` refuses,
/// one whose end passes the user address limit (`__access_ok` and
/// `valid_user_address`, arch/x86/include/asm/uaccess_64.h:56-57 and 98-107
/// at v6.17). That limit is the kernel's (four- or five-level paging on a
/// host), so it is decided only from `user_limit`, the guest's limit as its
/// backend reports it, and left to the backend without one:
/// https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/fork.c?h=v6.17#n2829
fn clone3_args_einval(bytes: &[u8], user_limit: Option<u64>) -> bool {
    if clone3_tail_e2big(bytes) {
        return false;
    }
    if clone3_shape_einval(bytes) {
        return true;
    }
    clone3_field(bytes, 64) == 0 && clone3_flags_einval(bytes, user_limit)
}

/// The two flags of `clone3` that lie above the 32 bits of `clone`'s.
const CLONE_CLEAR_SIGHAND: u64 = 1 << 32;
const CLONE_INTO_CGROUP: u64 = 1 << 33;

/// A field of the `struct clone_args` `bytes`, zero-extended as the kernel
/// extends a struct shorter than its last version (`copy_struct_from_user`).
fn clone3_field(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0u8; 8];
    for (i, byte) in word.iter_mut().enumerate() {
        *byte = bytes.get(offset + i).copied().unwrap_or(0);
    }
    u64::from_ne_bytes(word)
}

/// Whether the struct `bytes` has a nonzero byte past the 88 of the last
/// version that Linux reads: `copy_struct_from_user` fails it with E2BIG, as the
/// first check after the two on the size.
fn clone3_tail_e2big(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .skip(CLONE_ARGS_SIZE_VER2)
        .any(|byte| *byte != 0)
}

/// Whether `copy_clone_args_from_user` fails the struct `bytes` with EINVAL on
/// the shape of its `set_tid` array (more entries than PID namespaces nest, or
/// an address and a count that disagree), on its exit signal, or on the field of
/// `CLONE_INTO_CGROUP`, all before it reads the array.
fn clone3_shape_einval(bytes: &[u8]) -> bool {
    let field = |offset: usize| clone3_field(bytes, offset);
    let (flags, exit_signal) = (field(0), field(32));
    let (set_tid, set_tid_size) = (field(64), field(72));
    let into_cgroup = flags & CLONE_INTO_CGROUP != 0;
    set_tid_size > 32
        || (set_tid == 0) != (set_tid_size == 0)
        || exit_signal > 64
        || (into_cgroup && (field(80) > i32::MAX as u64 || bytes.len() < CLONE_ARGS_SIZE_VER2))
}

/// Whether Linux fails a `clone3` before it uses any pointer of its struct, by
/// what the struct `bytes` alone show: a nonzero byte past its 88
/// ([`clone3_tail_e2big`]), a shape Linux refuses ([`clone3_shape_einval`]), or
/// flags, an exit signal or a stack it refuses ([`clone3_flags_einval`]),
/// whether or not the `set_tid` array is copied first: where that copy faults,
/// the call fails with EFAULT, and no pointer is used either. The guest's user
/// address limit is not asked, so a stack past it is taken as valid, the side
/// where the pointers are checked.
fn clone3_fails_before_its_pointers(bytes: &[u8]) -> bool {
    clone3_tail_e2big(bytes) || clone3_shape_einval(bytes) || clone3_flags_einval(bytes, None)
}

/// Whether `clone3_args_valid` and `copy_process` fail the struct `bytes` with
/// EINVAL on its flags, its exit signal or its stack, which
/// [`clone3_args_einval`] decides only where no `set_tid` array is copied
/// first.
fn clone3_flags_einval(bytes: &[u8], user_limit: Option<u64>) -> bool {
    let field = |offset: usize| clone3_field(bytes, offset);
    let (flags, exit_signal, stack, stack_size) = (field(0), field(32), field(40), field(48));
    let sighand = libc::CLONE_SIGHAND as u64 | CLONE_CLEAR_SIGHAND;
    flags & !(0xffff_ffff | CLONE_CLEAR_SIGHAND | CLONE_INTO_CGROUP) != 0
        || !clone3_signal_fields_valid(flags, exit_signal)
        || flags & libc::CLONE_DETACHED as u64 != 0
        || flags & sighand == sighand
        || (flags & (libc::CLONE_THREAD | libc::CLONE_PARENT) as u64 != 0 && exit_signal != 0)
        || (stack == 0) != (stack_size == 0)
        || stack.checked_add(stack_size).is_none()
        || (stack != 0 && user_limit.is_some_and(|limit| stack + stack_size > limit))
        || clone_flags_einval(flags, field(8) == field(24))
}

/// Whether the clone gate must leave a fully read `clone3` struct to
/// the backend because a Linux check that precedes the namespace
/// capability check could still refuse it: a nonzero tail past the
/// known fields is E2BIG and a `set_tid` array's copy can fault
/// (EFAULT), both in `copy_clone_args_from_user`
/// (kernel/fork.c:2768-2775, v6.17), and an argument EINVAL
/// ([`clone3_args_einval`]) precedes `copy_namespaces`' capability
/// check. False only where the struct is established clean, so the
/// gate's own EPERM cannot mask an earlier errno.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(D133765135): virtual-capability clone/chroot gate.
fn clone3_earlier_error_deferred(bytes: &[u8], user_limit: Option<u64>) -> bool {
    if bytes
        .iter()
        .skip(CLONE_ARGS_SIZE_VER2)
        .any(|byte| *byte != 0)
    {
        return true;
    }
    let set_tid = {
        let mut word = [0u8; 8];
        for (i, byte) in word.iter_mut().enumerate() {
            *byte = bytes.get(64 + i).copied().unwrap_or(0);
        }
        u64::from_ne_bytes(word)
    };
    set_tid != 0 || clone3_args_einval(bytes, user_limit)
}

#[cfg(test)]
mod linux_clone_einval_tests {
    use super::clone_flags_einval;
    use super::clone3_args_einval;
    use super::clone3_earlier_error_deferred;

    const VM: u64 = libc::CLONE_VM as u64;
    const FS: u64 = libc::CLONE_FS as u64;
    const FILES: u64 = libc::CLONE_FILES as u64;
    const SIGHAND: u64 = libc::CLONE_SIGHAND as u64;
    const THREAD: u64 = libc::CLONE_THREAD as u64;
    const PIDFD: u64 = 0x1000;
    const PARENT_SETTID: u64 = libc::CLONE_PARENT_SETTID as u64;
    /// glibc's pthread_create flags, less the tid and TLS flags.
    const PTHREAD: u64 = VM | FS | FILES | SIGHAND | THREAD | libc::CLONE_SYSVSEM as u64;

    /// Exactly copy_process's first checks and kernel_clone's pidfd check
    /// refuse: never the sharing Linux allows, such as a process with
    /// CLONE_VM and CLONE_FS, CLONE_FILES or CLONE_SIGHAND, or a thread
    /// without CLONE_FS, CLONE_FILES or CLONE_SYSVSEM.
    #[test]
    fn only_the_kernels_flag_rules_refuse() {
        let newns = libc::CLONE_NEWNS as u64;
        let newuser = libc::CLONE_NEWUSER as u64;
        let newpid = libc::CLONE_NEWPID as u64;
        let detached = libc::CLONE_DETACHED as u64;
        for (flags, pidfd_is_parent_tid, einval) in [
            (0, true, false),
            (VM | libc::CLONE_VFORK as u64, true, false),
            (PTHREAD, true, false),
            (VM | SIGHAND | THREAD, true, false),
            (VM | FS, true, false),
            (VM | FILES, true, false),
            (VM | SIGHAND, true, false),
            (VM | SIGHAND | THREAD | newns, true, false),
            (PIDFD | PTHREAD, true, false),
            (PIDFD | PARENT_SETTID, false, false),
            (newns | FS, true, true),
            (newuser | FS, true, true),
            (VM | FS | FILES | THREAD, true, true),
            (SIGHAND, true, true),
            (PTHREAD | newpid, true, true),
            (VM | SIGHAND | THREAD | newuser, true, true),
            (PIDFD | PARENT_SETTID, true, true),
            (PIDFD | detached, true, true),
        ] {
            assert_eq!(
                clone_flags_einval(flags, pidfd_is_parent_tid),
                einval,
                "{flags:#x} {pidfd_is_parent_tid}"
            );
        }
    }

    /// A clone_args of `len` bytes with these fields, the rest zero.
    fn args(len: usize, fields: &[(usize, u64)]) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        for (offset, value) in fields {
            bytes[*offset..*offset + 8].copy_from_slice(&value.to_ne_bytes());
        }
        bytes
    }

    /// clone3's own checks refuse first, in their order: a set_tid shape,
    /// the exit signal, CLONE_INTO_CGROUP's field, then flags clone3 does not
    /// take, CLONE_SIGHAND with CLONE_CLEAR_SIGHAND, an exit signal for a
    /// thread and an unpaired or overflowing stack. Where the kernel could
    /// fail another way first, a nonzero tail (E2BIG) or a set_tid array to
    /// copy (EFAULT), nothing is decided.
    #[test]
    fn clone3_decides_only_what_the_kernel_checks_first() {
        let sigchld = libc::SIGCHLD as u64;
        let fork = [(32, sigchld)];
        for (bytes, einval) in [
            (args(64, &fork), false),
            (args(88, &[(0, PTHREAD), (40, 0x1000), (48, 0x1000)]), false),
            (args(88, &[(0, 0x80), (32, sigchld)]), false),
            (args(128, &[(0, VM | FS), (32, sigchld)]), false),
            (args(88, &[(0, PTHREAD), (32, sigchld)]), true),
            (
                args(88, &[(0, libc::CLONE_PARENT as u64), (32, sigchld)]),
                true,
            ),
            (args(88, &[(0, 0x11)]), true),
            (args(88, &[(0, libc::CLONE_DETACHED as u64)]), true),
            (args(88, &[(0, VM | SIGHAND | (1 << 32))]), true),
            (args(88, &[(0, 1 << 34)]), true),
            (args(88, &[(32, 65)]), true),
            (args(88, &[(40, 0x1000)]), true),
            (args(88, &[(48, 0x1000)]), true),
            (args(88, &[(40, u64::MAX), (48, 2)]), true),
            (args(88, &[(64, 0x1000)]), true),
            (args(88, &[(72, 1)]), true),
            (args(88, &[(64, 0x1000), (72, 33)]), true),
            (args(80, &[(0, 1 << 33)]), true),
            (args(88, &[(0, 1 << 33), (80, 1 << 31)]), true),
            (args(88, &[(0, 1 << 33), (80, 3)]), false),
            (args(88, &[(0, THREAD), (64, 0x1000), (72, 1)]), false),
            (args(96, &[(0, THREAD), (88, 1)]), false),
            (args(96, &[(0, THREAD)]), true),
            (
                args(88, &[(0, PIDFD | PARENT_SETTID), (8, 8), (24, 8)]),
                true,
            ),
            (
                args(88, &[(0, PIDFD | PARENT_SETTID), (8, 8), (24, 16)]),
                false,
            ),
            (
                args(64, &[(0, libc::CLONE_NEWNS as u64 | FS), (32, sigchld)]),
                true,
            ),
        ] {
            assert_eq!(clone3_args_einval(&bytes, None), einval, "{bytes:x?}");
        }
    }

    /// A stack whose end passes the user address limit the backend reports
    /// is refused, as `access_ok` refuses it: one in the kernel's half, and
    /// one a byte past the limit. One that ends at the limit is not, and
    /// without a reported limit nothing is decided from the stack's place.
    #[test]
    fn clone3_refuses_a_stack_past_the_reported_user_limit() {
        let sigchld = libc::SIGCHLD as u64;
        let limit = (1_u64 << 47) - 4096;
        let stack = |base: u64, size: u64| args(88, &[(32, sigchld), (40, base), (48, size)]);
        for (bytes, user_limit, einval) in [
            (stack(0xffff_8000_0000_0000, 0x1000), Some(limit), true),
            (stack(0xffff_8000_0000_0000, 0x1000), None, false),
            (stack(limit - 0x1000, 0x1001), Some(limit), true),
            (stack(limit - 0x1000, 0x1000), Some(limit), false),
            (stack(0x7000_0000, 0x1000), Some(limit), false),
            (args(88, &[(32, sigchld)]), Some(limit), false),
        ] {
            assert_eq!(
                clone3_args_einval(&bytes, user_limit),
                einval,
                "{bytes:x?} {user_limit:?}"
            );
        }
    }

    /// Where two kernels order the same two failures differently: an exit
    /// signal that is not a signal, and a `set_tid` array that cannot be read.
    /// Bits of `exit_signal` above the eight of `CSIGNAL` fail with EINVAL
    /// before the array is copied, in v6.17 and in v7.1.3
    /// (`copy_clone_args_from_user`). A value that fits them but is above 64
    /// (65 to 255) fails before the array in v6.17, which tests `valid_signal`
    /// there, and after it in v7.1.3, where `kernel_clone` does, so an array
    /// that cannot be read gives EINVAL on v6.17 and EFAULT on v7.1.3 (a
    /// readable one gives EINVAL on both). Detcore decides what v6.17 does, as
    /// the check did before this change: this test pins that, row by row, and
    /// that the two kernels differ in these rows and in no others. What this
    /// host's kernel, v7.1.3, answers natively is the parity guest's case
    /// `settid_badsignal_first`.
    #[test]
    fn an_invalid_exit_signal_is_decided_before_the_array_as_v6_17_orders_it() {
        let sigchld = libc::SIGCHLD as u64;
        // The exit signal, and the answer for an array that cannot be read on
        // v6.17 and on v7.1.3.
        for (exit_signal, v6_17, v7_1_3) in [
            (1_u64 << 32, "EINVAL", "EINVAL"),
            (256, "EINVAL", "EINVAL"),
            (255, "EINVAL", "EFAULT"),
            (65, "EINVAL", "EFAULT"),
            (64, "EFAULT", "EFAULT"),
            (sigchld, "EFAULT", "EFAULT"),
            (0, "EFAULT", "EFAULT"),
        ] {
            let bytes = args(88, &[(32, exit_signal), (64, 0x1000), (72, 1)]);
            assert_eq!(
                clone3_args_einval(&bytes, None),
                v6_17 == "EINVAL",
                "an exit signal of {exit_signal:#x}: decided before the array where v6.17 does"
            );
            assert_eq!(
                v6_17 != v7_1_3,
                (65..=255).contains(&exit_signal),
                "an exit signal of {exit_signal:#x}: the kernels differ for 65 to 255 only"
            );
        }
    }
    /// The clone gate defers exactly where an earlier Linux error could
    /// precede its EPERM: a nonzero tail past VER2 (E2BIG), any set_tid
    /// array (its copy can fault, and its flag rules are EINVAL), and an
    /// argument EINVAL. A clean namespace struct is gated, not deferred.
    #[test]
    fn clone_gate_defers_to_earlier_linux_errors() {
        let sigchld = libc::SIGCHLD as u64;
        let newns = libc::CLONE_NEWNS as u64;
        // Clean CLONE_NEWNS, exit signal only: the gate decides.
        assert!(!clone3_earlier_error_deferred(
            &args(88, &[(0, newns), (32, sigchld)]),
            None
        ));
        // Nonzero extension tail at 96 bytes: E2BIG precedes EPERM.
        assert!(clone3_earlier_error_deferred(
            &args(96, &[(0, newns), (32, sigchld), (88, 1)]),
            None
        ));
        // A set_tid array: its copy/validation precedes the gate.
        assert!(clone3_earlier_error_deferred(
            &args(88, &[(0, newns), (32, sigchld), (64, 0x1000), (72, 1)]),
            None
        ));
        // CLONE_NEWNS|CLONE_FS is EINVAL before any capability check.
        assert!(clone3_earlier_error_deferred(
            &args(88, &[(0, newns | FS), (32, sigchld)]),
            None
        ));
    }
}

/// Where a `CLONE_PIDFD` clone writes the new process's pidfd (`clone`'s
/// `parent_tid` argument, or `clone3`'s `pidfd` field), for a child Detcore
/// tracks the pidfd of (`Detcore::register_clone_pidfd`): one that shares
/// neither the caller's memory nor its descriptor table and is no vfork
/// child. Such a child could rewrite the word, or close or replace the
/// descriptor, before the caller tracks it, and a vfork parent resumes, and
/// tracks it, only after its child is done, while a sibling may already
/// use the pidfd; Detcore leaves those pidfds untracked, as before
/// https://github.com/rrnewton/hermit/issues/4430
/// (https://github.com/rrnewton/hermit/issues/4443). A `clone3`'s pidfd
/// address is the `pidfd` field of `clone3_read`, the call's one read of its
/// struct.
fn clone_pidfd_address(
    clone_family: &syscalls::family::CloneFamily,
    clone3_read: Option<&super::chosen_ids::Clone3Read>,
    flags: CloneFlags,
) -> Option<usize> {
    let (flags, address) = match clone_family {
        syscalls::family::CloneFamily::Clone(clone) => {
            (flags, clone.ptid().map(|ptid| ptid.as_raw()))
        }
        syscalls::family::CloneFamily::Clone3(_) => {
            (flags, Some(usize::try_from(clone3_read?.field(8)?).ok()?))
        }
        #[cfg(not(target_arch = "aarch64"))]
        _ => return None,
    };
    if !flags.contains(CloneFlags::CLONE_PIDFD)
        || flags
            .intersects(CloneFlags::CLONE_VM | CloneFlags::CLONE_FILES | CloneFlags::CLONE_VFORK)
    {
        return None;
    }
    address
}

/// A5 step 3c.1e B (<https://github.com/rrnewton/hermit/issues/4485>): a
/// managed child wait under the in-guest delivery gate reads the guest's mask
/// without replacing it and restores nothing, so the mask its requests publish
/// while it parks, and the one the guest resumes under, is the guest's own,
/// never "every signal blocked".
#[cfg(test)]
mod disposition_mask_tests {
    use std::sync::Mutex;

    use reverie::Errno;
    use reverie::Error;
    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Guest;
    use reverie::Pid;
    use reverie::syscalls::Addr;
    use reverie::syscalls::AddrMut;
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::MemoryAccess;
    use reverie::syscalls::SyscallInfo;

    use super::*;
    use crate::tool_global::GlobalState;

    const GUEST_MASK: KernelSigset = (1 << (libc::SIGUSR1 - 1)) | (1 << (libc::SIGHUP - 1));

    struct UnusedStack;
    struct UnusedStackGuard;
    impl Drop for UnusedStackGuard {
        fn drop(&mut self) {}
    }
    impl reverie::Stack for UnusedStack {
        type StackGuard = UnusedStackGuard;
        fn size(&self) -> usize {
            panic!("the disposition mask uses the caller's addresses")
        }
        fn capacity(&self) -> usize {
            panic!("the disposition mask uses the caller's addresses")
        }
        fn push<'a, V>(&mut self, _: V) -> Addr<'a, V> {
            panic!("the disposition mask uses the caller's addresses")
        }
        fn reserve<'a, V>(&mut self) -> AddrMut<'a, V> {
            panic!("the disposition mask uses the caller's addresses")
        }
        fn commit(self) -> Result<Self::StackGuard, Errno> {
            panic!("the disposition mask uses the caller's addresses")
        }
    }

    /// A thread whose backend answers each injected `rt_sigprocmask` as the
    /// kernel would for a thread whose mask is `mask`, and records the
    /// `(how, set given)` of each.
    struct MaskGuest {
        config: Config,
        thread: crate::ThreadState<crate::SeededMode>,
        mask: KernelSigset,
        calls: Mutex<Vec<(i32, bool)>>,
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for MaskGuest {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            panic!("the disposition mask sends no RPC here: {:?}", message.2)
        }
        fn config(&self) -> &Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for MaskGuest {
        type Memory = LocalMemory;
        type Stack = UnusedStack;
        fn tid(&self) -> Pid {
            Pid::from_raw(41)
        }
        fn pid(&self) -> Pid {
            Pid::from_raw(41)
        }
        fn ppid(&self) -> Option<Pid> {
            None
        }
        fn memory(&self) -> LocalMemory {
            LocalMemory::new()
        }
        fn thread_state(&self) -> &crate::ThreadState<crate::SeededMode> {
            &self.thread
        }
        fn thread_state_mut(&mut self) -> &mut crate::ThreadState<crate::SeededMode> {
            &mut self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("no registers are read")
        }
        async fn stack(&mut self) -> UnusedStack {
            panic!("the disposition mask uses the caller's addresses")
        }
        async fn daemonize(&mut self) {
            panic!("no daemonize")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            assert_eq!(call.number(), syscalls::Sysno::rt_sigprocmask);
            let args = call.into_parts().1;
            let (how, set, old) = (args.arg0 as i32, args.arg1, args.arg2);
            self.calls.lock().unwrap().push((how, set != 0));
            let previous = self.mask;
            if set != 0 {
                let set: KernelSigset = LocalMemory::new()
                    .read_value(Addr::<KernelSigset>::from_raw(set).unwrap())
                    .unwrap();
                self.mask = set;
            }
            if old != 0 {
                LocalMemory::new()
                    .write_value(AddrMut::<KernelSigset>::from_raw(old).unwrap(), &previous)
                    .unwrap();
            }
            Ok(0)
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("no tail injection")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("no timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("no clock")
        }
    }

    fn mask_guest(gate: bool) -> MaskGuest {
        let mut config = Config {
            sequentialize_threads: true,
            max_timeslice: None,
            in_guest_signal_delivery: gate,
            ..Config::default()
        };
        config.backend = reverie::BackendCapabilities::LITEINST_IN_GUEST;
        let detpid = DetPid::from_raw(41);
        let mut thread = crate::ThreadState::<crate::SeededMode>::new(detpid, &config, ());
        thread.detpid = Some(detpid);
        MaskGuest {
            config,
            thread,
            mask: GUEST_MASK,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Under the gate the wait's mask step is a query and its restore is
    /// nothing, so the guest's mask stays its own throughout; with the gate
    /// off the in-guest backend keeps today's block and restore. Mutation:
    /// "the block left in place under the gate" (the gated row's mask is the
    /// blocked set while the wait runs, and its calls show a set).
    #[tokio::test]
    async fn a_gated_managed_wait_reads_the_guest_mask_without_replacing_it() {
        for (gate, calls_during, mask_during, calls_after) in [
            (
                true,
                vec![(libc::SIG_SETMASK, false)],
                GUEST_MASK,
                vec![(libc::SIG_SETMASK, false)],
            ),
            (
                false,
                vec![(libc::SIG_SETMASK, true)],
                blocked_signal_mask(),
                vec![(libc::SIG_SETMASK, true), (libc::SIG_SETMASK, true)],
            ),
        ] {
            let mut guest = mask_guest(gate);
            let blocked = blocked_signal_mask();
            let mut old = 0 as KernelSigset;
            let blocked_addr =
                Addr::<KernelSigset>::from_raw(&blocked as *const _ as usize).unwrap();
            let old_addr = AddrMut::<KernelSigset>::from_raw(&mut old as *mut _ as usize).unwrap();
            let read = block_signals_for_disposition(&mut guest, blocked_addr, old_addr)
                .await
                .unwrap();
            assert_eq!(read, GUEST_MASK, "gate={gate}");
            assert_eq!(*guest.calls.lock().unwrap(), calls_during, "gate={gate}");
            assert_eq!(
                guest.mask, mask_during,
                "gate={gate}: the mask while the wait runs"
            );
            restore_signals_after_disposition(
                &mut guest,
                read,
                (old_addr.as_raw(), old_addr.as_raw() + 8),
                &[],
            )
            .await
            .unwrap();
            assert_eq!(*guest.calls.lock().unwrap(), calls_after, "gate={gate}");
            assert_eq!(
                guest.mask, GUEST_MASK,
                "gate={gate}: the mask after the wait"
            );
        }
    }

    /// The guest aims `infop` at the scratch word holding its saved mask,
    /// so the result copyout zeroes that word. The restore still puts the
    /// guest's own mask back, and it leaves the result and the rusage
    /// exactly as the copyout left them. The fault form is the same
    /// frame with only the stores before the fault present.
    #[tokio::test]
    async fn a_result_over_the_saved_mask_does_not_unblock_the_guest() {
        for faulted in [false, true] {
            let mut guest = mask_guest(false);
            let mut scratch = vec![0xa5u8; 304];
            let base = scratch.as_mut_ptr() as usize;
            let blocked = blocked_signal_mask();
            scratch[..8].copy_from_slice(&blocked.to_ne_bytes());
            let blocked_addr = Addr::<KernelSigset>::from_raw(base).unwrap();
            let old_addr = AddrMut::<KernelSigset>::from_raw(base + 8).unwrap();
            let saved = block_signals_for_disposition(&mut guest, blocked_addr, old_addr)
                .await
                .unwrap();
            assert_eq!(saved, GUEST_MASK);
            // infop at the saved mask, rusage right behind it. The six
            // stores land, or only the first two do before a fault.
            let info = base;
            let rusage = base + 128;
            for (index, offset) in [0usize, 4, 8, 16, 20, 24].into_iter().enumerate() {
                if faulted && index >= 2 {
                    break;
                }
                scratch[offset..offset + 4].fill(0);
            }
            let after_copyout = scratch.clone();
            restore_signals_after_disposition(
                &mut guest,
                saved,
                (base, base + scratch.len()),
                &[(info, 128), (rusage, 144)],
            )
            .await
            .unwrap();
            assert_eq!(guest.mask, GUEST_MASK, "faulted={faulted}");
            assert_eq!(
                &scratch[..272],
                &after_copyout[..272],
                "faulted={faulted}: the outputs are untouched"
            );
        }
    }

    /// However the two outputs sit over the frame, a slot stays free.
    #[test]
    fn the_restore_scratch_always_leaves_a_slot() {
        for (frame, outputs) in [(304usize, [128usize, 144]), (176, [4, 144])] {
            for first in 0..=frame {
                for second in 0..=frame {
                    let spans = [
                        (10_000 + first.saturating_sub(outputs[0]), outputs[0]),
                        (10_000 + second.saturating_sub(outputs[1]), outputs[1]),
                    ];
                    // Placements that start inside the frame matter most;
                    // the shifted forms above also cover partial overlaps.
                    let slot =
                        mask_restore_slot((10_000, 10_000 + frame), &spans).expect("a free slot");
                    assert!(slot >= 10_000 && slot + 8 <= 10_000 + frame);
                    for (at, length) in spans {
                        assert!(slot + 8 <= at || slot >= at + length, "{slot} {spans:?}");
                    }
                }
                for second in 0..=frame {
                    let spans = [(10_000 + first, outputs[0]), (10_000 + second, outputs[1])];
                    assert!(
                        mask_restore_slot((10_000, 10_000 + frame), &spans).is_some(),
                        "frame={frame} spans={spans:?}"
                    );
                }
            }
        }
        // Mixed placements too: one output starting before the frame,
        // the other well inside it.
        for first in (0..=304).step_by(7) {
            for second in (0..=304).step_by(11) {
                let spans = [(10_000 - 128 + first, 128), (10_000 + second, 144)];
                assert!(
                    mask_restore_slot((10_000, 10_304), &spans).is_some(),
                    "{spans:?}"
                );
            }
        }
        assert_eq!(mask_restore_slot((0, 7), &[]), None);
        assert_eq!(mask_restore_slot((100, 108), &[(100, 8)]), None);
    }

    /// Linux's entry order: options before the selector, so bad options
    /// win over a pid that names no child, and each selector excludes
    /// exactly the ids Linux excludes.
    #[test]
    fn waitid_entry_validation_follows_linux() {
        let call = |which: i32, pid: i32, options: i32| {
            syscalls::Waitid::new()
                .with_which(which)
                .with_pid(pid)
                .with_options(options)
        };
        for (which, pid, options, expected) in [
            (libc::P_PID as i32, 999_999, 0, Err(Errno::EINVAL)),
            (libc::P_PID as i32, 0, 0, Err(Errno::EINVAL)),
            (999, 0, 0, Err(Errno::EINVAL)),
            (999, 123, libc::WEXITED, Err(Errno::EINVAL)),
            (libc::P_PID as i32, 0, libc::WEXITED, Err(Errno::EINVAL)),
            (libc::P_PID as i32, 1, libc::WEXITED, Ok(())),
            (libc::P_PGID as i32, -5, libc::WEXITED, Err(Errno::EINVAL)),
            (libc::P_PGID as i32, 0, libc::WEXITED, Ok(())),
            (libc::P_PIDFD as i32, -1, libc::WEXITED, Err(Errno::EINVAL)),
            (libc::P_PIDFD as i32, 0, libc::WEXITED, Ok(())),
            (libc::P_ALL as i32, -5, libc::WEXITED, Ok(())),
            (
                libc::P_ALL as i32,
                0,
                libc::WEXITED | 0x1000,
                Err(Errno::EINVAL),
            ),
            (libc::P_ALL as i32, 0, libc::WNOHANG, Err(Errno::EINVAL)),
            (libc::P_ALL as i32, 0, libc::WSTOPPED, Ok(())),
        ] {
            assert_eq!(
                validate_waitid_arguments(call(which, pid, options)),
                expected,
                "which={which} pid={pid} options={options}"
            );
        }
    }

    /// The frame level is the closest a test can drive: a guest can't
    /// consume tool scratch, so this proves the reservation answers
    /// `None` exactly where both waits now refuse as themselves, rather
    /// than proving the guest-visible errno.
    #[test]
    fn a_frame_without_room_refuses_rather_than_panicking() {
        struct FakeGuard;
        impl Drop for FakeGuard {
            fn drop(&mut self) {}
        }
        struct FakeStack {
            size: usize,
            capacity: usize,
        }
        impl Stack for FakeStack {
            type StackGuard = FakeGuard;
            fn size(&self) -> usize {
                self.size
            }
            fn capacity(&self) -> usize {
                self.capacity
            }
            fn push<'s, T>(&mut self, _value: T) -> Addr<'s, T> {
                self.reserve::<T>().into()
            }
            fn reserve<'s, T>(&mut self) -> AddrMut<'s, T> {
                let at = 10_000 + self.size;
                self.size += size_of::<T>();
                assert!(self.size <= self.capacity, "reserve must not overflow");
                AddrMut::from_raw(at).unwrap()
            }
            fn commit(self) -> Result<FakeGuard, Errno> {
                Ok(FakeGuard)
            }
        }
        // Outputs covering a 48-byte wait4 frame, with no room to extend.
        let mut stack = FakeStack {
            size: 48,
            capacity: 48,
        };
        assert_eq!(
            scratch_with_restore_slot(&mut stack, (10_000, 10_048), &[(10_000, 144)]),
            None
        );
        // The same frame with room grows, and an ordinary frame doesn't.
        let mut stack = FakeStack {
            size: 48,
            capacity: 896,
        };
        let grown =
            scratch_with_restore_slot(&mut stack, (10_000, 10_048), &[(10_000, 144)]).unwrap();
        assert!(mask_restore_slot(grown, &[(10_000, 144)]).is_some());
        let mut stack = FakeStack {
            size: 48,
            capacity: 48,
        };
        assert_eq!(
            scratch_with_restore_slot(&mut stack, (10_000, 10_048), &[(20_000, 144)]),
            Some((10_000, 10_048))
        );
    }
}
