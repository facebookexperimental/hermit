/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Miscellaneous virtualized syscalls.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use reverie::BackendCapabilities;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::AddrMut;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::ArchPrctlCmd;
use reverie::syscalls::Errno;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Sysno;

use crate::detlog;
use crate::fd::RandomDeviceStream;
use crate::random::RANDOM_FILL_CHUNK_BYTES;
#[cfg(test)]
use crate::random::getrandom_request_len;
use crate::random::splitmix64;
#[cfg(test)]
use crate::random::validate_getrandom_flags;
use crate::random::write_random_chunk;
use crate::record_or_replay::RecordOrReplay;
use crate::scheduler::HostTimedSignalScope;
use crate::tool_global::SigalrmControl;
use crate::tool_global::child_subreaper;
use crate::tool_global::create_session;
use crate::tool_global::record_host_timed_signals;
use crate::tool_global::refuse_sigalrm;
use crate::tool_global::registered_process_of;
use crate::tool_global::set_child_subreaper;
use crate::tool_global::set_process_group;
use crate::tool_local::Detcore;
use crate::types::DetPid;

#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_SUPP: libc::c_int = 0x1021;
#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_PERM: libc::c_int = 0x1022;
#[cfg(target_arch = "x86_64")]
const ARCH_REQ_XCOMP_PERM: libc::c_int = 0x1023;
#[cfg(target_arch = "x86_64")]
const ARCH_GET_XCOMP_GUEST_PERM: libc::c_int = 0x1024;
#[cfg(target_arch = "x86_64")]
const ARCH_REQ_XCOMP_GUEST_PERM: libc::c_int = 0x1025;

#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_ENABLE: libc::c_int = 0x5001;
#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_DISABLE: libc::c_int = 0x5002;
#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_LOCK: libc::c_int = 0x5003;
#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_UNLOCK: libc::c_int = 0x5004;
#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_STATUS: libc::c_int = 0x5005;
#[cfg(target_arch = "x86_64")]
const ARCH_SHSTK_VALID_MASK: usize = 0b11;

/// Whether Detcore sends parent-death signals itself
/// (https://github.com/rrnewton/hermit/issues/4440): only where a thread's
/// exit reaches the scheduler in order (sequentialized threads), and the
/// guest's tasks are host tasks it can signal (ptrace) or the backend
/// publishes signals Detcore decides (a nonempty
/// `publishable_parent_death_signals`, KVM's process signal control).
fn delivers_parent_death_signal(config: &crate::config::Config) -> bool {
    config.sequentialize_threads
        && (config.backend.host_task_reads_reach_guest_threads
            || config.backend.publishable_parent_death_signals != 0)
}

/// Whether Detcore holds parent-death signals itself, arming the kernel with
/// 0 and answering `PR_GET_PDEATHSIG` from its own record: wherever it sends
/// them ([`delivers_parent_death_signal`]), and on an in-guest run's default
/// route (`Config::in_guest_refuses_host_timed_producers`), where it cannot
/// send them yet and refuses the run when one would fire
/// (`Scheduler::deliver_parent_death_signals`; D28a of A5 step 3c,
/// https://github.com/rrnewton/hermit/issues/4485).
fn holds_parent_death_signal(config: &crate::config::Config) -> bool {
    delivers_parent_death_signal(config) || config.in_guest_refuses_host_timed_producers
}

/// Where `prctl(PR_SET_PDEATHSIG, signal)` goes ([`parent_death_signal_route`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParentDeathSignalRoute {
    /// Detcore keeps the value (0 disarms) and arms the kernel with 0.
    Hold,
    /// The kernel takes the call, as on Linux.
    Kernel,
    /// EPERM and a WARN: a signal Detcore cannot hold, which the kernel would
    /// send at a host-timed moment.
    Refuse,
}

/// Where `prctl(PR_SET_PDEATHSIG, signal)` goes, where Detcore holds
/// parent-death signals (`holds`) and refuses the ones it cannot hold
/// (`refuses_unheld`, an in-guest run's default route), on a backend that
/// publishes the signals in `published` for it (its declared set, empty
/// where it publishes none). Detcore holds 0 and every
/// signal it sends itself ([`detcore_sends_parent_death_signal`]). Elsewhere
/// SIGKILL keeps the kernel's path: it cannot be blocked or left pending, so
/// the in-guest runtime's mask does not make it host-timed in the way the
/// refusal is about (design section 16.32). Any other signal (SIGSTOP,
/// SIGALRM, a realtime signal) is refused where unheld signals are; a value
/// above 64 always goes to the kernel, which refuses it with EINVAL. On a
/// publishing backend the signals outside its declared set take the
/// backend's path, where the backend declines them (KVM with a typed refusal
/// that ends a fail-closed run by name, `ParentDeathSignal`).
fn parent_death_signal_route(
    signal: libc::c_ulong,
    holds: bool,
    refuses_unheld: bool,
    published: u64,
) -> ParentDeathSignalRoute {
    if holds && (signal == 0 || detcore_sends_parent_death_signal(signal, published)) {
        ParentDeathSignalRoute::Hold
    } else if refuses_unheld
        && (1..=64).contains(&signal)
        && signal != libc::SIGKILL as libc::c_ulong
    {
        ParentDeathSignalRoute::Refuse
    } else {
        ParentDeathSignalRoute::Kernel
    }
}

/// Whether parent-death signal `signal` is one Detcore sends itself.
///
/// Where the backend publishes none (`published` empty, so the guest's tasks
/// are host tasks Detcore signals itself): a standard
/// signal (1 to 31) other than SIGKILL and SIGSTOP, which the kernel keeps
/// acting on as before (a SIGKILL'd child is never counted as stuck,
/// `Scheduler::child_is_stuck`), and SIGALRM, whose scheduler sends go to the
/// process's alarm ledger.
///
/// Where the backend publishes them (`published`, the set it declares in
/// `BackendCapabilities::publishable_parent_death_signals`, bit `n - 1` for
/// signal `n`): the standard signals in that set. Each other signal takes the
/// backend's path, which refuses it by name. The backend decides what it can
/// publish. Detcore's own delivery carries standard signals only: each
/// pending send is one `Signal` (`PendingParentDeathSignal`), and the
/// parked-wait selection asks the backend about signals 1 to 31
/// (`Scheduler::select_parked_alarm`). So a real-time signal a backend
/// declares is not held, which would leave it registered but never sent: it
/// takes the backend's path and its refusal. KVM declares every standard signal except the stop
/// signals and SIGCHLD: SIGKILL is in it (KVM queues it like any other, and
/// it ends the process at its next delivery boundary), and so is SIGALRM
/// (the publication puts it in the process's shared queue beside a
/// controlled `ITIMER_REAL`'s copy, as Linux does); the stop signals are not
/// (KVM has no stopped state), nor SIGCHLD (KVM's queues carry it only for a
/// child's exit), nor the realtime signals (its process queue holds one
/// event per standard signal and none of a realtime one).
fn detcore_sends_parent_death_signal(signal: libc::c_ulong, published: u64) -> bool {
    if published != 0 {
        return (1..=31).contains(&signal) && published & (1_u64 << (signal - 1)) != 0;
    }
    (1..=31).contains(&signal)
        && ![libc::SIGKILL, libc::SIGSTOP, libc::SIGALRM].contains(&(signal as libc::c_int))
}

fn is_supported_prctl_option(option: libc::c_int) -> bool {
    matches!(
        option,
        libc::PR_SET_NAME
            | libc::PR_GET_NAME
            | libc::PR_SET_THP_DISABLE
            | libc::PR_GET_THP_DISABLE
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#919)
            //
            // Dumpability is per-process state initialized deterministically by
            // ordinary exec and subsequently controlled only by the guest. Keep
            // Linux's 0/1 validation and state transitions rather than refusing
            // applications that explicitly disable or restore core-dump access.
            | libc::PR_SET_DUMPABLE
            | libc::PR_GET_DUMPABLE
            // PR_SET_TIMERSLACK and PR_GET_TIMERSLACK are deliberately absent:
            // `handle_prctl` emulates them against per-thread Detcore state.
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#802)
            //
            // PR_{SET,GET}_KEEPCAPS only read/toggle the calling thread's
            // "keep capabilities across a UID change" flag. The result is a pure
            // function of the guest's own prior prctl calls (0/1), never host
            // state, so passthrough is deterministic and bitwise-identical across
            // runs. Supporting it lets `setpriv` (and the `date`/privilege-drop
            // wrappers that call it) run under --strict instead of aborting with
            // "keep process capabilities failed: Function not implemented".
            | libc::PR_SET_KEEPCAPS
            | libc::PR_GET_KEEPCAPS
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(#824)
            //
            // PR_{SET,GET}_PDEATHSIG only read/toggle the calling thread's
            // parent-death-signal attribute. PR_SET_PDEATHSIG validates its
            // signal argument (a valid signal or 0 succeeds, anything else
            // faults EINVAL) and PR_GET_PDEATHSIG reports the value the guest
            // previously set. The result is a pure function of the guest's own
            // prior prctl calls and its argument, never host state, so
            // passthrough is deterministic and bitwise-identical across runs.
            // The registered signal fires when the parent thread exits, and the
            // kernel posts it at a moment set by host timing, so `handle_prctl`
            // first records a nonzero PR_SET_PDEATHSIG signal as host-timed for
            // the caller's process: no gated wait of that process ends for it
            // (https://github.com/rrnewton/hermit/issues/3146). Supporting it lets
            // `setpriv --pdeathsig` run under --strict instead of aborting with
            // "set parent death signal failed: Function not implemented".
            | libc::PR_SET_PDEATHSIG
            | libc::PR_GET_PDEATHSIG
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-1125): Review KVM capability-control prctl forwarding.
            //
            // PR_CAPBSET_DROP and PR_CAP_AMBIENT change and read the calling
            // thread's capability bounding and ambient sets. They reach the
            // kernel on every backend (the host's, or KVM's provider), as
            // PR_CAPBSET_READ and capget already do, so each backend answers as
            // native Linux does for the same credentials: a drop or a raise
            // the caller is not entitled to fails with EPERM, an unknown
            // capability with EINVAL. The result is a function of the
            // container's initial credentials and the guest's own earlier
            // calls. They used to reach the kernel on KVM only, and fail with
            // ENOSYS everywhere else.
            | libc::PR_CAPBSET_DROP
            | libc::PR_CAP_AMBIENT
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-4763)
            //
            // PR_SET_PTRACER names which process may ptrace the caller's
            // process under the Yama LSM's ptrace scope 1, or any process
            // (PR_SET_PTRACER_ANY), or none (0). It changes only that
            // per-process exception, and the answer is a function of the
            // argument and the host kernel: 0 with Yama, EINVAL for a pid
            // that names no process, and EINVAL without Yama, where the option
            // reaches prctl's default case. Android's crash handler (bionic's
            // debuggerd) calls it with PR_SET_PTRACER_ANY on every fatal
            // signal and treats EINVAL as "no Yama", but any other error as
            // fatal: with ENOSYS from here, every crashing guest on Android
            // exited 1 from inside its own signal handler instead of dying of
            // the signal.
            | libc::PR_SET_PTRACER
    )
}

/// Whether Detcore can admit `PR_SET_CHILD_SUBREAPER`: threads are
/// sequentialized, so every exit reaches the scheduler through
/// `deregister_thread` and re-parents there (`Scheduler::reparent_orphans`);
/// without that, Detcore's record never learns the orphan moved while it still
/// decides ECHILD. And on `backend`, its own record of children decides waits
/// (`tracks_process_children`), and a process's exit reaches Detcore only
/// after its children have their new parent (neither asynchronous nor
/// separately reported physical exits), so the record agrees with whoever
/// performs the waits: the kernel, whose `exit_notify` re-parented them
/// (`!emulates_child_waits`), or a backend that emulates the waits and
/// places each orphan where Detcore names (`places_orphans`), in the same
/// critical section of the exit. Today that is ptrace, e9patch preprocessing
/// run under ptrace, and KVM, in a sequentialized run.
fn models_child_subreapers(sequentialize_threads: bool, backend: &BackendCapabilities) -> bool {
    sequentialize_threads
        && backend.tracks_process_children
        && (!backend.emulates_child_waits || backend.places_orphans)
        && !backend.process_exits_complete_asynchronously
        && !backend.reports_physical_process_exits
}

/// The name `PR_SET_NAME` stores from the caller's string at `address`
/// (`strncpy_from_user(comm, arg2, sizeof(me->comm) - 1)`): its bytes through
/// the first NUL, at most 15. The bytes are read with the vectored,
/// protection-respecting copy (`files::read_guest_prefix`, never
/// `PTRACE_PEEKDATA`, which reads whole words and could fault on the page
/// after a string that ends before it), so a string that ends just before an
/// unreadable page is read whole, as the kernel reads it. `None` where a byte
/// before the string's end or its 15th byte cannot be read.
fn prctl_task_name<M: reverie::syscalls::MemoryAccess>(
    memory: &M,
    address: libc::c_ulong,
) -> Option<crate::procfs::task_stat::TaskComm> {
    let mut bytes = [0_u8; crate::procfs::task_stat::TASK_COMM_LEN - 1];
    let address = AddrMut::<u8>::from_raw(usize::try_from(address).ok()?)?;
    let read = crate::syscalls::files::read_guest_prefix(memory, address, &mut bytes).ok()?;
    let readable = &bytes[..read];
    if read < bytes.len() && !readable.contains(&0) {
        return None;
    }
    Some(crate::procfs::task_stat::TaskComm::new(readable))
}

/// Is `which` one of the Linux `PRIO_*` target selectors for get/setpriority?
fn is_valid_prio_which(which: i32) -> bool {
    which == libc::PRIO_PROCESS as i32
        || which == libc::PRIO_PGRP as i32
        || which == libc::PRIO_USER as i32
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#806)
/// Deterministic raw `getpriority(2)` result under Hermit's inert-nice model.
///
/// Returns `20 - nice` (nice 0 -> 20) for any valid target regardless of `who`,
/// because nice is inert under the virtualized scheduler and `getpriority` never
/// checks permissions; an unknown `which` faults with `EINVAL`, matching Linux.
fn getpriority_result(which: i32) -> Result<i64, Errno> {
    if is_valid_prio_which(which) {
        Ok(20)
    } else {
        Err(Errno::EINVAL)
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#806)
/// Deterministic raw `setpriority(2)` result: accept any priority change for a
/// valid target as an inert no-op (returns 0), `EINVAL` for an unknown `which`.
fn setpriority_result(which: i32) -> Result<i64, Errno> {
    if is_valid_prio_which(which) {
        Ok(0)
    } else {
        Err(Errno::EINVAL)
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-857): Deterministic empty kernel-log action policy.
fn deterministic_syslog_result(action: i32, len: usize) -> Result<i64, Errno> {
    const SYSLOG_ACTION_CONSOLE_LEVEL: i32 = 8;

    match action {
        0..=7 | 9..=10 => Ok(0),
        SYSLOG_ACTION_CONSOLE_LEVEL if (1..=8).contains(&len) => Ok(0),
        _ => Err(Errno::EINVAL),
    }
}

fn from_str(s: &str) -> [libc::c_char; 65] {
    uts_field(s.as_bytes())
}

/// A `struct utsname` field holding `bytes`, at most 64 of them, then NULs,
/// as the kernel copies a name into a zeroed field (`sethostname`'s
/// `memset`).
fn uts_field(bytes: &[u8]) -> [libc::c_char; 65] {
    let mut ret: [libc::c_char; 65] = [0; 65];
    for (i, ch) in bytes.iter().take(64).enumerate() {
        ret[i] = *ch as libc::c_char;
    }
    ret
}

const RANDOM_DEVICE_BYTE_STRIDE: u8 = 73;
const RANDOM_DEVICE_FIRST_BYTE: u8 = 41;

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-1096): Review the backend-independent random-device stream.
fn canonical_random_device_byte(seed: u64, index: u64) -> u8 {
    let seed_byte = seed.rotate_right(((index % 8) * 8) as u32) as u8;
    (index as u8)
        .wrapping_mul(RANDOM_DEVICE_BYTE_STRIDE)
        .wrapping_add(RANDOM_DEVICE_FIRST_BYTE)
        ^ seed_byte
}

/// The seed of `stream`'s bytes in a run seeded `run_seed`. Distinct streams
/// of a run, like distinct run seeds, almost surely get distinct seeds, so two
/// open files of a random device read different bytes
/// (`crate::fd::RandomDeviceStream`).
fn random_device_stream_seed(run_seed: u64, stream: RandomDeviceStream) -> u64 {
    [stream.creator.as_raw() as u32 as u64, stream.sequence]
        .into_iter()
        .fold(run_seed, |seed, word| splitmix64(seed ^ splitmix64(word)))
}

/// Scatter one stream through an already-imported array. Scratch space is
/// independent of request size; only EFAULT becomes a successful copied prefix.
fn fill_canonical_random_iovecs(
    memory: &mut impl MemoryAccess,
    iovecs: &[crate::iovecs::ImportedIovec],
    seed: u64,
    stream_offset: u64,
    hasher: &mut DefaultHasher,
) -> Result<usize, Error> {
    let mut local_words = [0_u64; RANDOM_FILL_CHUNK_BYTES / std::mem::size_of::<u64>()];
    let mut written = 0_usize;
    for iov in iovecs {
        let mut segment_written = 0;
        while segment_written < iov.len {
            let remote_chunk = match iov
                .base
                .checked_add(segment_written)
                .and_then(AddrMut::<u8>::from_raw)
            {
                Some(address) => address,
                None if written == 0 => return Err(Errno::EFAULT.into()),
                None => return Ok(written),
            };
            let chunk_len = (iov.len - segment_written).min(RANDOM_FILL_CHUNK_BYTES);
            let local_buf = unsafe {
                std::slice::from_raw_parts_mut(local_words.as_mut_ptr().cast::<u8>(), chunk_len)
            };
            for (index, byte) in local_buf.iter_mut().enumerate() {
                *byte = canonical_random_device_byte(
                    seed,
                    stream_offset
                        .saturating_add(written as u64)
                        .saturating_add(index as u64),
                );
            }
            let n = match write_random_chunk(memory, remote_chunk, local_buf) {
                Ok(n) => n,
                Err(Errno::EFAULT) if written > 0 => return Ok(written),
                Err(error) => return Err(crate::random::copy_error(error)),
            };
            if n == 0 && written == 0 {
                return Err(Errno::EFAULT.into());
            }
            if cfg!(debug_assertions) {
                Hash::hash_slice(&local_buf[..n], hasher);
            }
            written += n;
            segment_written += n;
            if n < chunk_len {
                return Ok(written);
            }
        }
    }
    Ok(written)
}

impl<T: RecordOrReplay> Detcore<T> {
    /// The calling thread's user namespace, as Linux's credential setters
    /// read it (`crate::setter_ids::SetterNamespace`): its own `uid_map` and
    /// `gid_map`, in its procfs directory where the tool can name guest
    /// threads (`syscalls::namespace::guest_task_objects_procfs`). A backend
    /// where it cannot (KVM) has no user namespace a guest made, its Linux
    /// provider refusing `CLONE_NEWUSER`, so there the guest is in the
    /// tool's namespace, whose own files are read. `Err` names what could not
    /// be read.
    pub(crate) fn setter_namespace<G: Guest<Self>>(
        &self,
        guest: &G,
    ) -> Result<crate::setter_ids::SetterNamespace, String> {
        let directory = match super::namespace::guest_task_objects_procfs(
            &self.cfg.backend,
            guest.tid().as_raw(),
        ) {
            Some(directory) => directory,
            None if guest.thread_state().in_guest_user_namespace => {
                return Err(
                    "the thread is in a user namespace a guest made, and guest threads \
                            are not host tasks whose files the tool can read on this backend"
                        .to_owned(),
                );
            }
            None => std::path::PathBuf::from("/proc/self"),
        };
        let read = |name: &str| {
            let path = directory.join(name);
            crate::host_fs::read(&path)
                .map_err(|error| format!("reading {}: {error}", path.display()))
        };
        let map = |name: &str| {
            crate::file_owner::IdMap::parse(&read(name)?)
                .map_err(|error| format!("{}: {}", directory.join(name).display(), error.0))
        };
        Ok(crate::setter_ids::SetterNamespace {
            uid: map("uid_map")?,
            gid: map("gid_map")?,
        })
    }

    /// Linux's answer to the guest's credential setter `call` as far as its id
    /// checks decide it (`crate::setter_ids::setter_precheck`), from the caller's
    /// user namespace (`Self::setter_namespace`). `Err` where the namespace
    /// cannot be read, which refuses the call by name: the run stops under
    /// the default fail-closed policy, and with
    /// `--allow-unsupported-syscalls` the guest receives `EPERM`.
    pub(crate) async fn credential_setter_precheck<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &syscalls::Syscall,
    ) -> Result<crate::setter_ids::SetterPrecheck, Error> {
        let (sysno, args) = syscalls::SyscallInfo::into_parts(*call);
        let args = crate::raw_syscall_args(args);
        let namespace = match self.setter_namespace(guest) {
            Ok(namespace) => namespace,
            Err(reason) => {
                let reason = format!(
                    "the caller's user namespace, whose id maps decide whether Linux refuses \
                     the ids a credential setter names, cannot be read: {reason} (named \
                     refusal; with --allow-unsupported-syscalls the guest receives EPERM)"
                );
                super::helpers::report_refusal_reason(
                    self.cfg.panic_on_unsupported_syscalls,
                    &format!("[dtid {}] {sysno}: {reason}", guest.thread_state().dettid),
                );
                return Err(
                    match self
                        .refuse_unserviceable_operation_because(guest, sysno, Errno::EPERM, &reason)
                        .await
                    {
                        Ok(_) => Error::Errno(Errno::EPERM),
                        Err(error) => error,
                    },
                );
            }
        };
        // setgroups' list, read element by element as far as Linux reads it.
        let memory = guest.memory();
        let list = args[1] as usize;
        let precheck = crate::setter_ids::setter_precheck(sysno, args, &namespace, |index| {
            let at = list.checked_add(usize::try_from(index).ok()?.checked_mul(4)?)?;
            reverie::syscalls::Addr::<u32>::from_raw(at).and_then(|at| memory.read_value(at).ok())
        });
        Ok(precheck)
    }

    /// The host xstate facts of an x86-64-v3 run, or `None` under v2.
    #[cfg(target_arch = "x86_64")]
    fn v3_host_xstate(&self) -> Option<&detcore_model::cpu_profile::HostXstate> {
        (self.cfg.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V3)
            .then_some(self.cfg.cpu_profile_host.as_ref())
            .flatten()
    }

    #[cfg(target_arch = "x86_64")]
    fn write_arch_prctl_u64<G: Guest<Self>>(
        &self,
        guest: &mut G,
        raw_addr: usize,
        value: u64,
    ) -> Result<i64, Error> {
        let addr = AddrMut::<u64>::from_raw(raw_addr).ok_or(Errno::EFAULT)?;
        guest.memory().write_value(addr, &value)?;
        Ok(0)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#539): Confirm the virtual arch_prctl control policy.
    /// Preserve thread-local bases while hiding host CPU feature controls.
    #[cfg(target_arch = "x86_64")]
    pub async fn handle_arch_prctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::ArchPrctl,
    ) -> Result<i64, Error> {
        let cpuid_uses_faulting = self.cfg.virtualize_cpuid && guest.has_cpuid_interception();
        match call.cmd() {
            ArchPrctlCmd::ARCH_SET_FS(_)
            | ArchPrctlCmd::ARCH_SET_GS(_)
            | ArchPrctlCmd::ARCH_GET_FS(_)
            | ArchPrctlCmd::ARCH_GET_GS(_) => Ok(guest.inject(call).await?),

            // When Reverie successfully disables native CPUID, Detcore answers its fault from a
            // fixed table. Preserve that backend state and reject attempts to re-enable CPUID.
            ArchPrctlCmd::ARCH_GET_CPUID(_) if cpuid_uses_faulting => Ok(0),
            ArchPrctlCmd::ARCH_SET_CPUID(value) if cpuid_uses_faulting => {
                if value == 0 {
                    Ok(0)
                } else {
                    Err(Errno::EPERM.into())
                }
            }
            // Reverie cannot faithfully deliver a CPUID fault requested by the tracee. In
            // explicit host-CPUID mode, expose a fixed enabled control state and reject disable.
            ArchPrctlCmd::ARCH_GET_CPUID(_) if !self.cfg.virtualize_cpuid => Ok(1),
            ArchPrctlCmd::ARCH_SET_CPUID(value) if !self.cfg.virtualize_cpuid => {
                if value == 0 {
                    Err(Errno::EPERM.into())
                } else {
                    Ok(0)
                }
            }

            // Ptrace hosts without CPUID-faulting support retain the kernel's honest state.
            ArchPrctlCmd::ARCH_GET_CPUID(_) | ArchPrctlCmd::ARCH_SET_CPUID(_) => {
                Ok(guest.inject(call).await?)
            }

            // The host profile exposes the native XSAVE layout, including
            // dynamic components, so Linux must answer its permission queries
            // and apply requests to the guest task itself. Preserve its masks,
            // pointer checks and errno rather than the fixed-profile policy:
            // Linux v7.1.3, fpu_xstate_prctl, arch/x86/kernel/fpu/xstate.c:1840.
            // https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/arch/x86/kernel/fpu/xstate.c?h=v7.1.3#n1840
            ArchPrctlCmd::Other(
                ARCH_GET_XCOMP_SUPP
                | ARCH_GET_XCOMP_PERM
                | ARCH_GET_XCOMP_GUEST_PERM
                | ARCH_REQ_XCOMP_PERM
                | ARCH_REQ_XCOMP_GUEST_PERM,
                _,
            ) if self.cfg.cpu_profile == detcore_model::cpu_profile::CpuProfile::HostNoRdrand => {
                Ok(guest.inject(call).await?)
            }

            // Under x86-64-v3 the guest's XGETBV and XSAVE run on the host, so
            // the xstate queries answer with the host's masks, captured at
            // startup on a host without dynamic features and bound in the
            // recording; the requests answer as Linux does on such a host:
            // EOPNOTSUPP below XFEATURE_MAX and EINVAL from it up
            // (https://github.com/rrnewton/hermit/issues/4243).
            ArchPrctlCmd::Other(
                cmd @ (ARCH_GET_XCOMP_SUPP | ARCH_GET_XCOMP_PERM | ARCH_GET_XCOMP_GUEST_PERM),
                addr,
            ) if let Some(host) = self.v3_host_xstate() => {
                let mask = match cmd {
                    ARCH_GET_XCOMP_SUPP => host.xcomp_supp,
                    ARCH_GET_XCOMP_PERM => host.xcomp_perm,
                    _ => host.xcomp_guest_perm,
                };
                self.write_arch_prctl_u64(guest, addr, mask)
            }
            ArchPrctlCmd::Other(ARCH_REQ_XCOMP_PERM | ARCH_REQ_XCOMP_GUEST_PERM, index)
                if let Some(host) = self.v3_host_xstate() =>
            {
                if index >= host.xfeature_max as usize {
                    Err(Errno::EINVAL.into())
                } else {
                    Err(Errno::EOPNOTSUPP.into())
                }
            }
            // Expose a conservative virtual CPU with no optional extended-state permissions.
            ArchPrctlCmd::Other(
                ARCH_GET_XCOMP_SUPP | ARCH_GET_XCOMP_PERM | ARCH_GET_XCOMP_GUEST_PERM,
                addr,
            ) => self.write_arch_prctl_u64(guest, addr, 0),
            ArchPrctlCmd::Other(ARCH_REQ_XCOMP_PERM | ARCH_REQ_XCOMP_GUEST_PERM, _) => {
                Err(Errno::EINVAL.into())
            }

            // Keep shadow stacks disabled in the virtual policy. Disabling an already-disabled
            // feature is idempotent; enable/lock/unlock requests cannot be honored.
            ArchPrctlCmd::Other(ARCH_SHSTK_STATUS, addr) => {
                self.write_arch_prctl_u64(guest, addr, 0)
            }
            ArchPrctlCmd::Other(ARCH_SHSTK_DISABLE, features)
                if features != 0 && features & !ARCH_SHSTK_VALID_MASK == 0 =>
            {
                Ok(0)
            }
            ArchPrctlCmd::Other(ARCH_SHSTK_DISABLE, _)
            | ArchPrctlCmd::Other(ARCH_SHSTK_ENABLE | ARCH_SHSTK_LOCK | ARCH_SHSTK_UNLOCK, _) => {
                Err(Errno::EINVAL.into())
            }

            ArchPrctlCmd::Other(_, _) => Err(Errno::EINVAL.into()),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#663)
    /// Preserve deterministic Ruby thread controls, report the container's fixed
    /// capability bounding set, and reject options that expose unmodeled process
    /// or host state.
    pub async fn handle_prctl<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Prctl,
    ) -> Result<i64, Error> {
        match call.option() {
            // The capability bounding set is fixed by the container launch policy.
            libc::PR_CAPBSET_READ => Ok(self.record_or_replay(guest, call).await?),
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-2150): Timer slack is shared with the
            // virtual `/proc/<tid>/timerslack_ns` channel.  Never pass either
            // setter through to the physical tracee: a large physical slack
            // changes wake timing on Detcore's remaining host-timed waits.
            libc::PR_SET_TIMERSLACK => {
                let requested = call.arg2();
                let state = guest.thread_state_mut();
                // Linux treats zero as reset-to-default. Hermit virtualizes the
                // Linux scheduling policy as SCHED_OTHER, so the kernel's
                // RT/DL no-op branch is unreachable in the guest model.
                state.timer_slack_ns = if requested == 0 {
                    state.default_timer_slack_ns
                } else {
                    requested
                };
                Ok(0)
            }
            libc::PR_GET_TIMERSLACK => Ok(guest.thread_state().timer_slack_ns as i64),
            // The kernel sends a parent-death signal process-directed
            // (`group_send_sig_info` with `PIDTYPE_TGID`) when the parent thread
            // exits, at a moment set by host timing. Record it in this turn,
            // before the call reaches the kernel, for every thread of the
            // caller's process, and never forget it: a later disarm or `exec`
            // does not remove it (`Scheduler::record_host_timed_signals`). Linux
            // accepts 0 (disarm) and 1 to 64; anything else fails with EINVAL in
            // the kernel and arms nothing.
            // A parent-death signal Detcore sends itself is held by Detcore,
            // not the kernel (armed with 0); any other comes from the kernel.
            libc::PR_GET_PDEATHSIG if holds_parent_death_signal(guest.config()) => {
                let held = crate::tool_global::parent_death_signal(guest, None).await;
                if held == 0 {
                    return self.passthrough(guest, call.into()).await;
                }
                let target =
                    AddrMut::<libc::c_int>::from_raw(call.arg2() as usize).ok_or(Errno::EFAULT)?;
                guest
                    .memory()
                    .write_value(target, &held)
                    .map_err(|_| Errno::EFAULT)?;
                Ok(0)
            }
            libc::PR_SET_PDEATHSIG => {
                let signal = call.arg2();
                // A reserved in-guest signal as the parent-death signal; 0
                // disarms and is never reserved, nor is a value the kernel
                // refuses with EINVAL (above 64).
                Self::refuse_reserved_signal_arming(
                    guest,
                    crate::refused_signal_controls::ReservedArming::PrctlPdeathsig,
                    i64::try_from(signal).unwrap_or(-1),
                )?;
                if signal == libc::SIGALRM as libc::c_ulong {
                    refuse_sigalrm(guest, SigalrmControl::ArmProducer).await?;
                }
                // A signal Detcore sends itself when the parent thread leaves
                // (`Scheduler::deliver_parent_death_signals`,
                // https://github.com/rrnewton/hermit/issues/4440), or, on an
                // in-guest run's default route, one it holds and refuses the
                // run over if it would fire (D28a): the kernel is armed with
                // 0, so it never posts a copy of its own at a host-timed
                // moment, and Detcore keeps the value. There, a signal Detcore
                // cannot hold is refused. Any other value takes the kernel's
                // path below, and disarms Detcore's only once the kernel has
                // accepted it (an invalid one, which the kernel refuses with
                // EINVAL, changes nothing).
                let held = holds_parent_death_signal(guest.config());
                let route = parent_death_signal_route(
                    signal,
                    held,
                    guest.config().in_guest_refuses_host_timed_producers,
                    guest.config().backend.publishable_parent_death_signals,
                );
                if route == ParentDeathSignalRoute::Refuse {
                    tracing::warn!(
                        "{}",
                        crate::host_timed_producers::parent_death_signal_refused_warning(
                            signal as i32,
                            guest.thread_state().dettid.as_raw(),
                        )
                    );
                    return Err(Errno::EPERM.into());
                }
                if route == ParentDeathSignalRoute::Hold {
                    // The call is Detcore's, not recorded: replay decides it
                    // the same way. The kernel may hold a value an earlier
                    // kernel-path call armed, which this one replaces, so it
                    // is disarmed (retried if interrupted). Detcore's record
                    // changes first: a parent that dies at a host-timed moment
                    // between the two then sends the new signal and the old
                    // (a death just before the call, on Linux, sends the old,
                    // which a fatal old one makes the outcome), never neither.
                    // A disarm that fails restores Detcore's previous value.
                    let previous = crate::tool_global::parent_death_signal(guest, None).await;
                    crate::tool_global::parent_death_signal(guest, Some(signal as i32)).await;
                    if let Err(errno) = guest
                        .inject_with_retry(syscalls::Syscall::from(call.with_arg2(0)))
                        .await
                    {
                        crate::tool_global::parent_death_signal(guest, Some(previous)).await;
                        return Err(errno.into());
                    }
                    return Ok(0);
                }
                if (1..=64).contains(&signal)
                    && guest.config().backend.host_timed_signals_are_physical
                {
                    record_host_timed_signals(
                        guest,
                        HostTimedSignalScope::Caller,
                        1_u64 << (signal - 1),
                    )
                    .await;
                }
                if signal == libc::SIGKILL as libc::c_ulong {
                    crate::reserved_input::expose_global(guest, "kernel-parent-death-sigkill")?;
                }
                // A backend that cannot arm a valid signal declines it with
                // the typed refusal `ParentDeathSignal` (KVM, for a stop
                // signal, SIGCHLD or a real-time signal, which it cannot
                // send). That ends a
                // fail-closed run by name, instead of handing the guest an
                // ENOSYS that Linux never gives for a signal from 1 to 64.
                let result = self.passthrough(guest, call.into()).await;
                let result = self
                    .report_backend_refusal(
                        guest,
                        Sysno::prctl,
                        reverie::UnsupportedOperation::ParentDeathSignal,
                        result,
                    )
                    .await?;
                if held {
                    crate::tool_global::parent_death_signal(guest, Some(0)).await;
                }
                Ok(result)
            }
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-4000)
            //
            // The subreaper flag is per-process state only the guest sets, so
            // the kernel call is deterministic. It is injected in replay too,
            // like setpgid, rather than replayed from the log: the kernel must
            // hold the flag for orphans to become this process's children, so
            // that the waits Detcore injects for them succeed. On success
            // Detcore mirrors it in its thread tree, in this turn, so that an
            // orphan re-parented to this process becomes its child for
            // Detcore's waits too (`Scheduler::reparent_orphans`). The process
            // is the one Detcore registered the calling thread in, resolved
            // before the call: a raw clone child with a non-SIGCHLD exit
            // signal is its own process there, although the backend reports
            // its creator's pid. A thread with no registered process is
            // refused before any effect. Linux treats any nonzero argument as
            // "on". PR_GET_CHILD_SUBREAPER reads the caller's own flag back
            // from the kernel.
            libc::PR_SET_CHILD_SUBREAPER
                if models_child_subreapers(
                    guest.config().sequentialize_threads,
                    &guest.config().backend,
                ) =>
            {
                let dettid = guest.thread_state().dettid;
                let Some(process) = registered_process_of(guest, dettid).await else {
                    return Err(Errno::ENOSYS.into());
                };
                // A backend that places orphans where Detcore names
                // (`places_orphans`, KVM) holds no flag of its own: Detcore's
                // record is the flag, and Linux's prctl answers 0 for any
                // argument (`kernel/sys.c`).
                let result = if guest.config().backend.places_orphans {
                    0
                } else {
                    guest.inject(call).await?
                };
                set_child_subreaper(guest, process, call.arg2() != 0).await;
                Ok(result)
            }
            libc::PR_GET_CHILD_SUBREAPER
                if models_child_subreapers(
                    guest.config().sequentialize_threads,
                    &guest.config().backend,
                ) =>
            {
                if !guest.config().backend.places_orphans {
                    return Ok(guest.inject(call).await?);
                }
                // Linux writes the caller's process flag as an int
                // (`put_user`), EFAULT where it cannot.
                let dettid = guest.thread_state().dettid;
                let Some(process) = registered_process_of(guest, dettid).await else {
                    return Err(Errno::ENOSYS.into());
                };
                let flag = i32::from(child_subreaper(guest, process).await);
                let target =
                    AddrMut::<libc::c_int>::from_raw(call.arg2() as usize).ok_or(Errno::EFAULT)?;
                guest
                    .memory()
                    .write_value(target, &flag)
                    .map_err(|_| Errno::EFAULT)?;
                Ok(0)
            }
            // PR_SET_NAME reaches the kernel, as before, and Detcore then
            // records the name the kernel took, which a rendered
            // `/proc/<pid>/stat` shows where the tool cannot read the kernel's
            // own (`procfs::task_stat`): the caller's string through its first
            // NUL, at most 15 bytes (`strncpy_from_user(comm, arg2,
            // sizeof(me->comm) - 1)`, kernel/sys.c:2514-2521 in 6.17), read
            // byte-exactly through the guest's own protections
            // (`prctl_task_name`). A string Detcore cannot read where the
            // kernel could keeps the previous record.
            libc::PR_SET_NAME => {
                let result = self.passthrough(guest, call.into()).await?;
                let dettid = guest.thread_state().dettid;
                match prctl_task_name(&guest.memory(), call.arg2()) {
                    Some(comm) => crate::tool_global::set_task_comm(guest, dettid, comm).await,
                    None => tracing::warn!(
                        "[detcore, dtid {dettid}] PR_SET_NAME succeeded but its name could not \
                         be read again; the previous recorded name stands"
                    ),
                }
                Ok(result)
            }
            // Detcore keeps the guest's seccomp filters and no_new_privs and
            // never passes a filter to the kernel (`guest_seccomp`).
            libc::PR_SET_SECCOMP
            | libc::PR_GET_SECCOMP
            | libc::PR_SET_NO_NEW_PRIVS
            | libc::PR_GET_NO_NEW_PRIVS => self.handle_prctl_seccomp(guest, call).await,
            option if is_supported_prctl_option(option) => {
                self.passthrough(guest, call.into()).await
            }
            _ => Err(Errno::ENOSYS.into()),
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#806)
    /// Report the deterministic default nice value for any scheduling target.
    ///
    /// Under Hermit the Linux nice value is inert: the scheduler is virtualized
    /// and guest threads are serialized onto one virtual CPU, so a process's,
    /// group's, or user's scheduling priority never affects guest-visible
    /// computation. Report the deterministic default nice (0) for every valid
    /// target regardless of `who` — real tools such as `renice -p <pid>` always
    /// pass an explicit pid, and the raw `getpriority(2)` never checks
    /// permissions on a read, so it must never return `EPERM`. An unknown
    /// `which` still faults with `EINVAL`, matching Linux.
    pub async fn handle_getpriority<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: syscalls::Getpriority,
    ) -> Result<i64, Error> {
        Ok(getpriority_result(call.which())?)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-857): Deterministic syslog(2) virtualization.
    /// Present an empty kernel ring buffer. Reads and size queries return zero,
    /// controls are inert, and invalid actions preserve Linux's EINVAL boundary.
    pub async fn handle_syslog<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: syscalls::Syslog,
    ) -> Result<i64, Error> {
        Ok(deterministic_syslog_result(call.priority(), call.len())?)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#806)
    /// Accept any priority change as a deterministic no-op.
    ///
    /// Nice values are inert under Hermit's virtualized, serialized scheduler,
    /// so accept the request without touching host scheduling. The guest runs as
    /// a single uid-0 container principal, so a real `setpriority(2)` from the
    /// caller would succeed anyway; never fabricate `EPERM` for tools such as
    /// `nice -n 5 <cmd>`, `renice -p <pid>`, or Python's `os.nice`. An unknown
    /// `which` still faults with `EINVAL`, matching Linux.
    pub async fn handle_setpriority<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: syscalls::Setpriority,
    ) -> Result<i64, Error> {
        Ok(setpriority_result(call.which())?)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#663)
    /// Reject cross-process memory advice without consulting host process state.
    pub fn handle_process_madvise(pidfd: usize, flags: usize) -> Result<i64, Error> {
        if flags != 0 {
            return Err(Errno::EINVAL.into());
        }

        // Linux interprets pidfd as an int. Preserve its deterministic invalid-fd
        // rejection, but never let a valid host pidfd alter another process's memory.
        if (pidfd as libc::c_int) < 0 {
            Err(Errno::EBADF.into())
        } else {
            Err(Errno::EPERM.into())
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-1096): Review the backend-independent random-device stream.
    /// Fill guest memory from `stream`, one of the canonical streams that every
    /// backend's `/dev/random` and `/dev/urandom` virtualization reads.
    pub(super) fn fill_random_device_bytes<G: Guest<Self>>(
        &self,
        guest: &mut G,
        stream: RandomDeviceStream,
        remote_buf: AddrMut<u8>,
        len: usize,
        stream_offset: u64,
    ) -> Result<usize, Error> {
        self.fill_random_device_iovecs(
            guest,
            stream,
            &[crate::iovecs::ImportedIovec {
                base: remote_buf.as_raw(),
                len,
            }],
            stream_offset,
        )
    }

    pub(super) fn fill_random_device_iovecs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        stream: RandomDeviceStream,
        iovecs: &[crate::iovecs::ImportedIovec],
        stream_offset: u64,
    ) -> Result<usize, Error> {
        let seed = random_device_stream_seed(guest.config().rng_seed(), stream);
        let mut hasher = DefaultHasher::new();
        let written = fill_canonical_random_iovecs(
            &mut guest.memory(),
            iovecs,
            seed,
            stream_offset,
            &mut hasher,
        )?;
        if cfg!(debug_assertions) {
            detlog!(
                "[dtid {}] USER RAND [/dev/[u]random] Filled guest memory with {} canonical random bytes of {:?} at offset {}, hash of bytes: {}",
                guest.thread_state().dettid,
                written,
                stream,
                stream_offset,
                hasher.finish()
            );
        }
        Ok(written)
    }

    /// uname syscall
    pub async fn handle_uname<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Uname,
    ) -> Result<i64, Error> {
        let ret = self.record_or_replay(guest, call).await?;
        if let Some(buf) = call.buf() {
            let mut un = guest.memory().read_value(buf)?;
            let kernel = crate::machine::MachineDescription::of(guest.config()).kernel;

            // The node and domain names of the caller's UTS namespace, which
            // Detcore keeps on every backend (`syscalls::unshare_namespaces`):
            // the container's until a guest sets them, with or without a
            // kernel UTS namespace beneath.
            let (hostname, domainname) = self.own_uts_names(guest).await;
            un.nodename = uts_field(&hostname);
            un.domainname = uts_field(&domainname);

            // The kernel procfs describes too (`procfs::fixed`).
            un.sysname = from_str(&kernel.sysname);
            un.release = from_str(&kernel.release);
            un.version = from_str(&kernel.version());
            guest.memory().write_value(buf, &un)?;
        }

        Ok(ret)
    }

    /// Fill `getrandom(2)` requests from the current thread's seeded deterministic PRNG.
    /// Supported blocking/source-selection flags share that always-ready stream; invalid Linux
    /// flag combinations are rejected before guest memory is touched.
    pub async fn handle_getrandom<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getrandom,
    ) -> Result<i64, Error> {
        let memory = guest.memory();
        let dettid = guest.thread_state().dettid;
        crate::random::getrandom(guest.thread_state_mut().thread_prng(), memory, dettid, call)
    }

    /// setsid system call, answered as Linux answers it from Detcore's model
    /// of the guest's sessions and process groups (`ThreadTree`), the same on
    /// every backend (slice B3a-4c of
    /// <https://github.com/rrnewton/hermit/issues/4266>). The call then goes to
    /// the backend too, so that a kernel that keeps process groups (ptrace's)
    /// stays in step; a backend that keeps none answers ENOSYS (KVM's
    /// executor), and the model is the guest's answer. Any other disagreement
    /// is refused by name, never answered with the backend's errno. A caller
    /// in a nested PID namespace, whose ids are not the model's, is answered
    /// by a kernel that keeps process groups and mirrored, and by the model,
    /// in its namespace's numbers, where the backend keeps none
    /// ([`Self::nested_group_change_refused`]).
    // TODO-HUMAN-REVIEW(PR-b3a4c): Review setsid from the model.
    pub async fn handle_setsid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Setsid,
    ) -> Result<i64, Error> {
        let process = guest.thread_state().detpid.expect("detpid unset");
        let res = if guest.thread_state().nested_pid_namespace {
            let res = match guest.inject(call).await {
                Ok(res) => res,
                Err(errno) => {
                    self.nested_group_change_refused(guest, Sysno::setsid, errno)
                        .await?;
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(nested-containers-setsid): a nested
                    // caller's setsid from the model, in its namespace's
                    // numbers, where the backend keeps no process groups.
                    // Linux answers EPERM where a group with the caller's id
                    // exists, and otherwise the new session's id, the
                    // caller's own pid in its namespace (`ksys_setsid`
                    // returns `pid_vnr(sid)`).
                    crate::tool_global::setsid_decision(guest, process).await?;
                    match crate::tool_global::local_pid(
                        guest,
                        crate::types::DetTid::from_raw(process.as_raw()),
                    )
                    .await
                    {
                        Ok(Some(local)) => i64::from(local),
                        Ok(None) => {
                            return self
                                .refuse_nested_group_change(
                                    guest,
                                    Sysno::setsid,
                                    "the caller has no pid in its own PID namespace".to_owned(),
                                )
                                .await;
                        }
                        Err(reason) => {
                            return self
                                .refuse_nested_group_change(guest, Sysno::setsid, reason)
                                .await;
                        }
                    }
                }
            };
            let _ = create_session(guest, process).await;
            res
        } else {
            crate::tool_global::setsid_decision(guest, process).await?;
            self.mirror_group_change(guest, reverie::syscalls::Syscall::Setsid(call))
                .await?;
            let _ = create_session(guest, process).await;
            i64::from(process.as_raw())
        };

        // task is trying to become a daemon process. for more details
        // see: https://notes.shichao.io/apue/ch13/
        if guest.config().kill_daemons {
            guest.daemonize().await;
        }
        Ok(res)
    }

    /// `getpgrp`, `getpgid` and `getsid`, answered from Detcore's model of the
    /// guest's process groups and sessions (`ThreadTree`), which `setpgid` and
    /// `setsid` keep, the same on every backend. The root process's group and
    /// session come from outside the container's PID namespace and read as 0,
    /// as on Linux (`scheduler::OUTSIDE_NAMESPACE`), and so do the namespace
    /// init's, pid 1. A pid that names no task Linux still has (none
    /// registered, an exited thread, a process already reaped, automatically
    /// or by the namespace's init) is ESRCH; a negative one too, as Linux
    /// finds no task for it (`Scheduler::group_or_session_of`). A caller in a
    /// nested PID namespace is answered from the same model in its own
    /// namespace's numbers ([`Self::nested_group_or_session`]).
    // TODO-HUMAN-REVIEW(PR-b3a4c): Review the group and session model answers
    // (slice B3a-4c of https://github.com/rrnewton/hermit/issues/4266).
    pub async fn handle_group_or_session_getter<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: reverie::syscalls::Syscall,
    ) -> Result<i64, Error> {
        let (sysno, args) = reverie::syscalls::SyscallInfo::into_parts(call);
        if guest.thread_state().nested_pid_namespace {
            #[cfg(target_arch = "x86_64")]
            let pid = if sysno == Sysno::getpgrp {
                0
            } else {
                args.arg0 as libc::pid_t
            };
            #[cfg(not(target_arch = "x86_64"))]
            let pid = args.arg0 as libc::pid_t;
            return self.nested_group_or_session(guest, sysno, pid).await;
        }
        #[cfg(target_arch = "x86_64")]
        let pid = if sysno == Sysno::getpgrp {
            0
        } else {
            args.arg0 as libc::pid_t
        };
        #[cfg(not(target_arch = "x86_64"))]
        let pid = {
            let _ = sysno;
            args.arg0 as libc::pid_t
        };
        let task = match pid {
            0 => guest.thread_state().detpid.expect("detpid unset"),
            pid if pid < 0 => return Err(Errno::ESRCH.into()),
            pid => DetPid::from_raw(pid),
        };
        let answer =
            crate::tool_global::group_or_session_of(guest, task, sysno == Sysno::getsid).await;
        Ok(i64::from(answer.ok_or(Errno::ESRCH)?.as_raw()))
    }

    /// [`Self::handle_group_or_session_getter`] for a caller in a nested PID
    /// namespace. Linux looks `pid` up in the caller's namespace
    /// (`find_task_by_vpid`) and answers the group or session leader's pid in
    /// that namespace (`task_pgrp_vnr`, `task_session_vnr`): 0 where the
    /// leader is not visible there, as a namespace init's inherited group is
    /// not. Answered from Detcore's model, which `setpgid` and `setsid` keep
    /// for nested callers too, through its PID namespaces
    /// (`tool_global::guest_pid`, `tool_global::local_pid`), the same on every
    /// backend: these calls are Detcore's on every backend, and KVM, which
    /// keeps no copy of their answers, refused the one Detcore injected here,
    /// which ended the run (https://github.com/rrnewton/hermit/issues/4531).
    /// A pid Detcore cannot translate is refused by name.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-4531): a nested caller's group and
    // session ids from Detcore's model, in its namespace's numbers.
    async fn nested_group_or_session<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        pid: libc::pid_t,
    ) -> Result<i64, Error> {
        use crate::scheduler::pid_namespaces::GuestPidAnswer;
        let dettid = guest.thread_state().dettid;
        let untranslatable = |what: String| {
            tracing::error!(
                "[detcore, dtid {dettid}] {sysno} from a nested PID namespace is not supported: \
                 {what} (https://github.com/rrnewton/hermit/issues/4155)",
            );
        };
        let task = match pid {
            0 => guest.thread_state().detpid.expect("detpid unset"),
            pid if pid < 0 => return Err(Errno::ESRCH.into()),
            pid => match crate::tool_global::guest_pid(guest, pid).await {
                GuestPidAnswer::Task { task, .. } => DetPid::from_raw(task.as_raw()),
                GuestPidAnswer::NoSuchPid => return Err(Errno::ESRCH.into()),
                GuestPidAnswer::Untranslatable(reason) => {
                    untranslatable(reason);
                    return self
                        .refuse_unserviceable_operation(guest, sysno, Errno::ENOSYS)
                        .await;
                }
            },
        };
        let leader = crate::tool_global::group_or_session_of(guest, task, sysno == Sysno::getsid)
            .await
            .ok_or(Errno::ESRCH)?;
        if leader == crate::scheduler::OUTSIDE_NAMESPACE {
            return Ok(0);
        }
        match crate::tool_global::local_pid(guest, crate::types::DetTid::from_raw(leader.as_raw()))
            .await
        {
            Ok(Some(local)) => Ok(i64::from(local)),
            Ok(None) => Ok(0),
            Err(reason) => {
                untranslatable(reason);
                self.refuse_unserviceable_operation(guest, sysno, Errno::ENOSYS)
                    .await
            }
        }
    }

    /// setpgid system call, answered as Linux answers it from Detcore's model
    /// (`ThreadTree::setpgid_decision`), and mirrored to the backend, as
    /// `handle_setsid`. A caller in a nested PID namespace is answered by a
    /// kernel that keeps process groups and the model mirrors it, as before:
    /// the kernel validates, and group-selecting waits read the model rather
    /// than host `/proc` state. Where the backend keeps none, the model
    /// answers, in the caller's namespace's numbers
    /// ([`Self::nested_setpgid_decision`]).
    // TODO-HUMAN-REVIEW(PR-b3a4c): Review setpgid from the model.
    pub async fn handle_setpgid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Setpgid,
    ) -> Result<i64, Error> {
        let caller = guest.thread_state().detpid.expect("detpid unset");
        if !guest.thread_state().nested_pid_namespace {
            let (process, group) =
                crate::tool_global::setpgid_decision(guest, caller, call.pid(), call.pgid())
                    .await?;
            self.mirror_group_change(guest, reverie::syscalls::Syscall::Setpgid(call))
                .await?;
            let _ = set_process_group(guest, process, group).await;
            return Ok(0);
        }
        let res = match guest.inject(call).await {
            Ok(res) => res,
            Err(errno) => {
                self.nested_group_change_refused(guest, Sysno::setpgid, errno)
                    .await?;
                let (process, group) = self
                    .nested_setpgid_decision(guest, caller, call.pid(), call.pgid())
                    .await?;
                let _ = set_process_group(guest, process, group).await;
                return Ok(0);
            }
        };
        // A nested caller's ids are its own PID namespace's; the kernel took
        // them so, and the model records the tasks they name
        // (https://github.com/rrnewton/hermit/issues/4155).
        let process = if call.pid() == 0 {
            caller
        } else {
            self.task_named_after_success(guest, Sysno::setpgid, call.pid())
                .await?
        };
        let group = if call.pgid() == 0 {
            process
        } else {
            self.task_named_after_success(guest, Sysno::setpgid, call.pgid())
                .await?
        };
        let _ = set_process_group(guest, process, group).await;
        Ok(res)
    }

    /// The backend failed the `sysno` (`setsid` or `setpgid`) of a caller in
    /// a nested PID namespace with `errno`: `Ok` where it keeps no process
    /// groups and says so with a typed refusal
    /// (`UnsupportedOperation::ProcessGroups`, KVM's executor), so that
    /// Detcore's model answers the call; otherwise the kernel's errno, which
    /// is Linux's answer. Ask before anything else is injected: the next
    /// injection replaces the backend's record. An errno alone never stands
    /// for that refusal, and an ENOSYS without it, which no kernel that keeps
    /// process groups gives for these calls, is refused by name: the guest
    /// never sees a bare ENOSYS for a call the backend did not perform.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setsid): a nested caller's group
    // change, answered by the model where the backend keeps no process
    // groups.
    async fn nested_group_change_refused<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        errno: Errno,
    ) -> Result<(), Error> {
        match guest.take_unsupported_refusal() {
            Some(refusal) if refusal.operation == reverie::UnsupportedOperation::ProcessGroups => {
                Ok(())
            }
            _ if errno == Errno::ENOSYS => self
                .refuse_nested_group_change(
                    guest,
                    sysno,
                    "the backend answered ENOSYS and named no reason".to_owned(),
                )
                .await
                .map(|_| ()),
            _ => Err(errno.into()),
        }
    }

    /// Linux's answer to `setpgid(pid, pgid)` by `caller`, a process in a
    /// nested PID namespace, from Detcore's model, where the backend keeps no
    /// process groups (`ThreadTree::setpgid_decision`). The ids are the
    /// caller's namespace's, and are looked up there as Linux looks them up
    /// (`ksys_setpgid`: a zero pid is the caller and a zero group the pid; a
    /// negative group is EINVAL; `find_task_by_vpid(pid)`, ESRCH where the
    /// namespace has no such task; `find_vpid(pgid)`, EPERM where it has no
    /// such group, after the checks on the process). Returns the process to
    /// move and its group. An id the record cannot translate is refused by
    /// name.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-setsid): a nested caller's setpgid
    // from the model, in its namespace's numbers.
    async fn nested_setpgid_decision<G: Guest<Self>>(
        &self,
        guest: &mut G,
        caller: DetPid,
        pid: libc::pid_t,
        pgid: libc::pid_t,
    ) -> Result<(DetPid, DetPid), Error> {
        use crate::scheduler::pid_namespaces::GuestPidAnswer;
        if (if pgid == 0 { pid } else { pgid }) < 0 {
            return Err(Errno::EINVAL.into());
        }
        let target = match pid {
            0 => 0,
            pid if pid < 0 => return Err(Errno::ESRCH.into()),
            pid => match crate::tool_global::guest_pid(guest, pid).await {
                GuestPidAnswer::Task { task, .. } => task.as_raw(),
                GuestPidAnswer::NoSuchPid => return Err(Errno::ESRCH.into()),
                GuestPidAnswer::Untranslatable(reason) => {
                    return self
                        .refuse_nested_group_change(guest, Sysno::setpgid, reason)
                        .await
                        .map(|_| unreachable!("a refusal never answers"));
                }
            },
        };
        let group = match pgid {
            0 => Some(0),
            pgid => match crate::tool_global::guest_pid(guest, pgid).await {
                GuestPidAnswer::Task { task, .. } => Some(task.as_raw()),
                GuestPidAnswer::NoSuchPid => None,
                GuestPidAnswer::Untranslatable(reason) => {
                    return self
                        .refuse_nested_group_change(guest, Sysno::setpgid, reason)
                        .await
                        .map(|_| unreachable!("a refusal never answers"));
                }
            },
        };
        match group {
            Some(group) => {
                Ok(crate::tool_global::setpgid_decision(guest, caller, target, group).await?)
            }
            // No group with that id in the caller's namespace: the checks on
            // the process come first, then EPERM.
            None => {
                crate::tool_global::setpgid_decision(guest, caller, target, 0).await?;
                Err(Errno::EPERM.into())
            }
        }
    }

    /// Refuse by name a nested caller's `setsid` or `setpgid` the model
    /// cannot answer (`reason`): an id the record cannot translate, or a
    /// backend that failed the call without saying why.
    async fn refuse_nested_group_change<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        reason: String,
    ) -> Result<i64, Error> {
        tracing::error!(
            "[detcore, dtid {}] {} from a nested PID namespace is not supported: {} (https://github.com/rrnewton/hermit/issues/4155)",
            guest.thread_state().dettid,
            sysno,
            reason,
        );
        self.refuse_unserviceable_operation(guest, sysno, Errno::ENOSYS)
            .await
    }

    /// Give the backend a `setsid` or `setpgid` the model accepted, so that a
    /// kernel that keeps process groups stays in step with the model. A
    /// backend that keeps none says so with a typed refusal
    /// (`UnsupportedOperation::ProcessGroups`), and the model's answer stands.
    /// Any other failure, whatever its errno, means the backend's process
    /// groups disagree with the model's: refused by name rather than answered
    /// with the backend's errno. An errno alone never stands for a refusal: a
    /// kernel ENOSYS for another reason would otherwise read as success.
    async fn mirror_group_change<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: reverie::syscalls::Syscall,
    ) -> Result<(), Error> {
        let result = guest.inject(call).await;
        // Ask before anything else is injected: the next injection replaces
        // the backend's record.
        let refusal = result
            .is_err()
            .then(|| guest.take_unsupported_refusal())
            .flatten();
        match result {
            Ok(_) => Ok(()),
            Err(_)
                if refusal.is_some_and(|refusal| {
                    refusal.operation == reverie::UnsupportedOperation::ProcessGroups
                }) =>
            {
                Ok(())
            }
            Err(errno) => {
                let sysno = reverie::syscalls::SyscallInfo::number(&call);
                tracing::error!(
                    "[detcore, dtid {}] {} was accepted by Detcore's process-group model but the backend answered {}: its process groups disagree with the model's (slice B3a-4c of https://github.com/rrnewton/hermit/issues/4266)",
                    guest.thread_state().dettid,
                    sysno,
                    errno,
                );
                self.refuse_unserviceable_operation(guest, sysno, errno)
                    .await
                    .map(|_| ())
            }
        }
    }

    /// The task a positive id the calling thread passed names, after the
    /// kernel accepted it: the id itself at depth 0, translated from the
    /// caller's PID namespace below that. An id the record cannot name is
    /// refused by name; the kernel found it, so the record is incomplete.
    async fn task_named_after_success<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        id: libc::pid_t,
    ) -> Result<DetPid, Error> {
        if !guest.thread_state().nested_pid_namespace {
            return Ok(DetPid::from_raw(id));
        }
        let reason = match crate::tool_global::guest_pid(guest, id).await {
            crate::scheduler::pid_namespaces::GuestPidAnswer::Task { task, .. } => return Ok(task),
            crate::scheduler::pid_namespaces::GuestPidAnswer::NoSuchPid => {
                format!(
                    "the kernel accepted id {id}, which no recorded task of the caller's namespace has"
                )
            }
            crate::scheduler::pid_namespaces::GuestPidAnswer::Untranslatable(reason) => reason,
        };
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
            Err(error) => Err(error),
            Ok(_) => Err(Errno::ENOSYS.into()),
        }
    }

    /// membarrier (system call).
    ///
    /// `membarrier(2)` issues process-wide memory barriers so that userspace can
    /// use asymmetric fences (e.g. CPython's QSBR, RCU-style reclamation).
    /// Detcore serializes all guest threads onto a single logical CPU with a
    /// total memory order, so any requested barrier is *already* satisfied and
    /// every command is a deterministic no-op. For `MEMBARRIER_CMD_QUERY` we
    /// report the set of commands we emulate so the guest stays on this
    /// controlled path instead of a host-dependent fallback; every other command
    /// returns success without doing anything.
    pub async fn handle_membarrier<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Membarrier,
    ) -> Result<i64, Error> {
        // Values from <linux/membarrier.h>.
        const MEMBARRIER_CMD_QUERY: i32 = 0;
        const MEMBARRIER_CMD_GLOBAL: i32 = 1 << 0;
        const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
        const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
        const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
        const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
        const SUPPORTED: i32 = MEMBARRIER_CMD_GLOBAL
            | MEMBARRIER_CMD_GLOBAL_EXPEDITED
            | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
            | MEMBARRIER_CMD_PRIVATE_EXPEDITED
            | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED;

        let cmd = call.cmd();
        if cmd == MEMBARRIER_CMD_QUERY {
            detlog!(
                "[dtid {}] membarrier(QUERY) => reporting emulated commands {:#x}",
                guest.thread_state().dettid,
                SUPPORTED,
            );
            Ok(SUPPORTED as i64)
        } else {
            detlog!(
                "[dtid {}] membarrier(cmd={}) no-op (threads are serialized on one CPU)",
                guest.thread_state().dettid,
                cmd,
            );
            Ok(0)
        }
    }

    /// getcpu system call: CPU 0 of Hermit's historical single CPU, or under
    /// `--virtual-cpus` the thread's virtual CPU (`Detcore::virtual_cpu`).
    /// The vDSO's `getcpu` reaches here too: Reverie turns it into this
    /// system call.
    pub async fn handle_getcpu<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getcpu,
    ) -> Result<i64, Error> {
        let current = match self.cfg.virtual_cpus {
            Some(cpus) => self.virtual_cpu(guest, cpus.get()).await,
            None => 0,
        };
        if let Some(cpu) = call.cpu() {
            guest.memory().write_value(cpu, &current)?;
        }

        // Always set the NUMA node to 0.
        if let Some(node) = call.node() {
            guest.memory().write_value(node, &0)?;
        }

        Ok(0)
    }

    /// getresuid under Hermit. Detcore presents a fixed virtual-root identity, so
    /// the real, effective, and saved user IDs are all the constant 0. Under the
    /// ptrace backend the guest runs inside a CLONE_NEWUSER namespace that already
    /// maps the host uid to 0; emulating the same constant here makes in-process
    /// backends (DBT) agree with that golden reference instead of leaking the host
    /// uid, and the fully emulated result is bitwise-identical across --verify and
    /// record/replay.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#1549)
    pub async fn handle_getresuid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getresuid,
    ) -> Result<i64, Error> {
        // In a user namespace a guest made, the kernel's answer there
        // (`ThreadState::in_guest_user_namespace`).
        if guest.thread_state().in_guest_user_namespace {
            return self
                .record_or_replay_preserving_tool_errors(guest, call)
                .await;
        }
        if let Some(ruid) = call.ruid() {
            guest.memory().write_value(ruid, &0)?;
        }
        if let Some(euid) = call.euid() {
            guest.memory().write_value(euid, &0)?;
        }
        if let Some(suid) = call.suid() {
            guest.memory().write_value(suid, &0)?;
        }
        Ok(0)
    }

    /// getresgid under Hermit. The group-ID counterpart of `handle_getresuid`:
    /// the real, effective, and saved group IDs are all the fixed virtual-root
    /// constant 0, matching the ptrace CLONE_NEWUSER identity and deterministic
    /// across --verify and record/replay.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#1549)
    pub async fn handle_getresgid<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Getresgid,
    ) -> Result<i64, Error> {
        if guest.thread_state().in_guest_user_namespace {
            return self
                .record_or_replay_preserving_tool_errors(guest, call)
                .await;
        }
        if let Some(rgid) = call.rgid() {
            guest.memory().write_value(rgid, &0)?;
        }
        if let Some(egid) = call.egid() {
            guest.memory().write_value(egid, &0)?;
        }
        if let Some(sgid) = call.sgid() {
            guest.memory().write_value(sgid, &0)?;
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    /// PR_SET_NAME's name: the caller's string through its first NUL, at
    /// most 15 bytes, read exactly: a string that ends just before an
    /// unmapped page is read whole, and one whose bytes run into it is not.
    #[test]
    fn prctl_set_name_reads_exactly_up_to_15_bytes_and_the_first_nul() {
        let memory = reverie::syscalls::LocalMemory::new();
        let name = |address: usize| {
            super::prctl_task_name(&memory, address as libc::c_ulong)
                .map(|comm| comm.as_bytes().to_vec())
        };
        let text = |bytes: &[u8]| name(bytes.as_ptr() as usize);
        assert_eq!(text(b"worker\0junk"), Some(b"worker".to_vec()));
        assert_eq!(
            text(b"0123456789abcdefghij\0"),
            Some(b"0123456789abcde".to_vec())
        );
        assert_eq!(text(b"\0"), Some(Vec::new()));
        assert_eq!(text(b"\xff\n\\L\0"), Some(b"\xff\n\\L".to_vec()));
        // Two pages, the second made unreadable: "x\0" in the last two bytes
        // of the first page is a whole name; "xy" there runs into the
        // unreadable page.
        let page = crate::test_pages::page_size();
        // SAFETY: a private anonymous mapping this test owns and unmaps.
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
        let base = base as usize;
        // SAFETY: inside the first, writable page; then the second page is
        // made unreadable.
        unsafe {
            *((base + page - 2) as *mut u8) = b'x';
            *((base + page - 1) as *mut u8) = 0;
            assert_eq!(
                libc::mprotect((base + page) as *mut _, page, libc::PROT_NONE),
                0
            );
        }
        assert_eq!(name(base + page - 2), Some(b"x".to_vec()));
        // SAFETY: the first page is still writable.
        unsafe { *((base + page - 1) as *mut u8) = b'y' };
        assert_eq!(name(base + page - 2), None);
        // SAFETY: the mapping this test made.
        assert_eq!(unsafe { libc::munmap(base as *mut _, 2 * page) }, 0);
    }

    use super::*;

    /// D28a: on an in-guest run's default route Detcore holds 0 and every
    /// signal it sends itself, as on ptrace; SIGKILL keeps the kernel's path;
    /// SIGSTOP, SIGALRM and the realtime signals are refused; a value above 64
    /// is the kernel's EINVAL. Where Detcore delivers them (ptrace), nothing
    /// is refused. Where it does neither (every other backend), everything is
    /// the kernel's.
    #[test]
    fn parent_death_signals_are_held_refused_or_the_kernels() {
        use ParentDeathSignalRoute::*;
        for signal in 0..=66_u64 {
            let held = signal == 0 || detcore_sends_parent_death_signal(signal, 0);
            let in_guest = parent_death_signal_route(signal, true, true, 0);
            let ptrace = parent_death_signal_route(signal, true, false, 0);
            let other = parent_death_signal_route(signal, false, false, 0);
            assert_eq!(other, Kernel, "{signal}");
            assert_eq!(ptrace, if held { Hold } else { Kernel }, "{signal}");
            let expected = if held {
                Hold
            } else if signal == libc::SIGKILL as u64 || signal > 64 {
                Kernel
            } else {
                Refuse
            };
            assert_eq!(in_guest, expected, "{signal}");
        }
        // The values the brief names.
        for (signal, route) in [
            (libc::SIGUSR1, Hold),
            (libc::SIGUSR2, Hold),
            (0, Hold),
            (libc::SIGKILL, Kernel),
            (libc::SIGSTOP, Refuse),
            (libc::SIGALRM, Refuse),
            (32, Refuse),
            (64, Refuse),
            (65, Kernel),
        ] {
            assert_eq!(
                parent_death_signal_route(signal as u64, true, true, 0),
                route,
                "{signal}"
            );
        }
    }

    /// Where the backend publishes the signals Detcore decides, Detcore holds
    /// 0 and the standard signals the backend declares. KVM declares every
    /// standard signal but the stop signals and SIGCHLD, SIGKILL and SIGALRM
    /// among them; the stop signals, SIGCHLD, the realtime signals and a
    /// value above 64 take the backend's path, which refuses or rejects them.
    /// A backend declaring another set gets its standard signals held, and
    /// none of the real-time ones it declares, which Detcore's delivery
    /// cannot carry.
    #[test]
    fn a_publishing_backend_holds_every_standard_signal_but_the_stop_signals_and_sigchld() {
        use ParentDeathSignalRoute::*;
        let kvm = BackendCapabilities::KVM.publishable_parent_death_signals;
        let unsent = [
            libc::SIGSTOP,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGCHLD,
        ];
        for signal in 0..=66_u64 {
            let expected = if signal == 0
                || ((1..=31).contains(&signal) && !unsent.contains(&(signal as i32)))
            {
                Hold
            } else {
                Kernel
            };
            assert_eq!(
                parent_death_signal_route(signal, true, false, kvm),
                expected,
                "{signal}"
            );
            assert_eq!(
                parent_death_signal_route(signal, false, false, kvm),
                Kernel,
                "{signal}: nothing is held where Detcore does not deliver"
            );
        }
        for signal in [libc::SIGKILL, libc::SIGALRM, libc::SIGCONT, libc::SIGTERM] {
            assert_eq!(
                parent_death_signal_route(signal as u64, true, false, kvm),
                Hold,
                "{signal}"
            );
        }
        let other = (1_u64 << (libc::SIGUSR1 - 1)) | (1_u64 << (40 - 1)) | (1_u64 << (64 - 1));
        for signal in 0..=66_u64 {
            let expected = if [0, libc::SIGUSR1 as u64].contains(&signal) {
                Hold
            } else {
                Kernel
            };
            assert_eq!(
                parent_death_signal_route(signal, true, false, other),
                expected,
                "{signal} of another backend's set"
            );
        }
    }

    /// Detcore holds parent-death signals where it delivers them (ptrace,
    /// sequentialized) and on an in-guest run's default route, and only
    /// delivers them on ptrace.
    #[test]
    fn holding_a_parent_death_signal_is_split_from_delivering_it() {
        let ptrace = crate::config::Config {
            sequentialize_threads: true,
            backend: BackendCapabilities::PTRACE,
            ..Default::default()
        };
        assert!(delivers_parent_death_signal(&ptrace));
        assert!(holds_parent_death_signal(&ptrace));
        let unsequentialized = crate::config::Config {
            sequentialize_threads: false,
            ..ptrace.clone()
        };
        assert!(!delivers_parent_death_signal(&unsequentialized));
        assert!(!holds_parent_death_signal(&unsequentialized));
        let in_guest = crate::config::Config {
            sequentialize_threads: true,
            backend: BackendCapabilities::LITEINST_IN_GUEST,
            in_guest_refuses_host_timed_producers: true,
            ..Default::default()
        };
        assert!(!delivers_parent_death_signal(&in_guest));
        assert!(holds_parent_death_signal(&in_guest));
        let off = crate::config::Config {
            in_guest_refuses_host_timed_producers: false,
            ..in_guest
        };
        assert!(!holds_parent_death_signal(&off));
        // KVM publishes the signals Detcore decides, in a sequentialized run.
        let kvm = crate::config::Config {
            sequentialize_threads: true,
            backend: BackendCapabilities::KVM,
            ..Default::default()
        };
        assert!(delivers_parent_death_signal(&kvm));
        assert!(holds_parent_death_signal(&kvm));
        let kvm_unsequentialized = crate::config::Config {
            sequentialize_threads: false,
            ..kvm
        };
        assert!(!delivers_parent_death_signal(&kvm_unsequentialized));
        assert!(!holds_parent_death_signal(&kvm_unsequentialized));
    }

    mod group_mirror {
        use std::sync::Mutex;

        use reverie::GlobalRPC;
        use reverie::GlobalTool;
        use reverie::Tid;
        use reverie::Tool;
        use reverie::syscalls::Addr;
        use reverie::syscalls::AddrMut;
        use reverie::syscalls::SyscallInfo;

        use super::*;
        use crate::config::Config;
        use crate::tool_global::GlobalState;

        /// A guest whose backend answers the mirrored `setsid` with `answer`,
        /// recording `refusal` as its typed refusal when the answer fails.
        struct MirrorGuest<'a> {
            config: &'a Config,
            global: &'a GlobalState,
            thread: crate::ThreadState<()>,
            sender: Tid,
            answer: Result<i64, Errno>,
            refusal: Option<reverie::UnsupportedOperation>,
            recorded: Option<reverie::UnsupportedRefusal>,
            injections: Mutex<usize>,
            /// The one call this guest expects to be injected.
            expected: Sysno,
        }

        struct NoStack;
        struct NoStackGuard;
        impl Drop for NoStackGuard {
            fn drop(&mut self) {}
        }
        impl reverie::Stack for NoStack {
            type StackGuard = NoStackGuard;
            fn size(&self) -> usize {
                panic!("a mirror must not use the guest stack")
            }
            fn capacity(&self) -> usize {
                panic!("a mirror must not use the guest stack")
            }
            fn push<'stack, T>(&mut self, _: T) -> Addr<'stack, T> {
                panic!("a mirror must not use the guest stack")
            }
            fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
                panic!("a mirror must not use the guest stack")
            }
            fn commit(self) -> Result<Self::StackGuard, Errno> {
                panic!("a mirror must not use the guest stack")
            }
        }

        #[reverie::tool]
        impl GlobalRPC<GlobalState> for MirrorGuest<'_> {
            async fn send_rpc(
                &self,
                message: <GlobalState as GlobalTool>::Request,
            ) -> <GlobalState as GlobalTool>::Response {
                self.global.receive_rpc(self.sender, message).await
            }
            fn config(&self) -> &Config {
                self.config
            }
        }

        #[reverie::tool]
        impl Guest<Detcore> for MirrorGuest<'_> {
            type Memory = reverie::syscalls::LocalMemory;
            type Stack = NoStack;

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
            fn thread_state(&self) -> &crate::ThreadState<()> {
                &self.thread
            }
            fn thread_state_mut(&mut self) -> &mut crate::ThreadState<()> {
                &mut self.thread
            }
            async fn regs(&mut self) -> libc::user_regs_struct {
                panic!("a mirror must not read registers")
            }
            async fn stack(&mut self) -> Self::Stack {
                panic!("a mirror must not use a guest stack")
            }
            async fn daemonize(&mut self) {
                panic!("a mirror must not daemonize")
            }
            async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
                assert_eq!(call.number(), self.expected);
                *self.injections.lock().unwrap() += 1;
                if let Err(errno) = self.answer {
                    self.recorded = self.refusal.map(|operation| {
                        reverie::UnsupportedRefusal::new(operation, errno, "test backend")
                    });
                }
                self.answer
            }
            fn take_unsupported_refusal(&mut self) -> Option<reverie::UnsupportedRefusal> {
                self.recorded.take()
            }
            async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
                panic!("a mirror must not retire the guest")
            }
            fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
                panic!("a mirror must not set a timer")
            }
            fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
                panic!("a mirror must not set a timer")
            }
            fn read_clock(&mut self) -> Result<u64, Error> {
                panic!("a mirror must not read the clock")
            }
        }

        /// The negative control for the mirror of a group change the model
        /// accepted: the backend's success, or its typed statement that it
        /// keeps no process groups, lets the model's answer stand; any other
        /// failure, a bare ENOSYS (as a guest's seccomp filter could give)
        /// or an errno the model did not predict, refuses the run by name in
        /// a fail-closed run, never passing the errno on.
        #[tokio::test]
        async fn a_failed_mirror_stands_only_with_the_typed_process_group_refusal() {
            use reverie::UnsupportedOperation::Flock;
            use reverie::UnsupportedOperation::ProcessGroups;
            let process = DetPid::from_raw(23);
            for (answer, refusal, accepted) in [
                (Ok(23), None, true),
                (Err(Errno::ENOSYS), Some(ProcessGroups), true),
                (Err(Errno::ENOSYS), None, false),
                (Err(Errno::EPERM), None, false),
                (Err(Errno::ENOSYS), Some(Flock), false),
            ] {
                let config = Config {
                    panic_on_unsupported_syscalls: true,
                    exit_on_unsupported_syscall: true,
                    shutdown_on_unsupported_syscall: false,
                    ..Config::default()
                };
                let global = GlobalState::init_global_state(&config).await;
                let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
                let mut thread = crate::ThreadState::new(process, &config, ());
                thread.detpid = Some(process);
                let mut guest = MirrorGuest {
                    config: &config,
                    global: &global,
                    thread,
                    sender: Tid::from_raw(process.as_raw()),
                    answer,
                    refusal,
                    recorded: None,
                    injections: Mutex::new(0),
                    expected: Sysno::setsid,
                };
                let result = tool
                    .mirror_group_change(
                        &mut guest,
                        reverie::syscalls::Syscall::Setsid(reverie::syscalls::Setsid::new()),
                    )
                    .await;
                match result {
                    Ok(()) if accepted => {}
                    Err(Error::Tool(error)) if !accepted => assert_eq!(
                        error
                            .downcast_ref::<crate::UnsupportedSyscallError>()
                            .unwrap()
                            .0,
                        Sysno::setsid,
                        "{answer:?} {refusal:?}"
                    ),
                    result => panic!("wrong mirror policy for {answer:?} {refusal:?}: {result:?}"),
                }
                assert_eq!(*guest.injections.lock().unwrap(), 1);
                assert_eq!(guest.recorded, None, "a reported refusal must be taken");
            }
        }

        /// A nested PID namespace's own `getpgrp` (aarch64: `getpgid`) is
        /// answered from Detcore's model, never injected: KVM leaves these
        /// calls to the Tool and refused the one this handler used to pass
        /// through, which ended the run
        /// (https://github.com/rrnewton/hermit/issues/4531). A caller whose
        /// process the model does not know has no such task: ESRCH.
        #[tokio::test]
        async fn a_nested_group_getter_is_answered_from_the_model_not_injected() {
            #[cfg(target_arch = "x86_64")]
            let (sysno, call) = (
                Sysno::getpgrp,
                reverie::syscalls::Syscall::Getpgrp(reverie::syscalls::Getpgrp::new()),
            );
            #[cfg(not(target_arch = "x86_64"))]
            let (sysno, call) = (
                Sysno::getpgid,
                reverie::syscalls::Syscall::Getpgid(reverie::syscalls::Getpgid::new()),
            );
            let process = DetPid::from_raw(23);
            let config = Config::default();
            let global = GlobalState::init_global_state(&config).await;
            let tool = Detcore::new(Tid::from_raw(process.as_raw()), &config);
            let mut thread = crate::ThreadState::new(process, &config, ());
            thread.detpid = Some(process);
            thread.nested_pid_namespace = true;
            let mut guest = MirrorGuest {
                config: &config,
                global: &global,
                thread,
                sender: Tid::from_raw(process.as_raw()),
                answer: Err(Errno::ENOSYS),
                refusal: Some(reverie::UnsupportedOperation::ToolDecided),
                recorded: None,
                injections: Mutex::new(0),
                expected: sysno,
            };
            let result = tool.handle_group_or_session_getter(&mut guest, call).await;
            assert_eq!(*guest.injections.lock().unwrap(), 0);
            assert!(
                matches!(result, Err(Error::Errno(Errno::ESRCH))),
                "{result:?}"
            );
            assert_eq!(guest.recorded, None);
        }

        /// The tripwire for the calls KVM leaves to the Tool: a backend's
        /// `ToolDecided` refusal of a call Detcore injected (no handler passes
        /// one through since the nested group getters answer from the model,
        /// https://github.com/rrnewton/hermit/issues/4531) panics with the
        /// tripwire's internal-failure marker. The test injects the call and
        /// then calls the tripwire directly; it does not cover the tripwire's
        /// call site in `handle_syscall_event`.
        #[tokio::test]
        #[should_panic(expected = "HERMIT_INTERNAL_FAILURE class=tool-decided-injection")]
        async fn an_injected_tool_decided_call_ends_the_run() {
            #[cfg(target_arch = "x86_64")]
            let (sysno, call) = (
                Sysno::getpgrp,
                reverie::syscalls::Syscall::Getpgrp(reverie::syscalls::Getpgrp::new()),
            );
            #[cfg(not(target_arch = "x86_64"))]
            let (sysno, call) = (
                Sysno::getpgid,
                reverie::syscalls::Syscall::Getpgid(reverie::syscalls::Getpgid::new()),
            );
            let process = DetPid::from_raw(23);
            let config = Config::default();
            let global = GlobalState::init_global_state(&config).await;
            let mut thread = crate::ThreadState::new(process, &config, ());
            thread.detpid = Some(process);
            let mut guest = MirrorGuest {
                config: &config,
                global: &global,
                thread,
                sender: Tid::from_raw(process.as_raw()),
                answer: Err(Errno::ENOSYS),
                refusal: Some(reverie::UnsupportedOperation::ToolDecided),
                recorded: None,
                injections: Mutex::new(0),
                expected: sysno,
            };
            assert_eq!(guest.inject(call).await, Err(Errno::ENOSYS));
            crate::syscalls::helpers::fail_on_tool_decided_injection::<
                crate::record_or_replay::NoopTool,
                _,
            >(&mut guest, sysno);
        }
    }

    struct ScatterMemory {
        bytes: Vec<u8>,
        outcomes: std::collections::VecDeque<Result<usize, Errno>>,
        writes: usize,
    }

    impl ScatterMemory {
        fn new(size: usize, outcomes: impl IntoIterator<Item = Result<usize, Errno>>) -> Self {
            Self {
                bytes: vec![0xa5; size],
                outcomes: outcomes.into_iter().collect(),
                writes: 0,
            }
        }
    }

    impl MemoryAccess for ScatterMemory {
        fn read_vectored(
            &self,
            _: &[std::io::IoSlice],
            _: &mut [std::io::IoSliceMut],
        ) -> Result<usize, Errno> {
            panic!("canonical scatter must not read guest bytes")
        }
        fn write_vectored(
            &mut self,
            _: &[std::io::IoSlice],
            _: &mut [std::io::IoSliceMut],
        ) -> Result<usize, Errno> {
            panic!("canonical scatter must use the user-access capability")
        }
        fn write_with_user_access(
            &mut self,
            address: AddrMut<u8>,
            bytes: &[u8],
        ) -> Result<usize, Errno> {
            self.writes += 1;
            let count = self.outcomes.pop_front().unwrap_or(Ok(bytes.len()))?;
            assert!(count <= bytes.len());
            let offset = address.as_raw() - 0x1000;
            self.bytes[offset..offset + count].copy_from_slice(&bytes[..count]);
            Ok(count)
        }
    }

    fn assert_copy_failure(error: Error, expected: Errno) {
        let Error::Tool(error) = error else {
            panic!("copy failure became a guest errno: {error:?}")
        };
        assert_eq!(
            error
                .downcast_ref::<crate::random::RandomCopyFailure>()
                .expect("typed copy failure")
                .errno(),
            expected
        );
    }

    fn scatter(memory: &mut ScatterMemory, lengths: &[usize], offset: u64) -> Result<usize, Error> {
        let mut base = 0x1000;
        let vectors: Vec<_> = lengths
            .iter()
            .map(|&len| {
                let vector = crate::iovecs::ImportedIovec { base, len };
                base += len;
                vector
            })
            .collect();
        fill_canonical_random_iovecs(memory, &vectors, 0, offset, &mut DefaultHasher::new())
    }

    #[test]
    fn random_scatter_distinguishes_fault_prefixes_from_backend_errors() {
        // Exercise both an earlier complete iovec and an earlier complete chunk.
        for lengths in [vec![3, 5], vec![RANDOM_FILL_CHUNK_BYTES + 5]] {
            let prefix = if lengths.len() == 2 {
                3
            } else {
                RANDOM_FILL_CHUNK_BYTES
            };
            for error in [Errno::EFAULT, Errno::EIO, Errno::ENOMEM] {
                let mut memory = ScatterMemory::new(prefix + 5, [Ok(prefix), Err(error)]);
                let result = scatter(&mut memory, &lengths, 7);
                match error {
                    Errno::EFAULT => assert_eq!(result.unwrap(), prefix),
                    _ => assert_copy_failure(result.unwrap_err(), error),
                }
                let expected: Vec<_> = (7..7 + prefix as u64)
                    .map(|index| canonical_random_device_byte(0, index))
                    .collect();
                assert_eq!(&memory.bytes[..prefix], expected);
                assert_eq!(&memory.bytes[prefix..], &[0xa5; 5]);
                assert_eq!(memory.writes, 2);
            }
        }
    }

    #[test]
    fn random_scatter_short_or_zero_copy_stops_without_touching_later_segments() {
        for first in [0, 2] {
            let mut memory = ScatterMemory::new(10, [Ok(first)]);
            let result = scatter(&mut memory, &[5, 5], 0);
            if first == 0 {
                assert!(matches!(result, Err(Error::Errno(Errno::EFAULT))));
            } else {
                assert_eq!(result.unwrap(), first);
                assert_eq!(&memory.bytes[..2], &[41, 114]);
            }
            assert!(memory.bytes[first..].iter().all(|&byte| byte == 0xa5));
            assert_eq!(memory.writes, 1);
        }
        let mut memory = ScatterMemory::new(10, [Ok(5), Ok(0)]);
        assert_eq!(scatter(&mut memory, &[5, 5], 0).unwrap(), 5);
        assert!(memory.bytes[5..].iter().all(|&byte| byte == 0xa5));
        assert_eq!(memory.writes, 2);
    }

    #[test]
    fn random_scatter_saturated_bytes_match_partitioned_calls() {
        for (offset, expected) in [(u64::MAX - 2, [78, 151, 224, 224]), (u64::MAX, [224; 4])] {
            let mut single = ScatterMemory::new(4, []);
            assert_eq!(scatter(&mut single, &[4], offset).unwrap(), 4);
            let mut partitioned = ScatterMemory::new(4, []);
            let mut hash = DefaultHasher::new();
            assert_eq!(
                fill_canonical_random_iovecs(
                    &mut partitioned,
                    &[crate::iovecs::ImportedIovec {
                        base: 0x1000,
                        len: 1
                    }],
                    0,
                    offset,
                    &mut hash
                )
                .unwrap(),
                1
            );
            assert_eq!(
                fill_canonical_random_iovecs(
                    &mut partitioned,
                    &[crate::iovecs::ImportedIovec {
                        base: 0x1001,
                        len: 3
                    }],
                    0,
                    offset.saturating_add(1),
                    &mut hash
                )
                .unwrap(),
                3
            );
            assert_eq!(single.bytes, expected);
            assert_eq!(partitioned.bytes, expected);
        }
    }

    #[test]
    fn random_scatter_backend_error_rolls_back_shared_cursor_after_eight_byte_prefix() {
        let fd = crate::fd::DetFd::new(
            3,
            nix::fcntl::OFlag::O_RDONLY,
            crate::fd::FdType::Rng,
            crate::types::OpenFileId::new(crate::types::DetTid::from_raw(1), 0),
        );
        for error in [Errno::EFAULT, Errno::EIO] {
            let mut memory = ScatterMemory::new(8, [Ok(4), Err(error)]);
            let result = fd.with_random_device_stream(|offset| scatter(&mut memory, &[8], offset));
            if error == Errno::EFAULT {
                assert_eq!(result.unwrap(), 4);
            } else {
                assert_copy_failure(result.unwrap_err(), Errno::EIO);
            }
            // First iteration commits four; the EIO iteration must not commit
            // its physically copied prefix or fabricate a successful result.
            assert_eq!(fd.random_device_offset(), 4);
            assert_eq!(&memory.bytes[4..], &[0xa5; 4]);
            assert_eq!(memory.writes, 2);
        }
    }

    #[test]
    fn prctl_support_covers_deterministic_controls() {
        for option in [
            libc::PR_SET_NAME,
            libc::PR_GET_NAME,
            libc::PR_SET_THP_DISABLE,
            libc::PR_GET_THP_DISABLE,
            // Deterministic per-process dumpability state.
            libc::PR_SET_DUMPABLE,
            libc::PR_GET_DUMPABLE,
            // Deterministic per-thread capability-retention flag used by setpriv.
            libc::PR_SET_KEEPCAPS,
            libc::PR_GET_KEEPCAPS,
            // Deterministic per-thread parent-death-signal flag used by setpriv.
            libc::PR_SET_PDEATHSIG,
            libc::PR_GET_PDEATHSIG,
        ] {
            assert!(is_supported_prctl_option(option));
        }

        // `handle_prctl_seccomp` answers these from Detcore's record; none
        // passes a filter to the kernel, on which Detcore's
        // serialized-execution contract (`Tool::enforces_serialized_execution`)
        // rests.
        assert!(!is_supported_prctl_option(libc::PR_SET_NO_NEW_PRIVS));
        assert!(!is_supported_prctl_option(libc::PR_SET_SECCOMP));
        assert!(!is_supported_prctl_option(libc::PR_SET_TIMERSLACK));
        assert!(!is_supported_prctl_option(libc::PR_GET_TIMERSLACK));
    }

    /// The subreaper prctls are admitted only where Detcore's record of
    /// children decides waits and the orphans have their new parent by the
    /// time an exit reaches Detcore: ptrace, and e9patch preprocessing under
    /// ptrace, where the kernel re-parented them, and KVM, which places each
    /// one where Detcore names, with threads sequentialized. Without
    /// sequentialization no exit reaches the scheduler, nothing re-parents,
    /// and a subreaper's wait would see ECHILD while its orphan lives, so the
    /// call keeps failing with ENOSYS.
    #[test]
    fn child_subreaper_prctls_are_admitted_only_where_detcore_models_them() {
        for backend in [
            BackendCapabilities::PTRACE,
            BackendCapabilities::E9PATCH,
            BackendCapabilities::KVM,
        ] {
            assert!(models_child_subreapers(true, &backend), "{backend:?}");
            assert!(!models_child_subreapers(false, &backend), "{backend:?}");
        }
        for backend in [
            BackendCapabilities::LITEINST_IN_GUEST,
            BackendCapabilities::SABRE,
            BackendCapabilities::DBT,
        ] {
            assert!(!models_child_subreapers(true, &backend), "{backend:?}");
            assert!(!models_child_subreapers(false, &backend), "{backend:?}");
        }
        assert!(!is_supported_prctl_option(libc::PR_SET_CHILD_SUBREAPER));
        assert!(!is_supported_prctl_option(libc::PR_GET_CHILD_SUBREAPER));
    }

    #[test]
    fn capability_set_prctls_are_supported_on_every_backend() {
        for option in [libc::PR_CAPBSET_DROP, libc::PR_CAP_AMBIENT] {
            assert!(is_supported_prctl_option(option));
        }
        assert!(!is_supported_prctl_option(libc::PR_SET_SECUREBITS));
    }

    /// PR_SET_PTRACER reaches the kernel, which answers as Linux does: 0 with
    /// Yama, EINVAL without it. Before, Detcore answered ENOSYS, which
    /// bionic's crash handler takes as fatal.
    #[test]
    fn set_ptracer_reaches_the_kernel() {
        assert_eq!(libc::PR_SET_PTRACER, 0x5961_6d61);
        assert!(is_supported_prctl_option(libc::PR_SET_PTRACER));
    }

    #[test]
    fn getrandom_accepts_linux_flags() {
        for flags in [
            0,
            libc::GRND_NONBLOCK as usize,
            libc::GRND_RANDOM as usize,
            (libc::GRND_NONBLOCK | libc::GRND_RANDOM) as usize,
            libc::GRND_INSECURE as usize,
            (libc::GRND_NONBLOCK | libc::GRND_INSECURE) as usize,
            1_usize << 32,
        ] {
            assert!(
                validate_getrandom_flags(flags).is_ok(),
                "valid flags rejected: {flags:#x}"
            );
        }
    }

    #[test]
    fn getrandom_rejects_invalid_flags() {
        for flags in [
            0x8000_0000,
            (1_usize << 32) | 0x8000_0000,
            (libc::GRND_RANDOM | libc::GRND_INSECURE) as usize,
        ] {
            assert_eq!(validate_getrandom_flags(flags), Err(Errno::EINVAL));
        }
    }

    #[test]
    fn getrandom_caps_requests_at_linux_max_rw_count() {
        assert_eq!(getrandom_request_len(16), 16);
        assert_eq!(
            getrandom_request_len(usize::MAX),
            crate::page::max_rw_count()
        );
    }

    #[test]
    fn canonical_random_device_stream_matches_kvm_root_contract() {
        let first: Vec<_> = (0..8)
            .map(|index| canonical_random_device_byte(0, index))
            .collect();
        assert_eq!(first, [41, 114, 187, 4, 77, 150, 223, 40]);

        let continued: Vec<_> = (8..16)
            .map(|index| canonical_random_device_byte(0, index))
            .collect();
        assert_eq!(continued, [113, 186, 3, 76, 149, 222, 39, 112]);

        let seeded: Vec<_> = (0..16)
            .map(|index| canonical_random_device_byte(17, index))
            .collect();
        assert_eq!(
            seeded,
            [
                56, 114, 187, 4, 77, 150, 223, 40, 96, 186, 3, 76, 149, 222, 39, 112
            ]
        );
        assert_ne!(seeded, [first, continued].concat());
    }

    /// Distinct random-device open files read distinct bytes, and each one's
    /// bytes depend only on the run seed and its name. The pinned seeds catch
    /// an accidental change to the derivation, which would change every
    /// guest's random-device bytes and stop older recordings replaying.
    #[test]
    fn random_device_streams_are_distinct_per_open_file_and_pinned() {
        let named = |creator, sequence| RandomDeviceStream {
            creator: DetPid::from_raw(creator),
            sequence,
        };
        assert_eq!(
            random_device_stream_seed(0, named(3, 0)),
            0x0581_cd8e_1945_b98c
        );
        assert_eq!(
            random_device_stream_seed(0, named(3, 1)),
            0xbd1c_08a3_03e1_67c7
        );
        assert_eq!(
            random_device_stream_seed(17, named(3, 0)),
            0x149b_5f6d_a3c3_0dbc
        );
        let first_bytes = |run_seed, stream| -> Vec<u8> {
            let seed = random_device_stream_seed(run_seed, stream);
            (0..8)
                .map(|index| canonical_random_device_byte(seed, index))
                .collect()
        };
        assert_eq!(
            first_bytes(0, named(3, 0)),
            [165, 203, 254, 29, 195, 91, 94, 45]
        );
        let mut seen = std::collections::BTreeSet::new();
        for run_seed in [0, 1, 17] {
            for creator in [3, 5, 7] {
                for sequence in 0..4 {
                    assert!(
                        seen.insert(first_bytes(run_seed, named(creator, sequence))),
                        "seed {run_seed}, creator {creator}, sequence {sequence}"
                    );
                }
            }
        }
    }

    #[test]
    fn getpriority_reports_default_nice_for_every_target() {
        // Every valid PRIO_* selector reports the default nice (raw 20 = nice 0),
        // regardless of `who`. Real tools such as `renice -p <pid>` pass an
        // explicit pid, and getpriority never checks permissions, so this must
        // never be EPERM (the pre-fix stub only accepted PRIO_PROCESS/who==0).
        for which in [libc::PRIO_PROCESS, libc::PRIO_PGRP, libc::PRIO_USER] {
            assert_eq!(getpriority_result(which as i32), Ok(20));
        }
    }

    #[test]
    fn setpriority_accepts_any_change_for_valid_target() {
        // Nice is inert under Hermit, so any priority change for a valid target
        // succeeds as a no-op — including nonzero nice (`nice -n 5`, os.nice).
        for which in [libc::PRIO_PROCESS, libc::PRIO_PGRP, libc::PRIO_USER] {
            assert_eq!(setpriority_result(which as i32), Ok(0));
        }
    }

    #[test]
    fn get_and_set_priority_reject_unknown_which_with_einval() {
        // Match Linux: an unknown target selector faults with EINVAL, not EPERM.
        for which in [-1, 3, 42] {
            assert_eq!(getpriority_result(which), Err(Errno::EINVAL));
            assert_eq!(setpriority_result(which), Err(Errno::EINVAL));
        }
    }

    #[test]
    fn process_madvise_is_rejected_deterministically() {
        assert!(matches!(
            Detcore::<crate::record_or_replay::NoopTool>::handle_process_madvise(
                (-10_000_i32) as usize,
                0
            ),
            Err(Error::Errno(Errno::EBADF))
        ));
        assert!(matches!(
            Detcore::<crate::record_or_replay::NoopTool>::handle_process_madvise(3, 1),
            Err(Error::Errno(Errno::EINVAL))
        ));
        assert!(matches!(
            Detcore::<crate::record_or_replay::NoopTool>::handle_process_madvise(3, 0),
            Err(Error::Errno(Errno::EPERM))
        ));
    }

    #[test]
    fn syslog_exposes_an_empty_log_and_validates_actions() {
        for action in 0..=7 {
            assert_eq!(deterministic_syslog_result(action, 0), Ok(0));
        }
        for action in [9, 10] {
            assert_eq!(deterministic_syslog_result(action, 0), Ok(0));
        }
        assert_eq!(deterministic_syslog_result(8, 1), Ok(0));
        assert_eq!(deterministic_syslog_result(8, 8), Ok(0));
        assert_eq!(deterministic_syslog_result(8, 0), Err(Errno::EINVAL));
        assert_eq!(deterministic_syslog_result(8, 9), Err(Errno::EINVAL));
        assert_eq!(deterministic_syslog_result(11, 0), Err(Errno::EINVAL));
    }
}
