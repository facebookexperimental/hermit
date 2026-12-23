/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! System calls for dealing with threads and concurrency.
use std::time::Duration;

use nix::sys::signal::Signal;
use reverie::Error;
use reverie::Guest;
use reverie::Stack;
use reverie::syscalls;
use reverie::syscalls::AddrMut;
use reverie::syscalls::ClockId;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::Sysno;
use reverie::syscalls::Timespec;
use reverie::syscalls::Timeval;
use reverie::syscalls::family::NanosleepFamily;
use tracing::error;
use tracing::info;
use tracing::trace;

use super::signal::SleepCheck;
use super::signal::SleepSignal;
use crate::cpu_clock;
use crate::cpu_clock::ClockIdClass;
use crate::cpu_clock::ClockLookup;
use crate::cpu_clock::ClockTask;
use crate::detlog;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::run_mode::RunMode;
use crate::scheduler::Priority;
use crate::scheduler::expiry_log::ExpiryKind;
use crate::tool_global::PosixTimerNotification;
use crate::tool_global::ResumeStatus;
use crate::tool_global::SigalrmControl;
use crate::tool_global::posix_timer_thread;
use crate::tool_global::refuse_sigalrm;
use crate::tool_global::register_posix_timer;
use crate::tool_global::thread_observe_time;
use crate::tool_local::Detcore;
use crate::types::LogicalTime;
use crate::types::PosixTimerThread;
use crate::types::SigWrapper;
use crate::r#unsafe::GuestCopies;
use crate::r#unsafe::GuestSigevent;

/// Whether Linux accepts `clockid` in clock_gettime and clock_getres, as far as
/// the id alone decides: the fixed clocks 0 to 9 and CLOCK_TAI (11). Linux
/// answers EINVAL for 10 (CLOCK_SGI_CYCLE, gone since Linux 4.x) and for
/// every id from 12 up. A negative id names a process's or thread's CPU
/// clock, or a clock descriptor; whether it is valid depends on the process
/// or descriptor it names, so it is accepted here as before.
fn clock_id_is_known(clockid: ClockId) -> bool {
    match raw_clock_id(clockid) {
        0..=9 | 11 => true,
        id => id < 0,
    }
}

/// `clockid` as the kernel's `clockid_t`.
fn raw_clock_id(clockid: ClockId) -> i32 {
    use reverie::syscalls::FromToRaw;
    clockid.into_raw() as i32
}

/// Linux's answer to `timer_create` for `clockid` alone, which it gives
/// before it reads the notification (`do_timer_create`,
/// kernel/time/posix-timers.c:448-455 at v6.12): EINVAL for an id with no
/// clock (`clockid_to_kclock` and the `posix_clocks` table at :1529-1556: 10,
/// and 12 up), EOPNOTSUPP for a clock with no timers (CLOCK_MONOTONIC_RAW,
/// CLOCK_REALTIME_COARSE, CLOCK_MONOTONIC_COARSE, and a clock descriptor: a
/// negative id with `(id & CLOCKFD_MASK) == CLOCKFD`, which names
/// `clock_posix_dynamic`, kernel/time/posix-clock.c:334-339, whatever
/// descriptor it encodes; include/linux/posix-timers_types.h:24-32), and
/// EINVAL for a negative id whose clock bits name no CPU clock (`(id & 7) ==
/// 7`: per-thread with CPUCLOCK_WHICH 3, which is CPUCLOCK_MAX, so
/// `pid_for_clock` refuses it from the bits alone,
/// kernel/time/posix-cpu-timers.c:63-64, and `posix_cpu_timer_create`
/// answers EINVAL, :392-395). `None` for the clocks with timers, for the
/// alarm clocks (whose answer depends on the host) and for the other
/// negative ids, CPU clocks, whose answer depends on the process or thread
/// the id names: a CPU-clock id naming a task that does not exist therefore
/// gets the reserved-signal EPERM where Linux answers EINVAL. Only a
/// `timer_create` whose sigevent names a reserved signal reads it, right
/// after the copy and before the notification is checked, as Linux orders
/// them, so that neither the refusal nor Detcore's notification checks come
/// before Linux's clock answer. Detcore's virtual timers do not otherwise
/// check the clock, which https://github.com/rrnewton/hermit/issues/4556
/// tracks together with the CPU-clock case above.
fn timer_create_clock_refusal(clockid: ClockId) -> Option<Errno> {
    use reverie::syscalls::FromToRaw;
    const CLOCKFD: i32 = 3;
    const CLOCKFD_MASK: i32 = 4 | 3;
    if !clock_id_is_known(clockid) {
        return Some(Errno::EINVAL);
    }
    match clockid.into_raw() as i32 {
        libc::CLOCK_MONOTONIC_RAW | libc::CLOCK_REALTIME_COARSE | libc::CLOCK_MONOTONIC_COARSE => {
            Some(Errno::EOPNOTSUPP)
        }
        id if id < 0 && id & CLOCKFD_MASK == CLOCKFD => Some(Errno::EOPNOTSUPP),
        // CPUCLOCK_PERTHREAD_MASK | CPUCLOCK_MAX: no CPU clock.
        id if id < 0 && id & CLOCKFD_MASK == CLOCKFD_MASK => Some(Errno::EINVAL),
        _ => None,
    }
}

/// A clock's name, for a refusal that names it: the constant's name for a
/// fixed clock, else its raw id (a negative one names a CPU clock or a clock
/// descriptor).
fn clock_name(id: i32) -> String {
    match id {
        libc::CLOCK_REALTIME => "CLOCK_REALTIME".to_owned(),
        libc::CLOCK_MONOTONIC => "CLOCK_MONOTONIC".to_owned(),
        libc::CLOCK_PROCESS_CPUTIME_ID => "CLOCK_PROCESS_CPUTIME_ID".to_owned(),
        libc::CLOCK_THREAD_CPUTIME_ID => "CLOCK_THREAD_CPUTIME_ID".to_owned(),
        libc::CLOCK_MONOTONIC_RAW => "CLOCK_MONOTONIC_RAW".to_owned(),
        libc::CLOCK_REALTIME_COARSE => "CLOCK_REALTIME_COARSE".to_owned(),
        libc::CLOCK_MONOTONIC_COARSE => "CLOCK_MONOTONIC_COARSE".to_owned(),
        libc::CLOCK_BOOTTIME => "CLOCK_BOOTTIME".to_owned(),
        libc::CLOCK_REALTIME_ALARM => "CLOCK_REALTIME_ALARM".to_owned(),
        libc::CLOCK_BOOTTIME_ALARM => "CLOCK_BOOTTIME_ALARM".to_owned(),
        libc::CLOCK_TAI => "CLOCK_TAI".to_owned(),
        id if id < 0 => format!("the CPU clock or clock descriptor {id}"),
        id => format!("clock id {id}"),
    }
}

/// What an absolute `clock_nanosleep` can do under `hermit record` with real
/// time (`Detcore::timed_waits_on_host_clock`), by its clock alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AbsoluteSleepClock {
    /// The sleep can wait, on a host `CLOCK_MONOTONIC` deadline:
    /// `CLOCK_MONOTONIC`, whose absolute value is that deadline as it is, and
    /// `CLOCK_REALTIME`, which converts through one recorded read.
    HostDeadline,
    /// The clock has sleeps on Linux, but no value of it converts to a host
    /// monotonic deadline, so one recorded read of the clock itself decides:
    /// a deadline it has reached returns at once, and one it has not is
    /// refused by name. A CPU clock counts CPU time, `CLOCK_TAI` stands at an
    /// offset from realtime, and `CLOCK_BOOTTIME` counts the host's suspends.
    /// Read as `CLOCK_MONOTONIC`, such a sleep ended at once, early, or
    /// never; a deadline already reached needs no conversion at all, which
    /// is where the virtualized CPU-clock sleep draws the same line
    /// (`Detcore::cpu_clock_sleep`).
    ReachedOrRefused,
    /// Linux's own answer for the id, whatever the deadline (`clock_nanosleep`,
    /// kernel/time/posix-timers.c: a clock with no `nsleep` answers
    /// EOPNOTSUPP, and an id with no clock EINVAL).
    NoSleep(Errno),
    /// An alarm clock, refused by name with the reason given. Its sleeps also
    /// need `CAP_WAKE_ALARM`, which a reading of the clock cannot decide, so
    /// a reached deadline is not on its own a sleep Linux would have served.
    Refused(String),
}

/// [`AbsoluteSleepClock`] for `clockid`, total over every id a guest can
/// name. The fixed clocks split as Linux's `posix_clocks` table splits them,
/// and a negative id is a CPU clock, a clock descriptor, or no clock at all
/// (`cpu_clock::classify`). `CLOCK_THREAD_CPUTIME_ID` has no `nsleep`
/// (`clock_thread`, kernel/time/posix-cpu-timers.c), while a negative thread
/// clock does, so the two spellings of a thread's clock differ here as they
/// do on Linux.
pub(crate) fn absolute_sleep_clock(clockid: ClockId) -> AbsoluteSleepClock {
    use AbsoluteSleepClock::*;
    let id = raw_clock_id(clockid);
    match id {
        libc::CLOCK_REALTIME | libc::CLOCK_MONOTONIC => HostDeadline,
        libc::CLOCK_PROCESS_CPUTIME_ID | libc::CLOCK_BOOTTIME | libc::CLOCK_TAI => ReachedOrRefused,
        libc::CLOCK_THREAD_CPUTIME_ID
        | libc::CLOCK_MONOTONIC_RAW
        | libc::CLOCK_REALTIME_COARSE
        | libc::CLOCK_MONOTONIC_COARSE => NoSleep(Errno::EOPNOTSUPP),
        libc::CLOCK_REALTIME_ALARM | libc::CLOCK_BOOTTIME_ALARM => Refused(format!(
            "an absolute sleep on {} under record: only absolute CLOCK_MONOTONIC and \
             CLOCK_REALTIME sleeps have a host-clock deadline, and an alarm sleep also \
             needs CAP_WAKE_ALARM",
            clock_name(id)
        )),
        id if id < 0 => match cpu_clock::classify(id) {
            ClockIdClass::Cpu(_) => ReachedOrRefused,
            ClockIdClass::NoCpuClock => NoSleep(Errno::EINVAL),
            // The one negative id left names a clock descriptor, which Linux
            // gives no sleeps.
            ClockIdClass::Other => NoSleep(Errno::EOPNOTSUPP),
        },
        _ => NoSleep(Errno::EINVAL),
    }
}

/// The refusal of an absolute `clock_nanosleep` under record on a clock with
/// no host-clock deadline, naming the clock.
pub(crate) fn host_clock_absolute_sleep_refusal(clockid: ClockId) -> String {
    format!(
        "an absolute sleep on {} under record that would have to wait: only absolute \
         CLOCK_MONOTONIC and CLOCK_REALTIME sleeps have a host-clock deadline",
        clock_name(raw_clock_id(clockid))
    )
}

/// Under `hermit record` with real time, the refusal of an arming of a POSIX
/// timer on `clock`, absolute when `absolute`, naming the clock, or `None`.
/// A `CLOCK_TAI` or `CLOCK_REALTIME_ALARM` timer's absolute expiration has
/// no conversion to the host's `CLOCK_MONOTONIC` there (read as a monotonic
/// deadline, it would never fire). Its relative armings, which tick with
/// `CLOCK_MONOTONIC`, and every other timer's armings are served.
pub(crate) fn host_clock_absolute_arming_refusal(
    absolute: bool,
    clock: crate::tool_local::PosixTimerClock,
) -> Option<String> {
    match clock {
        crate::tool_local::PosixTimerClock::NoAbsoluteHostDeadline(id) if absolute => {
            Some(format!(
                "an absolute arming of a {} timer under record: only its relative armings \
                 have a host-clock deadline",
                clock_name(id)
            ))
        }
        _ => None,
    }
}

/// Which clock a POSIX timer created on `clockid` counts down on
/// (`PosixTimerClock`): a CPU clock stays virtual; `CLOCK_REALTIME` converts
/// an absolute arming through a recorded read; `CLOCK_TAI` and
/// `CLOCK_REALTIME_ALARM` keep their id, since an absolute arming of theirs
/// is refused under record (`host_clock_absolute_arming_refusal`); every
/// other clock counts down as `CLOCK_MONOTONIC`.
pub(crate) fn posix_timer_clock(clockid: ClockId) -> crate::tool_local::PosixTimerClock {
    use crate::tool_local::PosixTimerClock;
    match cpu_clock::classify(raw_clock_id(clockid)) {
        ClockIdClass::Cpu(_) => PosixTimerClock::Cpu,
        _ => match raw_clock_id(clockid) {
            libc::CLOCK_REALTIME => PosixTimerClock::Realtime,
            id @ (libc::CLOCK_TAI | libc::CLOCK_REALTIME_ALARM) => {
                PosixTimerClock::NoAbsoluteHostDeadline(id)
            }
            _ => PosixTimerClock::Monotonic,
        },
    }
}

/// Why a recorded host clock read refuses the run
/// (`Detcore::recorded_host_clock_ns`).
const HOST_CLOCK_READ_INTERRUPTED_TWICE: &str = "a host clock read was interrupted twice by a \
     pending signal: the backend holds one signal for delivery as the call returns, and a \
     second one would replace it";

/// The errno a call returns when a signal pending for the thread stops the
/// host clock read that arms its wait (`Detcore::recorded_host_clock_once`),
/// from `restart`, what Linux's call returns for a signal pending as it
/// starts to wait. The backend holds that signal, out of the kernel's queue,
/// and delivers it as the call returns, so the kernel's restart decision for
/// the code returned here applies to it as it would to Linux's code. The
/// wait has not parked, and the signal is one the read cannot name:
/// - `ERESTART_RESTARTBLOCK` (a relative sleep, a timed futex wait) becomes
///   `ERESTARTNOHAND`, as it does for a wait that a held signal other than
///   `SIGSTOP` ends (`helpers::held_signal_restart_errno`). A handler turns
///   either into `EINTR`, and with none the kernel restarts the call; the
///   restart block `restart_syscall` would resume needs the host deadline
///   this read was to give, so the call runs again instead, from its own
///   arguments.
/// - `EINTR` (a timed socket wait, by `sock_intr_errno`, and a timed
///   `rt_sigtimedwait`) becomes `ERESTARTNOHAND` too: a handler turns it into
///   that `EINTR`, and a signal with no handler restarts the call, as Linux's
///   wait goes on past a signal it ignores, where a plain `EINTR` would end
///   the call for it.
/// - Every other code is kept: `ERESTARTNOHAND` (an absolute sleep),
///   `ERESTARTNOINTR` (a priority-inheritance lock) and `ERESTARTSYS`.
pub(crate) fn interrupted_arming_errno(restart: Errno) -> Errno {
    match restart {
        Errno::ERESTART_RESTARTBLOCK | Errno::EINTR => Errno::ERESTARTNOHAND,
        restart => restart,
    }
}

fn time_from_resources(rsrcs: &Resources) -> Option<LogicalTime> {
    if rsrcs.resources.len() > 1 {
        panic!(
            "time_from_resources: multiple resource ids in resource request: {:?}",
            rsrcs
        );
    }
    for rs in rsrcs.resources.iter() {
        if let (ResourceID::SleepUntil(tm), _) = rs {
            return Some(*tm);
        }
    }
    None
}

/// Flatten a `timespec` to nanoseconds. Negative fields are not valid for the
/// timer syscalls we handle; treat them as zero rather than panicking.
fn timespec_to_ns(ts: libc::timespec) -> u64 {
    let secs = ts.tv_sec.max(0) as u64;
    let nsec = ts.tv_nsec.max(0) as u64;
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

/// The CPU time an absolute CPU-clock sleep to `deadline` still has to wait
/// for when the clock reads `now`: none once the deadline has passed, where
/// Linux returns at once (`posix_cpu_timer_set` fires an expired timer,
/// kernel/time/posix-cpu-timers.c:729-735 at v6.16). The caller checked the
/// request's fields; the deadline saturates.
fn cpu_sleep_remaining(deadline: &Timespec, now: LogicalTime) -> Duration {
    let deadline =
        LogicalTime::ZERO + Duration::new(deadline.tv_sec as u64, deadline.tv_nsec as u32);
    if deadline > now {
        deadline.duration_since(now)
    } else {
        Duration::ZERO
    }
}

/// Inverse of [`timespec_to_ns`].
fn ns_to_timespec(ns: u64) -> libc::timespec {
    libc::timespec {
        tv_sec: (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-857): Query-only timex mode boundary.
fn timex_mode_is_query(modes: libc::c_uint) -> bool {
    modes == 0 || modes == libc::ADJ_OFFSET_SS_READ
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-857): Host-independent NTP discipline snapshot.
/// The timex the guest receives. A derived mirror rather than `libc::timex`,
/// whose implicit padding would carry uninitialized bytes into the guest;
/// every field Hermit does not model, and every padding word, is zero.
fn deterministic_timex(now: Timespec) -> crate::guest_abi::GuestTimex {
    let mut tx = crate::guest_abi::GuestTimex::default();
    tx.status = libc::STA_UNSYNC;
    tx.tick = 10_000;
    tx.time = crate::guest_abi::GuestTimeval {
        tv_sec: now.tv_sec,
        tv_usec: now.tv_nsec / 1_000,
    };
    tx
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-845): Review SaBRe thread-local guest clock reads.
pub(crate) async fn guest_clock_time<G, T>(guest: &mut G) -> LogicalTime
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let raw = thread_observe_time(guest).await;
    guest.thread_state().observe_guest_clock(raw)
}

/// Replacing host time in the `tv` of a `gettimeofday` that failed with EFAULT
/// could not finish. `tv` may still hold host wall-clock time, so this is a
/// failed run, not a guest errno.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TvRepairFailure {
    /// The word being stored: `tv_sec` or `tv_usec`.
    field: &'static str,
    kind: TvRepairFailureKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(target_arch = "x86_64"),
    allow(
        dead_code,
        reason = "the repair's time(2) probes, which build most of these, are x86_64-only"
    )
)]
enum TvRepairFailureKind {
    /// The backend could not execute the `time(2)` probe. EFAULT is not a
    /// failure: it means Linux stopped before storing this word.
    ProbeFailed(Errno),
    /// After a store probe returned EFAULT, `time(NULL)`, which Linux cannot
    /// fail, failed too. Something other than the store, such as a seccomp
    /// filter, produced the EFAULT, so it says nothing about `tv`.
    ControlProbeFailed(Errno),
    /// A word at or after the one whose store probe returned EFAULT no longer
    /// reads as it did before the call, so the original call stored it and the
    /// EFAULT did not come from the store.
    StoppedWordChanged,
    /// A word at or after the one whose store probe returned EFAULT could not
    /// be read before or after the call, although every byte of it is mapped.
    /// The read failure may not be a fault: a seccomp filter can deny the
    /// read while the store went through, so nothing shows the word unstored.
    StoppedWordUnreadable,
    /// The guest's memory map, needed to tell an unmapped word from an
    /// unreadable one, could not be read or was empty.
    MapsUnavailable,
    /// The exact overwrite after a successful probe failed. The probe just
    /// stored host seconds, so the run cannot safely continue.
    OverwriteFailed(Errno),
    /// The one-shot overwrite reported a count other than the whole word.
    OverwriteCount { expected: usize, reported: usize },
    /// Adding the field offset to the guest's `timeval` address overflowed.
    AddressOverflow,
    /// A recorded EFAULT does not prove that this replay execution performed
    /// the original stores, so live probing would mix replayed and host state.
    ReplayMode,
    /// This architecture has no `time(2)` to probe each word with.
    #[cfg(not(target_arch = "x86_64"))]
    NoStoreProbe,
}

impl std::fmt::Display for TvRepairFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "replacing host time in the {} of a failed gettimeofday: ",
            self.field
        )?;
        match self.kind {
            TvRepairFailureKind::ProbeFailed(errno) => {
                write!(f, "time(2) store probe failed: {errno}")
            }
            TvRepairFailureKind::ControlProbeFailed(errno) => write!(
                f,
                "time(NULL) control probe failed: {errno}, so the store probe's EFAULT was not a store fault"
            ),
            TvRepairFailureKind::StoppedWordChanged => f.write_str(
                "the word changed during the call although its store probe returned EFAULT",
            ),
            TvRepairFailureKind::StoppedWordUnreadable => f.write_str(
                "the word is mapped but could not be read, so its store probe's EFAULT is unconfirmed",
            ),
            TvRepairFailureKind::MapsUnavailable => {
                f.write_str("the guest's memory map could not be read")
            }
            TvRepairFailureKind::OverwriteFailed(errno) => {
                write!(f, "virtual-time overwrite failed: {errno}")
            }
            TvRepairFailureKind::OverwriteCount { expected, reported } => write!(
                f,
                "virtual-time overwrite reported {reported} of {expected} bytes"
            ),
            TvRepairFailureKind::AddressOverflow => f.write_str("field address overflowed"),
            TvRepairFailureKind::ReplayMode => {
                f.write_str("cannot probe a recorded or replayed EFAULT")
            }
            #[cfg(not(target_arch = "x86_64"))]
            TvRepairFailureKind::NoStoreProbe => f.write_str(
                "this architecture has no time(2) to probe which words Linux stored",
            ),
        }
    }
}

impl std::error::Error for TvRepairFailure {}

fn tv_repair_error(field: &'static str, kind: TvRepairFailureKind) -> Error {
    Error::Tool(anyhow::Error::new(TvRepairFailure { field, kind }))
}

#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeStoreProbe {
    Stored,
    Stopped,
}

#[cfg(target_arch = "x86_64")]
fn classify_time_store_probe(
    field: &'static str,
    result: Result<i64, Errno>,
) -> Result<TimeStoreProbe, Error> {
    match result {
        Ok(_) => Ok(TimeStoreProbe::Stored),
        Err(Errno::EFAULT) => Ok(TimeStoreProbe::Stopped),
        Err(errno) => Err(tv_repair_error(
            field,
            TvRepairFailureKind::ProbeFailed(errno),
        )),
    }
}

/// `time(NULL)` stores nothing and cannot fail on Linux, so any error means
/// the injected `time(2)` never reached the native call.
#[cfg(target_arch = "x86_64")]
fn require_native_time_control_probe(
    field: &'static str,
    result: Result<i64, Errno>,
) -> Result<(), Error> {
    match result {
        Ok(_) => Ok(()),
        Err(errno) => Err(tv_repair_error(
            field,
            TvRepairFailureKind::ControlProbeFailed(errno),
        )),
    }
}

/// How a word that Linux did not store reads after the call.
#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoppedWord {
    /// Readable, with the value it held before the call.
    Unchanged,
    /// Unreadable both before and after the call. This proves nothing by
    /// itself; see [`require_unmapped_unreadable_word`].
    Unreadable,
}

/// A word Linux did not store keeps both its contents and its readability.
#[cfg(target_arch = "x86_64")]
fn require_unchanged_stopped_word(
    field: &'static str,
    before: Result<libc::time_t, Errno>,
    after: Result<libc::time_t, Errno>,
) -> Result<StoppedWord, Error> {
    match (before, after) {
        (Ok(before), Ok(after)) if before == after => Ok(StoppedWord::Unchanged),
        (Err(_), Err(_)) => Ok(StoppedWord::Unreadable),
        _ => Err(tv_repair_error(
            field,
            TvRepairFailureKind::StoppedWordChanged,
        )),
    }
}

/// Whether every byte of the `time_t` at `word` lies in one of `ranges`, the
/// half-open address ranges of the guest's mappings.
#[cfg(target_arch = "x86_64")]
fn time_word_is_fully_mapped(mut ranges: Vec<(u64, u64)>, word: u64) -> bool {
    let Some(end) = word.checked_add(std::mem::size_of::<libc::time_t>() as u64) else {
        return false;
    };
    ranges.sort_unstable();
    let mut covered = word;
    for (start, stop) in ranges {
        if start <= covered && covered < stop {
            covered = stop;
            if covered >= end {
                return true;
            }
        }
    }
    false
}

/// An unreadable word is accepted as unstored only when part of it is
/// unmapped: Linux's eight-byte `put_user` faults there before storing any
/// byte. A failed read of a fully mapped word is not evidence of a fault: a
/// seccomp filter can deny the read while the store succeeds. Ptrace reads use
/// `FOLL_FORCE`, which bypasses page permissions, but some listed mappings
/// still refuse the read: file pages beyond end of file, hardware-poisoned
/// pages, `MADV_GUARD_INSTALL` guard regions, `VM_PFNMAP` mappings without an
/// `access` operation, missing pages of a userfaultfd region in SIGBUS mode,
/// and `[vsyscall]` in xonly mode. Backends
/// that read with `process_vm_readv` also cannot read `PROT_NONE` pages. A
/// `gettimeofday` whose store faults on any of these ends the run rather than
/// returning EFAULT. An empty map is refused because a filter that fakes a
/// successful zero-byte read would otherwise make every word look unmapped.
#[cfg(target_arch = "x86_64")]
fn require_unmapped_unreadable_word(
    field: &'static str,
    maps: Result<Vec<(u64, u64)>, Error>,
    word: u64,
) -> Result<(), Error> {
    let ranges = match maps {
        Ok(ranges) if !ranges.is_empty() => ranges,
        Ok(_) => {
            error!("gettimeofday tv repair: the guest's memory map is empty");
            return Err(tv_repair_error(field, TvRepairFailureKind::MapsUnavailable));
        }
        Err(err) => {
            error!("gettimeofday tv repair: reading the guest's memory map: {err}");
            return Err(tv_repair_error(field, TvRepairFailureKind::MapsUnavailable));
        }
    };
    if time_word_is_fully_mapped(ranges, word) {
        Err(tv_repair_error(
            field,
            TvRepairFailureKind::StoppedWordUnreadable,
        ))
    } else {
        Ok(())
    }
}

/// What Detcore's memory reader returned for `tv_sec` and `tv_usec` before a
/// `gettimeofday`, with the read error where it failed. Under ptrace the read
/// ignores page protection and protection keys; backends that read with
/// `process_vm_readv` respect `VM_READ`.
type TimevalWordSnapshot = [Result<libc::time_t, Errno>; 2];

const TIMEVAL_WORDS: [(&str, usize); 2] = [
    ("tv_sec", std::mem::offset_of!(Timeval, tv_sec)),
    ("tv_usec", std::mem::offset_of!(Timeval, tv_usec)),
];

fn snapshot_timeval_words<'a, G, T>(
    guest: &mut G,
    tv_addr: AddrMut<'a, Timeval>,
) -> TimevalWordSnapshot
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    TIMEVAL_WORDS.map(|(field, offset)| {
        let addr = timeval_word_addr(field, tv_addr, offset).map_err(|_| Errno::EFAULT)?;
        guest.memory().read_value(addr)
    })
}

fn timeval_word_addr<'a>(
    field: &'static str,
    tv_addr: AddrMut<'a, Timeval>,
    offset: usize,
) -> Result<AddrMut<'a, libc::time_t>, Error> {
    tv_addr
        .as_raw()
        .checked_add(offset)
        .and_then(AddrMut::<libc::time_t>::from_raw)
        .ok_or_else(|| tv_repair_error(field, TvRepairFailureKind::AddressOverflow))
}

/// The address of `tv`'s word at `offset` for checking that a stopped
/// `gettimeofday` left it alone, or `None` when the address is past the end of
/// the address space. No store can reach such a word, so it needs no check.
/// (A probe needs a real address, so `timeval_word_addr` fails closed instead.)
#[cfg(target_arch = "x86_64")]
fn stopped_timeval_word_addr<'a>(
    tv_addr: AddrMut<'a, Timeval>,
    offset: usize,
) -> Option<AddrMut<'a, libc::time_t>> {
    tv_addr
        .as_raw()
        .checked_add(offset)
        .and_then(AddrMut::<libc::time_t>::from_raw)
}

#[cfg(target_arch = "x86_64")]
fn require_complete_time_word_overwrite(
    field: &'static str,
    expected: usize,
    result: Result<usize, Errno>,
) -> Result<(), Error> {
    match result {
        Ok(reported) if reported == expected => Ok(()),
        Ok(reported) => Err(tv_repair_error(
            field,
            TvRepairFailureKind::OverwriteCount { expected, reported },
        )),
        Err(errno) => Err(tv_repair_error(
            field,
            TvRepairFailureKind::OverwriteFailed(errno),
        )),
    }
}

fn require_live_time_store_probe(replay_data_is_some: bool) -> Result<(), Error> {
    if replay_data_is_some {
        Err(tv_repair_error("tv", TvRepairFailureKind::ReplayMode))
    } else {
        Ok(())
    }
}

/// Replaces the host wall-clock time that a `gettimeofday` failing with EFAULT
/// may have stored in `tv` with virtual time, in exactly the words Linux
/// stored.
///
/// Linux stores `tv_sec`, then `tv_usec`, each with one eight-byte `put_user`,
/// and only then copies `tz`; the first fault ends the call with EFAULT. A
/// store that faults on either page it touches commits nothing, so each word
/// is stored whole or not at all, and nothing after an unstored word is
/// attempted. `time(2)` uses the same eight-byte `put_user` store for its
/// `tloc`, so the repair injects it at each word in kernel order. EFAULT means
/// the original call stopped at that word too. Success means the probe itself
/// just stored host seconds in those exact bytes; only then does Hermit replace
/// the word with its virtual value. Other probe errors and overwrite failures
/// fail closed because host time may remain.
///
/// An EFAULT from the probe is only evidence about `tv` if it came from the
/// store. A seccomp filter can return EFAULT for `time(2)` without running it,
/// and would otherwise end the repair while host time remains in a writable
/// `tv`. Two checks therefore confirm every EFAULT before it is trusted.
/// First, `time(NULL)` is injected: it stores nothing and cannot fail on
/// Linux, so any error means the probes are not reaching the native call.
/// Second, every word from the stopped one onward must still read exactly as
/// it did before the original call: readable with the same value, or
/// unreadable both times and not fully mapped, so that the store could only
/// have faulted. A changed word was stored by that call, and an unreadable
/// word that is fully mapped may have been, because a failed read is not
/// itself a fault. Each of these failures ends the run, including for the
/// mapped but unreadable pages listed at `require_unmapped_unreadable_word`.
///
/// These checks are observations Detcore makes with its own syscalls, so they
/// trust those syscalls' results, as every Detcore handler that reads back a
/// result does. They catch a filter that makes a syscall fail, whether it is
/// the guest's probe or Detcore's own read. A seccomp filter installed on
/// Hermit itself can also make one of Detcore's own syscalls report success
/// without running it, and that is outside this guarantee. A guest cannot
/// install a filter: Detcore refuses `seccomp(2)` and `PR_SET_SECCOMP`.
///
/// The repair never writes a word the kernel could not store, and it does not
/// test writability by rewriting a word, because a remote write ignores
/// protection keys that deny the guest's own stores. The pre-call snapshot is
/// a read only. The host seconds written by a successful
/// probe exist transiently until the overwrite. Default thread
/// sequentialization prevents another guest thread from observing that
/// interval, but another process sharing the page can observe it; such
/// external shared state is outside Hermit's determinism guarantee.
/// Standard record/replay disables time virtualization, so this handler is not
/// used there. A custom configuration that combines replay data with virtual
/// time fails closed before probing: a recorded EFAULT does not establish that
/// this execution performed any stores for a live `time(2)` to reproduce.
///
/// Every backend runs this repair. The memory map comes from
/// `Guest::storable_memory_ranges`, which lists `/proc/<pid>/maps` of the
/// guest by default and the guest's own page record on a backend whose
/// `pid()` is not the guest (KVM). A backend that executes `gettimeofday` and
/// `time(2)` itself, as KVM does, stores them as Linux does: each word with an
/// all-or-nothing store to a writable page, in kernel order.
#[cfg(target_arch = "x86_64")]
async fn overwrite_failed_gettimeofday_tv<'a, G, T>(
    guest: &mut G,
    tv_addr: AddrMut<'a, Timeval>,
    tv: &Timeval,
    before: &TimevalWordSnapshot,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let values = [tv.tv_sec as libc::time_t, tv.tv_usec as libc::time_t];
    for (index, (field, offset)) in TIMEVAL_WORDS.into_iter().enumerate() {
        let addr = timeval_word_addr(field, tv_addr, offset)?;
        let probe = syscalls::Time::new().with_tloc(Some(addr));
        match classify_time_store_probe(field, guest.inject(probe).await)? {
            TimeStoreProbe::Stored => {
                let bytes = values[index].to_ne_bytes();
                let overwrite = guest
                    .memory()
                    .write_with_user_access(addr.cast::<u8>(), &bytes);
                require_complete_time_word_overwrite(field, bytes.len(), overwrite)?;
            }
            TimeStoreProbe::Stopped => {
                let control = syscalls::Time::new().with_tloc(None);
                require_native_time_control_probe(field, guest.inject(control).await)?;
                for (stopped, (field, offset)) in TIMEVAL_WORDS.into_iter().enumerate().skip(index)
                {
                    let Some(addr) = stopped_timeval_word_addr(tv_addr, offset) else {
                        continue;
                    };
                    let after = guest.memory().read_value(addr);
                    match require_unchanged_stopped_word(field, before[stopped], after)? {
                        StoppedWord::Unchanged => {}
                        StoppedWord::Unreadable => {
                            let maps = guest.storable_memory_ranges();
                            require_unmapped_unreadable_word(field, maps, addr.as_raw() as u64)?;
                        }
                    }
                }
                break;
            }
        }
    }
    Ok(())
}

/// The repair above probes each `tv` word with `time(2)`, which aarch64 does
/// not have, so there it cannot tell which words Linux stored and refuses.
#[cfg(not(target_arch = "x86_64"))]
async fn overwrite_failed_gettimeofday_tv<'a, G, T>(
    _guest: &mut G,
    _tv_addr: AddrMut<'a, Timeval>,
    _tv: &Timeval,
    _before: &TimevalWordSnapshot,
) -> Result<(), Error>
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    Err(tv_repair_error("tv", TvRepairFailureKind::NoStoreProbe))
}

/// Whether a sleep interrupted at `interrupted` had already reached its
/// deadline: Linux's `do_nanosleep` returns 0 then (kernel/time/hrtimer.c:
/// `if (rem <= 0) return 0;`), never EINTR with no time left.
fn sleep_completed_by_deadline(target: LogicalTime, interrupted: LogicalTime) -> bool {
    interrupted >= target
}

fn remaining_sleep_duration(target: LogicalTime, now: LogicalTime) -> Duration {
    if target > now {
        target.duration_since(now)
    } else {
        Duration::ZERO
    }
}

/// A host clock that a host-clock deadline is made from, read through the
/// recorder (`Detcore::recorded_host_clocks`), so that replay serves the same
/// value from the recording and reads no clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostClock {
    /// `CLOCK_MONOTONIC`, the clock every host deadline is on.
    Monotonic,
    /// `CLOCK_REALTIME`, which an absolute realtime deadline converts through.
    Realtime,
}

/// The recorded readings, in nanoseconds, of the host clocks a host-clock
/// deadline is made from: `None` for a clock it did not read.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct HostClockReadings {
    pub(crate) monotonic: Option<u64>,
    pub(crate) realtime: Option<u64>,
}

impl HostClockReadings {
    /// Keep `ns` as the reading of `clock`.
    pub(crate) fn set(&mut self, clock: HostClock, ns: u64) {
        match clock {
            HostClock::Monotonic => self.monotonic = Some(ns),
            HostClock::Realtime => self.realtime = Some(ns),
        }
    }
}

/// The host clocks `Detcore::handle_timer_settime` reads for an arming on
/// the host clock of a timer on `clock`, absolute when `absolute`, in the
/// order it reads them: one `CLOCK_MONOTONIC` read for every such arming (a
/// relative arming's host deadline adds to it, and an absolute
/// `CLOCK_MONOTONIC` arming's virtual deadline is rebased onto it), and for
/// an absolute `CLOCK_REALTIME` arming a `CLOCK_REALTIME` read before it. A
/// CPU-clock timer reads none: it stays virtual. [`posix_timer_host_deadline`]
/// combines the readings. Which clock is read second decides which way the
/// time between the two reads errs: read second, realtime would make the host
/// deadline early by it, so realtime is read first and the deadline errs
/// late, which Linux allows
/// (`tests::absolute_realtime_posix_timer_host_deadline_is_never_early`). A
/// `CLOCK_TAI` or `CLOCK_REALTIME_ALARM` timer reads as a monotonic one: its
/// relative armings tick with `CLOCK_MONOTONIC`, and its absolute armings
/// are refused by name before any read
/// (`host_clock_absolute_arming_refusal`).
fn posix_timer_host_deadline_reads(
    absolute: bool,
    clock: crate::tool_local::PosixTimerClock,
) -> &'static [HostClock] {
    use crate::tool_local::PosixTimerClock;
    match clock {
        PosixTimerClock::Cpu => &[],
        PosixTimerClock::Realtime if absolute => &[HostClock::Realtime, HostClock::Monotonic],
        PosixTimerClock::Realtime
        | PosixTimerClock::Monotonic
        | PosixTimerClock::NoAbsoluteHostDeadline(_) => &[HostClock::Monotonic],
    }
}

/// The host `CLOCK_MONOTONIC` deadline of a POSIX timer arming of
/// `value_ns`, absolute when `absolute`, from the `readings` that
/// [`posix_timer_host_deadline_reads`] named: `None` without a monotonic
/// reading (an arming not on the host clock); a relative arming adds its
/// value to that reading; an absolute arming with a realtime reading adds the
/// time from that reading to its value; any other absolute arming is its own
/// deadline, the guest's `CLOCK_MONOTONIC` being the host's.
fn posix_timer_host_deadline(
    absolute: bool,
    value_ns: u64,
    readings: HostClockReadings,
) -> Option<u64> {
    match (readings.monotonic, absolute) {
        (Some(monotonic), false) => Some(monotonic.saturating_add(value_ns)),
        (Some(monotonic), true) => Some(match readings.realtime {
            Some(realtime) => monotonic.saturating_add(value_ns.saturating_sub(realtime)),
            None => value_ns,
        }),
        _ => None,
    }
}

impl<T: RunMode> Detcore<T> {
    /// Whether this run's timed waits run on the host clock: `hermit record`
    /// with real time (`RECORD_REPLAY_VIRTUALIZES_TIME` is false), whose
    /// guest clock is the host's, and its replay. A wait then carries a host
    /// deadline (`Resources::host_deadline`), so it lasts its duration on
    /// that clock.
    pub(crate) fn timed_waits_on_host_clock(&self) -> bool {
        self.cfg.recordreplay_modes && !self.cfg.virtualize_time
    }

    /// The host's `CLOCK_MONOTONIC` in nanoseconds, read through the recorder
    /// so that replay serves the same value from the recording and reads no
    /// clock: the one read a host-clock wait's deadline is made from, taken
    /// when the wait is armed. A relative wait's host deadline is this plus
    /// its duration, so it is never shorter than asked.
    pub(crate) async fn recorded_host_monotonic_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<u64, Error> {
        self.recorded_host_clock_ns(guest, syscalls::ClockId::CLOCK_MONOTONIC)
            .await
    }

    /// [`Self::recorded_host_monotonic_ns`] for `CLOCK_REALTIME`, which an
    /// absolute realtime deadline converts through.
    pub(crate) async fn recorded_host_realtime_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Result<u64, Error> {
        self.recorded_host_clock_ns(guest, syscalls::ClockId::CLOCK_REALTIME)
            .await
    }

    /// [`Self::recorded_host_monotonic_ns`] for the read that ARMS a wait (a
    /// sleep's, a timed futex wait's, a socket wait's or a timed
    /// `rt_sigtimedwait`'s host deadline): one read, never retried
    /// (`recorded_host_clock_once`). A signal that stops it fails the call
    /// before the wait parks, as the signal would end the wait at once, with
    /// the code [`interrupted_arming_errno`] gives for `restart`, what
    /// Linux's call returns for a signal pending as it starts to wait. `kind`
    /// marks the call (`Detcore::mark_host_clock_wait`).
    pub(crate) async fn recorded_host_monotonic_ns_arming<G: Guest<Self>>(
        &self,
        guest: &mut G,
        kind: ExpiryKind,
        restart: Errno,
    ) -> Result<u64, Error> {
        self.recorded_host_clock_once(guest, syscalls::ClockId::CLOCK_MONOTONIC, kind, restart)
            .await
    }

    /// [`Self::recorded_host_monotonic_ns_arming`] for `CLOCK_REALTIME`.
    pub(crate) async fn recorded_host_realtime_ns_arming<G: Guest<Self>>(
        &self,
        guest: &mut G,
        kind: ExpiryKind,
        restart: Errno,
    ) -> Result<u64, Error> {
        self.recorded_host_clock_once(guest, syscalls::ClockId::CLOCK_REALTIME, kind, restart)
            .await
    }

    /// Reads each of `clocks` through the recorder
    /// ([`Self::recorded_host_monotonic_ns`], [`Self::recorded_host_realtime_ns`]),
    /// one read each, in the order given, so the caller's list alone decides
    /// which clock is read first.
    pub(crate) async fn recorded_host_clocks<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clocks: &[HostClock],
    ) -> Result<HostClockReadings, Error> {
        let mut readings = HostClockReadings::default();
        for &clock in clocks {
            let ns = match clock {
                HostClock::Monotonic => self.recorded_host_monotonic_ns(guest).await?,
                HostClock::Realtime => self.recorded_host_realtime_ns(guest).await?,
            };
            readings.set(clock, ns);
        }
        Ok(readings)
    }

    /// [`Self::recorded_host_clocks`] for the reads that ARM a wait of kind
    /// `kind`, each read once and never retried, a stopped one ending the
    /// call by `restart` (`recorded_host_monotonic_ns_arming`).
    pub(crate) async fn recorded_host_clocks_arming<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clocks: &[HostClock],
        kind: ExpiryKind,
        restart: Errno,
    ) -> Result<HostClockReadings, Error> {
        let mut readings = HostClockReadings::default();
        for &clock in clocks {
            let ns = match clock {
                HostClock::Monotonic => {
                    self.recorded_host_monotonic_ns_arming(guest, kind, restart)
                        .await?
                }
                HostClock::Realtime => {
                    self.recorded_host_realtime_ns_arming(guest, kind, restart)
                        .await?
                }
            };
            readings.set(clock, ns);
        }
        Ok(readings)
    }

    /// Under `hermit record` with real time, the host deadline of an
    /// `alarm`/`setitimer` arming of `duration`: one recorded
    /// `CLOCK_MONOTONIC` read plus the duration. `None` for a disarm and
    /// outside that mode. Interval timers reload by forwarding from the
    /// previous host deadline by the interval, as `hrtimer_forward` does:
    /// no drift, with overruns counted against a recorded read, never a
    /// fresh recorded read plus the interval.
    pub(crate) async fn alarm_host_deadline<G: Guest<Self>>(
        &self,
        guest: &mut G,
        duration: LogicalTime,
    ) -> Result<Option<u64>, Error> {
        if !self.timed_waits_on_host_clock() || duration == LogicalTime::ZERO {
            return Ok(None);
        }
        Ok(Some(
            self.recorded_host_monotonic_ns(guest)
                .await?
                .saturating_add(duration.as_nanos()),
        ))
    }

    /// One recorded read of the host clock `clock`, in nanoseconds: an
    /// injected `clock_gettime` that record logs and replay serves from the
    /// recording, so replay reads no clock.
    ///
    /// A signal pending for the thread can stop the injected read before its
    /// `syscall` instruction runs, as it does after a wake for that very
    /// signal when an interrupted `nanosleep` reads its time left. The
    /// backend then answers `ERESTARTSYS`, which `clock_gettime` itself never
    /// returns, and holds the signal, now out of the kernel's queue, for
    /// delivery as the guest's call returns: it cannot stop the read again,
    /// so the read is made once more and that answer is the reading. A
    /// second `ERESTARTSYS` means another signal stopped the retry and took
    /// the backend's single held slot from the first, which is refused by
    /// name rather than read a third time. Record logs each answer,
    /// `ERESTARTSYS` included, so replay serves the same answers in the same
    /// order and retries at the same point.
    async fn recorded_host_clock_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clock: syscalls::ClockId,
    ) -> Result<u64, Error> {
        match self.recorded_host_clock_read(guest, clock).await {
            Err(Error::Errno(Errno::ERESTARTSYS)) => {
                match self.recorded_host_clock_read(guest, clock).await {
                    Err(Error::Errno(Errno::ERESTARTSYS)) => Err(self
                        .refuse_on_host_clock(
                            guest,
                            Sysno::clock_gettime,
                            Errno::ERESTARTSYS,
                            HOST_CLOCK_READ_INTERRUPTED_TWICE,
                        )
                        .await),
                    retried => retried,
                }
            }
            read => read,
        }
    }

    /// One recorded read of the host clock `clock`, never retried: the read
    /// that arms a wait. A pending signal that stops it (the backend's
    /// `ERESTARTSYS`) fails the call before the wait parks, where a retry
    /// would move the signal past the wait's own check for it and let the
    /// wait run its full length. The call then returns
    /// [`interrupted_arming_errno`] of `restart`, never the backend's report,
    /// whose `SA_RESTART` restart would rerun a sleep or a timed wait that
    /// Linux ends with `EINTR` for a handler. Record logs the read's own
    /// answer, so replay serves it and returns the same code.
    ///
    /// It marks the call with the wait's `kind` first
    /// ([`Self::mark_host_clock_wait`]), even when a signal stops the read:
    /// that signal arrived while the call armed the wait.
    async fn recorded_host_clock_once<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clock: syscalls::ClockId,
        kind: ExpiryKind,
        restart: Errno,
    ) -> Result<u64, Error> {
        self.mark_host_clock_wait(guest, kind);
        match self.recorded_host_clock_read(guest, clock).await {
            Err(Error::Errno(Errno::ERESTARTSYS)) => {
                Err(Error::Errno(interrupted_arming_errno(restart)))
            }
            read => read,
        }
    }

    /// Under record, marks `guest`'s current call as one that armed a
    /// host-clock wait of `kind` (`ThreadState::in_host_clock_wait`), where
    /// the host deadline is decided: the arming read, or the kept deadline a
    /// restart resumes with. Replay marks nothing.
    pub(crate) fn mark_host_clock_wait<G: Guest<Self>>(&self, guest: &mut G, kind: ExpiryKind) {
        if !self.cfg.replaying {
            guest.thread_state_mut().in_host_clock_wait = Some(kind);
        }
    }

    /// Clears the mark ([`Self::mark_host_clock_wait`]) at `guest`'s next
    /// syscall entry (`handle_syscall_event`).
    pub(crate) fn clear_host_clock_wait_mark<G: Guest<Self>>(guest: &mut G) {
        guest.thread_state_mut().in_host_clock_wait = None;
    }

    /// The injected, recorded `clock_gettime` of `clock` itself.
    async fn recorded_host_clock_read<G: Guest<Self>>(
        &self,
        guest: &mut G,
        clock: syscalls::ClockId,
    ) -> Result<u64, Error> {
        let mut stack = guest.stack().await;
        let clock_output = syscalls::TimespecMutPtr(stack.reserve());
        let _stack_guard = stack.commit()?;
        let clock_call = syscalls::ClockGettime::new()
            .with_clockid(clock)
            .with_tp(Some(clock_output));
        self.record_or_replay(guest, clock_call).await?;
        let now: Timespec = guest.memory().read_value(clock_output.0)?;
        Ok(u64::try_from(now.tv_sec)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(now.tv_nsec).unwrap_or(0)))
    }

    /// Refuses `sysno` by name under the unsupported-operation policy, as a
    /// CPU-clock refusal does (`refuse_cpu_clock`), with `reason` reported
    /// first (`report_refusal_reason`): on stderr too when the run ends, since
    /// the policy's own error names only the call. A run that allows
    /// unsupported operations goes on, and the guest gets `fallback`.
    async fn refuse_on_host_clock<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        fallback: Errno,
        reason: &str,
    ) -> Error {
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!(
                "[dtid {}] {sysno} refused: {reason}",
                guest.thread_state().dettid
            ),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, fallback, reason)
            .await
            .expect_err("an unserviceable operation is never served")
    }

    /// Convenience function for constructing a sleep request with a nanosecond offset from "now".
    /// A zero offset marks the request a zero-length sleep (`Resources::zero_length_sleep`).
    pub async fn sleep_request<G: Guest<Self>>(guest: &mut G, ns_delta: Duration) -> Resources {
        let base_time = thread_observe_time(guest).await;
        let target_time = base_time + ns_delta;
        let resource = ResourceID::SleepUntil(target_time);
        let mut request = guest.thread_state().mk_request(resource, Permission::W);
        request.zero_length_sleep = ns_delta.is_zero();
        request
    }

    /// Convenience function for constructing a sleep request with a absolute nanosecond value from the realtime clock.
    pub async fn sleep_request_abs<G: Guest<Self>>(guest: &mut G, time: LogicalTime) -> Resources {
        // TODO T124594597 Record-replay case requires better handling of time
        let resource = ResourceID::SleepUntil(time);
        guest.thread_state().mk_request(resource, Permission::W)
    }

    /// Convenience function for constructing a thread yield request.
    /// Implemented as a sleep ending at the epoch (in the past).
    pub fn yield_request<G: Guest<Self>>(guest: &mut G) -> Resources {
        let resource = ResourceID::SleepUntil(LogicalTime::from_nanos(0));
        guest.thread_state().mk_request(resource, Permission::W)
    }

    /// Construct a request for a strong, one-turn scheduler yield.
    pub fn sched_yield_request<G: Guest<Self>>(guest: &mut G) -> Resources {
        guest
            .thread_state()
            .mk_request(ResourceID::SchedYield, Permission::W)
    }

    /// Construct a PriorityChangePoint request using the supplied time and priority.
    pub fn priority_changepoint_request<G: Guest<Self>>(
        guest: &mut G,
        change_time: LogicalTime,
        new_priority: Priority,
    ) -> Resources {
        // AUTONOMOUS-BOT-IMPLEMENTED
        // TODO-HUMAN-REVIEW(PR-1151)
        let epochs = guest.thread_state_mut().take_pending_chaos_epochs();
        let rcbs = guest.thread_state().committed_clock_value;
        let resource = ResourceID::PriorityChangePoint(new_priority, change_time, rcbs, epochs);
        guest.thread_state().mk_request(resource, Permission::W)
    }

    /// gettimeofday
    pub async fn handle_gettimeofday<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Gettimeofday,
    ) -> Result<i64, Error> {
        let time_ns = guest_clock_time(guest).await;

        // What Detcore could read in `tv` before the call; the repair uses it
        // to confirm which words a failing call left alone.
        let before = call.tv().map(|tp| snapshot_timeval_words(guest, tp.into()));

        // A call failing with EFAULT may still have stored host wall-clock time
        // in `tv`, so keep its result until `tv` holds virtual time.
        let result = self
            .record_or_replay_preserving_tool_errors(guest, call)
            .await;

        let tv: Timeval = time_ns.into();

        if let Some(tp) = call.tv() {
            match (&result, &before) {
                (Ok(_), _) => guest.memory().write_value(tp, &tv)?,
                // Linux's gettimeofday fails only with EFAULT, which is taken
                // to be its own even when a seccomp filter returned it without
                // running the call. Any other error came from the backend, the
                // tool, a seccomp filter or a replayed log, and says nothing
                // about what reached `tv`, so memory is left alone.
                (Err(Error::Errno(Errno::EFAULT)), Some(before)) => {
                    require_live_time_store_probe(self.cfg.replay_data.is_some())?;
                    overwrite_failed_gettimeofday_tv(guest, tp.into(), &tv, before).await?
                }
                (Err(_), _) => {}
            }
        }

        result
    }

    /// time
    #[cfg(target_arch = "x86_64")]
    pub async fn handle_time<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Time,
    ) -> Result<i64, Error> {
        let time_ns = guest_clock_time(guest).await;
        let secs = time_ns.as_secs() as i64;

        if let Some(tloc) = call.tloc() {
            let mut memory = guest.memory();
            memory.write_value(tloc, &secs)?;
        }

        Ok(secs)
    }

    /// clock_gettime. A CPU clock reads Detcore's logical CPU accounting
    /// (`crate::cpu_clock`); every other clock reads the guest clock. Every
    /// accepted id first makes the guest-clock observation, a global request,
    /// as every clock read always has, so a CPU-clock read keeps its place in
    /// the schedule and only the value it returns is the CPU clock's.
    pub async fn handle_clock_gettime<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::ClockGettime,
    ) -> Result<i64, Error> {
        if !clock_id_is_known(call.clockid()) {
            return Err(Errno::EINVAL.into());
        }
        let guest_time = guest_clock_time(guest).await;
        let time_ns = match cpu_clock::classify(raw_clock_id(call.clockid())) {
            ClockIdClass::Other => guest_time,
            ClockIdClass::NoCpuClock => return Err(Errno::EINVAL.into()),
            ClockIdClass::Cpu(clock) => {
                self.read_cpu_clock(guest, Sysno::clock_gettime, clock)
                    .await?
            }
        };
        trace!("Converting nanoseconds into clock_gettime: {}", time_ns);

        let tp = call.tp().ok_or(Errno::EFAULT)?;

        let t: Timespec = time_ns.into();

        guest.memory().write_value(tp, &t)?;

        Ok(0)
    }

    /// clock_getres
    pub async fn handle_clock_getres<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::ClockGetres,
    ) -> Result<i64, Error> {
        if !clock_id_is_known(call.clockid()) {
            return Err(Errno::EINVAL.into());
        }
        // A CPU clock is valid while the thread or process it names lives
        // (`posix_cpu_clock_getres`, kernel/time/posix-cpu-timers.c:160-176 at
        // v6.16), which is how glibc's `clock_getcpuclockid` checks a pid, and
        // has its kind's resolution.
        let cpu_resolution = match cpu_clock::classify(raw_clock_id(call.clockid())) {
            ClockIdClass::Other => None,
            ClockIdClass::NoCpuClock => return Err(Errno::EINVAL.into()),
            ClockIdClass::Cpu(clock) => {
                self.cpu_clock_task(guest, Sysno::clock_getres, clock.owner, ClockLookup::Other)
                    .await?;
                Some(clock.kind.resolution())
            }
        };
        // A NULL `res` pointer is valid for clock_getres: the kernel validates
        // the clockid and returns 0 without storing the resolution. GHC's RTS
        // probes the per-thread CPU clock exactly this way
        // (clock_getres(clockid, NULL)) in getCurrentThreadCPUTime, so
        // returning EFAULT here spuriously aborts the guest. Only write the
        // resolution when the caller supplied a destination.
        if let Some(res) = call.res() {
            // Every other clock reports a constant resolution of 10 us.
            let resolution = cpu_resolution.unwrap_or(Duration::from_micros(10));
            let t = Timespec {
                tv_sec: 0,
                tv_nsec: resolution.as_nanos() as i64,
            };

            guest.memory().write_value(res, &t)?;
        }

        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-857): Deterministic adjtimex query/refusal policy.
    /// Report Hermit's virtual clock with a fixed unsynchronized discipline.
    /// Adjustment modes are capability-gated host mutations and receive EPERM.
    pub async fn handle_adjtimex<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Adjtimex,
    ) -> Result<i64, Error> {
        self.write_deterministic_timex(guest, call.buf()).await
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-857): Deterministic clock_adjtime query/refusal policy.
    /// Apply the adjtimex policy to CLOCK_REALTIME. Linux does not permit NTP
    /// adjustment of the other fixed clock IDs, so reject them with EOPNOTSUPP.
    pub async fn handle_clock_adjtime<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::ClockAdjtime,
    ) -> Result<i64, Error> {
        if call.clockid() != ClockId::CLOCK_REALTIME {
            return Err(Errno::EOPNOTSUPP.into());
        }
        self.write_deterministic_timex(guest, call.buf()).await
    }

    async fn write_deterministic_timex<G: Guest<Self>>(
        &self,
        guest: &mut G,
        buf: Option<reverie::syscalls::AddrMut<'_, libc::timex>>,
    ) -> Result<i64, Error> {
        let buf = buf
            .ok_or(Errno::EFAULT)?
            .cast::<crate::guest_abi::GuestTimex>();
        let request = guest.memory().read_value(buf)?;
        if !timex_mode_is_query(request.modes) {
            return Err(Errno::EPERM.into());
        }

        let now: Timespec = thread_observe_time(guest).await.into();
        guest.memory().write_value(buf, &deterministic_timex(now))?;
        Ok(libc::TIME_ERROR as i64)
    }

    /// Helper function to wait a given period, which may either succeed or be interrupted by a signal.
    /// Return 0 or EINTR respectively.
    async fn wait_and_return<R: Guest<Self>>(
        &self,
        guest: &mut R,
        mut request: Resources,
        call: NanosleepFamily,
    ) -> Result<i64, Error> {
        let target_time = time_from_resources(&request).expect("a sleepuntil resource request");
        // Lets the scheduler end the sleep for a cross-task signal that
        // interrupts it (`scheduler::sleep_signal`).
        request.fyi(crate::resources::NANOSLEEP_FYI);
        let mut claimed = false;
        // When the timed signal that ended the sleep was due, if one did
        // (`Scheduler::take_sleep_interruption`): Linux interrupts the sleep
        // then, and reports the time left from there, even when Detcore's
        // pass pops the timer later (https://github.com/rrnewton/hermit/issues/4931).
        let mut interrupted_at = None;
        // Whether the scheduler woke the sleep for the signal that ends it,
        // rather than the signal already pending before it parked. The
        // completion rule below reads it, because only a wake carries the
        // scheduler's committed selection of interruption over expiry.
        let mut woken_for_signal = false;
        loop {
            // A signal already pending ends the sleep before it parks, and one
            // still pending after a wake ends it; a wake whose signal was taken
            // back parks it again with its original absolute deadline
            // (`super::signal::sleep_signal`).
            if super::signal::sleep_signal(guest, SleepCheck::BeforePark, false).await?
                == SleepSignal::Pending
            {
                break;
            }
            request.in_guest_sleep_sigalrm = self.in_guest_sleep_sigalrm_snapshot(guest).await;
            match crate::tool_global::parked_wait_request(
                guest,
                request.clone(),
                crate::scheduler::parked::ParkedWaitPolicy::NanosleepNoHandlerRestart {
                    absolute_deadline: target_time,
                },
            )
            .await
            {
                ResumeStatus::InGuestFatalAlarm => {
                    // The default action terminates the guest. In particular,
                    // do not observe time or write `rem` after this fatal wake.
                    self.stage_in_guest_fatal_alarm(guest).await;
                    return Err(Errno::EINTR.into());
                }
                // A sleep never asks for `NothingElseCanRun`, and files a
                // host wait instead of polling with one, so it is never
                // answered Expired.
                ResumeStatus::Normal | ResumeStatus::NothingElseCanRun => return Ok(0),
                ResumeStatus::Expired => {
                    panic!(
                        "Internal violation: a parked sleep was answered Expired, which only step2b marks on polling waits!"
                    )
                }
                ResumeStatus::Signaled(signals) => {
                    // Taken at every wake, so a wake that does not end the
                    // sleep leaves nothing for a later one.
                    interrupted_at = crate::tool_global::take_sleep_interruption(guest).await;
                    match super::signal::sleep_signal(guest, SleepCheck::AfterWake(signals), false)
                        .await?
                    {
                        SleepSignal::Pending | SleepSignal::Held => {
                            woken_for_signal = true;
                            break;
                        }
                        SleepSignal::Claimed => {
                            claimed = true;
                            woken_for_signal = true;
                            break;
                        }
                        SleepSignal::None => trace!(
                            "nanosleep woken for a signal no longer pending for it; sleeping again until {}",
                            target_time
                        ),
                    }
                }
            }
        }
        let now = thread_observe_time(guest).await;
        let interrupted = interrupted_at.map_or(now, |due| due.min(now));
        // The one completion rule for a sleep a signal reached. Linux's
        // `do_nanosleep` returns 0 when no time remains, even with a signal
        // pending (it is then delivered as the call returns), and never
        // reports EINTR with no time left; which clock says whether time
        // remains is the clock the sleep ran on, never a mixture.
        //
        // - A sleep on virtual time is over once the interruption reached
        //   its deadline, and its remainder counts from the interruption.
        // - A sleep on the host clock was selected by the scheduler, not by
        //   its virtual twin: a committed host expiry answers `Normal`
        //   above, and a wake that names a signal was committed while
        //   the host wait was still live (`Scheduler::sleep_is_over`, at
        //   the cross-task drain and at the scheduler's own sends), so a
        //   woken sleep is interrupted whatever virtual time says. A
        //   computing sibling carries virtual time past the twin long
        //   before the host deadline, and judging the wake by the twin
        //   returned 0 seconds early, with a requested `rem` untouched.
        //   Its remainder therefore comes only from a recorded host read
        //   against the host deadline, whose running out completes the
        //   sleep at the copyout, as Linux's does. A woken absolute sleep,
        //   or one with a null `rem`, asked for no remainder and needs no
        //   read: the committed interruption is the whole decision.
        // - A signal already pending before the sleep parked carries no
        //   committed selection, because no wait stands filed for the
        //   scheduler to expire or wake. A host sleep in that state takes
        //   the recorded read even when it asked for no remainder, since
        //   only the host clock can tell a deadline already past (a past
        //   absolute target, above all) from a signal that beat it.
        //
        // `remaining` is `None` exactly where no clock was consulted: the
        // woken host sleep above, which falls through to its interruption
        // code below.
        let host_deadline = self
            .timed_waits_on_host_clock()
            .then_some(request.host_deadline)
            .flatten();
        let remainder_requested = call.flags() & libc::TIMER_ABSTIME == 0 && call.rem().is_some();
        let remaining = match host_deadline {
            Some(host_deadline) if remainder_requested || !woken_for_signal => {
                Some(Duration::from_nanos(host_deadline.saturating_sub(
                    self.recorded_host_monotonic_ns(guest).await?,
                )))
            }
            Some(_) => None,
            None => {
                if sleep_completed_by_deadline(target_time, interrupted) {
                    return Ok(0);
                }
                Some(remaining_sleep_duration(target_time, interrupted))
            }
        };
        if remaining == Some(Duration::ZERO) {
            return Ok(0);
        }
        // Linux never touches remain for TIMER_ABSTIME, even when
        // a caught signal interrupts the absolute sleep. It also leaves
        // remain alone when the remainder completes the sleep, which the
        // zero rule above has already returned (`do_nanosleep` writes only
        // with EINTR).
        let addr2 = if call.flags() & libc::TIMER_ABSTIME == 0 {
            call.rem()
        } else {
            None
        };
        if let (Some(addr2), Some(delta)) = (addr2, remaining) {
            info!(
                "[interrupted] sleep till (until {}), woke up {:?} early, writing into nanosleep rem argument.",
                target_time, delta
            );
            let t = Timespec {
                tv_sec: delta.as_secs() as i64,
                tv_nsec: delta.subsec_nanos() as i64,
            };
            guest.memory().write_value(addr2, &t)?;
        } else {
            info!("[interrupted] nanosleep rem argument is null, not writing it.")
        }
        if claimed {
            // A claimed `SIGCHLD` is held for delivery as the thread resumes
            // (`SleepSignal::Claimed`): `EINTR` if a handler runs, else the
            // kernel's restart. As Linux's own `nanosleep`, a relative sleep
            // returns `ERESTART_RESTARTBLOCK` and keeps its deadline for the
            // `restart_syscall` the kernel runs only when no handler ran
            // (`helpers::RestartBlock`, `resume_nanosleep`), so a new call,
            // from a handler or a retry, cannot take it. An absolute one
            // returns `ERESTARTNOHAND`: re-executed, it reads the same target.
            if call.flags() & libc::TIMER_ABSTIME != 0 {
                return Err(reverie::Error::Errno(Errno::ERESTARTNOHAND));
            }
            let result = Err(reverie::Error::Errno(Errno::ERESTART_RESTARTBLOCK));
            crate::syscalls::helpers::keep_restart_block_with_host(
                guest,
                &result,
                crate::syscalls::helpers::RestartCall::Nanosleep(call),
                Some(target_time),
                request.host_deadline,
            )
            .await;
            return result;
        }
        Err(reverie::Error::Errno(Errno::EINTR))
    }

    /// The kernel's `restart_syscall` of a relative `nanosleep` that ended for
    /// a claimed `SIGCHLD` no handler ran for (`helpers::RestartCall::Nanosleep`).
    /// Like Linux's restart block, it keeps the deadline it already has and
    /// does not read the request again, which another thread may have changed.
    /// Under record with real time it keeps the original host deadline too.
    pub(crate) async fn resume_nanosleep<R: Guest<Self>>(
        &self,
        guest: &mut R,
        call: NanosleepFamily,
        deadline: LogicalTime,
        host_deadline: Option<u64>,
    ) -> Result<i64, Error> {
        let mut request = Self::sleep_request_abs(guest, deadline).await;
        request.host_deadline = host_deadline;
        if host_deadline.is_some() {
            self.mark_host_clock_wait(guest, ExpiryKind::Sleep);
        }
        self.wait_and_return(guest, request, call).await
    }

    /// clock_nanosleep and nanosleep
    pub async fn handle_nanosleep_family<R: Guest<Self>>(
        &self,
        guest: &mut R,
        call: NanosleepFamily,
    ) -> Result<i64, Error> {
        if call.flags() > libc::TIMER_ABSTIME {
            trace!("Unhandled clock_nanosleep flags, letting syscall through...");
            // Linux reads only TIMER_ABSTIME from the flags, so the kernel runs
            // this as a relative or absolute sleep and may leave a restart block.
            return crate::syscalls::helpers::inject_keeping_kernel_restart(
                guest,
                Syscall::from(call),
            )
            .await;
        }

        // The CPU clocks are Detcore's own only where it virtualizes time;
        // otherwise the host's clocks are read and slept on.
        let clock_class = if self.cfg.virtualize_time {
            // `clock_thread` has no `nsleep` (kernel/time/posix-cpu-timers.c:1666-1670
            // at v6.16), so Linux answers EOPNOTSUPP before it reads the
            // request (`clock_nanosleep`, kernel/time/posix-timers.c:1385-1386).
            // glibc answers EINVAL itself, without the syscall.
            if raw_clock_id(call.clockid()) == libc::CLOCK_THREAD_CPUTIME_ID {
                return Err(Errno::EOPNOTSUPP.into());
            }
            cpu_clock::classify(raw_clock_id(call.clockid()))
        } else {
            ClockIdClass::Other
        };

        let addr = call.req().ok_or(Errno::EFAULT)?;
        let t: Timespec = guest.memory().read_value(addr)?;

        // Linux validates the requested interval BEFORE sleeping: nanosleep(2)
        // and clock_nanosleep(2) both fail EINVAL when tv_nsec is outside
        // [0, 999999999] or tv_sec is negative.
        //
        // Detcore skipped that check and fed the raw fields through `as u64`.
        // `Timespec` stores both as i64, so `tv_sec = -1` wrapped to
        // u64::MAX (~1.8e19 seconds) and became `SleepUntil(INDEFINITE)`: the
        // only guest thread parked with no deadline, the run queue emptied, and
        // `step2d_handle_empty_queue` deliberately never jumps the clock for an
        // indefinite waiter (doing so would also wake a `pause(2)`). The
        // container then died -- exit 1, "Sandbox container exited
        // unexpectedly" -- where Linux returns an errno and keeps running.
        //
        // A past *absolute* deadline is NOT an error and must still return 0,
        // so this rejects only malformed fields, never an early deadline.
        if t.tv_sec < 0 || t.tv_nsec < 0 || t.tv_nsec > 999_999_999 {
            return Err(Errno::EINVAL.into());
        }

        match clock_class {
            ClockIdClass::Other => {}
            ClockIdClass::NoCpuClock => return Err(Errno::EINVAL.into()),
            ClockIdClass::Cpu(clock) => return self.cpu_clock_sleep(guest, call, clock, &t).await,
        }

        match call.flags() {
            0 => {
                // Main's `sleep_for` is this arm's sequentialized path plus
                // the kernel run; `sleep_for` keeps the kernel restart
                // below, which is this change's non-sequentialized arm.
                let time =
                    Duration::from_secs(t.tv_sec as u64) + Duration::from_nanos(t.tv_nsec as u64);
                self.sleep_for(guest, call, time).await
            }
            libc::TIMER_ABSTIME => {
                let target_time = LogicalTime::from_secs(t.tv_sec as u64)
                    + LogicalTime::from_nanos(t.tv_nsec as u64);
                if self.cfg.sequentialize_threads {
                    if self.cfg.virtualize_time {
                        let request = Self::sleep_request_abs(guest, target_time).await;
                        trace!(
                            "nanosleep setting absolute time {:?} to yield request {:?}",
                            target_time, &request
                        );
                        self.wait_and_return(guest, request, call).await
                    } else if self.timed_waits_on_host_clock() {
                        // Record with real time: absolute sleeps wait on the
                        // host clock like relative ones, instead of
                        // yielding. Monotonic takes the absolute time
                        // directly; realtime converts through a recorded
                        // read; the virtual twin rebases onto it, clamped at
                        // now. Every other clock `absolute_sleep_clock`
                        // decides: Linux's own errno where it gives the id no
                        // sleep, a refusal by name for an alarm clock, and
                        // otherwise one recorded read of the clock itself.
                        use syscalls::ClockId;
                        match absolute_sleep_clock(call.clockid()) {
                            AbsoluteSleepClock::HostDeadline => {}
                            AbsoluteSleepClock::NoSleep(errno) => return Err(errno.into()),
                            AbsoluteSleepClock::Refused(reason) => {
                                return Err(self
                                    .refuse_on_host_clock(
                                        guest,
                                        Sysno::clock_nanosleep,
                                        Errno::ENOSYS,
                                        &reason,
                                    )
                                    .await);
                            }
                            AbsoluteSleepClock::ReachedOrRefused => {
                                return self
                                    .absolute_sleep_without_host_deadline(guest, call, target_time)
                                    .await;
                            }
                        }
                        let now = thread_observe_time(guest).await;
                        // A signal that stops an arming read ends the sleep
                        // with Linux's code for an absolute sleep
                        // (`hrtimer_nanosleep`): `ERESTARTNOHAND`, which a
                        // handler turns into `EINTR` and which reruns the
                        // call, to the same target, when none runs.
                        let restart = Errno::ERESTARTNOHAND;
                        let (host_deadline, virtual_target) = if call.clockid()
                            == ClockId::CLOCK_REALTIME
                        {
                            let realtime = self
                                .recorded_host_realtime_ns_arming(guest, ExpiryKind::Sleep, restart)
                                .await?;
                            let monotonic = self
                                .recorded_host_monotonic_ns_arming(
                                    guest,
                                    ExpiryKind::Sleep,
                                    restart,
                                )
                                .await?;
                            let absolute_ns = target_time.as_nanos();
                            (
                                monotonic.saturating_add(absolute_ns.saturating_sub(realtime)),
                                crate::syscalls::threads::rebase_absolute_timeout(
                                    target_time,
                                    LogicalTime::from_nanos(realtime),
                                    now,
                                ),
                            )
                        } else {
                            // CLOCK_MONOTONIC, the one other clock with a
                            // host deadline.
                            let monotonic = self
                                .recorded_host_monotonic_ns_arming(
                                    guest,
                                    ExpiryKind::Sleep,
                                    restart,
                                )
                                .await?;
                            let absolute_ns = target_time.as_nanos();
                            (
                                absolute_ns,
                                crate::syscalls::threads::rebase_absolute_timeout(
                                    target_time,
                                    LogicalTime::from_nanos(monotonic),
                                    now,
                                ),
                            )
                        };
                        let mut request = Self::sleep_request_abs(guest, virtual_target).await;
                        request.host_deadline = Some(host_deadline);
                        trace!(
                            "nanosleep absolute time {:?} on the host clock: host {:?}, virtual {:?}",
                            target_time, host_deadline, virtual_target,
                        );
                        self.wait_and_return(guest, request, call).await
                    } else {
                        // TODO T124594597: Record-replay case here, need better ideas to enable proper handling of this case.
                        error!(
                            "Sequentializing but not virtualizing, so can't rely on passed abs time, especially when replaying a recording, just yelding"
                        );
                        let request = Self::yield_request(guest);
                        self.wait_and_return(guest, request, call).await
                    }
                } else if self.cfg.virtualize_time {
                    trace!(
                        "Not sequentializing, but virtualizing so calculating relative time and invoking nanosleep..."
                    );
                    let relative_ts = Self::relative_time_from_abs_target(guest, target_time).await;
                    let mut stack = guest.stack().await;
                    let req = stack.push(relative_ts);
                    stack.commit()?;
                    let modified_call = syscalls::Nanosleep::new().with_req(Some(req));
                    // Linux restarts an absolute sleep by running it again, but
                    // this relative one keeps the host end the kernel computed,
                    // so it restarts from the kernel's restart block. Running
                    // the absolute call again would wait the whole interval
                    // again: logical time stands still while the thread sleeps
                    // in the kernel. The block holds no pointer to the request
                    // on the stack, and no `rem`.
                    crate::syscalls::helpers::inject_keeping_kernel_restart(guest, modified_call)
                        .await
                } else {
                    trace!(
                        "Not sequentializing threads not virtualizing, letting nanosleep through..."
                    );
                    Ok(guest.inject(Syscall::from(call)).await?)
                }
            }
            _ => unreachable!("Unexpected, unhandled flag value"),
        }
    }

    /// An absolute sleep under record on a clock with no host-clock deadline
    /// ([`AbsoluteSleepClock::ReachedOrRefused`]): one recorded read of the
    /// clock itself, through the recorder as a guest's own `clock_gettime`
    /// goes there, so replay serves the same reading and reads no clock. A
    /// deadline that reading has reached returns at once, as Linux's expired
    /// timer does and as the virtualized CPU-clock sleep already did; one it
    /// has not reached is refused by name, since nothing converts it to the
    /// host monotonic deadline a recorded wait lasts until.
    ///
    /// The read also carries the rest of a CPU clock's validity, because the
    /// host answers `clock_gettime` and `clock_nanosleep` alike for a task
    /// that doesn't exist or a thread of another process, and a guest that
    /// read the clock a moment earlier gets a sleep consistent with what it
    /// read. The caller's own thread clock is the one case a reading can't
    /// decide, so it's asked first (`Detcore::cpu_clock_has_no_sleep_for_caller`).
    /// A signal that stops the read ends the sleep with Linux's code for an
    /// absolute one, as the monotonic and realtime arming reads do, and no
    /// sleep is filed either way.
    async fn absolute_sleep_without_host_deadline<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: NanosleepFamily,
        target_time: LogicalTime,
    ) -> Result<i64, Error> {
        if let ClockIdClass::Cpu(clock) = cpu_clock::classify(raw_clock_id(call.clockid()))
            && self
                .cpu_clock_has_no_sleep_for_caller(guest, Sysno::clock_nanosleep, clock)
                .await?
        {
            return Err(Errno::EINVAL.into());
        }
        let reading = self
            .recorded_host_clock_once(
                guest,
                call.clockid(),
                ExpiryKind::Sleep,
                Errno::ERESTARTNOHAND,
            )
            .await?;
        if target_time.as_nanos() <= reading {
            return Ok(0);
        }
        Err(self
            .refuse_on_host_clock(
                guest,
                Sysno::clock_nanosleep,
                Errno::ENOSYS,
                &host_clock_absolute_sleep_refusal(call.clockid()),
            )
            .await)
    }

    /// Sleep for `time`: on the virtual clock where threads are
    /// sequentialized, otherwise in the kernel as the call is.
    async fn sleep_for<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: NanosleepFamily,
        time: Duration,
    ) -> Result<i64, Error> {
        if self.cfg.sequentialize_threads {
            let mut request = Self::sleep_request(guest, time).await;
            if self.timed_waits_on_host_clock() && !time.is_zero() {
                // Linux's relative sleep returns `ERESTART_RESTARTBLOCK` for a
                // signal (`hrtimer_nanosleep`).
                let restart = Errno::ERESTART_RESTARTBLOCK;
                let host_now = match self
                    .recorded_host_monotonic_ns_arming(guest, ExpiryKind::Sleep, restart)
                    .await
                {
                    Err(Error::Errno(errno)) if errno == interrupted_arming_errno(restart) => {
                        // A signal stopped the arming read, so the sleep ends
                        // before it parks with all of its time left, which
                        // `do_nanosleep` writes to a non-null `rem` before it
                        // returns its restart code, whether a handler runs
                        // or not.
                        if let Some(rem) = call.rem() {
                            let left = Timespec {
                                tv_sec: time.as_secs() as i64,
                                tv_nsec: time.subsec_nanos() as i64,
                            };
                            guest.memory().write_value(rem, &left)?;
                        }
                        return Err(Error::Errno(errno));
                    }
                    read => read?,
                };
                request.host_deadline = Some(
                    host_now.saturating_add(u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)),
                );
            }
            trace!(
                "nanosleep adding delta {:?} to yield request {:?}",
                time, &request
            );
            return self.wait_and_return(guest, request, call).await;
        }
        trace!("Not sequentializing threads, letting nanosleep through...");
        // A kernel-run relative sleep keeps the kernel's restart
        // block, as in the handlers this change converted.
        crate::syscalls::helpers::inject_keeping_kernel_restart(guest, Syscall::from(call)).await
    }

    /// Linux's CPU-clock sleep (`posix_cpu_nsleep`,
    /// kernel/time/posix-cpu-timers.c:1570-1595 at v6.16) for a `clock`
    /// Detcore reads: EINVAL for the caller's own thread's clock (:1579-1582)
    /// and for a clock of no live task, as `posix_cpu_timer_create` answers
    /// (:386-397). Linux arms a CPU timer on the clock's task and sleeps until
    /// that task has used the CPU time (`posix_cpu_timer_set`, :622-739):
    /// only the task's own threads can end the sleep, never another process,
    /// and a single-threaded process sleeping on its own clock sleeps until a
    /// signal. Detcore has no wait keyed to a task's CPU time: its sleeps
    /// count down on the virtual clock, which every process advances. So a
    /// sleep whose deadline the clock has already reached returns at once, as
    /// on Linux (an expired timer fires at once, :729-735), and one that would
    /// have to wait is refused by the unsupported-operation policy rather than
    /// ended by another process's work. That refusal is a known limitation,
    /// tracked as a follow-up
    /// (<https://github.com/rrnewton/hermit/issues/5102>): a wait keyed to a
    /// task's CPU time, which relative CPU timers need too, would let such a
    /// sleep wait as on Linux. A relative sleep waits for the CPU time it
    /// requests, so only a zero request returns at once. An absolute
    /// one waits for its deadline less the clock's current reading
    /// ([`cpu_sleep_remaining`]), which needs the reading, so an absolute
    /// sleep on another process's clock is refused too (`cpu_clock_reading`).
    async fn cpu_clock_sleep<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: NanosleepFamily,
        clock: cpu_clock::CpuClock,
        request: &Timespec,
    ) -> Result<i64, Error> {
        let task = self
            .cpu_clock_task(
                guest,
                Sysno::clock_nanosleep,
                clock.owner,
                ClockLookup::Other,
            )
            .await?;
        if task == ClockTask::OwnThread {
            return Err(Errno::EINVAL.into());
        }
        // A zero request, relative or absolute, arms nothing and returns at
        // once, whatever the clock reads (`posix_cpu_timer_set` arms only a
        // nonzero expiration, :704-722, and `do_cpu_nanosleep` then finds it
        // unarmed, :1511-1518).
        if request.tv_sec == 0 && request.tv_nsec == 0 {
            return Ok(0);
        }
        let remaining = if call.flags() & libc::TIMER_ABSTIME != 0 {
            let now = self
                .cpu_clock_reading(guest, Sysno::clock_nanosleep, task, clock.kind)
                .await?;
            cpu_sleep_remaining(request, now)
        } else {
            Duration::new(request.tv_sec as u64, request.tv_nsec as u32)
        };
        if remaining.is_zero() {
            return Ok(0);
        }
        Err(self
            .refuse_cpu_clock(
                guest,
                Sysno::clock_nanosleep,
                "a CPU-clock sleep that would have to wait: Detcore has no wait that only the clock's task's CPU time can end (its sleeps count down on the virtual clock, which every process advances)",
            )
            .await)
    }

    async fn relative_time_from_abs_target<G: Guest<Self>>(
        guest: &mut G,
        target_time: LogicalTime,
    ) -> Timespec {
        let base_time = thread_observe_time(guest).await;

        // An absolute deadline already in the past is NOT an error on Linux --
        // clock_nanosleep(TIMER_ABSTIME) simply returns 0 without sleeping.
        // `LogicalTime`'s `Sub` is a plain subtraction (unlike its `Add` impls,
        // which saturate deliberately), so `target_time - base_time` underflows
        // for a past deadline: a debug build panics with "attempt to subtract
        // with overflow", and a release build wraps to an enormous interval --
        // the same effectively-indefinite sleep this handler exists to avoid.
        //
        // Clamped here rather than by making the shared operator saturate,
        // because this is the only subtraction of two `LogicalTime`s in the
        // tree and a silently-saturating operator could hide a real underflow
        // in some future caller.
        let relative_logical = if target_time <= base_time {
            LogicalTime::from_nanos(0)
        } else {
            target_time - base_time
        };

        Timespec {
            tv_sec: relative_logical.as_secs() as i64,
            tv_nsec: relative_logical.subsec_nanos() as i64,
        }
    }

    /// Whether a POSIX timer notifying with `signo` registers its expirations
    /// with the scheduler. A standard signal always does. A real-time signal
    /// (32 to 64; glibc's SIGEV_THREAD timers use one through SIGEV_THREAD_ID)
    /// cannot be delivered by Detcore, whose signal model carries nix's `Signal`
    /// (https://github.com/rrnewton/hermit/issues/3893). Creating, arming, reading
    /// and deleting such a timer still behave as on Linux; only an expiration is
    /// unserviceable. A fail-closed run registers it anyway, and the scheduler
    /// refuses the run by name if it ever comes due; a permissive run
    /// (`--allow-unsupported-syscalls`) leaves it unregistered, so it never fires.
    fn posix_timer_expiry_is_registered(&self, signo: i32) -> bool {
        Signal::try_from(signo).is_ok() || self.cfg.panic_on_unsupported_syscalls
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    /// timer_create: allocate a per-process POSIX timer and hand back a
    /// deterministic id, retaining any scheduler-deliverable signal and, for
    /// `SIGEV_THREAD_ID`, the thread it notifies. The notification is checked
    /// as Linux's `good_sigevent` does: `SIGEV_SIGNAL` and `SIGEV_THREAD` (which
    /// the kernel treats alike; libc implements the thread itself) need a
    /// signal from 1 to 64; `SIGEV_THREAD_ID` needs, first, a thread of the
    /// caller's own process (<https://github.com/rrnewton/hermit/issues/4164>);
    /// any other value is EINVAL.
    pub async fn handle_timer_create<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::TimerCreate,
    ) -> Result<i64, Error> {
        // The kernel writes the new timer id here; a null pointer is EFAULT.
        let timerid_ptr = call.timerid().ok_or(Errno::EFAULT)?;
        let clockid = call.clockid();
        let (signo, thread, value) = if let Some(event_ptr) = call.sevp() {
            // Only the plain fields: `sigevent` holds a pointer, which must not
            // be kept across the query below. The value is kept as the 64 bits
            // Linux copies into `si_value`.
            let (notify, signo, named, value) = {
                let event: GuestSigevent = guest
                    .memory()
                    .read_plain(event_ptr.cast::<GuestSigevent>())?;
                (
                    event.sigev_notify,
                    event.sigev_signo,
                    event.sigev_notify_thread_id,
                    event.sigev_value as usize as u64,
                )
            };
            // A reserved in-guest signal: Linux answers for the clock right
            // after copying the sigevent, before it looks at the notification
            // (`do_timer_create`), so an unsupported clock is that answer even
            // when the notification is invalid too
            // (`timer_create_clock_refusal`).
            if guest.config().reserves_in_guest_signal(signo.into())
                && let Some(errno) = timer_create_clock_refusal(clockid)
            {
                return Err(errno.into());
            }
            let thread = match notify {
                libc::SIGEV_NONE => None,
                libc::SIGEV_SIGNAL | libc::SIGEV_THREAD => None,
                reverie::syscalls::linux_abi::SIGEV_THREAD_ID => {
                    match posix_timer_thread(guest, named).await {
                        PosixTimerThread::Thread(thread) => Some(thread),
                        PosixTimerThread::NotInGroup => return Err(Errno::EINVAL.into()),
                        PosixTimerThread::NestedNamespace => {
                            tracing::error!(
                                "[detcore, dtid {}] timer_create with SIGEV_THREAD_ID is not supported in a nested PID namespace: the thread id is a pid of that namespace, which Detcore does not translate (https://github.com/rrnewton/hermit/issues/4155)",
                                guest.thread_state().dettid,
                            );
                            return self
                                .refuse_unserviceable_operation(
                                    guest,
                                    Sysno::timer_create,
                                    Errno::ENOSYS,
                                )
                                .await;
                        }
                    }
                }
                _ => return Err(Errno::EINVAL.into()),
            };
            if notify == libc::SIGEV_NONE {
                (None, None, Some(value))
            } else if !(1..=64).contains(&signo) {
                return Err(Errno::EINVAL.into());
            } else {
                (Some(signo), thread, Some(value))
            }
        } else {
            (Some(libc::SIGALRM), None, None)
        };
        // A CPU clock names a task, which must be live
        // (`posix_cpu_timer_create`, kernel/time/posix-cpu-timers.c:386-397 at
        // v6.16): Linux checks it after the notification, before it arms
        // anything. Record keeps the CPU-clock identity too, so the task
        // checks and the virtual countdown apply there as they do under
        // virtual time. Where Detcore neither virtualizes time nor records,
        // the host's clocks serve the timer, as before.
        let cpu_timer_clock = match (
            self.cfg.virtualize_time || self.timed_waits_on_host_clock(),
            cpu_clock::classify(raw_clock_id(clockid)),
        ) {
            (true, ClockIdClass::Cpu(clock)) => Some(self.cpu_timer_clock(guest, clock).await?),
            _ => None,
        };
        // A reserved in-guest signal as the timer's notification signal, for
        // each notification that delivers one (`SIGEV_SIGNAL`, `SIGEV_THREAD`,
        // `SIGEV_THREAD_ID`), after Linux's answers for the clock and the
        // sigevent above. With no `sigevent` the signal is SIGALRM, which is
        // never reserved.
        if let Some(signo) = signo
            && guest.config().reserves_in_guest_signal(signo.into())
        {
            Self::refuse_reserved_signal_arming(
                guest,
                crate::refused_signal_controls::ReservedArming::TimerCreate,
                signo.into(),
            )?;
        }
        // `None` for a real-time signal (32 to 64): see `handle_timer_settime`.
        let signal = signo.and_then(|signo| Signal::try_from(signo).ok());
        if signal == Some(Signal::SIGALRM) {
            refuse_sigalrm(guest, SigalrmControl::ArmProducer).await?;
        }
        if signo == Some(libc::SIGKILL) {
            crate::reserved_input::expose_global(guest, "posix-timer-sigkill")?;
        }
        let id = {
            let mut timers = guest.thread_state().posix_timers.lock().unwrap();
            timers.create(
                signo,
                thread,
                value,
                cpu_timer_clock,
                posix_timer_clock(clockid),
            )
        };
        guest
            .memory()
            .write_value(timerid_ptr, &(id as libc::c_int))?;
        // The process has a POSIX timer on this signal from its creation, armed
        // or not, which decides how a kept send standing on another sender's
        // record is classified (https://github.com/rrnewton/hermit/issues/4262).
        if crate::scheduler::discarded_at_send::records(guest.config())
            && let Some(signo) = signo
            && (1..32).contains(&signo)
        {
            crate::tool_global::discarded_signal(
                guest,
                crate::scheduler::discarded_at_send::DiscardedSignalControl::TimerCreated {
                    signal: signo,
                },
            )
            .await;
        }
        detlog!(
            "[dtid {}] timer_create(clockid={:?}) => deterministic timer id {}, signal {:?}, thread {:?}",
            guest.thread_state().dettid,
            clockid,
            id,
            signal,
            thread,
        );
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    /// timer_settime: arm or disarm a timer against the deterministic virtual
    /// clock. The old arming is reported through `old_value` when requested.
    pub async fn handle_timer_settime<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::TimerSettime,
    ) -> Result<i64, Error> {
        let id = call.timerid();
        let new_ptr = call.new_value().ok_or(Errno::EINVAL)?;
        let new: libc::itimerspec = guest.memory().read_plain(new_ptr)?;
        let interval_ns = timespec_to_ns(new.it_interval);
        let value_ns = timespec_to_ns(new.it_value);

        // A CPU clock's absolute expiration is a CPU time of the task the
        // timer was created for (`posix_cpu_timer_set`,
        // kernel/time/posix-cpu-timers.c:622-739 at v6.16, samples the clock
        // and arms against the sample). Linux first finds that task, and
        // answers ESRCH, arming or disarming nothing, once it is gone
        // (:634-643). An expiration the clock has already passed fires at once
        // (:729-735), and so does it here. Detcore's timers count down on the
        // virtual clock, which every process advances, so one that would wait
        // for CPU time still to come, or reload for more, is refused by the
        // unsupported-operation policy rather than ended by another process's
        // work, as a CPU-clock sleep is (`cpu_clock_sleep`; the same known
        // limitation and follow-up,
        // https://github.com/rrnewton/hermit/issues/5102). A relative
        // expiration counts down on the virtual clock as before, which that
        // follow-up would also correct.
        let cpu_timer_clock = guest
            .thread_state()
            .posix_timers
            .lock()
            .unwrap()
            .cpu_clock(id);
        let cpu_timer_task = match cpu_timer_clock {
            Some(clock) => Some((self.cpu_timer_task(guest, clock).await?, clock.kind)),
            None => None,
        };
        let cpu_remaining = match cpu_timer_task {
            Some((task, kind)) if value_ns != 0 && call.flags() & libc::TIMER_ABSTIME != 0 => {
                let reading = self
                    .cpu_clock_reading(guest, Sysno::timer_settime, task, kind)
                    .await?;
                if LogicalTime::from_nanos(value_ns) > reading || interval_ns != 0 {
                    return Err(self
                        .refuse_cpu_clock(
                            guest,
                            Sysno::timer_settime,
                            "an absolute expiration on a CPU-clock timer that would wait for CPU time still to come, or reload for more: Detcore's timers count down on the virtual clock, which every process advances",
                        )
                        .await);
                }
                Some(Duration::ZERO)
            }
            _ => None,
        };

        let now = thread_observe_time(guest).await;
        let timer_clock = guest.thread_state().posix_timers.lock().unwrap().clock(id);
        let absolute = call.flags() & libc::TIMER_ABSTIME != 0;
        // Under `hermit record` with real time, a wall-clock arming also
        // carries a host deadline, made from one recorded clock read, and an
        // absolute arming's virtual deadline is rebased onto it. CPU-clock
        // timers stay virtual, as today (https://github.com/rrnewton/hermit/issues/5102).
        let host_clock = self.timed_waits_on_host_clock()
            && value_ns != 0
            && !matches!(timer_clock, crate::tool_local::PosixTimerClock::Cpu);
        // An absolute arming of a `CLOCK_TAI` or `CLOCK_REALTIME_ALARM` timer
        // has no host deadline: refused by name, before any host clock read
        // and before the timer changes.
        if host_clock
            && let Some(reason) = host_clock_absolute_arming_refusal(absolute, timer_clock)
        {
            return Err(self
                .refuse_on_host_clock(guest, Sysno::timer_settime, Errno::ENOSYS, &reason)
                .await);
        }
        // One recorded read of each clock the arming needs, in the order
        // `posix_timer_host_deadline_reads` gives, shared by the rebase and
        // the host deadline below.
        let readings = if host_clock {
            self.recorded_host_clocks(
                guest,
                posix_timer_host_deadline_reads(absolute, timer_clock),
            )
            .await?
        } else {
            HostClockReadings::default()
        };
        let monotonic_now = readings.monotonic;
        let realtime_now = readings.realtime;
        let deadline = if value_ns == 0 {
            None
        } else if let Some(remaining) = cpu_remaining {
            Some(now + remaining)
        } else if absolute && host_clock {
            let clock_now = realtime_now
                .map(LogicalTime::from_nanos)
                .unwrap_or_else(|| {
                    LogicalTime::from_nanos(monotonic_now.expect("host clock read above"))
                });
            Some(crate::syscalls::threads::rebase_absolute_timeout(
                LogicalTime::from_nanos(value_ns),
                clock_now,
                now,
            ))
        } else if absolute {
            // Absolute expiration is interpreted against the same virtual clock.
            Some(LogicalTime::from_nanos(value_ns))
        } else {
            Some(now + Duration::from_nanos(value_ns))
        };
        let host_deadline = posix_timer_host_deadline(absolute, value_ns, readings);

        let (old, old_unnotified, signal_number, thread, value) = {
            let mut timers = guest.thread_state().posix_timers.lock().unwrap();
            // A timer with no notification signal keeps its host-clock
            // arming here alone: the old one is read before it is replaced.
            let old_unnotified = timers.unnotified_host_reading(id);
            let old = timers.settime(id, interval_ns, deadline, now);
            // Kept whatever the notification: a `SIGEV_NONE` timer's
            // remaining time is read against it (`unnotified_host_reading`).
            timers.set_host_deadline(id, host_deadline);
            let signal = timers.signal(id);
            (
                old,
                old_unnotified,
                signal,
                timers.thread(id),
                timers.value(id).unwrap_or(0),
            )
        };
        let (old_remaining_ns, old_interval_ns) = old.ok_or(Errno::EINVAL)?;
        let signal_number = signal_number.ok_or(Errno::EINVAL)?;
        // The old value is the timer's remaining time as `timer_gettime`
        // reads it now; the scheduler still holds the old arming here.
        let old_remaining_ns = self
            .posix_timer_remaining_ns(guest, id, now, old_remaining_ns, old_unnotified)
            .await?;

        // Linux changes the timer, its generation and its overrun before it
        // copies the old value out (`do_timer_settime`), and an EFAULT there
        // undoes none of it, so the scheduler is told first (the Codex review
        // of https://github.com/rrnewton/hermit/pull/4491, P2-2).
        if let Some(signo) = signal_number {
            if self.posix_timer_expiry_is_registered(signo) {
                register_posix_timer(
                    guest,
                    id,
                    deadline,
                    LogicalTime::from_nanos(interval_ns),
                    PosixTimerNotification {
                        sig: SigWrapper(signo),
                        thread,
                        value,
                        deleted: false,
                    },
                    host_deadline,
                )
                .await;
            } else if deadline.is_some() {
                tracing::error!(
                    "[detcore, dtid {}] POSIX timer {} notifies with real-time signal {}, which Detcore does not deliver from a timer; it is armed but will never fire",
                    guest.thread_state().dettid,
                    id,
                    signo,
                );
            }
        }

        if let Some(old_ptr) = call.old_value() {
            let old_spec = libc::itimerspec {
                it_interval: ns_to_timespec(old_interval_ns),
                it_value: ns_to_timespec(old_remaining_ns),
            };
            guest.memory().write_plain(old_ptr, &old_spec)?;
        }

        detlog!(
            "[dtid {}] timer_settime(id={}, interval_ns={}, value_ns={}) armed against virtual clock",
            guest.thread_state().dettid,
            id,
            interval_ns,
            value_ns,
        );
        Ok(0)
    }

    /// The remaining time of POSIX timer `id` at the caller's time `now`, from
    /// `remaining_ns`, the timer model's own answer: the scheduler's where it
    /// keeps the timer's phase, and under record and its replay, for a timer
    /// armed on the host clock, the time left on that clock at a recorded host
    /// read, which replay serves from the recording. `unnotified` is the
    /// host-clock arming of a timer with no notification signal
    /// (`SIGEV_NONE`, `PosixTimers::unnotified_host_reading`), which the
    /// scheduler never holds: its time left comes from the same kind of read,
    /// as Linux's `common_timer_get` reads the timer's clock, and it never
    /// fires, so no expiry of it is logged or replayed.
    async fn posix_timer_remaining_ns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        id: i32,
        now: LogicalTime,
        remaining_ns: u64,
        unnotified: Option<crate::scheduler::timed_waiters::HostTimerReading>,
    ) -> Result<u64, Error> {
        if self.timed_waits_on_host_clock()
            && let Some(host) = unnotified
        {
            return Ok(host.sigev_none_remaining_at(self.recorded_host_monotonic_ns(guest).await?));
        }
        let Some((remaining, _, host)) = posix_timer_readout(guest, id, now).await else {
            return Ok(remaining_ns);
        };
        if self.timed_waits_on_host_clock()
            && let Some(host) = host
        {
            return Ok(host.remaining_at(self.recorded_host_monotonic_ns(guest).await?));
        }
        Ok(remaining.map_or(remaining_ns, |remaining| remaining.as_nanos()))
    }

    /// timer_gettime: report the time remaining until the next expiration and
    /// the reload interval, both computed from the virtual clock.
    pub async fn handle_timer_gettime<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::TimerGettime,
    ) -> Result<i64, Error> {
        let id = call.timerid();
        let value_ptr = call.value().ok_or(Errno::EFAULT)?;
        let now = thread_observe_time(guest).await;
        let (cur, unnotified) = {
            let timers = guest.thread_state().posix_timers.lock().unwrap();
            (timers.gettime(id, now), timers.unnotified_host_reading(id))
        };
        let (remaining_ns, interval_ns) = cur.ok_or(Errno::EINVAL)?;
        let remaining_ns = self
            .posix_timer_remaining_ns(guest, id, now, remaining_ns, unnotified)
            .await?;
        let spec = libc::itimerspec {
            it_interval: ns_to_timespec(interval_ns),
            it_value: ns_to_timespec(remaining_ns),
        };
        guest.memory().write_plain(value_ptr, &spec)?;
        Ok(0)
    }

    /// timer_getoverrun: the expirations the timer's last delivered signal
    /// missed (`it_overrun_last`), where the scheduler coalesces timers
    /// (<https://github.com/rrnewton/hermit/issues/4262>); 0 elsewhere.
    pub async fn handle_timer_getoverrun<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::TimerGetoverrun,
    ) -> Result<i64, Error> {
        let id = call.timerid();
        let exists = guest
            .thread_state()
            .posix_timers
            .lock()
            .unwrap()
            .contains(id);
        if !exists {
            return Err(Errno::EINVAL.into());
        }
        // The overrun is the scheduler's record alone, not a function of the
        // caller's time, which is not observed here.
        Ok(posix_timer_readout(guest, id, LogicalTime::ZERO)
            .await
            .map_or(0, |(_, overrun, _)| overrun as i64))
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#869)
    /// timer_delete: destroy a timer created by `timer_create`.
    pub async fn handle_timer_delete<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::TimerDelete,
    ) -> Result<i64, Error> {
        let id = call.timerid();
        let signal_number = guest
            .thread_state()
            .posix_timers
            .lock()
            .unwrap()
            .signal(id)
            .ok_or(Errno::EINVAL)?;
        let existed = {
            let mut timers = guest.thread_state().posix_timers.lock().unwrap();
            timers.remove(id)
        };
        if existed {
            if let Some(signo) = signal_number
                && self.posix_timer_expiry_is_registered(signo)
            {
                register_posix_timer(
                    guest,
                    id,
                    None,
                    LogicalTime::ZERO,
                    PosixTimerNotification {
                        sig: SigWrapper(signo),
                        thread: None,
                        value: 0,
                        deleted: true,
                    },
                    None,
                )
                .await;
            }
            detlog!(
                "[dtid {}] timer_delete(id={})",
                guest.thread_state().dettid,
                id,
            );
            Ok(0)
        } else {
            Err(Errno::EINVAL.into())
        }
    }
}

/// The scheduler's remaining time (`None`: the caller's own answer stands)
/// and overrun of the calling process's POSIX timer `id` at `now`, where it
/// keeps them (`DiscardedSignalControl::TimerReadout`); `None` elsewhere.
async fn posix_timer_readout<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    id: i32,
    now: LogicalTime,
) -> Option<(
    Option<LogicalTime>,
    i32,
    Option<crate::scheduler::timed_waiters::HostTimerReading>,
)> {
    use crate::scheduler::discarded_at_send::DiscardedSignalAnswer;
    use crate::scheduler::discarded_at_send::DiscardedSignalControl;
    if !crate::scheduler::discarded_at_send::records(guest.config()) {
        return None;
    }
    match crate::tool_global::discarded_signal(
        guest,
        DiscardedSignalControl::TimerReadout { timer: id, now },
    )
    .await
    {
        DiscardedSignalAnswer::TimerReadout {
            remaining,
            overrun,
            host,
        } => Some((remaining, overrun, host)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's clock answer to `timer_create`, which a reserved-signal refusal
    /// must not come before: EINVAL for an id with no clock, EOPNOTSUPP for a
    /// clock without timers, nothing for the clocks with timers and for the
    /// ids whose answer depends on the host or the process they name.
    #[test]
    fn timer_create_clock_refusal_matches_linuxs_clock_table() {
        use reverie::syscalls::FromToRaw;
        let refusal = |id: i32| timer_create_clock_refusal(ClockId::from_raw(id as _));
        for id in [
            libc::CLOCK_REALTIME,
            libc::CLOCK_MONOTONIC,
            libc::CLOCK_PROCESS_CPUTIME_ID,
            libc::CLOCK_THREAD_CPUTIME_ID,
            libc::CLOCK_BOOTTIME,
            libc::CLOCK_REALTIME_ALARM,
            libc::CLOCK_BOOTTIME_ALARM,
            libc::CLOCK_TAI,
            -2,
        ] {
            assert_eq!(refusal(id), None, "{id}");
        }
        // FD_TO_CLOCKID(fd), ((~fd) << 3) | CLOCKFD, for descriptors 3 and 0:
        // clock descriptors, which have no timers.
        let clock_descriptor = |fd: i32| (!fd << 3) | 3;
        for id in [
            libc::CLOCK_MONOTONIC_RAW,
            libc::CLOCK_REALTIME_COARSE,
            libc::CLOCK_MONOTONIC_COARSE,
            clock_descriptor(3),
            clock_descriptor(0),
        ] {
            assert_eq!(refusal(id), Some(Errno::EOPNOTSUPP), "{id}");
        }
        // CPU clocks of a process (pid 1, CPUCLOCK_SCHED) and of a thread
        // (perthread bit) keep `None`: their answer depends on the task.
        for id in [(!1 << 3) | 2, (!1 << 3) | 4 | 2] {
            assert_eq!(refusal(id), None, "{id}");
        }
        // Per-thread CPU-clock bits with CPUCLOCK_WHICH 3: no such clock.
        for id in [10, 12, 99, (!1 << 3) | 7, (!0 << 3) | 7] {
            assert_eq!(refusal(id), Some(Errno::EINVAL), "{id}");
        }
    }

    /// The code a call returns when a signal stops the host clock read that
    /// arms its wait, from the code Linux's call returns for a signal pending
    /// as it starts to wait: never `ERESTART_RESTARTBLOCK`, whose restart
    /// block would need the host deadline the read was to give, and never a
    /// plain `EINTR`, which would end the call for a signal it ignores; each
    /// becomes `ERESTARTNOHAND`, which a handler turns into `EINTR`. The other
    /// restart codes are kept, so a priority-inheritance lock still restarts
    /// after a handler. The futex rows are the codes `futex_host_deadline`
    /// passes (`NonblockableSyscall::kernel_restart_errno`). Before the
    /// mapping every row returned the backend's `ERESTARTSYS`, which
    /// `SA_RESTART` restarts.
    #[test]
    fn an_interrupted_arming_read_ends_its_call_with_a_code_the_kernel_resolves_as_linux() {
        use crate::syscalls::helpers::NonblockableSyscall;
        for (linux, returned) in [
            (Errno::ERESTART_RESTARTBLOCK, Errno::ERESTARTNOHAND),
            (Errno::EINTR, Errno::ERESTARTNOHAND),
            (Errno::ERESTARTNOHAND, Errno::ERESTARTNOHAND),
            (Errno::ERESTARTNOINTR, Errno::ERESTARTNOINTR),
            (Errno::ERESTARTSYS, Errno::ERESTARTSYS),
        ] {
            assert_eq!(interrupted_arming_errno(linux), returned, "{linux}");
        }
        let timed = |op: i32| {
            reverie::syscalls::Futex::new()
                .with_futex_op(op)
                .with_timeout(reverie::syscalls::Addr::from_raw(0x1000))
        };
        for (op, name, returned) in [
            (libc::FUTEX_WAIT, "FUTEX_WAIT", Errno::ERESTARTNOHAND),
            (
                libc::FUTEX_WAIT_BITSET,
                "FUTEX_WAIT_BITSET",
                Errno::ERESTARTNOHAND,
            ),
            (libc::FUTEX_LOCK_PI, "FUTEX_LOCK_PI", Errno::ERESTARTNOINTR),
            (
                libc::FUTEX_LOCK_PI2,
                "FUTEX_LOCK_PI2",
                Errno::ERESTARTNOINTR,
            ),
        ] {
            assert_eq!(
                interrupted_arming_errno(timed(op).kernel_restart_errno()),
                returned,
                "{name}"
            );
        }
    }

    /// Under `hermit record` with real time, the host deadline of an absolute
    /// `CLOCK_REALTIME` POSIX timer arming is never early: when
    /// `CLOCK_MONOTONIC` reaches it, `CLOCK_REALTIME` has reached the arming's
    /// absolute expiration. Linux never fires such a timer before its
    /// expiration on its own clock. Fake host clocks, realtime a fixed offset
    /// ahead of monotonic, share one tick of 1 ms that passes at every read,
    /// and the reads are made in the order `posix_timer_host_deadline_reads`
    /// gives, as `Detcore::handle_timer_settime` makes them. Monotonic read
    /// first and realtime second puts the deadline one tick early, so this
    /// fails on that order; realtime read first puts it one tick late, which
    /// Linux allows.
    #[test]
    fn absolute_realtime_posix_timer_host_deadline_is_never_early() {
        use crate::tool_local::PosixTimerClock;
        const TICK_NS: u64 = 1_000_000;
        const REALTIME_AHEAD_NS: u64 = 1_700_000_000_000_000_000;
        let mut monotonic: u64 = 5_000_000_000;
        // Ten seconds ahead on the realtime clock.
        let absolute = REALTIME_AHEAD_NS + monotonic + 10_000_000_000;
        let mut readings = HostClockReadings::default();
        for &read in posix_timer_host_deadline_reads(true, PosixTimerClock::Realtime) {
            monotonic += TICK_NS;
            let value = match read {
                HostClock::Monotonic => monotonic,
                HostClock::Realtime => monotonic + REALTIME_AHEAD_NS,
            };
            readings.set(read, value);
        }
        assert!(
            readings.monotonic.is_some() && readings.realtime.is_some(),
            "an absolute realtime arming reads both clocks: {readings:?}"
        );
        let host_deadline = posix_timer_host_deadline(true, absolute, readings)
            .expect("an arming with a monotonic reading has a host deadline");
        let realtime_at_host_deadline = host_deadline + REALTIME_AHEAD_NS;
        assert!(
            realtime_at_host_deadline >= absolute,
            "the host deadline is {} ns early: CLOCK_REALTIME reads {realtime_at_host_deadline} \
             when CLOCK_MONOTONIC reaches it, before the absolute expiration {absolute}",
            absolute - realtime_at_host_deadline
        );
    }

    /// `posix_timer_host_deadline` keeps the arithmetic each arming had
    /// before the reads were split from it, and the other armings keep their
    /// reads: one `CLOCK_MONOTONIC` read for a relative arming of either
    /// clock and an absolute `CLOCK_MONOTONIC` one, none for a CPU-clock
    /// timer. A relative arming adds its value to the monotonic reading; an
    /// absolute arming without a realtime reading is its own deadline; one
    /// with a realtime reading adds the time to its expiration from it, none
    /// for an expiration already past; without a monotonic reading there is no
    /// host deadline.
    #[test]
    fn posix_timer_host_deadline_arithmetic_per_arming() {
        use crate::tool_local::PosixTimerClock;
        let monotonic_only = &[HostClock::Monotonic][..];
        for (absolute, clock) in [
            (false, PosixTimerClock::Monotonic),
            (false, PosixTimerClock::Realtime),
            (true, PosixTimerClock::Monotonic),
        ] {
            assert_eq!(
                posix_timer_host_deadline_reads(absolute, clock),
                monotonic_only,
                "absolute {absolute} {clock:?}"
            );
        }
        for absolute in [false, true] {
            assert!(posix_timer_host_deadline_reads(absolute, PosixTimerClock::Cpu).is_empty());
        }
        let monotonic = HostClockReadings {
            monotonic: Some(7_000),
            realtime: None,
        };
        let both = HostClockReadings {
            realtime: Some(1_000_000),
            ..monotonic
        };
        assert_eq!(
            posix_timer_host_deadline(false, 500, monotonic),
            Some(7_500)
        );
        assert_eq!(
            posix_timer_host_deadline(true, 9_000, monotonic),
            Some(9_000)
        );
        assert_eq!(
            posix_timer_host_deadline(true, 1_002_000, both),
            Some(9_000)
        );
        assert_eq!(posix_timer_host_deadline(true, 999_000, both), Some(7_000));
        for absolute in [false, true] {
            assert_eq!(
                posix_timer_host_deadline(absolute, 500, HostClockReadings::default()),
                None
            );
        }
    }

    /// An absolute CPU-clock deadline waits for the CPU time still to come,
    /// and none once the clock has passed it.
    #[test]
    fn an_absolute_cpu_deadline_waits_for_the_rest() {
        let deadline = Timespec {
            tv_sec: 2,
            tv_nsec: 500,
        };
        let at = LogicalTime::from_nanos;
        assert_eq!(
            cpu_sleep_remaining(&deadline, at(1_999_999_000)),
            Duration::from_nanos(1_500)
        );
        assert_eq!(
            cpu_sleep_remaining(&deadline, at(2_000_000_500)),
            Duration::ZERO
        );
        assert_eq!(
            cpu_sleep_remaining(&deadline, at(9_000_000_000)),
            Duration::ZERO
        );
        let far = Timespec {
            tv_sec: i64::MAX,
            tv_nsec: 999_999_999,
        };
        assert_eq!(
            cpu_sleep_remaining(&far, LogicalTime::ZERO),
            Duration::from_nanos(u64::MAX)
        );
    }

    #[test]
    fn timex_policy_distinguishes_queries_from_mutations() {
        assert!(timex_mode_is_query(0));
        assert!(timex_mode_is_query(libc::ADJ_OFFSET_SS_READ));
        assert!(!timex_mode_is_query(libc::ADJ_OFFSET));
        assert!(!timex_mode_is_query(libc::ADJ_FREQUENCY));
    }

    #[test]
    fn timex_snapshot_is_unsynchronized_and_uses_virtual_time() {
        let tx = deterministic_timex(Timespec {
            tv_sec: 123,
            tv_nsec: 456_789_000,
        });
        assert_eq!(tx.status, libc::STA_UNSYNC);
        assert_eq!(tx.tick, 10_000);
        assert_eq!(tx.time.tv_sec, 123);
        assert_eq!(tx.time.tv_usec, 456_789);
        assert!(
            tx.padding_is_zero(),
            "the guest receives zero padding, not stale bytes"
        );
    }

    #[test]
    fn a_sleep_interrupted_at_or_after_its_deadline_is_complete() {
        let target = LogicalTime::from_nanos(1_000);

        assert!(!sleep_completed_by_deadline(
            target,
            LogicalTime::from_nanos(750)
        ));
        assert!(sleep_completed_by_deadline(target, target));
        assert!(sleep_completed_by_deadline(
            target,
            LogicalTime::from_nanos(1_250)
        ));
    }

    #[test]
    fn interrupted_sleep_remaining_time_floors_at_zero() {
        let target = LogicalTime::from_nanos(1_000);

        assert_eq!(
            remaining_sleep_duration(target, LogicalTime::from_nanos(750)),
            Duration::from_nanos(250)
        );
        assert_eq!(remaining_sleep_duration(target, target), Duration::ZERO);
        assert_eq!(
            remaining_sleep_duration(target, LogicalTime::from_nanos(1_250)),
            Duration::ZERO
        );
    }

    mod failed_gettimeofday_tv {
        use super::*;

        fn failure(error: Error) -> TvRepairFailure {
            match error {
                Error::Tool(error) => *error
                    .downcast_ref::<TvRepairFailure>()
                    .expect("a typed repair failure"),
                other => panic!("expected a Tool error, got {other:?}"),
            }
        }

        /// The aarch64 side of the repair: with no time(2) to probe each word
        /// with, the repair of a `gettimeofday` that failed with EFAULT
        /// refuses with the typed `NoStoreProbe` failure, injects nothing and
        /// leaves `tv` as the call left it.
        #[cfg(target_arch = "aarch64")]
        #[test]
        fn without_a_store_probe_the_repair_refuses() {
            use crate::record_or_replay::NoopTool;
            use crate::syscall_hot_path_tests::InjectGuest;
            let tv: &'static mut Timeval = Box::leak(Box::new(Timeval {
                tv_sec: 7,
                tv_usec: 8,
            }));
            let tv_addr = tv as *mut Timeval as usize;
            let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
            let virtual_tv = Timeval {
                tv_sec: 1,
                tv_usec: 2,
            };
            let result = futures::executor::block_on(overwrite_failed_gettimeofday_tv(
                &mut guest,
                AddrMut::from_raw(tv_addr).unwrap(),
                &virtual_tv,
                &[Ok(7), Ok(8)],
            ));
            assert_eq!(
                failure(result.expect_err("the repair refuses")),
                TvRepairFailure {
                    field: "tv",
                    kind: TvRepairFailureKind::NoStoreProbe,
                }
            );
            assert!(guest.injected().is_empty(), "no probe is injected");
            // SAFETY: the leaked timeval this test owns.
            let tv = unsafe { *(tv_addr as *const Timeval) };
            assert_eq!((tv.tv_sec, tv.tv_usec), (7, 8), "tv is left alone");
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn successful_time_store_probe_requires_an_overwrite() {
            assert_eq!(
                classify_time_store_probe("tv_sec", Ok(1)).unwrap(),
                TimeStoreProbe::Stored
            );
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn efault_time_store_probe_stops_without_an_overwrite() {
            assert_eq!(
                classify_time_store_probe("tv_usec", Err(Errno::EFAULT)).unwrap(),
                TimeStoreProbe::Stopped
            );
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn any_control_probe_error_means_the_efault_was_not_a_store_fault() {
            require_native_time_control_probe("tv_sec", Ok(1_767_225_600)).unwrap();
            for errno in [Errno::EFAULT, Errno::EPERM, Errno::ENOSYS] {
                let error = require_native_time_control_probe("tv_usec", Err(errno))
                    .expect_err("time(NULL) cannot fail natively");
                assert_eq!(
                    failure(error),
                    TvRepairFailure {
                        field: "tv_usec",
                        kind: TvRepairFailureKind::ControlProbeFailed(errno),
                    }
                );
            }
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn a_stopped_word_must_keep_its_contents_and_readability() {
            assert_eq!(
                require_unchanged_stopped_word("tv_sec", Ok(7), Ok(7)).unwrap(),
                StoppedWord::Unchanged
            );
            for (before, after) in [(Errno::EFAULT, Errno::EFAULT), (Errno::EIO, Errno::EPERM)] {
                assert_eq!(
                    require_unchanged_stopped_word("tv_sec", Err(before), Err(after)).unwrap(),
                    StoppedWord::Unreadable
                );
            }
            for (before, after) in [
                (Ok(7), Ok(1_791_041_091)),
                (Ok(7), Err(Errno::EFAULT)),
                (Err(Errno::EFAULT), Ok(7)),
            ] {
                let error = require_unchanged_stopped_word("tv_usec", before, after)
                    .expect_err("a changed stopped word means the call stored it");
                assert_eq!(
                    failure(error),
                    TvRepairFailure {
                        field: "tv_usec",
                        kind: TvRepairFailureKind::StoppedWordChanged,
                    }
                );
            }
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn an_unreadable_word_is_unstored_only_if_part_of_it_is_unmapped() {
            const PAGE: u64 = 0x1000;
            let two_pages = || Ok(vec![(3 * PAGE, 4 * PAGE), (2 * PAGE, 3 * PAGE)]);
            // Outside every mapping, and straddling either end of the mapped pages.
            for word in [1, 2 * PAGE - 4, 4 * PAGE - 4, 5 * PAGE, u64::MAX - 3] {
                require_unmapped_unreadable_word("tv_sec", two_pages(), word).unwrap();
            }
            // Inside one page, and across the boundary of two adjacent mappings.
            for word in [2 * PAGE, 3 * PAGE - 4, 4 * PAGE - 8] {
                let error = require_unmapped_unreadable_word("tv_usec", two_pages(), word)
                    .expect_err("a failed read of a mapped word is not a fault");
                assert_eq!(
                    failure(error),
                    TvRepairFailure {
                        field: "tv_usec",
                        kind: TvRepairFailureKind::StoppedWordUnreadable,
                    }
                );
            }
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn an_unreadable_word_needs_a_readable_nonempty_map() {
            let unreadable = Err(Error::Errno(Errno::EPERM));
            for maps in [Ok(Vec::new()), unreadable] {
                let error = require_unmapped_unreadable_word("tv_sec", maps, 1)
                    .expect_err("without a map an unreadable word proves nothing");
                assert_eq!(
                    failure(error),
                    TvRepairFailure {
                        field: "tv_sec",
                        kind: TvRepairFailureKind::MapsUnavailable,
                    }
                );
            }
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn other_time_store_probe_errors_fail_closed() {
            for errno in [Errno::ENOSYS, Errno::EPERM, Errno::EIO] {
                let error = classify_time_store_probe("tv_sec", Err(errno))
                    .expect_err("a non-EFAULT probe error must fail the repair");
                assert_eq!(
                    failure(error),
                    TvRepairFailure {
                        field: "tv_sec",
                        kind: TvRepairFailureKind::ProbeFailed(errno),
                    }
                );
            }
        }

        // x86_64 only: the repair's time(2) store probe, which aarch64 does not
        // have.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn overwrite_errors_and_nonexact_counts_fail_closed() {
            assert_eq!(
                failure(
                    require_complete_time_word_overwrite("tv_usec", 8, Err(Errno::EFAULT),)
                        .unwrap_err()
                ),
                TvRepairFailure {
                    field: "tv_usec",
                    kind: TvRepairFailureKind::OverwriteFailed(Errno::EFAULT),
                }
            );
            for reported in [0, 3, 7, 9] {
                assert_eq!(
                    failure(
                        require_complete_time_word_overwrite("tv_sec", 8, Ok(reported))
                            .unwrap_err()
                    ),
                    TvRepairFailure {
                        field: "tv_sec",
                        kind: TvRepairFailureKind::OverwriteCount {
                            expected: 8,
                            reported,
                        },
                    }
                );
            }
            require_complete_time_word_overwrite("tv_sec", 8, Ok(8)).unwrap();

            require_live_time_store_probe(false).unwrap();
            assert_eq!(
                failure(require_live_time_store_probe(true).unwrap_err()),
                TvRepairFailure {
                    field: "tv",
                    kind: TvRepairFailureKind::ReplayMode,
                }
            );
        }

        #[test]
        fn timeval_word_addresses_follow_kernel_order_and_overflow_fails_closed_only_for_probes() {
            assert_eq!(TIMEVAL_WORDS, [("tv_sec", 0), ("tv_usec", 8)]);
            let tv_addr = AddrMut::<Timeval>::from_raw(0x10_0000).unwrap();
            assert_eq!(
                timeval_word_addr("tv_sec", tv_addr, std::mem::offset_of!(Timeval, tv_sec))
                    .unwrap()
                    .as_raw(),
                tv_addr.as_raw()
            );
            assert_eq!(
                timeval_word_addr("tv_usec", tv_addr, std::mem::offset_of!(Timeval, tv_usec))
                    .unwrap()
                    .as_raw(),
                tv_addr.as_raw() + 8
            );

            let overflowing = AddrMut::<Timeval>::from_raw(usize::MAX - 3).unwrap();
            let error = timeval_word_addr("tv_usec", overflowing, 8)
                .expect_err("overflowing field address must fail the repair");
            assert_eq!(
                failure(error),
                TvRepairFailure {
                    field: "tv_usec",
                    kind: TvRepairFailureKind::AddressOverflow,
                }
            );

            // x86_64 only: stopped words are checked only by the time(2) store
            // probe, which aarch64 does not have.
            #[cfg(target_arch = "x86_64")]
            {
                // Checking a stopped word needs no probe, so a word past the end of
                // the address space is simply one no store reached.
                for (_, offset) in TIMEVAL_WORDS {
                    assert_eq!(
                        stopped_timeval_word_addr(tv_addr, offset).map(|addr| addr.as_raw()),
                        Some(tv_addr.as_raw() + offset)
                    );
                }
                // `gettimeofday((void *)-1, NULL)`: `tv_sec` is the last byte of
                // the address space and `tv_usec` has no address at all.
                let last = AddrMut::<Timeval>::from_raw(usize::MAX).unwrap();
                assert_eq!(
                    stopped_timeval_word_addr(last, 0).map(|addr| addr.as_raw()),
                    Some(usize::MAX)
                );
                assert!(stopped_timeval_word_addr(last, 8).is_none());
                assert!(stopped_timeval_word_addr(overflowing, 8).is_none());
            }
        }
    }
}

#[cfg(test)]
mod sleep_request_tests {
    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Tid;
    use reverie::syscalls::Addr;
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::SyscallInfo;

    use super::*;
    use crate::Config;
    use crate::GlobalState;
    use crate::ThreadState;
    use crate::scheduler::ends_a_due_sleep;
    use crate::tool_global::GlobalRequest;
    use crate::tool_global::GlobalResponse;
    use crate::types::DetPid;

    /// The clock reading the coordinator answers.
    fn now() -> LogicalTime {
        LogicalTime::from_nanos(5_000_000)
    }
    const THREAD: DetPid = DetPid::from_raw(7);

    /// A thread whose one RPC is the clock reading a relative sleep starts
    /// from (`thread_observe_time`), answered with `now()`.
    struct ClockReader {
        config: Config,
        thread: ThreadState<crate::SeededMode>,
    }

    impl ClockReader {
        fn new() -> Self {
            let config = Config::default();
            let mut thread = ThreadState::<crate::SeededMode>::new(THREAD, &config, ());
            thread.detpid = Some(THREAD);
            Self { config, thread }
        }
    }

    /// Building a sleep request takes no stack.
    struct NoStack;
    struct NoStackGuard;
    impl Drop for NoStackGuard {
        fn drop(&mut self) {}
    }
    impl Stack for NoStack {
        type StackGuard = NoStackGuard;
        fn size(&self) -> usize {
            panic!("building a sleep request must not use the guest stack")
        }
        fn capacity(&self) -> usize {
            panic!("building a sleep request must not use the guest stack")
        }
        fn push<'stack, T>(&mut self, _: T) -> Addr<'stack, T> {
            panic!("building a sleep request must not use the guest stack")
        }
        fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
            panic!("building a sleep request must not use the guest stack")
        }
        fn commit(self) -> Result<Self::StackGuard, Errno> {
            panic!("building a sleep request must not use the guest stack")
        }
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for ClockReader {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            match message.2 {
                GlobalRequest::GlobalTimeLowerBound => {
                    (None, GlobalResponse::GlobalTimeLowerBound(now()))
                }
                other => panic!("building a sleep request sent {other:?}"),
            }
        }
        fn config(&self) -> &Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for ClockReader {
        type Memory = LocalMemory;
        type Stack = NoStack;

        fn tid(&self) -> Tid {
            Tid::from_raw(THREAD.as_raw())
        }
        fn pid(&self) -> Tid {
            self.tid()
        }
        fn ppid(&self) -> Option<Tid> {
            None
        }
        fn memory(&self) -> Self::Memory {
            panic!("building a sleep request must not read guest memory")
        }
        fn thread_state(&self) -> &ThreadState<crate::SeededMode> {
            &self.thread
        }
        fn thread_state_mut(&mut self) -> &mut ThreadState<crate::SeededMode> {
            &mut self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            panic!("building a sleep request must not read registers")
        }
        async fn stack(&mut self) -> Self::Stack {
            panic!("building a sleep request must not use the guest stack")
        }
        async fn daemonize(&mut self) {
            panic!("building a sleep request must not daemonize")
        }
        async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
            panic!(
                "building a sleep request must not inject {:?}",
                call.number()
            )
        }
        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("building a sleep request must not retire the guest")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("building a sleep request must not set a timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("building a sleep request must not set a timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("building a sleep request must not read the clock")
        }
    }

    /// `sleep_request`, which `nanosleep` and `clock_nanosleep` without
    /// `TIMER_ABSTIME` build their request with, marks a sleep of zero length
    /// (`usleep(0)` is `nanosleep` of zero) and no other: a yield idiom the
    /// scheduler must not take for a due sleep at its deadline
    /// (`ends_a_due_sleep`), so its turn counts toward a chaos slice. A sleep
    /// of 1 ns or 100 us is not marked and is a due sleep once its deadline has
    /// come, and so is an absolute sleep whose deadline is already now
    /// (`sleep_request_abs`).
    #[tokio::test]
    async fn only_a_relative_sleep_of_zero_is_a_zero_length_sleep() {
        for (length, zero_length) in [
            (Duration::ZERO, true),
            (Duration::from_nanos(1), false),
            (Duration::from_micros(100), false),
        ] {
            let mut guest = ClockReader::new();
            let request = <Detcore>::sleep_request(&mut guest, length).await;
            let deadline = now() + length;
            assert_eq!(request.zero_length_sleep, zero_length, "{length:?}");
            assert_eq!(
                request.resources.keys().collect::<Vec<_>>(),
                [&ResourceID::SleepUntil(deadline)],
                "{length:?}"
            );
            assert_eq!(
                ends_a_due_sleep(&request, deadline),
                !zero_length,
                "{length:?}: a due sleep at its deadline"
            );
        }
        let mut guest = ClockReader::new();
        let request = <Detcore>::sleep_request_abs(&mut guest, now()).await;
        assert!(!request.zero_length_sleep, "an absolute sleep");
        assert!(
            ends_a_due_sleep(&request, now()),
            "an absolute sleep at its deadline"
        );
    }
}
