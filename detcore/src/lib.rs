/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Detcore is a Reverie tool that determinizes the execution of a process.
//!
//! # Backend-abstraction commandment
//!
//! Detcore is a *tool* written against Reverie's **abstract** instrumentation
//! interface (the `reverie` crate). It depends only on those traits and types
//! and is deliberately ignorant of how a guest is actually traced.
//!
//! Detcore MUST NEVER depend on or import a concrete Reverie backend or support
//! crate -- any `reverie-*` crate other than the abstract `reverie-core`
//! interface. Choosing and instantiating a backend, and running a detcore tool
//! against it, is the sole responsibility of the `hermit-cli` package. There
//! are no backend-specific hacks in detcore: any tracing-mechanism-specific
//! behavior belongs behind the Reverie abstraction, not here.
//!
//! Why: Hermit follows Reverie's abstract model. A backend dependency in
//! detcore would couple the determinism engine to one tracing mechanism and
//! break the clean abstraction boundary that lets the same tool run over any
//! backend.
//!
//! The one allowed exception is test-only: detcore's own integration tests
//! (under `detcore/tests/`, wired via the `reverie-ptrace` **dev-dependency**)
//! drive a real tracer to exercise the tool. That coupling never reaches the
//! shipped library. This invariant is enforced in CI by
//! `scripts/check-detcore-backend-abstraction.sh`.

#![deny(clippy::all)]
#![deny(missing_docs)]
#![allow(clippy::uninlined_format_args)]

pub mod aarch64_lse;
pub mod access_trace;
mod arch;
pub mod clock_identity;
mod commit_creds;
mod config;
mod consts;
mod cpu_clock;
mod cpu_set;
mod cpuid;
mod digest;
mod dirents;
#[cfg(feature = "dispatch-observer")]
pub mod dispatch_observer;
/// Schedule-alignment and edit-distance algorithms shared by Hermit tools.
#[allow(missing_docs)]
pub mod edit_distance;
#[cfg(test)]
mod edited_replay_hook_tests;
pub mod exec_record;
pub mod exit_dependencies;
mod fatal_core;
mod fd;
mod fifo_peer;
mod file_owner;
mod finalization;
pub mod guest_log;
mod guest_mounts;
mod guest_seccomp;
pub mod host_fs;
mod host_inputs;
pub mod host_timed_producers;
mod ignored_signals;
pub mod in_guest_launch;
pub mod in_guest_site_patching;
mod io_buffers;
mod iovecs;
#[allow(unused)]
mod ivar;
pub mod launcher_signals;
// Its refusal runs only where CPU profiles do (x86-64).
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
mod loader_cpu_abort;
pub mod logdiff;
pub mod machine;
mod memory;
pub mod native_exec;
mod net_binding;
pub mod netlink_audit;
pub mod netlink_route;
pub mod nonwaiting_write;
mod oom_score_adj;
mod page;
mod pidfd_self;
#[cfg(test)]
mod pidfd_self_tests;
mod pipe_wake;
pub mod post_crash;
#[cfg(test)]
mod predicted_death_tests;
mod procfs;
mod procfs_inode;
mod procmaps;
pub mod race_probe;
pub mod random;
mod record_lock_waits;
mod record_or_replay;
pub mod refused_signal_controls;
mod reserved_input;
mod resources;
mod scheduler;
mod secure_exec;
mod setter_ids;
mod shared_open_files;
mod sigalrm_phase1;
#[cfg(test)]
mod signal_announcement_tests;
pub mod signal_restart;
mod signal_state;
pub mod skid_overshoots;
pub mod slice_boundary;
mod sock_diag;
mod stat;
mod store_exclusive;
mod syscall_classification;
mod syscall_histogram;
#[cfg(test)]
mod syscall_hot_path_tests;
mod syscall_time;
mod syscalls;
#[cfg(test)]
mod test_pages;
mod tool_global;
#[cfg(feature = "physical-mm-test-support")]
pub use tool_global::initial_mm_probe;

/// Keep each traced thread's `/proc/<pid>/task/<tid>/status` open in this
/// process and re-read it with pread(2), instead of opening it for every
/// signal-state read. Call it only from a process that never shares a guest's
/// descriptor table: Hermit's own binary, at startup. Detcore linked into a
/// guest (the in-guest runtimes) must never call it, or the kept descriptors
/// would be the guest's.
pub fn keep_host_status_files_open() {
    crate::syscalls::keep_status_files_open();
}

/// Whether a run on the backend whose capabilities are `backend` needs the
/// placeholder directory hermit-cli mounts for Detcore
/// (`Config::directory_placeholder`): where the guest's procfs is not the
/// kernel's, as one capability says (`procfs_inode::tool_can_name_guest_descriptors`).
/// Where it is the kernel's, Detcore's served `/proc` directories are open on
/// that procfs's root, and hermit-cli mounts nothing for them.
pub fn needs_directory_placeholder(backend: &reverie::BackendCapabilities) -> bool {
    !procfs_inode::tool_can_name_guest_descriptors(backend)
}
mod tool_local;
pub mod util;
mod wait_signal_end;
pub mod watch;

pub mod detlog;
pub mod preemptions;
pub mod types;
use std::io::Write;
use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

pub use config::BlockingMode;
pub use config::CONFIG_FINGERPRINT_ENV;
pub use config::Config;
pub use config::FatalCoreCapture;
pub use config::InheritedSeccomp;
pub use config::LITEINST_CONFIG_FINGERPRINT_ENV;
pub use config::LaunchImage;
pub use config::RcbClockClaim;
pub use config::RunsPostFork;
pub use config::SchedHeuristic;
pub use config::config_fingerprint_mismatch;
pub use config::config_wire_fingerprint;
pub use config::decode_backend_config_json;
pub use config::encode_backend_config_json;
pub use config::from_legacy_backend_json;
pub use config::set_kernel_signal_facts;
pub use config::to_legacy_backend_json;
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-1120): Review the public canonical Detcore root identity.
pub use consts::ROOT_DETPID;
pub use detcore_model::cpu_profile::CpuProfile;
pub use detcore_model::pid::GuestIds;
pub use digest::Digest;
pub use digest::DigestBuilder;
pub use fatal_core::RegisterReader as FatalCoreRegisterReader;
pub use fatal_core::install_register_reader as install_fatal_core_register_reader;
pub use finalization::FinalizationFailure;
pub use finalization::PriorityHistoryRefusal;
pub use finalization::ReplayDepartureError;
pub use finalization::TerminalReplayRefusal;

/// Why a run cannot leave the pass-through syscalls untrapped
/// (`Config::untrap_passthrough_syscalls`, `--untrap-passthrough-syscalls`),
/// whatever launched it ([`untrap_passthrough_admission`]): a policy refusal
/// made before the guest starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrapPassthroughRefusal {
    /// The run records or replays a preemption record, whose callback
    /// history counts the calls the mode untraps.
    PreemptionRecord,
    /// The run has no RCB time (`Config::use_rcb_time`): no preemption
    /// timer, or `no_rcb_time`. Syscall charges are then the only progress
    /// of virtual time and trapped syscalls the only points where a thread
    /// yields, so a loop on the untrapped calls would never yield or let
    /// virtual time advance.
    NoRcbTime,
    /// The run has a happens-before program (`Config::happens_before`),
    /// whose syscall anchors count the calls the mode untraps.
    HappensBefore,
    /// The run's backend, named here, is not ptrace. Untrapping changes only
    /// the ptrace backend's seccomp filter; every other backend intercepts
    /// syscalls its own way, which the mode has not been checked against.
    /// Detcore reads what a backend can do, never which backend it is, so
    /// this one is decided by each launcher that runs Detcore on another
    /// backend ([`untrap_passthrough_off_ptrace`]), never by
    /// [`untrap_passthrough_admission`].
    Backend(&'static str),
}

impl std::fmt::Display for UntrapPassthroughRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::Backend(backend) = self {
            return write!(
                f,
                "--untrap-passthrough-syscalls cannot be combined with a backend other than \
                 ptrace (`{backend}`), whose syscall interception it has not been checked against"
            );
        }
        f.write_str(match self {
            Self::PreemptionRecord => {
                "--untrap-passthrough-syscalls cannot be combined with a preemption record, \
                 whose callback history counts the calls it untraps"
            }
            Self::NoRcbTime => {
                "--untrap-passthrough-syscalls needs the preemption timer and RCB time (not \
                 --max-timeslice=disabled, --no-rcb-time, or a host without usable \
                 performance counters): without them a loop on the calls it untraps would \
                 never yield or let virtual time advance"
            }
            Self::HappensBefore => {
                "--untrap-passthrough-syscalls cannot be combined with --happens-before, whose \
                 syscall anchors count the calls it untraps"
            }
            Self::Backend(_) => unreachable!("written above"),
        })
    }
}

impl std::error::Error for UntrapPassthroughRefusal {}

/// A refusal as a Reverie backend returns it from a tool's admission.
impl From<UntrapPassthroughRefusal> for reverie::Error {
    fn from(refusal: UntrapPassthroughRefusal) -> Self {
        reverie::Error::Tool(anyhow::Error::new(refusal))
    }
}

/// The backend prerequisite of `Config::untrap_passthrough_syscalls`, for a
/// launch of Detcore on BACKEND, a backend other than ptrace: the mode is
/// refused there. Untrapping changes only the ptrace backend's seccomp
/// filter, and none of the capabilities a backend declares
/// (`Config::backend`) says whether a call the tool does not subscribe runs
/// in the kernel without a stop, so Detcore's own admission cannot decide
/// it. Every launcher that runs Detcore on another backend asks this before
/// the guest starts: the hermit library's launch dispatchers
/// (`hermit::untrap_passthrough_backend_admission`) and KVM's direct entry,
/// `hermit_run_kvm::run_detcore`.
pub fn untrap_passthrough_off_ptrace(
    config: &Config,
    backend: &'static str,
) -> Result<(), UntrapPassthroughRefusal> {
    if config.untrap_passthrough_syscalls {
        return Err(UntrapPassthroughRefusal::Backend(backend));
    }
    Ok(())
}

/// The prerequisites of `Config::untrap_passthrough_syscalls` that the
/// configuration itself decides: no preemption record, recorded or
/// replayed, no happens-before program, and RCB time. Every launch reaches it through Detcore's
/// `facility_admission`, the library entry points (`hermit::run`,
/// `hermit::run_with_output` and the rest) as well as `hermit run`, whose
/// validation asks it too so that its options are refused by name before
/// any launch. A configuration without the mode is always admitted.
pub fn untrap_passthrough_admission(config: &Config) -> Result<(), UntrapPassthroughRefusal> {
    if !config.untrap_passthrough_syscalls {
        return Ok(());
    }
    if config.record_preemptions
        || config.record_preemptions_to.is_some()
        || config.replay_preemptions_from.is_some()
        || config.replay_schedule_from.is_some()
    {
        return Err(UntrapPassthroughRefusal::PreemptionRecord);
    }
    if config.happens_before.is_some() {
        return Err(UntrapPassthroughRefusal::HappensBefore);
    }
    if !config.use_rcb_time() {
        return Err(UntrapPassthroughRefusal::NoRcbTime);
    }
    Ok(())
}
/// Detcore's refusal of a restart code (`ERESTARTSYS`, `ERESTARTNOINTR`,
/// `ERESTARTNOHAND` or `ERESTART_RESTARTBLOCK`) that it answered a guest
/// syscall with and that the backend could not hand to the kernel
/// (`Tool::handle_unresolved_restart`, [`unresolved_restart_answer`]). Linux
/// never returns these codes to user space, so the run stops rather than give
/// the guest one, unless `Config::allow_unresolved_restart_codes`
/// (`--allow-unsupported-syscalls`) admits it, and the guest gets `EINTR`.
///
/// Whether a run meets it depends on the host as well as the guest: the
/// ptrace backend on aarch64 cannot hand the code to the kernel when a tracer
/// thread may be under a seccomp filter, as inside some containers
/// (`UnresolvedRestart::TracerMayBeFiltered`), or when the guest installed a
/// filter of its own (`GuestSeccompFilter`). x86-64's kernel resolves every
/// code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnresolvedRestartRefusal {
    /// The syscall Detcore answered.
    pub syscall: reverie::syscalls::Sysno,
    /// The restart code it answered it with.
    pub code: Errno,
    /// Why the backend could not let the kernel resolve it.
    pub reason: reverie::UnresolvedRestart,
}

impl std::fmt::Display for UnresolvedRestartRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unresolved restart code refused ({:?}): Detcore answered {} with {}, which the \
             backend could not hand to the kernel to resolve, and Linux never returns to a \
             program. Whether a run meets this depends on the host: on aarch64 the backend \
             cannot hand the code over when a tracer thread may be under a seccomp filter \
             (TracerMayBeFiltered) or the guest installed one (GuestSeccompFilter). \
             --allow-unsupported-syscalls gives the guest EINTR instead",
            self.reason, self.syscall, self.code
        )?;
        if matches!(self.reason, reverie::UnresolvedRestart::TracerMayBeFiltered) {
            write!(
                f,
                ". Hermit's threads are under a seccomp filter when Hermit inherited one, \
                 as a run that --unsafe-ignore-host-seccomp admits does: run Hermit where it \
                 inherits no filter to let the kernel resolve the code"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for UnresolvedRestartRefusal {}

/// Detcore's answer to a restart code its backend could not hand to the kernel
/// (`Tool::handle_unresolved_restart`): an [`UnresolvedRestartRefusal`] that
/// ends the run, unless `Config::allow_unresolved_restart_codes` admits it;
/// then `EINTR`, Linux's result for an interrupted call that does not
/// restart, never the code itself, after the same refusal is logged as a
/// warning.
pub fn unresolved_restart_answer(
    config: &Config,
    syscall: reverie::syscalls::Sysno,
    code: Errno,
    reason: reverie::UnresolvedRestart,
) -> Result<i64, Error> {
    let refusal = UnresolvedRestartRefusal {
        syscall,
        code,
        reason,
    };
    if !config.allow_unresolved_restart_codes {
        error!("[detcore] {refusal}");
        return Err(Error::Tool(anyhow::Error::new(refusal)));
    }
    warn!("[detcore] {refusal}; admitted, the guest gets EINTR");
    Err(Errno::EINTR.into())
}

/// The cases Detcore cannot decide the outcome of a restart code in under
/// a pending temporary mask's restore ([`linux_mask_restore_outcome`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UndecidableRestart {
    /// `ERESTARTSYS` for a signal with a handler: the outcome hangs on the
    /// handler's `SA_RESTART`, which procfs does not show. Linux never
    /// returns the code with a restore pending.
    ErestartsysWithHandlerUnderPendingRestore,
    /// A signal to deliver that the mask in effect blocks: the kernel would
    /// queue it again rather than deliver it. A held signal was let through
    /// by the mask in effect when it was taken; a later mask-swapping
    /// injection that blocks it and is interrupted leaves a new restore
    /// pending under its own mask.
    DeliveredSignalBlockedUnderPendingRestore,
}

impl UndecidableRestart {
    fn explanation(self) -> &'static str {
        match self {
            UndecidableRestart::ErestartsysWithHandlerUnderPendingRestore => {
                "-ERESTARTSYS with a handler, whose outcome hangs on SA_RESTART, which the \
                 backend cannot read"
            }
            UndecidableRestart::DeliveredSignalBlockedUnderPendingRestore => {
                "the mask in effect blocks the signal to deliver, which the kernel would \
                 queue again"
            }
        }
    }
}

/// Detcore's refusal of a restart code it answered a syscall with while a
/// temporary signal mask's restore is pending and a signal is held for the
/// resume, in a case whose outcome it cannot decide ([`UndecidableRestart`]).
/// It ends the run unless `Config::allow_unresolved_restart_codes`
/// (`--allow-unsupported-syscalls`) admits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartOutcomeRefusal {
    /// The syscall Detcore answered.
    pub syscall: reverie::syscalls::Sysno,
    /// The restart code it answered it with.
    pub code: Errno,
    /// Why its outcome cannot be decided.
    pub reason: UndecidableRestart,
}

impl std::fmt::Display for RestartOutcomeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "restart code refused ({:?}): Detcore answered {} with {} while a temporary signal \
             mask's restore is pending and a signal is held: {}. --allow-unsupported-syscalls \
             gives the guest EINTR instead",
            self.reason,
            self.syscall,
            self.code,
            self.reason.explanation()
        )
    }
}

impl std::error::Error for RestartOutcomeRefusal {}

fn signal_bit(signal: i32) -> u64 {
    1u64 << (signal - 1)
}

/// Whether a handler runs at the resume the facts describe: `get_signal`
/// takes the delivered signal unless the mask in effect blocks it (then the
/// kernel queues it again, `ptrace_signal`, kernel/signal.c:2591-2632 at
/// v6.12.9), then, while none has a handler, the pending signals the mask in
/// effect lets through. SIGKILL and SIGSTOP never run one.
pub fn mask_restore_handler_runs(facts: &reverie::PendingMaskRestore) -> bool {
    let unrunnable = signal_bit(libc::SIGKILL) | signal_bit(libc::SIGSTOP);
    let runs = |signals: u64| signals & facts.caught & !facts.mask_in_effect & !unrunnable != 0;
    facts
        .delivered
        .is_some_and(|signal| runs(signal_bit(signal)))
        || runs(facts.pending)
}

/// The outcome Linux's `do_signal` takes for the restart code the facts
/// name (arch/arm64/kernel/signal.c:1395-1464 at v6.12.9): with a handler,
/// `-EINTR` for `ERESTARTNOHAND` and `ERESTART_RESTARTBLOCK` and a restart for
/// `ERESTARTNOINTR`; with none, a restart for every code. Refuses the two
/// cases it cannot decide ([`UndecidableRestart`]).
pub fn linux_mask_restore_outcome(
    facts: &reverie::PendingMaskRestore,
) -> Result<reverie::MaskRestoreOutcome, UndecidableRestart> {
    if let Some(signal) = facts.delivered
        && facts.mask_in_effect & signal_bit(signal) != 0
    {
        return Err(UndecidableRestart::DeliveredSignalBlockedUnderPendingRestore);
    }
    let handler_runs = mask_restore_handler_runs(facts);
    match facts.code {
        Errno::ERESTARTNOHAND | Errno::ERESTART_RESTARTBLOCK if handler_runs => {
            Ok(reverie::MaskRestoreOutcome::Interrupted { handler_runs })
        }
        Errno::ERESTARTSYS if handler_runs => {
            Err(UndecidableRestart::ErestartsysWithHandlerUnderPendingRestore)
        }
        _ => Ok(reverie::MaskRestoreOutcome::Restart { handler_runs }),
    }
}

/// Detcore's outcome for a restart code under a pending temporary mask's
/// restore, with a signal held for the resume
/// (`Tool::resolve_restart_under_pending_mask_restore`): Linux's
/// ([`linux_mask_restore_outcome`]). A case that cannot decide is refused by
/// name ([`RestartOutcomeRefusal`]), which ends the run, unless
/// `Config::allow_unresolved_restart_codes` admits it; then `EINTR`, after
/// the same refusal is logged as a warning.
pub fn pending_mask_restore_outcome(
    config: &Config,
    facts: &reverie::PendingMaskRestore,
) -> Result<reverie::MaskRestoreOutcome, Error> {
    let reason = match linux_mask_restore_outcome(facts) {
        Ok(outcome) => return Ok(outcome),
        Err(reason) => reason,
    };
    let refusal = RestartOutcomeRefusal {
        syscall: facts.syscall,
        code: facts.code,
        reason,
    };
    if !config.allow_unresolved_restart_codes {
        error!("[detcore] {refusal}");
        return Err(Error::Tool(anyhow::Error::new(refusal)));
    }
    warn!("[detcore] {refusal}; admitted, the guest gets EINTR");
    Ok(reverie::MaskRestoreOutcome::Interrupted {
        handler_runs: mask_restore_handler_runs(facts),
    })
}

/// The name an admitted restart code is listed under in the end-of-run
/// unsupported-syscall report (`tool_global::report_unsupported_name`).
fn admitted_restart_name(syscall: reverie::syscalls::Sysno, refusal: &str) -> String {
    format!("{syscall} (restart code refused: {refusal})")
}

pub use finalization::combine_finalization;
pub use pidfd_self::PidfdSelfQualificationRefusal;
#[cfg(test)]
use rand::RngExt as _;
#[cfg(target_arch = "x86_64")]
use raw_cpuid::CpuIdResult;
#[cfg(target_arch = "x86_64")]
use raw_cpuid::cpuid;
pub use record_or_replay::ChosenBinaryInputRefusal;
pub use record_or_replay::RecordOrReplay;
pub use record_or_replay::admit_chosen_input_stream;
pub use record_or_replay::require_chosen_input_stream;
use reverie::Error;
use reverie::ExitStatus;
use reverie::GlobalRPC;
use reverie::Guest;
use reverie::Pid;
#[cfg(target_arch = "x86_64")]
use reverie::Rdtsc;
#[cfg(target_arch = "x86_64")]
use reverie::RdtscResult;
use reverie::RegDisplay;
use reverie::Signal;
use reverie::Subscription;
use reverie::Tid;
use reverie::TimerSchedule;
use reverie::Tool;
use reverie::UnknownSyscallPolicy;
pub use reverie::process::Namespace;
use reverie::syscalls::CloneFlags;
use reverie::syscalls::Displayable;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::EpollCreate1;
use reverie::syscalls::Errno;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::InotifyInit1;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
pub use scheduler::Priority;
pub use scheduler::ReplayRefusalExitHook;
pub use scheduler::TerminalDeadlockHook;
pub use scheduler::TerminalOutcome;
pub use scheduler::TerminalOutcomeUnwind;
pub use scheduler::TerminalOutcomeUnwindGuard;
pub use scheduler::VirtualTimeoutExitHook;
pub use scheduler::runqueue::DEFAULT_PRIORITY;
pub use scheduler::runqueue::FIRST_PRIORITY;
pub use scheduler::runqueue::LAST_PRIORITY;
pub use scheduler::set_replay_refusal_exit_hook;
pub use scheduler::set_terminal_deadlock_hook;
pub use scheduler::set_virtual_timeout_exit_hook;
pub use syscalls::binder::capture_host_binder_modules;
pub use syscalls::chosen_ids::holder_of as chosen_id_holder;
pub use tool_global::BackendFailureCleanup;
pub use tool_global::GlobalState;
pub use tool_global::SyscallObservationGap;
use tool_global::ThreadDeregistration;
use tool_global::acknowledge_robust_list_exit_time;
pub use tool_global::cancel_exec;
use tool_global::create_child_thread;
use tool_global::create_vfork_child_thread;
use tool_global::deregister_thread;
pub use tool_global::format_unsupported_syscall_warning;
pub use tool_global::native_exec as native_exec_control;
pub use tool_global::prepare_exec;
use tool_global::report_unsupported_syscall;
use tool_global::robust_list_wakes_after_exec;
use tool_global::robust_list_wakes_after_exit;
pub use tool_global::shared_open_file_reply;
pub use tool_global::shared_open_file_request;
pub use tool_local::initial_resource_limit;

fn select_thread_exit_detpid(
    thread_detpid: Option<DetPid>,
    process_detpid: DetPid,
) -> (DetPid, bool) {
    match thread_detpid {
        Some(detpid) => (detpid, false),
        None => (process_detpid, true),
    }
}

fn select_thread_start_detpid(thread_detpid: Option<DetPid>, guest_pid: Pid) -> DetPid {
    thread_detpid.unwrap_or_else(|| DetPid::from_raw(guest_pid.into()))
}

/// What a stop of a thread did with a copy of the standard `signal` (`kept`:
/// resumed into the thread, or else dropped), for the scheduler's record of
/// copies Linux discarded when they were sent (`scheduler::discarded_at_send`,
/// <https://github.com/rrnewton/hermit/issues/4293>). `read_state` reads,
/// after the stop, the thread's queues and its mask, which decides whether a
/// kept copy is requeued at the resume (`ptrace_signal`); the caller names
/// where it reads them. `None` for a signal the record does not track, or a
/// state that cannot be read, which changes nothing.
fn consumed_signal_control(
    read_state: impl FnOnce() -> Result<syscalls::KernelSignalState, Errno>,
    signal: i32,
    kept: bool,
) -> Option<scheduler::discarded_at_send::DiscardedSignalControl> {
    use scheduler::discarded_at_send::Consumption;
    use scheduler::discarded_at_send::DiscardedSignalControl;
    if !(1..32).contains(&signal) {
        return None;
    }
    let state = read_state().ok()?;
    let bit = scheduler::kernel_signal_bit(signal);
    let how = if kept {
        Consumption::KeptResume {
            blocked: state.blocked & bit != 0,
        }
    } else {
        Consumption::Dropped
    };
    Some(DiscardedSignalControl::Consumed {
        signal,
        how,
        thread_holds: state.thread_pending & bit != 0,
        process_holds: state.shared_pending & bit != 0,
    })
}

fn thread_start_needs_registration(
    is_root_process: bool,
    past_first_execve: bool,
    dettid: DetTid,
    detpid: DetPid,
) -> bool {
    dettid == detpid && (is_root_process || !past_first_execve)
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-644): Review the typed fail-closed backend signal.
/// Identifies an unsupported syscall that a backend must terminate without unwinding.
#[derive(Debug)]
pub struct UnsupportedSyscallError(pub Sysno);

impl std::fmt::Display for UnsupportedSyscallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "unsupported syscall: {:?}", self.0)
    }
}

impl std::error::Error for UnsupportedSyscallError {}
pub use fd::OpenFileLease;
pub use fd::OpenFileModel;
pub use fd::SharedOpenFileChannel;
pub use fd::SharedOpenFileError;
pub use fd::install_shared_open_file_channel;
pub use shared_open_files::ChunkedOpenFileChannel;
pub use shared_open_files::OpenFileControl;
pub use shared_open_files::OpenFileControlReply;
pub use shared_open_files::OpenFileControlTransport;
pub use tool_local::Detcore;
pub use tool_local::FileMetadata;
/// Returns whether the audited runtime policy classifies `sysno` as unsupported.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-644): Review the copied-DBT-child classification surface.
pub fn is_unsupported_syscall(sysno: Sysno) -> bool {
    matches!(
        syscall_classification::classify_syscall(sysno),
        syscall_classification::SyscallClassification::Unsupported
    )
}

/// Every syscall in the pinned x86_64 table, including the final entry.
///
/// Backends that sweep the classification table must use this rather than
/// `Sysno::iter()`, which stops one short and silently drops the last row.
pub fn all_pinned_syscalls() -> impl Iterator<Item = Sysno> {
    syscall_classification::all_pinned_syscalls()
}

/// Returns whether the audited runtime policy classifies `sysno` as
/// `Determinized` — that is, Detcore either models the syscall with a handler
/// or applies an explicit deterministic refusal policy to it.
///
/// This is the complement of the refusal boundary below. A backend that
/// executes guest syscalls outside `handle_syscall_event` needs BOTH: the
/// refusal set tells it which syscalls to answer with a fixed errno, and this
/// predicate tells it which syscalls Detcore claims to determinize at all.
/// Running a `Determinized` syscall natively is a determinism hole even when it
/// is not in the refusal set, because the modelling that makes it deterministic
/// lives in a handler the backend never entered.
pub fn is_determinized_syscall(sysno: Sysno) -> bool {
    matches!(
        syscall_classification::classify_syscall(sysno),
        syscall_classification::SyscallClassification::Determinized
    )
}

/// Returns whether `sysno` is a kernel-keyring syscall (`add_key`,
/// `request_key`, `keyctl`) that Detcore hides behind a deterministic
/// `CONFIG_KEYS`-absent boundary under the default fail-closed policy.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-916): Exposed so the copied-DBT-child policy can preserve
// the same keyring isolation boundary that the reclassification (PR-848) moved
// out of the Unsupported set.
pub fn is_kernel_keyring_syscall(sysno: Sysno) -> bool {
    syscall_classification::is_kernel_keyring_syscall(sysno)
}

/// Returns whether Detcore deterministically refuses `sysno` with a fixed
/// errno when the fail-closed policy is active, without consulting the host.
///
/// A backend that lets a guest execute a syscall outside Detcore's
/// `handle_syscall_event` dispatcher consults this to enforce the same fixed
/// refusal the ptrace path enforces. The only production consumer is the DBT
/// copied pre-exec child policy in `detcore-dbt`, which runs without a Detcore
/// tool; the KVM backend, like ptrace, delivers these syscalls to
/// `handle_syscall_event`. It deliberately excludes emulated / no-op /
/// host-forwarding families (credential no-ops, `timer_create`, AF_UNIX
/// autobind), because fail-closing a copied child for those would diverge from
/// the ptrace path rather than match it.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-978): Review the copied-DBT-child deterministic-refusal surface.
pub fn is_deterministically_refused_syscall(sysno: Sysno) -> bool {
    syscall_classification::is_deterministically_refused_syscall(sysno)
}

/// Returns whether Detcore answers `sysno` from state it keeps itself rather
/// than from the kernel (the UTS namespace's host and domain names). A
/// backend that executes a guest syscall outside `handle_syscall_event`
/// cannot reach that state, so it must fail closed for these, whatever the
/// policy: the only consumer is the DBT copied pre-exec child policy, as for
/// [`is_deterministically_refused_syscall`]. The ptrace and KVM backends
/// deliver them to `handle_syscall_event`.
pub fn is_detcore_kept_state_syscall(sysno: Sysno) -> bool {
    syscall_classification::is_detcore_kept_state_syscall(sysno)
}

/// Returns whether `sysno` reads the state [`is_detcore_kept_state_syscall`]
/// names, which Detcore answers from its record rather than the kernel
/// (`uname`). A backend that executes a guest syscall outside
/// `handle_syscall_event` reads the kernel's names instead, so it refuses
/// these where determinism is claimed: the only consumer is the DBT copied
/// pre-exec child policy, under `--strict`.
pub fn is_detcore_kept_state_read_syscall(sysno: Sysno) -> bool {
    syscall_classification::is_detcore_kept_state_read_syscall(sysno)
}

/// Returns whether `sysno` is refused by the default fail-closed policy but
/// forwarded under the explicit compatibility opt-out. The legacy
/// `strict_only` name is retained for API compatibility.
pub fn is_strict_only_deterministic_refusal_syscall(sysno: Sysno) -> bool {
    syscall_classification::is_strict_only_deterministic_refusal_syscall(sysno)
}

use tool_local::PosixTimers;
use tool_local::ProcessCpuTime;
pub use tool_local::ThreadState;
pub use tool_local::ThreadStats;
pub use tool_local::thread_rng_from_parent;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::trace;
use tracing::warn;
pub use types::DetTid;
use types::*;
pub use util::punch_out_print;

use crate::resources::InstructionOffset;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::scheduler::itimer_coalesce::GuestSigalrmTarget;
use crate::syscall_classification::SyscallClassification;
use crate::syscall_classification::UnshareAnswer;
use crate::syscall_classification::classify_syscall;
use crate::syscall_classification::is_credential_identity_noop_syscall;
use crate::syscall_classification::is_futex2_enosys_syscall;
use crate::syscall_classification::is_host_kernel_probe_syscall;
use crate::syscall_classification::is_host_security_identity_probe_syscall;
use crate::syscall_classification::is_landlock_sandbox_syscall;
use crate::syscall_classification::is_memory_policy_syscall;
use crate::syscall_classification::is_mount_introspection_enosys_syscall;
use crate::syscall_classification::is_mount_ns_admin_refused_syscall;
use crate::syscall_classification::is_optional_memory_feature_syscall;
use crate::syscall_classification::is_ownership_change_noop_syscall;
use crate::syscall_classification::is_perf_event_enosys_syscall;
use crate::syscall_classification::is_privileged_admin_refused_syscall;
use crate::syscall_classification::is_privileged_observation_refused_syscall;
use crate::syscall_classification::is_process_isolation_refused_syscall;
use crate::syscall_classification::is_remap_file_pages_enosys_syscall;
use crate::syscall_classification::is_unimplemented_enosys_syscall;
use crate::syscall_classification::is_unsupported_async_ipc_syscall;
use crate::syscall_classification::is_zero_copy_pipe_syscall;
use crate::syscall_classification::unshare_answer;
use crate::syscalls::helpers::with_guest_rip;
use crate::syscalls::helpers::with_guest_time;
#[cfg(target_arch = "x86_64")]
use crate::syscalls::time::guest_clock_time;
use crate::tool_global::resource_request;
use crate::tool_global::trace_schedevent;
use crate::tool_global::trace_schedevent_with_access;
use crate::tool_global::unrecoverable_shutdown;
use crate::types::SigWrapper;

#[macro_use]
extern crate bitflags;

/// Report that thread `tid` ran `delta_rcbs` branches since its last handler,
/// to clock value `clock_value`, past the `last_timer` its timer was armed
/// for, which made the timer due at Reverie clock value `rcb_target`. The
/// report is keyed by thread and target, the pair a Reverie report of the same
/// event names (`skid_overshoots`), and counted in Reverie's count of reports,
/// where it also stands for an overshoot no Reverie site saw.
#[cold]
fn report_rcb_overshoot(
    panic_on_rcb_overshoot: bool,
    tid: reverie::Tid,
    rcb_target: u64,
    clock_value: u64,
    delta_rcbs: u64,
    last_timer: u64,
) {
    let message = format!(
        "{} prehook: PMU RCB overshoot! Clock_value: {}. Stepped forward {} RCBs, but should have trapped at {} (tid={} rcb_target={})",
        reverie::SKID_OVERSHOOT_MARKER,
        clock_value,
        delta_rcbs,
        last_timer,
        tid,
        rcb_target
    );
    if panic_on_rcb_overshoot {
        panic!("{}", message);
    }
    skid_overshoots::record_rcb_overshoot_report(skid_overshoots::RcbOvershootReport {
        tid,
        rcb_target,
    });
    reverie::record_skid_overshoot();
    error!("{}", message);
}

/// Where a replayed timeslice's timer is armed (`post_handler_hook`).
#[derive(Debug, PartialEq, Eq)]
enum ReplayTimer {
    /// At this absolute PMU branch count: the recorded offset's branch
    /// target, or the recorded end of a timeslice without an offset.
    Recorded(u64),
    /// The thread is already at or past this recorded offset's branch
    /// target (`report_replay_inside_offset`).
    InsideOffset(InstructionOffset),
}

fn replay_timer_target(
    offset: Option<InstructionOffset>,
    replay_rcb_end: u64,
    current: u64,
) -> ReplayTimer {
    match offset {
        Some(offset) if offset.rcb_target > current => ReplayTimer::Recorded(offset.rcb_target),
        Some(offset) => ReplayTimer::InsideOffset(offset),
        None => ReplayTimer::Recorded(replay_rcb_end),
    }
}

/// A replay of a timeslice recorded with an instruction offset found the
/// thread at `current` PMU branches, at or past the recorded branch target.
/// Nothing in the original run stopped the thread between that target and
/// its delivery point, so only a stop whose place host timing decided can
/// have done so here, and the recorded point can no longer be reached: fail
/// closed with the retryable skid marker, as a late PMU interrupt does. The
/// caller then arms the next branch without the offset.
#[cold]
fn report_replay_inside_offset(
    panic_on_rcb_overshoot: bool,
    offset: InstructionOffset,
    current: u64,
) {
    let message = format!(
        "{} posthook: replay stopped the thread at PMU RCB {} inside a recorded instruction \
         offset (+{} steps past RCB {})",
        reverie::SKID_OVERSHOOT_MARKER,
        current,
        offset.instructions,
        offset.rcb_target
    );
    if panic_on_rcb_overshoot {
        panic!("{}", message);
    }
    reverie::record_skid_overshoot();
    error!("{}", message);
}

/// Whether the clock passed the point the last timer was armed for:
/// `last_timer` branches, plus, for a timer armed `instruction_offset` single
/// steps past its branch target (`--chaos-instruction-offset`), at most one
/// more branch per step.
fn rcb_timer_overshot(delta_rcbs: u64, last_timer: u64, instruction_offset: u64) -> bool {
    delta_rcbs > last_timer.saturating_add(instruction_offset)
}

/// The branches from `now` to the point the last handler armed the thread's
/// timer for: `armed` branches past `committed`, that handler's clock value
/// (`keep_timer_across_dropped_signal`). At least one: a stop at or past the
/// point fires the event at once, where the backend records any overshoot.
/// Timeslice ends processed without a stop (`Detcore::catch_up_lone_slice_ends`),
/// counted for the run summary (`PreemptionSummary::stopless_slice_ends`).
/// Process-wide: a run reports its growth since it started, so two runs in
/// one process at the same time would each count both.
pub(crate) static STOPLESS_SLICE_ENDS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// How far ahead, in retired conditional branches, the backstop timer of a
/// thread running alone fires at the earliest (`arm_lone_backstop`): 20 ms of
/// virtual time at the default clock multiplier. A stop this rare costs
/// nothing next to the slice ends it replaces at small `--max-timeslice`
/// values, and it bounds how long a host input waits for a scheduler turn.
const LONE_BACKSTOP_RCBS: u64 = 2_000_000;

/// Arm the timer of a thread running alone: an imprecise one, at least
/// [`LONE_BACKSTOP_RCBS`] ahead and never before the pending slice end
/// (`rcbs_to_end` away), so it adds no stop a stop at every end would not.
/// It ends no slice. Its event processes the slice ends the thread ran past
/// (`Detcore::catch_up_lone_slice_ends`) and arms the next timer, so a long
/// stretch without a syscall still enters Detcore now and then. Where it
/// lands does not matter: each end is processed at its own branch count.
fn arm_lone_backstop<G, T>(guest: &mut G, rcbs_to_end: u64)
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    guest
        .set_timer(TimerSchedule::Rcbs(LONE_BACKSTOP_RCBS.max(rcbs_to_end)))
        .expect("Failed to set timer");
}

/// Stop skipping the pending slice end of a thread that no longer runs
/// alone (a reply without `GlobalResponse::WithLoneGrant`): arm the precise
/// timer for it, as the post-hook arms it for a thread that never ran alone.
/// The counter has not passed it: every callback first processes the ends
/// the thread ran past.
pub(crate) fn stop_skipping_lone_slice_end<G, T>(guest: &mut G)
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let Some(end) = guest.thread_state_mut().lone_slice_end.take() else {
        return;
    };
    let now = guest.read_clock().expect("Couldn't read clock");
    assert!(
        end > now,
        "a slice end at branch {end} that the counter ({now}) passed was not processed"
    );
    {
        let thread_state = guest.thread_state_mut();
        let committed = thread_state.committed_clock_value;
        thread_state.last_rcb_timer = Some(end - committed);
        thread_state.last_rcb_timer_is_max = true;
    }
    guest
        .set_timer_precise(TimerSchedule::Rcbs(end - now))
        .expect("Failed to set timer");
}

fn kept_timer_rcbs(committed: u64, armed: u64, now: u64) -> u64 {
    committed.saturating_add(armed).saturating_sub(now).max(1)
}

/// What `keep_timer_across_dropped_signal` does with a timer the stop
/// cancelled (`kept_timer_schedule`).
enum KeptTimer {
    /// Arm this again: it reaches the point the timer was armed for.
    Rearm(TimerSchedule),
    /// The stop came at or past `target`, the branch target of a timer armed
    /// past it (`--chaos-instruction-offset`): during its single steps, at a
    /// point no clock value names.
    InsideOffset { target: u64 },
}

/// The timer that reaches the point the last handler armed: `armed` branches
/// past `committed` (`kept_timer_rcbs`), or, for a timer armed past its
/// branch target, the same target and steps while the clock is short of the
/// target.
fn kept_timer_schedule(
    committed: u64,
    armed: u64,
    offset: Option<InstructionOffset>,
    now: u64,
) -> KeptTimer {
    match offset {
        Some(offset) if now < offset.rcb_target => KeptTimer::Rearm(
            TimerSchedule::RcbsAndInstructions(offset.rcb_target - now, offset.instructions),
        ),
        Some(offset) => KeptTimer::InsideOffset {
            target: offset.rcb_target,
        },
        None => KeptTimer::Rearm(TimerSchedule::Rcbs(kept_timer_rcbs(committed, armed, now))),
    }
}

/// The timer `keep_timer_across_dropped_signal` arms at clock value `now` for
/// `kept`, leaving the thread's armed offset and last timer as that timer's:
/// a timer armed again for the same point keeps both. One re-armed inside its
/// steps (one branch) takes no steps, so it has no offset, and the batch it
/// ends records none (`update_logical_time_rcbs`); its point is one branch
/// past `now`, so the next handler's overshoot check measures against it and
/// does not report again the overshoot this stop has reported.
fn rearm_kept_timer<T>(thread: &mut ThreadState<T>, kept: KeptTimer, now: u64) -> TimerSchedule {
    match kept {
        KeptTimer::Rearm(schedule) => schedule,
        KeptTimer::InsideOffset { .. } => {
            thread.armed_instruction_offset = None;
            thread.last_rcb_timer = Some(now + 1 - thread.committed_clock_value);
            TimerSchedule::Rcbs(1)
        }
    }
}

fn choose_rcb_timer(
    max_rcbs_remaining: u64,
    current_rcbs: u64,
    next_interrupt: Option<u64>,
) -> (u64, bool) {
    if let Some(next_interrupt) = next_interrupt {
        let interrupt_rcbs = next_interrupt - current_rcbs;
        if interrupt_rcbs < max_rcbs_remaining {
            return (interrupt_rcbs, false);
        }
    }
    (max_rcbs_remaining, true)
}

/// What a schedule replay's recorded callback checkpoints decided at one
/// check-in site (`Detcore::replay_callback_checkpoint`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayCheckpoint {
    /// No checkpoint decides here; the slice's own end does.
    Undecided,
    /// The next checkpoint ended the slice here.
    Ended,
    /// The next checkpoint ends the slice later, at a later site of the
    /// running callback.
    EndsLater,
}

impl ReplayCheckpoint {
    /// Whether the checkpoints, not the slice's own end, decide here.
    fn decides(self) -> bool {
        self != Self::Undecided
    }
}

/// The actual callback check-in at which a slice ends, carried into
/// `end_timeslice_with_checkpoint` so that priority-history replay of a
/// callback-annotated record (`Config::annotated_priority_replay`) decides
/// each row that check-in installs from the same callback and site, with
/// freshly observed progress, rather than from the legacy RCB expiry.
#[derive(Clone, Copy)]
struct PriorityCheckin<'a> {
    token: Option<&'a preemptions::callback_history::Token>,
    site: preemptions::callback_history::Site,
}

/// Why this configuration cannot keep the two-phase delivery protocol
/// (`Tool::announce_signal_event`), if it cannot: a part of the commit would
/// file a scheduler request, or would read what only exists after the
/// kernel's dequeue (the thread's queues, or the delivery's siginfo).
///
/// Public because the host's in-guest delivery gate requires `None` on the
/// final prepared configuration (`Config::in_guest_signal_delivery`, D35 of
/// the A5 design), and must ask Detcore rather than restate the rows.
pub fn two_phase_refusal(cfg: &Config) -> Option<&'static str> {
    if scheduler::discarded_at_send::records(cfg) {
        return Some(
            "the record of copies Linux discarded at send reads the thread's queues after the dequeue",
        );
    }
    if cfg.backend.reports_kernel_child_exit_signals {
        return Some("a child-exit SIGCHLD is told apart from the scheduler's copy by its siginfo");
    }
    if cfg.sequentialize_threads && cfg.backend.requires_thread_directed_process_signals {
        return Some("a fatal delivery files its thread group's exit");
    }
    if cfg.target_timeslice.or(cfg.max_timeslice).is_some() {
        return Some("the post-handler hook can end the timeslice");
    }
    if cfg.observes_schedevents() {
        return Some(
            "a recorded or replayed schedule traces the delivery, and a replay can hand off",
        );
    }
    if cfg.pipe_wake_latency_in_effect().is_some() {
        return Some("the post-handler hook can hand the pipe off");
    }
    None
}

/// A5 step 3c.1e A, IR-15: whether delivering `signal` takes its default
/// action (neither a handler nor `SIG_IGN`), as Detcore's copy of the
/// dispositions holds them or else as the kernel reports them, or the backend
/// where guest threads are not host tasks (`read_guest_signal_state`). A
/// thread whose state cannot be read counts as taking the default action, so
/// the IR-15 guard fails closed.
fn delivery_takes_default_action<G, T>(guest: &G, signal: i32) -> bool
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // SIGKILL and SIGSTOP always take their default action: Linux refuses any
    // other action for them (`do_sigaction`), so nothing is read.
    if matches!(signal, libc::SIGKILL | libc::SIGSTOP) {
        return true;
    }
    let bit = crate::syscalls::kernel_sigset_bit(signal);
    match crate::syscalls::signal_shadow::copied_dispositions_for(guest, signal) {
        Some(copied) => (copied.caught | copied.ignored) & bit == 0,
        None => crate::syscalls::read_guest_signal_state(guest)
            .map_or(true, |state| (state.caught | state.ignored) & bit == 0),
    }
}

/// Whether delivering `signal` now runs a handler the guest installed, as
/// Detcore's copy of the dispositions holds them or else as the kernel
/// reports them, or the backend where guest threads are not host tasks
/// (`read_guest_signal_state`; `ThreadState::delivered_since_request`). A
/// thread whose state cannot be read counts as running one, which keeps the
/// continuation; `MAX_SIGRETURN_CONTINUATIONS` still bounds it. On KVM the
/// host read was refused, so that fallback decided every delivery Detcore
/// holds no copy for, such as a SIGCHLD to a process that never installed a
/// handler, which then counted as running one.
fn delivery_runs_handler<G, T>(guest: &G, signal: i32) -> bool
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // SIGKILL and SIGSTOP never run a handler (`do_sigaction` refuses one), so
    // nothing is read: on a backend whose callbacks see a SIGKILL (a
    // published parent-death SIGKILL on KVM) the read would be refused.
    if matches!(signal, libc::SIGKILL | libc::SIGSTOP) {
        return false;
    }
    let bit = crate::syscalls::kernel_sigset_bit(signal);
    match crate::syscalls::signal_shadow::copied_dispositions_for(guest, signal) {
        Some(copied) => copied.caught & bit != 0,
        None => crate::syscalls::read_guest_signal_state(guest)
            .map_or(true, |state| state.caught & bit != 0),
    }
}

/// The installed disposition observed before submitting the signal event,
/// from Detcore's copy, or else the kernel's or, where guest threads are not
/// host tasks, the backend's (`read_guest_signal_state`).
/// A replay handoff can let another thread change it before kernel delivery.
/// This metadata never determines the signal's scheduling or continuation.
fn traced_disposition<G, T>(
    guest: &G,
    signal: i32,
) -> detcore_model::access_trace::ObservedSignalDisposition
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let dispositions = match crate::syscalls::signal_shadow::copied_dispositions_for(guest, signal)
    {
        Some(copied) => Some((copied.ignored, copied.caught)),
        None => crate::syscalls::read_guest_signal_state(guest)
            .ok()
            .map(|state| (state.ignored, state.caught)),
    };
    classify_traced_disposition(signal, dispositions)
}

/// Classify the disposition sample used by the signal trace payload.
fn classify_traced_disposition(
    signal: i32,
    dispositions: Option<(u64, u64)>,
) -> detcore_model::access_trace::ObservedSignalDisposition {
    use detcore_model::access_trace::ObservedSignalDisposition;

    let Some((ignored, caught)) = dispositions else {
        return ObservedSignalDisposition::Unknown;
    };
    let bit = crate::syscalls::kernel_sigset_bit(signal);
    if caught & bit != 0 {
        ObservedSignalDisposition::Handler
    } else if ignored & bit != 0 {
        ObservedSignalDisposition::Ignored
    } else {
        ObservedSignalDisposition::Default
    }
}

/// Whether a delivery's turn settles what only a delivery justifies
/// (`Detcore::inbound_turn`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnScope {
    /// A delivery the kernel already dequeued: everything (ptrace's stop).
    Delivery,
    /// An announcement made before the kernel's dequeue
    /// (`Tool::announce_signal_event`): the turn alone; its commit settles
    /// the rest.
    Announcement,
}

/// What returned control to Detcore, as far as ending a timeslice is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckIn {
    /// A syscall, signal, timer, exec or thread start: any expired slice ends.
    Event,
    /// A trapped `rdtsc` or `cpuid` in the middle of user code: see
    /// [`ThreadState::instruction_trap_ends_timeslice`]. Only x86 traps them.
    #[cfg(target_arch = "x86_64")]
    InstructionTrap,
}

/// The feature words the x86-64-v3 table advertises, as `(leaf, subleaf,
/// register, bits)` with registers 0-3 for EAX-EDX, for the CLI's check that
/// the host has every one of them natively
/// (<https://github.com/rrnewton/hermit/issues/4243>). Leaf 0xD, which comes
/// from the host, is not among them.
pub fn v3_feature_words() -> Vec<(u32, u32, usize, u32)> {
    cpuid::v3_feature_words()
}

/// Why a CPU profile configuration cannot run at all, or `None`. Host mode
/// requires CPUID and time virtualization; Detcore answers a v3
/// guest from the qualified host's facts, so a configuration without them is
/// refused rather than given a guessed leaf 0xD. Whether those facts came from
/// a real qualification is Hermit's to check, at its launch functions
/// (`cpu_profile_admission::refuse_unadmitted_launch`), before any backend
/// starts (<https://github.com/rrnewton/hermit/issues/4243>).
pub fn cpu_profile_admission_refusal(cfg: &Config) -> Option<&'static str> {
    use detcore_model::cpu_profile::CpuProfile;
    match cfg.cpu_profile {
        CpuProfile::Auto => Some("auto was not resolved to a named profile before launch"),
        CpuProfile::X86_64V3 if cfg.cpu_profile_host.is_none() => {
            Some("the configuration carries no qualified host facts")
        }
        CpuProfile::HostNoRdrand if !cfg.virtualize_cpuid => {
            Some("CPUID interception is required; remove --no-virtualize-cpuid")
        }
        CpuProfile::HostNoRdrand if !cfg.virtualize_time => {
            Some("virtual time is required for RDTSC/RDTSCP; remove --no-virtualize-time")
        }
        CpuProfile::HostNoRdrand if cfg.cpu_profile_source.is_none() => {
            Some("the configuration carries no admitted host CPUID source CPU")
        }
        _ => None,
    }
}

/// The digest of the CPUID table and bound host xstate facts `cfg` selects,
/// which a recording carries so that replay can refuse a different table
/// (<https://github.com/rrnewton/hermit/issues/4243>).
pub fn virtual_cpuid_digest(cfg: &Config) -> [u8; 32] {
    cpuid::InterceptedCpuid::for_config(cfg).digest(cfg.cpu_profile_host.as_ref())
}

/// Whether Detcore under `cfg` reads the backend's reports of the guest's
/// `rt_sigreturn`, which a gdbserver turns off. A recording and its replays
/// must all answer no, or they could take different signal continuations
/// (`ThreadState::returned_from_sigreturn`).
pub fn observes_sigreturns(cfg: &Config) -> bool {
    syscalls::signal_shadow::observes_sigreturns(cfg)
}

impl<T: RecordOrReplay> Detcore<T> {
    /// A5 step 3c.1e A, IR-15 (Detcore's half): whether the calling thread's
    /// process is the init of a PID namespace it created with `CLONE_NEWPID`
    /// (`Scheduler`'s `pid_namespace_inits`, through
    /// `GlobalRequest::InPidNamespaceInit`), in which case `hook` for
    /// `signal`, a delivery that takes its default action, is refused with a
    /// named WARN. Linux marks such an init `SIGNAL_UNKILLABLE`
    /// (kernel/fork.c:2558-2560 at v6.12): a signal whose action is
    /// `SIG_DFL` is ignored when it is sent, unless blocked
    /// (`sig_task_ignored`, kernel/signal.c:92-94, reached through
    /// `sig_ignored`, :104-120, which keeps a blocked one, :111), and a
    /// blocked one is queued and then discarded at dequeue (`get_signal`,
    /// :2843-2845). SIGKILL and SIGSTOP are ignored the same way unless the
    /// send is forced (`!(force && sig_kernel_only(sig))`, :93): forced when
    /// it comes from an ancestor PID namespace or from the kernel
    /// (`send_signal_locked`, :1217-1224), so whether one reaches the init
    /// depends on its sender, which the hook does not see. No default-action
    /// delivery or death can be predicted for any of them, SIGKILL and
    /// SIGSTOP included. A caught signal is delivered to an init as to any
    /// process.
    /// `unshare(CLONE_NEWPID)` is the other way a process becomes an init
    /// (kernel/fork.c:2558-2560 for its creator's next child): the clone
    /// turn marks that child an init as it marks a `clone(CLONE_NEWPID)`
    /// child (`scheduler::other_namespaces`). Called only under the in-guest
    /// delivery gate.
    async fn pid_namespace_init_refused<G: Guest<Self>>(
        &self,
        guest: &mut G,
        hook: &str,
        signal: i32,
    ) -> bool {
        let dettid = guest.thread_state().dettid;
        if !tool_global::in_pid_namespace_init(guest, dettid).await {
            return false;
        }
        warn!(
            "{}",
            crate::refused_signal_controls::pid_namespace_init_prediction_refused_warning(
                dettid.as_raw(),
                hook,
                signal,
            )
        );
        true
    }

    /// Whether `signal`, passed on to a guest thread without a report, could
    /// have entered a handler the thread's signal-state copy never saw: where
    /// the copy is kept against the kernel's own state, for any signal but
    /// Reverie's preemption signal, SIGKILL and SIGSTOP, which never reach a
    /// guest handler.
    fn copy_misses_unreported(&self, signal: i32) -> bool {
        self.cfg.signal_state_copy
            && self.cfg.sequentialize_threads
            && self.cfg.backend.kernel_signal_state_is_guests
            && signal != reverie::PERF_EVENT_SIGNAL as i32
            && signal != libc::SIGKILL
            && signal != libc::SIGSTOP
    }

    /// Rule 4 for the coalescing ITIMER_REAL: tell the scheduler about a
    /// committed guest SIGALRM send (https://github.com/rrnewton/hermit/issues/4139).
    async fn note_guest_sigalrm<G: Guest<Self>>(&self, guest: &mut G, target: GuestSigalrmTarget) {
        if guest.config().sequentialize_threads {
            crate::tool_global::note_sigalrm_event(
                guest,
                crate::tool_global::GlobalRequest::NoteGuestSigalrm(target),
            )
            .await;
        }
    }

    /// The table Detcore answers a guest's CPUID instruction from. Both the
    /// instruction (`handle_cpuid_event`) and `/proc/cpuinfo` take it from
    /// here, so a CPU profile such as
    /// <https://github.com/rrnewton/hermit/issues/4243> proposes cannot give
    /// the two views different CPUs.
    pub(crate) fn virtual_cpuid(&self) -> cpuid::InterceptedCpuid {
        cpuid::InterceptedCpuid::for_config(&self.cfg)
    }

    /// The procfs files this session renders (`procfs::RenderedFiles`):
    /// `/proc/cpuinfo` among them where the guest's CPUID instruction is
    /// answered from [`Self::virtual_cpuid`], which is where CPUID is
    /// virtualized and the backend delivers the instruction to Detcore.
    ///
    /// Recomputed at each lookup from this run's configuration and the
    /// guest's backend: one capability read, no injected call, and no state
    /// shared with another session in the process. The answer is the same at
    /// every lookup of a run: Reverie arms CPUID interception before the
    /// guest's first callback (ptrace in its post-spawn preinit, before
    /// `handle_thread_start`, and again at each `exec`; KVM from the Tool's
    /// subscription before the first entry; DBT always intercepts), and a new
    /// task takes its parent's.
    pub(crate) fn rendered_files<G: Guest<Self>>(&self, guest: &G) -> procfs::RenderedFiles {
        procfs::RenderedFiles::of(
            self.cfg.virtualize_cpuid,
            guest.has_cpuid_interception(),
            self.cfg.container_mount_table.is_some(),
            !procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend),
        )
    }

    /// The CPUs the machine Detcore presents has in sysfs
    /// (`procfs::SysfsCpus`): `--virtual-cpus` of them, and none with a
    /// `cache` directory where the guest's CPUID instruction is answered from
    /// a virtual table, whose leaf 4 lists no cache
    /// (`InterceptedCpuid::cache_leaves`), as Linux builds no such directory
    /// for that CPU (https://github.com/facebookexperimental/hermit/issues/438).
    /// Where the instruction is answered from the host's CPUID (the
    /// host-no-rdrand profile) or reaches the host (`--no-virtualize-cpuid`, a
    /// backend without CPUID interception), the host's directories stay.
    pub(crate) fn sysfs_cpus<G: Guest<Self>>(&self, guest: &G) -> procfs::SysfsCpus {
        let virtual_table = self.rendered_files(guest).cpuinfo
            && self.cfg.cpu_profile != detcore_model::cpu_profile::CpuProfile::HostNoRdrand;
        procfs::SysfsCpus {
            count: self.cfg.virtual_cpu_count(),
            caches: !(virtual_table && self.virtual_cpuid().cache_leaves() == 0),
        }
    }

    /// Linux's `commit_creds` clears the caller's parent-death signal when a
    /// credential change moves its effective or filesystem user or group id,
    /// or grows its permitted capabilities (`commit_creds::clears_parent_death`,
    /// kernel/cred.c:406-413). The credential setters succeed here as no-ops
    /// under the fixed virtual-root identity, so where the credentials a call
    /// would commit (`CommittedCredentials::after_setter`) differ from the
    /// virtual root's in one of those, Detcore clears the signal it holds for
    /// the caller and disarms the backend's copy, which is nonzero only where
    /// the backend holds a signal Detcore does not (a SIGKILL the ptrace
    /// kernel keeps). A setter never grows the permitted set, so the decision
    /// reads the call's arguments alone, in the caller's turn.
    async fn reset_parent_death_on_credential_change<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
    ) {
        let (sysno, args) = call.into_parts();
        let root = commit_creds::CommittedCredentials::virtual_root(0);
        let committed = root.after_setter(sysno, raw_syscall_args(args));
        if !commit_creds::clears_parent_death(&root, &committed) {
            return;
        }
        tool_global::parent_death_signal(guest, Some(0)).await;
        let disarm = reverie::syscalls::Prctl::new()
            .with_option(libc::PR_SET_PDEATHSIG)
            .with_arg2(0);
        if let Err(error) = guest.inject_with_retry(Syscall::from(disarm)).await {
            warn!(
                "[detcore, dtid {}] {sysno} moved an effective or filesystem id, but the \
                 backend's parent-death signal could not be disarmed: {error}",
                guest.thread_state().dettid
            );
        }
    }

    /// Declares the signal state the run's first image starts with: the
    /// signals whose action is `SIG_IGN` and the signal mask, which Linux
    /// keeps across `execve` from whatever started Hermit
    /// (`detcore_model::summary::InitialSignals`). Hermit does not change
    /// them. They are an input of the run, so they are declared, as read
    /// before the guest runs an instruction: in the compared log, in the
    /// run's summary, and in a recording's metadata, whose replay starts its
    /// guest with the recorded state. Reverie's preemption signal is Hermit's,
    /// not the guest's, and is left out. A backend that cannot report the
    /// state declares it unreadable.
    async fn declare_initial_signals<G: Guest<Self>>(&self, guest: &mut G) {
        let dettid = guest.thread_state().dettid;
        let hermits = crate::signal_state::sigbit(reverie::PERF_EVENT_SIGNAL as i32);
        match crate::syscalls::read_guest_thread_signal_state(guest) {
            Ok(state) => {
                let initial = detcore_model::summary::InitialSignals {
                    ignored: state.ignored & !hermits,
                    blocked: state.blocked & !hermits,
                };
                detlog!(
                    "[detcore, dtid {}] the guest starts with signal state {} (a declared input)",
                    dettid,
                    initial
                );
                tool_global::declare_initial_signals(guest, initial).await;
            }
            Err(errno) => {
                debug!("[detcore, dtid {dettid}] the guest's starting signal state: {errno}");
                detlog!(
                    "[detcore, dtid {}] the guest's starting signal state is unreadable",
                    dettid
                );
            }
        }
    }

    /// Declares the finite CPU-time limits the guest starts under, inherited
    /// from whatever launched hermit (`host_timed_producers::inherited_cpu_limits`),
    /// as read before the guest runs an instruction: an input of the run, in
    /// the compared log, as `ulimit -t` sets it for a CPU-primary test bound.
    /// A run that never reaches one is untouched by it; a SIGXCPU the kernel
    /// sends for one ends the run by name (`Tool::handle_signal_event`).
    /// Nothing is declared under unlimited ones (milestone seat A, item D1).
    fn declare_inherited_cpu_limits<G: Guest<Self>>(guest: &G) {
        if let Some(limits) = crate::host_timed_producers::inherited_cpu_limits() {
            detlog!(
                "[detcore, dtid {}] the guest starts under the CPU-time limits {} (a declared \
                 input): a SIGXCPU the kernel sends for one ends the run by name",
                guest.thread_state().dettid,
                limits
            );
        }
    }

    /// Give this image's descriptor table the session's answer to whether it
    /// renders `/proc/cpuinfo` ([`Self::rendered_files`]), at the image's
    /// first guest callback and before guest code runs, so that a placeholder
    /// the table rediscovered without a guest at hand (an in-guest backend's
    /// image after `exec`) is trusted exactly where the session renders the
    /// file (`FileMetadata::decide_cpuinfo_placeholders`).
    fn decide_cpuinfo_placeholders<G: Guest<Self>>(&self, guest: &G) -> Result<(), Errno> {
        let rendered = self.rendered_files(guest).cpuinfo;
        let mut metadata = guest.thread_state().file_metadata.lock().unwrap();
        // The run's `--proc` level too, which a table restored across `exec`
        // does not carry (`FileMetadata::note_proc_level`).
        metadata.note_proc_level(self.cfg.proc_level);
        metadata.decide_cpuinfo_placeholders(rendered)
    }

    /// Signal phase 1, step I4 (design section 4, "The commit"): when the
    /// caller's process holds a SIGALRM entry that is due for it, run the
    /// signal pipeline ptrace runs at a signal-delivery stop (step 2), take
    /// the entry inside that pipeline's `InboundSignal` turn (step 3), and
    /// hand the delivery to the backend (steps 4 to 8). An entry taken that
    /// the backend cannot deliver is a determinism loss.
    ///
    /// `before_syscall` is the I4 addendum's point c: the delivery happens at
    /// the current syscall's entry and the syscall, not yet run, starts again
    /// after the handler. Returns whether a delivery was handed to the
    /// backend; at a syscall's entry the caller then must not run the syscall.
    ///
    /// `completed` is the syscall's result at its completion (None at its
    /// entry): the signal pipeline then reads the completed register
    /// projection (design section 4).
    async fn deliver_due_sigalrm<G: Guest<Self>>(
        &self,
        guest: &mut G,
        before_syscall: bool,
        completed: Option<i64>,
    ) -> bool {
        if !tool_global::sigalrm_refuses(guest, tool_global::SigalrmControl::DueEntry).await {
            return false;
        }
        if let Some(result) = completed {
            let entry = guest.regs().await;
            guest.thread_state_mut().signal_register_projection =
                Some(arch::completed_syscall_projection(entry, result));
        }
        let pipeline = self.handle_signal_event(guest, Signal::SIGALRM).await;
        guest.thread_state_mut().signal_register_projection = None;
        let delivering = matches!(pipeline, Ok(Some(_)));
        // A suppressed signal's entry is dropped and nothing is delivered.
        if !tool_global::sigalrm_refuses(guest, tool_global::SigalrmControl::TakeEntry).await
            || !delivering
        {
            return false;
        }
        let info = scheduler::discarded_at_send::itimer_real_siginfo();
        let target = reverie::SignalTarget::Process { pid: guest.pid() };
        let delivered = match reverie::SignalEvent::new(libc::SIGALRM, info, target) {
            Ok(event) if before_syscall => guest
                .defer_signal_delivery_before_syscall(event)
                .await
                .is_ok(),
            Ok(event) => guest.defer_signal_delivery(event).await.is_ok(),
            Err(_) => false,
        };
        if !delivered {
            self.stop_after_sigalrm_loss(guest).await;
        }
        if before_syscall {
            // Faithful in its position relative to the guest's syscalls, but
            // not in the interrupted registers the handler sees: recorded as a
            // determinism loss, so verification refuses the run rather than
            // compare it (round 4 of the I4 review; the faithful alternative
            // is a delivery from the trampoline's return, before the syscall
            // instruction runs).
            tool_global::sigalrm_refuses(
                guest,
                tool_global::SigalrmControl::EntryDeliveryUnfaithful,
            )
            .await;
        }
        delivered
    }

    /// A SIGALRM entry this thread took cannot be delivered (or its virtual
    /// mask cannot be read): record the determinism loss in the coordinator,
    /// where the verifier reads it, and stop the process before any guest
    /// instruction runs. Linux would have delivered the signal; continuing
    /// would run the guest as if it never fired.
    ///
    /// The stop is the backend's `exit_group`, not `std::process::exit`: under
    /// in-guest LiteInst the latter is the guest's own `exit`, which runs the
    /// guest's `atexit` handlers and ELF finalizers.
    async fn stop_after_sigalrm_loss<G: Guest<Self>>(&self, guest: &mut G) -> ! {
        tool_global::sigalrm_refuses(guest, tool_global::SigalrmControl::DeliveryLost).await;
        guest_log::flush_unsent();
        match guest
            .tail_inject(
                reverie::syscalls::ExitGroup::new()
                    .with_status(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            )
            .await {}
    }

    /// Signal phase 1: before a callback can file a scheduler request, make
    /// the scheduler's SIGALRM-blocked bit match the runtime's virtual mask. A
    /// handler's start and return change that mask with no syscall, so the bit
    /// may be stale at any callback (a syscall, or a trapped instruction whose
    /// hooks may end a timeslice). Reads the runtime's virtual bit (one query
    /// it answers from its virtual state) and publishes it when it differs from
    /// the bit this thread last published, inside the thread's turn (no
    /// firing commits while it holds it). Returns the bit.
    async fn sync_sigalrm_eligibility<G: Guest<Self>>(&self, guest: &mut G) -> bool {
        let Ok(blocked) = crate::syscalls::virtual_sigalrm_blocked(guest).await else {
            self.stop_after_sigalrm_loss(guest).await
        };
        if blocked != guest.thread_state().sigalrm_blocked_published {
            tool_global::sigalrm_refuses(
                guest,
                tool_global::SigalrmControl::PublishBlocked(blocked),
            )
            .await;
            guest.thread_state_mut().sigalrm_blocked_published = blocked;
        }
        blocked
    }

    /// Publish the posthook happens-before anchors the current syscall entry
    /// reached at its prehook, now that `res` is the result the guest will
    /// get: after the last observer that can replace it, on every path that
    /// returns a guest result, including an observer's own final errno (the
    /// Codex review of https://github.com/rrnewton/hermit/pull/4048). Which
    /// results are a completion is decided by [`posthook_checkpoint`]; the
    /// pending names are consumed either way.
    ///
    /// `interrupted` is the restart code of a wait a default-fatal signal
    /// ended under the in-guest delivery gate (`wait_end_checkpoint`, A5
    /// design D40 and IR-2): the guest never resumes after such a call, as on
    /// ptrace, so the anchors fire as interrupted with that code, although the
    /// guest's result is `-EINTR`.
    async fn publish_posthook_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        count: u64,
        res: &Result<i64, Error>,
        interrupted: Option<Errno>,
    ) {
        let posthook = std::mem::take(&mut guest.thread_state_mut().stats.hb_pending_posthook);
        let interrupted = interrupted.map(|code| Err(Error::Errno(code)));
        if let Some(checkpoint) =
            posthook_checkpoint(count, posthook, interrupted.as_ref().unwrap_or(res))
        {
            let request = guest.thread_state().mk_request(checkpoint, Permission::R);
            resource_request(guest, request).await;
        }
    }

    /// Publish the posthook checkpoint for a syscall that ends with
    /// `res` instead of its result, and complete it with that result.
    /// Boxed at its post-dispatch call sites so those rare error paths
    /// do not grow every syscall's future
    /// (`hot_path_futures_stay_small`).
    /// The end of a syscall a guest seccomp filter did not allow
    /// (`guest_seccomp`), which never ran: what the end of
    /// `handle_syscall_event` does for any call's result, less what only a
    /// call that ran can need (its waits, its descriptors, its buffers).
    async fn finish_seccomp_skipped_call<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        res: Result<i64, Error>,
        count: u64,
        injected_at_entry: Option<u64>,
        boundary_token: Option<preemptions::callback_history::Token>,
    ) -> Result<i64, Error> {
        syscall_histogram::finish::<T, _>(guest, call.number(), &res, injected_at_entry);
        let finished = match &res {
            Ok(value) => Some(*value),
            Err(Error::Errno(errno)) => Some(-i64::from(errno.into_raw())),
            Err(_) => None,
        };
        if let Some(result) = finished {
            guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::Return {
                syscall: call.number() as i64,
                result,
            });
        }
        let dettid = guest.thread_state().dettid;
        detlog!(
            event = crate::detlog::DetLogEvent::SyscallResult {
                finished_syscall_number: count,
            };
            "[syscall][detcore, dtid {}] finish syscall #{}: {} = {:?}",
            dettid,
            count,
            display_syscall_finished(call, &guest.memory(), &res),
            res
        );
        if self.cfg.sequentialize_threads && self.cfg.observes_schedevents() {
            let access = self.access_trace_exit(guest, call, finished, None);
            trace_schedevent_with_access(
                guest,
                with_guest_time(
                    guest,
                    SchedEvent::syscall(dettid, call.number(), SyscallPhase::Posthook),
                ),
                true,
                access,
            )
            .await;
        }
        self.publish_posthook_checkpoint(guest, count, &res, None)
            .await;
        guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
        self.complete_syscall(guest, call, res).await
    }

    async fn complete_after_posthook<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        count: u64,
        res: Result<i64, Error>,
        interrupted: Option<Errno>,
    ) -> Result<i64, Error> {
        self.publish_posthook_checkpoint(guest, count, &res, interrupted)
            .await;
        self.complete_syscall(guest, call, res).await
    }

    /// A5 step 3c.1c, D40: resolve a `WaitSignalEnd::BehindCaught` end, in
    /// the thread's own turn (`wait_end_checkpoint`), by reading the caught
    /// actions Linux's delivery loop sets up, one query `rt_sigaction` each,
    /// in the loop's order and only while a later delivery could still end
    /// the process (`DequeueWalk::resolve`). A loop it cannot decide files a
    /// named stopping refusal (D49), which ends the run under the gate:
    /// HERMIT_CAUGHT_ACTION_UNREADABLE for an action it cannot read,
    /// HERMIT_SIGNAL_RESET_TO_STOP for an instance reset to a stop,
    /// HERMIT_REALTIME_INSTANCES_UNKNOWN for a real-time signal whose queued
    /// instances would meet its reset default. Were it to return, the end is
    /// `Fatal`.
    async fn resolve_wait_end<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        walk: crate::wait_signal_end::DequeueWalk,
    ) -> crate::wait_signal_end::WaitSignalEnd {
        let mut actions: Vec<(i32, Option<crate::wait_signal_end::CaughtAction>)> = Vec::new();
        let resolved = loop {
            let mut missing = None;
            let resolved =
                walk.resolve(
                    |signal| match actions.iter().find(|(known, _)| *known == signal) {
                        Some((_, action)) => *action,
                        None => {
                            missing.get_or_insert(signal);
                            None
                        }
                    },
                );
            match (resolved, missing) {
                (Err(_), Some(signal)) => {
                    let action = crate::syscalls::helpers::caught_action(guest, signal)
                        .await
                        .ok();
                    actions.push((signal, action));
                }
                (resolved, _) => break resolved,
            }
        };
        use crate::refused_signal_controls as refusals;
        use crate::wait_signal_end::WalkRefusal;
        let caller = guest.thread_state().dettid.as_raw();
        let name = call.number().name();
        let (reason, signal) = match resolved {
            Ok(end) => return end,
            Err(WalkRefusal::ActionUnknown { caught, behind }) => (
                refusals::caught_action_unreadable_refusal(name, caught, behind, caller),
                behind,
            ),
            Err(WalkRefusal::ResetToStop { signal }) => (
                refusals::signal_reset_to_stop_refusal(name, signal, caller),
                signal,
            ),
            Err(WalkRefusal::RealtimeInstances { signal }) => (
                refusals::realtime_instances_unknown_refusal(name, signal, caller),
                signal,
            ),
        };
        tracing::error!("{}", reason);
        crate::tool_global::stopping_refusal(guest, reason).await;
        crate::wait_signal_end::WaitSignalEnd::Fatal(signal)
    }

    /// The restart checkpoint (A5 step 3c.1c, design D40, with IR-2's
    /// placement): run straight after the dispatch `match`, before every
    /// observer of the result (`fail_on_tool_decided_injection`,
    /// `delivery_interruption`, DETLOG's `SyscallResult`, the posthook
    /// happens-before checkpoint, the post-handler hook and the completion),
    /// so each of them, and the backend, sees the result it returns. Under the
    /// in-guest delivery gate only, and on the current call's D40 flag
    /// (`ThreadState::wait_signal_end`), which the path that ended a wait for
    /// a signal set:
    ///
    /// | `res` | flag | guest result | posthook records |
    /// |---|---|---|---|
    /// | a restart code | `Fatal` | `-EINTR` | interrupted, with the code |
    /// | a restart code | `Caught(sig)` | the x86 restart table with `sig`'s flags (a restart of `-ERESTARTSYS` passed through, not honoured before 3c.2; any other restart refused, below) | a checkpoint |
    /// | a restart code | `BehindCaught` | resolved first by the caught handlers' masks (below), then the `Fatal` or `Caught` row | as that row |
    /// | `-ERESTARTSYS` | none | unchanged: the in-guest runtime re-runs it | interrupted |
    /// | `-ERESTARTNOINTR`, `-ERESTARTNOHAND`, `-ERESTART_RESTARTBLOCK` | none | the run ends (D49) | — |
    /// | anything else | any | unchanged | as before |
    ///
    /// The `-ERESTARTSYS` re-run is Reverie's restart protocol
    /// (<https://github.com/rrnewton/reverie/issues/362>), which in-guest's
    /// parked `wait4` and pipe reads reach today (3c.1.0's finding F6).
    ///
    /// A default-fatal end is `-EINTR` because the process dies at the return
    /// and the guest never sees the value; DETLOG then shows `-EINTR` where
    /// ptrace's record shows the kernel's restart code (a named record
    /// difference). A caught end that the table restarts with `-ERESTARTSYS`
    /// (`SA_RESTART`) is passed through, but not yet honoured: the in-guest
    /// Tool host re-runs the call at once (reverie-inguest
    /// `drive_tool_syscall`, src/tool_host.rs:283-301 at 5d9d4c4f), with no
    /// handler run in between, where Linux runs the handler and then restarts
    /// the call. It is unreachable in 3c.1: phase 1 admits only `pause` in a
    /// process that handles SIGALRM (F8), and `pause` ends with
    /// `-ERESTARTNOHAND`. Running the handler before the host's re-run is a
    /// step-3c.2 obligation. Any other restart code (`-ERESTARTNOINTR`, from
    /// D41's not-run call when the caught handlers' masks hold the
    /// default-fatal signal behind them) would need
    /// the register rewind and post-handler delivery of step 3c.2, and the
    /// pinned in-guest host would hand the raw code to the guest. It fails
    /// closed: the stopping refusal HERMIT_RESTART_AFTER_HANDLER (D49), which
    /// ends the run under the gate; were it to return, the result is `-EINTR`.
    /// (In that schedule Linux runs the handler with the default-fatal signal
    /// blocked and, unless the handler changes it, ends the process at the
    /// handler's `rt_sigreturn`, before the call is made again.) Returns the
    /// guest's result and, for the fatal row, the original code for the
    /// posthook checkpoint. With the gate off it returns `res` and nothing,
    /// and the flag is never set.
    ///
    /// A `BehindCaught` end (a caught signal first, and a later delivery that
    /// could end the process) is resolved here, in the thread's own turn just
    /// before the guest would resume, where Linux's delivery loop runs: each
    /// caught action the loop needs is read with a query `rt_sigaction`, in
    /// that order, and applied as Linux applies it (`sa_mask`, the signal
    /// unless `SA_NODEFER`, the reset to `SIG_DFL` under `SA_RESETHAND`;
    /// `DequeueWalk::resolve`, `resolve_wait_end`). A loop it cannot decide
    /// fails closed by a named stopping refusal (D49), which ends the run under
    /// the gate; were it to return, the end is `Fatal`.
    async fn wait_end_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        res: Result<i64, Error>,
    ) -> (Result<i64, Error>, Option<Errno>) {
        use crate::signal_restart::CaughtSignalReturn;
        use crate::wait_signal_end::WaitSignalEnd;
        let end = guest.thread_state_mut().wait_signal_end.take();
        if !self.cfg.in_guest_signal_delivery {
            return (res, None);
        }
        let code = match &res {
            Err(Error::Errno(errno)) if crate::wait_signal_end::is_restart_code(*errno) => {
                Some(*errno)
            }
            _ => None,
        };
        let end = match (end, code) {
            (Some(WaitSignalEnd::BehindCaught(walk)), Some(_)) => {
                Some(self.resolve_wait_end(guest, call, walk).await)
            }
            (end, _) => end,
        };
        match (end, code) {
            (Some(WaitSignalEnd::Fatal(_)), Some(code)) => (Err(Errno::EINTR.into()), Some(code)),
            (Some(WaitSignalEnd::Caught(signal)), Some(code)) => {
                let flags = if code == Errno::ERESTARTSYS {
                    match crate::syscalls::helpers::caught_action_flags(guest, signal).await {
                        Ok(flags) => flags,
                        Err(error) => return (Err(error), None),
                    }
                } else {
                    0
                };
                match crate::signal_restart::caught_signal_return(
                    -i64::from(code.into_raw()),
                    flags,
                ) {
                    CaughtSignalReturn::Returns(value) if value < 0 => (
                        Err(Errno::new(i32::try_from(-value).unwrap_or(libc::EINVAL)).into()),
                        None,
                    ),
                    CaughtSignalReturn::Returns(value) => (Ok(value), None),
                    CaughtSignalReturn::Restarts if code == Errno::ERESTARTSYS => (res, None),
                    CaughtSignalReturn::Restarts => {
                        let reason = crate::refused_signal_controls::restart_after_handler_refusal(
                            call.number().name(),
                            signal,
                            code.name().unwrap_or("a restart code"),
                            guest.thread_state().dettid.as_raw(),
                        );
                        tracing::error!("{}", reason);
                        crate::tool_global::stopping_refusal(guest, reason).await;
                        (Err(Errno::EINTR.into()), None)
                    }
                }
            }
            (None, Some(code)) if code != Errno::ERESTARTSYS => {
                let reason = crate::refused_signal_controls::restart_code_without_signal_refusal(
                    call.number().name(),
                    code.name().unwrap_or("a restart code"),
                    guest.thread_state().dettid.as_raw(),
                );
                tracing::error!("{}", reason);
                crate::tool_global::stopping_refusal(guest, reason).await;
                (res, None)
            }
            _ => (res, None),
        }
    }

    /// Signal phase 1's restart checkpoint for a due guest-handled SIGALRM
    /// (dev-hermit dh-ru056 slice 2: design rev.2 section 6 R2, rulings
    /// C2.1-C2.4), run right after [`Self::wait_end_checkpoint`] and so before
    /// every observer of the result. In a process whose runtime virtualizes
    /// SIGALRM, a call that finished with `-ERESTARTSYS` while its process's
    /// SIGALRM entry is due for it returns what Linux's `handle_signal`
    /// returns for the first caught delivery at that return
    /// (`caught_signal_return`, with the guest's own `sa_flags`, read from the
    /// runtime's virtual table): `-EINTR`, since phase 1's gate admits no
    /// such call under an `SA_RESTART` handler (one that gets here stops the
    /// run by name and ends the guest, C2.4). The delivery itself stays at
    /// the completion ([`Self::complete_syscall`]), after the observers,
    /// where ptrace's signal-delivery stop also follows the syscall's exit;
    /// this marks the call (`ThreadState::sigalrm_interrupts_completion`) so
    /// that the completion delivers it or stops the run (C2.1). Between the
    /// two points no other thread can take or block the entry: in-guest
    /// processes are single-threaded, so only this thread takes it, and only
    /// its own calls change its mask or disposition. The observers between
    /// them may yield to the scheduler only under `--happens-before` (the
    /// posthook anchor and the post-handler hook), which launch refuses on
    /// the in-guest backends.
    ///
    /// A pipe read phase 1 admitted also ends here first: the run stops by
    /// name if another process changed the description's status flags while
    /// it waited (review P1-b of 8871d444), or if a descriptor left the guest
    /// before its last attempt while an entry is due for it (finding 2 of
    /// the review of 29b3e6a8).
    ///
    /// Any other result, an entry that is not due, or a process that does not
    /// handle SIGALRM, is returned as it is: a raw `-ERESTARTSYS` goes back to
    /// the in-guest runtime's restart protocol, the faithful restart of a call
    /// no handler interrupts.
    ///
    /// The `-EINTR` is what DETLOG's `SyscallResult` and every later observer
    /// record, as the guest sees it. Under ptrace the kernel applies the table
    /// and Hermit's record shows the restart code: a named record difference
    /// between the backends (C2.5), like the default-fatal row of
    /// [`Self::wait_end_checkpoint`]. The posthook happens-before anchor
    /// differs the same way: a plain `HappensBeforeSyscallCheckpoint` here,
    /// `HappensBeforePosthookInterrupted` with `ERESTARTSYS` under ptrace.
    async fn sigalrm_restart_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        res: Result<i64, Error>,
    ) -> Result<i64, Error> {
        use crate::signal_restart::CaughtSignalReturn;
        guest.thread_state_mut().sigalrm_interrupts_completion = false;
        // A pipe read the gate admitted ends here however its wait ended (a
        // due SIGALRM's probe, data, or the last writer's close). While it
        // waited, another process may have changed the description's status,
        // which this process's copy does not show. Linux returns EINTR, the
        // data or end of file in each of those cases, before any O_NONBLOCK
        // test, so the stop is a deliberate over-refusal, stricter than
        // Linux wherever it fires: it withholds a result rather than reason
        // about which copy of the status decided the wait (review P1-b,
        // museli-lt's requirement (ii); finding 6 of coord7's review of
        // 29b3e6a8; `sigalrm_pipe_status_diverged_refusal`).
        if let Some((id, flags)) = guest.thread_state_mut().sigalrm_admitted_pipe_read.take() {
            if tool_global::sigalrm_refuses(
                guest,
                tool_global::SigalrmControl::PipeStatusDiffers { id, flags },
            )
            .await
            {
                let reason = crate::refused_signal_controls::sigalrm_pipe_status_diverged_refusal(
                    call.number().name(),
                    guest.thread_state().dettid.as_raw(),
                );
                self.stop_guest_by_name(guest, reason).await
            }
            // The gate admitted the read on guest-held marks. If a descriptor
            // has left the guest since, at any point up to this read's last
            // attempt (the wake a no-progress probe substituted included),
            // and an entry is due, whether that attempt found data or the
            // wake's EINTR may have depended on a process outside the guest:
            // stop the run by name rather than return either (review of
            // 29b3e6a8, finding 2). With no entry due, nothing raced the read.
            if tool_global::sigalrm_refuses(
                guest,
                tool_global::SigalrmControl::GuestHeldMarksRevoked,
            )
            .await
                && tool_global::sigalrm_refuses(guest, tool_global::SigalrmControl::DueEntry).await
            {
                let reason =
                    crate::refused_signal_controls::sigalrm_pipe_authority_revoked_at_end_refusal(
                        call.number().name(),
                        guest.thread_state().dettid.as_raw(),
                    );
                self.stop_guest_by_name(guest, reason).await
            }
        }
        if !(self.cfg.backend.virtualizes_guest_sigalrm && guest.thread_state().sigalrm_handled)
            || !matches!(res, Err(Error::Errno(Errno::ERESTARTSYS)))
            || !tool_global::sigalrm_refuses(guest, tool_global::SigalrmControl::DueEntry).await
        {
            return res;
        }
        let flags = crate::syscalls::helpers::caught_action_flags(guest, libc::SIGALRM).await?;
        match crate::signal_restart::caught_signal_return(crate::signal_restart::ERESTARTSYS, flags)
        {
            CaughtSignalReturn::Returns(value) => {
                guest.thread_state_mut().sigalrm_interrupts_completion = true;
                Err(Errno::new(i32::try_from(-value).unwrap_or(libc::EINVAL)).into())
            }
            CaughtSignalReturn::Restarts => {
                let reason = crate::refused_signal_controls::sigalrm_restart_after_handler_refusal(
                    call.number().name(),
                    guest.thread_state().dettid.as_raw(),
                );
                self.stop_guest_by_name(guest, reason).await
            }
        }
    }

    /// Ends the run with the named refusal `reason`, for a slice-2 SIGALRM
    /// backstop (dev-hermit dh-ru056): the coordinator records the policy
    /// refusal (`tool_global::stopping_refusal`), which ends the run where the
    /// in-guest delivery gate is on, and then the guest's process ends with
    /// the backend's `exit_group`, as [`Self::stop_after_sigalrm_loss`] ends
    /// it, so the guest never resumes with the result, whatever the gate
    /// (coord7 review of ec9b2177, S1).
    async fn stop_guest_by_name<G: Guest<Self>>(&self, guest: &mut G, reason: String) -> ! {
        tracing::error!("{}", reason);
        crate::tool_global::stopping_refusal(guest, reason).await;
        guest_log::flush_unsent();
        match guest
            .tail_inject(
                reverie::syscalls::ExitGroup::new()
                    .with_status(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
            )
            .await {}
    }

    /// The refusal that ends the run for `signal`, which the guest is about to
    /// take (`si_code` `code`, `None` where unknown), when host timing decided
    /// its moment (milestone seat A, item D1): a SIGXCPU the kernel sent for a
    /// CPU-time limit the guest inherited (`SI_KERNEL`;
    /// `host_timed_producers::guest_sigxcpu_refusal`), or a signal a
    /// descriptor's owner gets from the kernel
    /// (`host_timed_producers::sent_by_a_descriptor_owner`) while a descriptor
    /// the outside feeds is armed to send it to this thread's process
    /// (`Scheduler::outside_fed_signals_of`;
    /// `host_timed_producers::outside_fed_signal_refusal`). With no code (an
    /// `rt_sigtimedwait` given no siginfo buffer), the kernel is assumed where
    /// such a source exists. `None` in a run that does not sequentialize
    /// threads, which claims no determinism: its guest gets the signal as on
    /// Linux. Called where the guest would take the signal: its delivery
    /// (`Tool::handle_signal_event`, `Tool::handle_raw_signal_event`), a
    /// signalfd read (`Self::reconcile_signalfd_extents`), and
    /// `rt_sigtimedwait`. Hermit ends the run the same way for its own
    /// SIGXCPU (`host_cpu_limit`).
    pub(crate) async fn host_timed_signal_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: i32,
        code: Option<i32>,
    ) -> Option<String> {
        const SI_KERNEL: i32 = 0x80;
        if !self.cfg.sequentialize_threads {
            return None;
        }
        let dettid = guest.thread_state().dettid.as_raw();
        if signal == libc::SIGXCPU
            && code.map_or_else(
                || crate::host_timed_producers::inherited_cpu_limits().is_some(),
                |code| code == SI_KERNEL,
            )
        {
            return Some(crate::host_timed_producers::guest_sigxcpu_refusal(dettid));
        }
        let from_an_owner = code.map_or(
            signal == libc::SIGIO || signal == libc::SIGURG || signal >= 32,
            |code| crate::host_timed_producers::sent_by_a_descriptor_owner(signal, code),
        );
        if from_an_owner
            && guest.config().backend.host_timed_signals_are_physical
            && (1..=64).contains(&signal)
            && tool_global::outside_fed_signals_of(guest).await
                & crate::scheduler::kernel_signal_bit(signal)
                != 0
        {
            return Some(crate::host_timed_producers::outside_fed_signal_refusal(
                signal, dettid, code,
            ));
        }
        None
    }

    /// Ends the run, by name and with determinism lost, with `refusal`, the
    /// refusal [`Self::host_timed_signal_refusal`] gave for a signal host
    /// timing decided: recorded as a determinism loss, logged as an error,
    /// written to stderr, and ended with the policy refusal's status, so the
    /// run is never compared.
    pub(crate) async fn end_run_for_host_timed_signal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        refusal: &str,
    ) -> ! {
        crate::detlog::record_determinism_loss(refusal);
        tracing::error!("[dtid {}] {refusal}", guest.thread_state().dettid);
        eprintln!("{refusal}");
        unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT).await
    }

    /// Ends the run with the named refusal `refusal` of a woken wait's return
    /// (`settle_woken_wait_at_return`, `check_woken_wait_delivery`), printed
    /// as it is, with the policy refusal's status, as `Detcore::network_refuse`
    /// ends one.
    async fn refuse_at_woken_return<G: Guest<Self>>(guest: &mut G, refusal: &str) -> ! {
        tracing::error!("[dtid {}] {}", guest.thread_state().dettid, refusal);
        eprintln!("{refusal}");
        unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT).await
    }

    /// The completion of a syscall that can resume the guest (a result or an
    /// errno, not a backend failure): in a process that handles SIGALRM, a due
    /// entry is delivered here, where Linux would deliver a signal that became
    /// pending while the call ran (design section 4, point a).
    ///
    /// A call the restart checkpoint marked (`-ERESTARTSYS` turned `-EINTR`
    /// for a due SIGALRM, [`Self::sigalrm_restart_checkpoint`]) must deliver
    /// it here, and the run stops by name, ending the guest, if it does not
    /// (dh-ru056 slice 2, ruling C2.1). A call that still returns
    /// `-ERESTARTSYS` delivers nothing: no SIGALRM ended its wait, Linux
    /// would restart it, and the in-guest runtime does, so an entry that fell
    /// due meanwhile is delivered at the restarted call's entry
    /// (`sigalrm_at_syscall_entry`), not handed to a frame the restart would
    /// skip.
    async fn complete_syscall<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        res: Result<i64, Error>,
    ) -> Result<i64, Error> {
        let interrupts =
            std::mem::take(&mut guest.thread_state_mut().sigalrm_interrupts_completion);
        if self.cfg.backend.virtualizes_guest_sigalrm && guest.thread_state().sigalrm_handled {
            let completed = match &res {
                Err(Error::Errno(Errno::ERESTARTSYS)) => None,
                Ok(value) => Some(*value),
                Err(Error::Errno(errno)) => Some(-i64::from(errno.into_raw())),
                Err(_) => None,
            };
            let delivered = match completed {
                Some(_) => self.deliver_due_sigalrm(guest, false, completed).await,
                None => false,
            };
            if interrupts && !delivered {
                let reason =
                    crate::refused_signal_controls::sigalrm_interrupt_without_delivery_refusal(
                        call.number().name(),
                        guest.thread_state().dettid.as_raw(),
                    );
                self.stop_guest_by_name(guest, reason).await
            }
        }
        res
    }

    /// Signal phase 1 at a syscall's entry, before its first scheduler
    /// request, in a process that handles SIGALRM: sync the scheduler's
    /// blocked bit ([`Self::sync_sigalrm_eligibility`]), and while SIGALRM is
    /// unblocked deliver an entry that is already due before this syscall (the
    /// I4 addendum's point c). An entry is due here when it became deliverable
    /// with no syscall completing (a handler returned and unblocked SIGALRM),
    /// or committed during a scheduler yield inside a trapped instruction's
    /// hooks; Linux delivers it before any further guest instruction. Returns
    /// whether a delivery was prepared; the syscall then must not run.
    async fn sigalrm_at_syscall_entry<G: Guest<Self>>(&self, guest: &mut G) -> bool {
        let blocked = self.sync_sigalrm_eligibility(guest).await;
        !blocked && self.deliver_due_sigalrm(guest, true, None).await
    }

    /// Registers a child whose native backend executed the clone syscall.
    ///
    /// The caller must initialize the child's local thread state from the same
    /// parent state and clone flags before the child enters its start hook.
    /// No backend that reaches this keeps a signal-state copy; one that does
    /// must call `signal_shadow::before_clone` before its native clone, as
    /// `handle_clone_family` does.
    // TODO-HUMAN-REVIEW(PR-743): Review the backend-neutral native child registration API.
    pub async fn register_external_child<G: Guest<Self>>(
        &self,
        guest: &mut G,
        child_tid: Tid,
        child_tid_addr: usize,
        flags: CloneFlags,
        exit_signal: libc::c_int,
        physical_ids: Option<(i32, i32)>,
    ) {
        let child_dettid = DetTid::from_raw(child_tid.into());
        guest.thread_state_mut().clone_flags = Some(flags);
        if !flags.contains(CloneFlags::CLONE_THREAD) {
            guest
                .thread_state()
                .prepare_child_process_cpu_time(child_dettid);
        }
        let parent_dettid = guest.thread_state().dettid;
        let parent_pedigree = &mut guest.thread_state_mut().pedigree;
        let child_pedigree = parent_pedigree.fork_mut();
        debug!(
            "[dtid {}] after registering external child (tid {}, pedigree {}) parent's pedigree becomes {}",
            parent_dettid, child_dettid, child_pedigree, parent_pedigree,
        );
        // The kernel clone has already succeeded before an external backend
        // calls this method, so these parent updates are not speculative. If
        // registration observes a retired parent, create_child_thread exits
        // that parent by tail injection; no continuing caller can retry or
        // roll the successful clone back.
        tool_global::create_child_thread(
            guest,
            child_tid,
            tool_global::child_tid_clear_address(flags, child_tid_addr),
            Some(flags),
            exit_signal,
            physical_ids,
        )
        .await;
        // The run's record of its tasks names the child from here, ending
        // the clone the backend began counting at its native entry
        // (`ThreadState::begin_native_clone`); a clone it did not announce
        // there leaves the record unknown (`LiveTasks::end_reported_clone`).
        let child_process = if flags.contains(CloneFlags::CLONE_THREAD) {
            guest.thread_state().detpid.expect("detpid unset")
        } else {
            child_dettid
        };
        guest
            .thread_state()
            .live_tasks
            .lock()
            .expect("live tasks mutex poisoned")
            .end_reported_clone(parent_dettid, child_dettid, child_process);
        guest.thread_state_mut().clone_flags = None;
    }
    async fn passthrough<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        self.record_or_replay_preserving_tool_errors(guest, call)
            .await
    }

    /// A call the backend refused with an errno that is its own, not
    /// Linux's: because it cannot keep the call below the task's changed root
    /// (`reverie::UnsupportedOperation::ChangedRoot`), or because the call's
    /// path reaches a procfs instance other than the run's own, which the
    /// backend exposes no file system of (`reverie::UnsupportedOperation::Procfs`,
    /// such as a read below a procfs the guest mounted; see
    /// [`claims_backend_refusal`]). Named, and refused through the
    /// unsupported-operation policy (the run stops; with
    /// `--allow-unsupported-syscalls` the guest gets the refusal's errno), as
    /// `Detcore::report_backend_refusal` names any other backend refusal.
    async fn refuse_backend_declined_call<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        refusal: reverie::UnsupportedRefusal,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!(
                "[dtid {dettid}] {sysno} refused by the backend: {}",
                refusal.diagnostic
            ),
        );
        if !self.cfg.panic_on_unsupported_syscalls {
            crate::tool_global::report_unsupported_syscall(guest, sysno).await;
        }
        self.refuse_unserviceable_operation_because(guest, sysno, refusal.errno, refusal.diagnostic)
            .await
    }

    /// Refuse, by name, a call whose lookup the backend refused on procfs for a
    /// task Detcore renders no procfs file for (`renders_procfs` false): one
    /// that changed its root with chroot or pivot_root to a root whose `/proc`
    /// is not the run's own procfs, or a run under record and replay.
    /// Nothing serves that lookup, so the backend's errno is not Linux's
    /// answer (`claims_backend_refusal`). The message says why no procfs is
    /// rendered, after the backend's own diagnostic.
    async fn refuse_unrendered_procfs_lookup<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        refusal: reverie::UnsupportedRefusal,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let why = if guest
            .thread_state()
            .changed_root
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            "the task changed its root with chroot or pivot_root, and Detcore renders no procfs \
             file under a changed root whose /proc is not the run's own procfs"
        } else {
            "Detcore renders no procfs file under record and replay"
        };
        let reason = format!(
            "{}; {why}, so nothing serves this lookup, where Linux reads the file",
            refusal.diagnostic
        );
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {sysno} refused by the backend: {reason}"),
        );
        if !self.cfg.panic_on_unsupported_syscalls {
            crate::tool_global::report_unsupported_syscall(guest, sysno).await;
        }
        self.refuse_unserviceable_operation_because(guest, sysno, refusal.errno, &reason)
            .await
    }

    /// pkey_alloc, pkey_mprotect and pkey_free, passed through.
    ///
    /// An address space that allocates or applies a protection key may hold
    /// pages its guest cannot write although Hermit's copies can
    /// (`MemoryMetadata::protection_keys`). A key exists only once pkey_alloc
    /// returns one: a failed allocation (EINVAL, ENOSPC, or a backend without
    /// protection keys answering ENOSYS) allocates nothing, so it is not
    /// recorded.
    ///
    /// pkey_mprotect is recorded after it returns, unless it cannot have
    /// applied a key: key -1 (plain mprotect), ENOSYS (the backend ran
    /// nothing), no length, or a failure Linux returns before it changes any
    /// mapping. Every other outcome is recorded, failures included
    /// ([`pkey_mprotect_may_apply_a_key`]); a record is never cleared.
    /// Recording after the call is the same as before it for the reads that
    /// consult the record: they renumber only with sequentialized threads, so
    /// no other guest thread reads between the call and the record.
    ///
    /// A backend that does not implement protection keys declines all three
    /// calls with a typed refusal, which is named rather than handed to the
    /// guest as its errno ([`Detcore::report_backend_refusal`]).
    async fn handle_protection_key_call<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let sysno = call.number();
        let args = call.into_parts().1;
        let result = self.passthrough(guest, call).await;
        let records_a_key = match sysno {
            Sysno::pkey_alloc => matches!(result, Ok(key) if key >= 0),
            Sysno::pkey_mprotect => {
                pkey_mprotect_may_apply_a_key(args.arg0, args.arg1, args.arg2, args.arg3, &result)
            }
            _ => false,
        };
        if records_a_key {
            guest.thread_state().note_protection_keys();
        }
        self.report_backend_refusal(
            guest,
            sysno,
            reverie::UnsupportedOperation::ProtectionKeys,
            result,
        )
        .await
    }

    /// mlock, mlock2 and mlockall, passed through. A lock the backend may
    /// have run sets VM_LOCKED or VM_LOCKONFAULT on mappings (and mlockall
    /// with MCL_FUTURE on later ones), flags `smaps` prints that the
    /// backend's memory map does not list
    /// (`MemoryMetadata::mapping_flags_changed`). So where Detcore renders
    /// `smaps` from that map ([`Self::renders_address_space_files`]), every
    /// outcome is recorded but ENOSYS, which says the backend ran nothing
    /// (KVM's LinuxEmu answers all three so): a lock can fail part way
    /// (ENOMEM, EAGAIN) after locking the mappings before. Only a lock whose
    /// range overlaps a mapping the map lists, the only mappings a rendered
    /// file shows ([`Self::range_reaches_listed_mapping`]); mlockall reaches
    /// every mapping. Recording after the call is the same as before it for
    /// the reads that consult the record, as for protection keys
    /// ([`Self::handle_protection_key_call`]).
    async fn handle_memory_lock_call<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        let sysno = call.number();
        let args = call.into_parts().1;
        let result = self.passthrough(guest, call).await;
        if !matches!(result, Err(Error::Errno(Errno::ENOSYS))) && self.renders_address_space_files()
        {
            // `mlock(2)` and `mlock2(2)` act on the pages that hold
            // `[start, start + len)` (`do_mlock`); `mlockall(2)` on all.
            let (start, len) = match sysno {
                Sysno::mlockall => (0, u64::MAX),
                _ => (args.arg0 as u64, args.arg1 as u64),
            };
            if Self::range_reaches_listed_mapping(guest, start, len) {
                guest.thread_state().note_mapping_flags_changed();
            }
        }
        result
    }

    /// Whether this session renders a process's `smaps` and
    /// `smaps_rollup` from the backend's memory map
    /// (`procfs::RenderedFiles::address_space`): exactly where the guest's
    /// procfs is not the kernel's (`procfs_inode::tool_can_name_guest_descriptors`
    /// is false, KVM). A function of the configuration alone.
    pub(crate) fn renders_address_space_files(&self) -> bool {
        !procfs_inode::tool_can_name_guest_descriptors(&self.cfg.backend)
    }

    /// Whether the pages that hold `[start, start + len)`, the range a call
    /// acted on, overlap a mapping the backend's memory map lists, the only
    /// mappings a rendered `smaps` shows
    /// (`procfs::memory_map::smaps`), asked with
    /// `Guest::memory_map_overlaps` rather than by reading the whole list:
    /// a backend that keeps the address space can answer without listing
    /// every mapping. True where the backend gives no answer, which cannot
    /// show that the call reached none.
    ///
    /// A backend may answer where its whole list fails because a mapping
    /// elsewhere cannot be stated, counting that mapping as listed
    /// (`Guest::memory_map_overlaps`). The answer then marks the address
    /// space as a list that could state every mapping would. It differs from
    /// no answer only for a range that reaches no listed mapping, where the
    /// call changed nothing a rendered `smaps` shows. While the list still
    /// fails, a `smaps` read is refused before it reads a mark
    /// (`Detcore::smaps_facts` takes a list `memory_map` returned). Once the
    /// list is whole again, such a read renders what a whole list renders,
    /// where no answer would have marked the space and refused it. The
    /// marks' other reader, native-exec
    /// freshness (`MemoryMetadata::is_fresh_for_native_exec`), is reached by
    /// no session that renders these files.
    ///
    /// A zero length reaches no page, as for madvise, which returns before
    /// any when `start + PAGE_ALIGN(len)` is `start` (`madvise_should_skip`,
    /// mm/madvise.c, v6.17). Linux's mlock differs: `do_mlock` (mm/mlock.c,
    /// v6.17) page-aligns `len + offset_in_page(start)`, so `mlock` or
    /// `mlock2` of an unaligned start with length 0 locks the page that holds
    /// it, where this answers false. That cannot happen where it is asked
    /// today: only KVM renders the files, and its LinuxEmu answers mlock,
    /// mlock2 and mlockall with ENOSYS, which `handle_memory_lock_call`
    /// records nothing for. A backend that runs them and renders the files
    /// needs that page counted first.
    pub(crate) fn range_reaches_listed_mapping<G: Guest<Self>>(
        guest: &G,
        start: u64,
        len: u64,
    ) -> bool {
        if len == 0 {
            return false;
        }
        let page = crate::page::page_size();
        let first = start & !(page - 1);
        let end = start.saturating_add(len).saturating_add(page - 1) & !(page - 1);
        guest
            .memory_map_overlaps(guest.tid(), first, end)
            .unwrap_or(true)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-643): Review unsupported-syscall reporting and fail-fast behavior.
    /// Applies the legacy policy to an explicitly listed but unsupported syscall.
    async fn handle_unsupported_syscall<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        dettid: DetTid,
        panic_on_unsupported_syscalls: bool,
    ) -> Result<i64, Error> {
        if panic_on_unsupported_syscalls {
            error!(
                "[detcore, dtid {}] unsupported syscall: {} = ?",
                dettid,
                call.display(&guest.memory()),
            );
            if guest.config().shutdown_on_unsupported_syscall {
                // A fail-closed policy decision: the run named a syscall hermit
                // cannot service and `shutdown_on_unsupported_syscall` says stop.
                unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT).await;
            }
            if guest.config().exit_on_unsupported_syscall {
                return Err(Error::Tool(anyhow::Error::new(UnsupportedSyscallError(
                    call.number(),
                ))));
            }
            panic!("unsupported syscall: {:?}", call);
        }
        report_unsupported_syscall(guest, call.number()).await;
        self.passthrough(guest, call).await
    }

    /// Linux's `restart_syscall`. When no handler runs, the kernel restarts a wait
    /// that returned `ERESTART_RESTARTBLOCK` by running this call at the
    /// interrupted call's address, and the wait resumes with its original deadline
    /// (https://github.com/rrnewton/hermit/issues/3358). Detcore emulates those
    /// waits, so it resumes them from the record the wait kept
    /// (`syscalls::helpers::RestartBlock`), as it does a `poll` with a positive
    /// timeout that it ran in the kernel. Any other `restart_syscall` keeps the
    /// unsupported-syscall policy.
    // TODO-HUMAN-REVIEW(https://github.com/rrnewton/hermit/pull/3361): Review the
    // emulated `restart_syscall` resumption and the record it consumes.
    /// Observe completed incoming vectored calls using saved actual-attempt
    /// metadata for locations and real returned bytes for payload. The old
    /// outbound observation contract is unchanged: a send can have read the
    /// temporarily reinstated metadata itself as payload. Boxed at the call
    /// site to keep every syscall's future small.
    #[allow(clippy::too_many_arguments)]
    async fn detlog_io_buffers_in_entry_view<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: &Syscall,
        ret: i64,
        dettid: DetTid,
        rng_readv_output: Option<&[io_buffers::BufferExtent]>,
        count: u64,
        interrupted: Option<Errno>,
    ) -> Option<Result<i64, Error>> {
        if !guest.config().detlog_io_buffers || !io_buffers::observed() {
            return None;
        }
        let entry = entry_view(guest, call);
        let observed = if matches!(call, Syscall::Readv(_) | Syscall::Recvmsg(_)) {
            let geometry = entry
                .as_deref()
                .and_then(|entry| entry.observation_geometry());
            io_buffers::detlog_io_buffers_with_entry_geometry(
                guest,
                call,
                ret,
                dettid,
                rng_readv_output,
                geometry,
            )
        } else {
            // A write may have sent the restored metadata as payload. Its
            // existing observer contract is outside this read-side repair.
            let view = entry
                .as_deref()
                .map(|entry| (entry, entry.reinstate_returned(&mut guest.memory())));
            let observed =
                io_buffers::detlog_io_buffers(guest, call, ret, dettid, rng_readv_output);
            restore_entry_view(guest, view).and(observed)
        };
        match observed {
            Err(error) => Some(
                self.complete_after_posthook(guest, call, count, Err(error), interrupted)
                    .await,
            ),
            Ok(()) => None,
        }
    }

    async fn handle_restart_syscall<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        restart_block: Option<syscalls::helpers::RestartBlock>,
        dettid: DetTid,
        panic_on_unsupported_syscalls: bool,
    ) -> Result<i64, Error> {
        let rip = arch::instruction_pointer(&guest.regs().await);
        let Some(block) = restart_block.and_then(|block| block.resumed_at(rip)) else {
            trace!(
                "[detcore, dtid {}] restart_syscall at {:#x} restarts no wait Detcore kept a record for ({:?})",
                dettid, rip, restart_block
            );
            return self
                .handle_unsupported_syscall(guest, call, dettid, panic_on_unsupported_syscalls)
                .await;
        };
        trace!(
            "[detcore, dtid {}] restart_syscall resumes {:?}",
            dettid, block
        );
        match block.call {
            #[cfg(target_arch = "x86_64")]
            syscalls::helpers::RestartCall::Poll(poll) => {
                self.handle_internal_poll_until(guest, poll, block.deadline)
                    .await
            }
            #[cfg(target_arch = "x86_64")]
            syscalls::helpers::RestartCall::KernelPoll(poll, deadline) => {
                self.resume_kernel_poll(guest, poll, deadline, call).await
            }
            // A woken poll's rerun record serves only that rerun
            // (`RestartBlock::rerun_deadline`), never the kernel's restart.
            #[cfg(target_arch = "x86_64")]
            syscalls::helpers::RestartCall::PollRerun(_) => {
                self.handle_unsupported_syscall(guest, call, dettid, panic_on_unsupported_syscalls)
                    .await
            }
            syscalls::helpers::RestartCall::Futex(futex) => {
                self.handle_futex_from(
                    guest,
                    futex,
                    syscalls::FutexDeadline::Restart(block.deadline),
                )
                .await
            }
            syscalls::helpers::RestartCall::Nanosleep(call) => {
                let deadline = block
                    .deadline
                    .expect("a claimed nanosleep keeps its absolute deadline");
                self.resume_nanosleep(guest, call, deadline).await
            }
            // A wait Detcore ran in the kernel as the guest made it resumes in
            // the kernel, from the restart block that wait left.
            syscalls::helpers::RestartCall::InKernel(sysno) => {
                syscalls::helpers::resume_kernel_wait(guest, call, sysno).await
            }
        }
    }

    /// A precise timer event, or a skipped slice end of a lone thread
    /// processed at its own branch count (`catch_up_lone_slice_ends`, with
    /// `ThreadState::replaying_lone_slice_end` set): the same code either way.
    async fn take_timer_event<G: Guest<Self>>(&self, guest: &mut G) {
        // A preemption stops the guest in user code (A5 step 3.2).
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::NotInSyscall);
        // An armed crash handler that has returned disarms at the end of its
        // thread's slice, before another thread can run (`post_crash`).
        post_crash::note_stop(guest).await;

        info!(
            "[detcore, dtid {}] inbound timer preemption event",
            guest.thread_state().dettid
        );
        if guest.config().preemption_stacktrace {
            let mut file_writer: Box<dyn Write> =
                match &guest.config().preemption_stacktrace_log_file {
                    Some(path) => Box::new(
                        crate::host_fs::create(path)
                            .expect("Failed to open preemption stacktrace log file"),
                    ),
                    // Under --max-log-bytes a full stderr must not stop the
                    // run before the cap; see `util::DroppingStderr`.
                    None if crate::nonwaiting_write::diagnostics_must_not_wait() => {
                        Box::new(crate::util::DroppingStderr)
                    }
                    None => Box::new(std::io::stderr()),
                };
            let ts = guest.thread_state();
            writeln!(
                file_writer,
                "\n>>> Guest tid {} preempted at thread time {} with stack trace:",
                ts.dettid,
                ts.thread_logical_time.as_nanos(),
            )
            .unwrap();
            if let Some(backtrace) = guest.backtrace() {
                if let Ok(pbt) = backtrace.pretty() {
                    writeln!(file_writer, "{}", pbt).unwrap();
                } else {
                    writeln!(file_writer, "{}", backtrace).unwrap();
                }
            } else {
                warn!("Could not read backtrace!");
            }
        }
        // This may LOOK like a noop, but actually all of the logic for ending the timeslice is in
        // the prehook.  All the timer has to do is interrupt the guest and generate an extra call
        // to this prehook.
        let boundary_entry = if guest.config().no_rcb_time {
            slice_boundary::callbacks::Callback::NoRcbTimer
        } else {
            slice_boundary::callbacks::Callback::PmuTimer
        };
        // An event armed past its branch target lands after other
        // instructions; only one at the target follows a branch at once.
        let precise_branch = guest.thread_state().armed_instruction_offset.is_none();
        let boundary_token = self
            .pre_handler_hook_observed(guest, precise_branch, CheckIn::Event, Some(boundary_entry))
            .await;
        if guest.config().no_rcb_time && guest.thread_state().last_rcb_timer_is_max {
            let max_timeslice_end = guest
                .thread_state()
                .max_timeslice_end
                .expect("PMU maximum timer requires a deadline");
            guest
                .thread_state_mut()
                .thread_logical_time
                .advance_to(max_timeslice_end);
            if self.cfg.observes_schedevents() {
                let dettid = guest.thread_state().dettid;
                let ev = with_guest_time(
                    guest,
                    SchedEvent {
                        dettid,
                        op: Op::OtherInstructions,
                        count: 1,
                        start_rip: None,
                        end_rip: None,
                        end_time: None,
                        stopless: false,
                        instruction_offset: None,
                    },
                );
                let ev = with_guest_rip(guest, ev).await;
                trace_schedevent(guest, ev, false).await;
            }
            if guest.thread_state().follows_replayed_schedule(&self.cfg)
                && guest.thread_state().slice_boundary.is_none()
            {
                let fallback_deadline = max_timeslice_end
                    + Duration::from_nanos(
                        guest
                            .thread_state()
                            .after_post_crash(
                                self.cfg
                                    .max_timeslice
                                    .expect("PMU maximum must be configured"),
                            )
                            .get(),
                    );
                let thread_state = guest.thread_state_mut();
                let replay_deadline = thread_state
                    .end_of_timeslice
                    .filter(|deadline| *deadline > max_timeslice_end)
                    .unwrap_or(fallback_deadline);
                thread_state.install_schedule_deadline(replay_deadline, true);
                thread_state.last_rcb_timer = None;
                thread_state.last_rcb_timer_is_max = false;
                thread_state.armed_instruction_offset = None;
                thread_state.stats.reset_timeslice();
            } else if guest.thread_state().own_signal_turn_hold.is_none() {
                slice_boundary::no_rcb_maximum(guest.thread_state_mut())
                    .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error));
                self.end_timeslice(guest).await;
            }
        }
        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
    }

    /// Process, in order, every slice end a lone thread ran past without a
    /// stop (`ThreadState::lone_slice_end`), each at its own branch count and
    /// through the same code as a timer event there (`take_timer_event`).
    /// Called first in every callback that sees the guest stopped, before
    /// that callback changes anything, so these ends come where the stops
    /// would have put them: before what the guest did next. An end a replay
    /// does not allow without a stop is processed with one, at the check-in
    /// that stopped the guest.
    ///
    /// Equivalent to the stops: the scheduler marked each grant lone
    /// (`Scheduler::runs_alone_until_it_enters_detcore`), so until now nothing
    /// but this thread's own requests could change what any pass decides; a
    /// slice end reads nothing from the guest but its branch count, which
    /// the clock update takes from the end itself; and the next end follows
    /// from the same deadline arithmetic in the post-hook. Afterwards the
    /// thread keeps running alone, or, if the last grant was not marked
    /// lone, gets the precise timer for its next end.
    async fn catch_up_lone_slice_ends<G: Guest<Self>>(&self, guest: &mut G) {
        let Some(mut end) = guest.thread_state().lone_slice_end else {
            return;
        };
        let reached = guest.read_clock().expect("Couldn't read clock");
        // Every end up to `reached` is past, so each is processed here,
        // the first by the grant's decision and the rest at the counts the
        // post-hook notes. A recording marks the ones it took without a
        // stop; a faithful replay enters Detcore at the same count and
        // finds the same ends marked. A replay that does not is already
        // desynced, and the missing RIP is reported as a desync at that
        // end.
        while end <= reached {
            // An end the replay does not allow without a stop
            // (`replay_allows_stopless_end`) is taken with the stop of the
            // check-in whose callback this is: the recording's next event
            // for such an end is that check-in, at the end's own branch
            // count, so the guest is stopped there now. It is processed
            // like the run's earlier skipped ends, which keep the skip
            // that brought the thread here; only its recorded event
            // differs, carrying the check-in's RIP instead of a `stopless`
            // mark (`ThreadState::lone_slice_end_at_check_in`).
            let stopless = self.replay_allows_stopless_end(guest.thread_state(), end);
            {
                let thread_state = guest.thread_state_mut();
                thread_state.lone_slice_end = None;
                thread_state.replaying_lone_slice_end = Some(end);
                thread_state.lone_slice_end_at_check_in = !stopless;
            }
            self.take_timer_event(guest).await;
            if stopless {
                STOPLESS_SLICE_ENDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if std::mem::take(&mut guest.thread_state_mut().lone_replay_unsound) {
                // Another thread could run at an end this thread had already
                // run past: the run is no longer the one a stop gives.
                let reason = format!(
                    "HERMIT_LONE_SLICE_END_UNSOUND: thread {} was granted at a skipped slice end \
                     (branch {end}) while another thread could run; that end was processed \
                     after the thread reached branch {reached}",
                    guest.thread_state().dettid
                );
                tracing::error!("{reason}");
                crate::detlog::record_determinism_loss(&reason);
            }
            let thread_state = guest.thread_state_mut();
            thread_state.replaying_lone_slice_end = None;
            thread_state.lone_slice_end_at_check_in = false;
            end = thread_state
                .lone_slice_end
                .expect("a processed slice end notes the next one");
        }
        let thread_state = guest.thread_state();
        if !(thread_state.lone_grant && self.replay_allows_stopless_end(thread_state, end)) {
            stop_skipping_lone_slice_end(guest);
        }
    }

    /// Whether the post-hook may leave the slice end it is about to arm, at
    /// branch `end`, without a stop (`Config::replays_lone_preemptions`): the
    /// latest grant found the thread alone, the timer is for the maximum (not
    /// a manual interrupt), a replay allows it
    /// (`replay_allows_stopless_end`), and the thread holds no turn for a
    /// signal to its own process and owes no pipe hand-off.
    fn skips_lone_slice_end<G: Guest<Self>>(
        &self,
        guest: &G,
        timer_is_max: bool,
        end: u64,
    ) -> bool {
        let thread_state = guest.thread_state();
        self.cfg.replays_lone_preemptions()
            && thread_state.lone_grant
            && timer_is_max
            && self.replay_allows_stopless_end(thread_state, end)
            && thread_state.slice_boundary.is_none()
            && thread_state.own_signal_turn_hold.is_none()
            && thread_state.pipe_handoff_due.is_none()
    }

    /// Whether a replay lets a lone thread take its slice end at branch `end`
    /// without a stop. A schedule replay checks the RIP the recording saw at
    /// each end it stopped at, so it takes only an end the recording took
    /// without a stop (`ThreadState::replayed_stopless_end`). A preemption
    /// replay reads nothing at an end but its branch count and the recorded
    /// priority, so its recorded end (`ThreadState::replay_rcb_end`), or the
    /// thread's own maximum past the record, may go without a stop, as in a
    /// run that replays nothing. A record with per-thread chaos rates
    /// (`--chaos-per-thread-slowdown`) installs a recorded rate at slice ends
    /// whatever this run's flags say; those ends keep their stops, as the
    /// flag keeps them in a run that records it. So do the ends of a thread
    /// whose recorded ends hold an instruction offset
    /// (`--chaos-instruction-offset`): the offset is stepped from a stop at
    /// its branch target, which a record of the option always has
    /// (`Config::slice_ends_need_a_stop`), whatever this run's flags say.
    fn replay_allows_stopless_end<U>(&self, thread_state: &ThreadState<U>, end: u64) -> bool {
        stopless_end_allowed(self.cfg.replay_schedule_from.is_some(), thread_state, end)
    }

    /// Update logical thread time with any outstanding ticks of the Reverie clock.  Returns a list
    /// of corresponding Branch/OtherInstructions events if schedule recording is enabled.
    ///
    /// # Arguments
    ///
    /// * `precise_branch`: if true, there were no non-branch instructions since the last recorded branch instruction.
    async fn update_logical_time_rcbs<G: Guest<Self>>(
        &self,
        guest: &mut G,
        precise_branch: bool,
        timer_event: bool,
    ) -> Option<Vec<SchedEvent>> {
        if self.cfg.max_timeslice.is_some() {
            let precise_timers = !guest.config().imprecise_timers;
            // TODO(T86591083): we might need to not always increment as a hack fix
            // for deterministic virtual time without sequentialize threads.
            // A skipped slice end of a lone thread is processed at its own
            // branch count (`catch_up_lone_slice_ends`), not the counter's.
            let clock_value = match guest.thread_state().replaying_lone_slice_end {
                Some(end) => end,
                None => guest.read_clock().expect("Couldn't read clock"),
            };
            let tid = guest.tid();
            // N.B. clock_value does not yet include any updates for the inbound
            // syscall/instruction because this function is the very first thing that
            // happens in each type of handler.
            let thread_state = guest.thread_state_mut();
            let dettid = thread_state.dettid;
            let committed = thread_state.committed_clock_value;
            assert!(committed <= clock_value);
            let delta_rcbs: u64 = clock_value - committed;
            if self.cfg.use_rcb_time() {
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-1151)
                if thread_state.chaos_slowdown_active {
                    let factor = thread_state.rcb_time_multiplier();
                    thread_state
                        .thread_logical_time
                        .add_rcbs_with_multiplier(delta_rcbs, factor);
                } else {
                    thread_state.thread_logical_time.add_rcbs(delta_rcbs);
                }
            }
            thread_state.account_process_cpu_time();
            thread_state.committed_clock_value = clock_value;

            if thread_state.end_of_timeslice.is_some() {
                let instruction_offset = thread_state
                    .armed_instruction_offset
                    .map_or(0, |offset| offset.instructions);
                if let Some(last_timer) = thread_state.last_rcb_timer
                    && rcb_timer_overshot(delta_rcbs, last_timer, instruction_offset)
                    && precise_timers
                {
                    report_rcb_overshoot(
                        self.cfg.panic_on_rcb_overshoot,
                        tid,
                        // The last handler armed the timer `last_timer`
                        // branches past its clock value, `committed`
                        // (`post_handler_hook`), which is where Reverie's
                        // target for that programming lies.
                        committed.saturating_add(last_timer),
                        clock_value,
                        delta_rcbs,
                        last_timer,
                    );
                    // Preserve timer state. `pre_handler_hook` will yield through the normal
                    // scheduler path if the slice expired; `post_handler_hook` will otherwise
                    // re-arm an overshot `interrupt_at` timer.
                }
                // Otherwise we're very early, at the prehook of handle_thread_start.
            } else {
                panic!(
                    "Invariant violation: end_of_timeslice is None during update_logical_time_rcbs..."
                )
            }

            trace!(
                "[dtid {}] updated rcb clock, new logical time: {:?}, i.e. {}, timeslice end: {}, local rcb clock_value {:?}",
                dettid,
                &thread_state.thread_logical_time,
                thread_state.thread_logical_time.as_nanos(),
                thread_state
                    .end_of_timeslice
                    .map_or_else(|| "".to_string(), |x| format!("{}", x)),
                clock_value,
            );
            if self.cfg.use_rcb_time() && self.cfg.observes_schedevents() {
                let mut vec = Vec::new();
                // A PMU timer armed past its branch target
                // (`--chaos-instruction-offset`) that stopped the thread at or
                // past that target ended these branches: the batch records
                // where the timer was armed, so a schedule replay arms it again
                // (`trace_schedevent`). Only the timer's own event: a syscall
                // or trap among its steps ends the batch where the guest
                // decides, which a replay reaches without the timer.
                let instruction_offset = timer_event
                    .then_some(guest.thread_state().armed_instruction_offset)
                    .flatten()
                    .filter(|offset| clock_value >= offset.rcb_target);
                let ev = with_guest_time(
                    guest,
                    SchedEvent::branches(
                        dettid,
                        delta_rcbs
                            .try_into()
                            .expect("should not have more than 2^32 branches at once"),
                    )
                    .with_instruction_offset(instruction_offset),
                );
                let ev = if guest.thread_state().replaying_lone_slice_end.is_some()
                    && guest.thread_state().lone_slice_end_at_check_in
                {
                    // A slice end taken with its check-in's stop: the guest
                    // is stopped at that check-in, so its RIP is this end's.
                    with_guest_rip(guest, ev).await
                } else if guest.thread_state().replaying_lone_slice_end.is_some() {
                    // A slice end taken without a stop: the guest stopped
                    // later, so no RIP is this end's.
                    ev.taken_without_stop()
                } else if precise_branch {
                    with_guest_rip(guest, ev).await
                } else {
                    ev
                };

                if delta_rcbs > 0 {
                    // We don't fill the end_rip here, because the current rip is NOT precisely the
                    // end of this block of branch events.  Other instructions may have occured
                    // since the last branch.
                    vec.push(ev)
                } else {
                    trace!(
                        "[detcore, dtid {}] Refusing to record zero-braches event: {:?}",
                        &ev.dettid, ev
                    );
                }
                if !precise_branch {
                    // This will ALWAYS record, even if the branches above are zero.
                    let ev2 = with_guest_time(
                        guest,
                        SchedEvent {
                            dettid,
                            op: Op::OtherInstructions,
                            count: 1,
                            start_rip: None,
                            end_rip: None,
                            end_time: None,
                            stopless: false,
                            instruction_offset: None,
                        },
                    );
                    // Fill in end_rip because current rip represents the end of this event.
                    let ev2 = with_guest_rip(guest, ev2).await;
                    vec.push(ev2);
                }
                Some(vec)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// A common hook called at the start of *every* handler, just after we receive
    /// control from the guest.
    /// The guest's registers as Detcore's hooks report them: the completed
    /// projection while a SIGALRM delivery's signal pipeline runs at a
    /// syscall's completion, otherwise the backend's.
    async fn observed_regs<G: Guest<Self>>(&self, guest: &mut G) -> libc::user_regs_struct {
        match guest.thread_state().signal_register_projection {
            Some(projection) => projection,
            None => guest.regs().await,
        }
    }

    /// What a syscall's prehook event adds to the access trace: what the
    /// registers say. `None` unless the run records one.
    fn access_trace_entry<G: Guest<Self>>(
        &self,
        guest: &G,
        call: &Syscall,
    ) -> Option<access_trace::AccessPayload> {
        self.cfg.access_trace.as_ref()?;
        let (sysno, args) = call.into_parts();
        let thread = guest.thread_state();
        let pid = thread.detpid.expect("detpid unset");
        Some(access_trace::AccessPayload::SyscallEntry(
            access_trace::SyscallEntry {
                pid,
                // `count_syscall` counts this call right after the prehook.
                nth: thread.stats.syscall_count + 1,
                sysno,
                args: raw_syscall_args(args),
                accesses: access_trace::entry_accesses(sysno, pid, thread.dettid),
            },
        ))
    }

    /// Start noting the descriptor slots a traced syscall changes, from the
    /// descriptors it names as it reaches them.
    fn begin_traced_call<G: Guest<Self>>(&self, guest: &G, call: &Syscall) {
        if self.cfg.access_trace.is_none() {
            return;
        }
        let (sysno, args) = call.into_parts();
        let thread = guest.thread_state();
        let fds = thread.access_trace_fds(&access_trace::named_fds(sysno, raw_syscall_args(args)));
        thread.traced_call.begin(fds);
    }

    /// What a syscall's posthook event adds to the access trace: the result
    /// and what [`access_trace::accesses`] finds. It reads guest memory the
    /// way `--detlog-io-buffers` reads a syscall's buffers, and nothing that
    /// a scheduling decision reads. `None` unless the call was traced.
    fn access_trace_exit<G: Guest<Self>>(
        &self,
        guest: &G,
        call: &Syscall,
        result: Option<i64>,
        rng_output: Option<&[io_buffers::BufferExtent]>,
    ) -> Option<access_trace::AccessPayload> {
        let state = guest.thread_state().traced_call.take()?;
        let result = result?;
        let (sysno, args) = call.into_parts();
        let args = raw_syscall_args(args);
        let memory = guest.memory();
        let written = access_trace::read_written(&memory, sysno, args, result);
        let moved = io_buffers::access_trace_buffers(&memory, call, result, rng_output);
        let thread = guest.thread_state();
        let futex_id = |address: u64, private: bool| thread.futex_id(address as usize, private);
        let accesses = access_trace::accesses(&access_trace::CallFacts {
            sysno,
            args,
            result,
            pid: thread.detpid.expect("detpid unset"),
            tid: thread.dettid,
            files: thread.files_id(),
            mm: thread.mm_id,
            fds: &state.fds,
            notes: &state.notes,
            buffers: &moved.buffers,
            written: &written,
            futex_id: &futex_id,
        });
        Some(access_trace::AccessPayload::SyscallExit(Box::new(
            access_trace::SyscallOutcome {
                result,
                accesses,
                returned: moved.returned,
                out_bytes: moved.out_bytes,
            },
        )))
    }

    /// What a signal event adds to the access trace: its siginfo and the
    /// installed disposition observed before submitting the event. `None`
    /// unless the run records an access trace.
    fn access_trace_signal<G: Guest<Self>>(
        &self,
        guest: &G,
        signal: SigWrapper,
    ) -> Option<access_trace::AccessPayload> {
        self.cfg.access_trace.as_ref()?;
        let siginfo = guest.signal_info();
        Some(access_trace::AccessPayload::Signal(
            access_trace::signal_note(
                signal.raw(),
                siginfo.as_ref().map(|info| &info[..]),
                traced_disposition(guest, signal.raw()),
            ),
        ))
    }

    /// Detcore's handling of an inbound signal, for both of Reverie's signal
    /// hooks (`Tool::handle_signal_event`, and `Tool::handle_raw_signal_event`
    /// for a realtime signal): a signal-delivery stop, the delivery of
    /// `signal` the backend reports once, after the kernel dequeued it (the
    /// ptrace backend's stop). The signal takes its turn in the schedule
    /// before it is delivered. Returns the signal to deliver, or `None` to
    /// suppress it. It runs
    /// the stop's three parts in order: what the dequeue settles
    /// ([`Self::inbound_dequeued`]), the delivery's turn
    /// ([`Self::inbound_turn`]), and what the granted delivery settles
    /// ([`Self::inbound_delivered`]). A backend that announces a delivery
    /// before the kernel dequeues it runs the turn first and the rest at its
    /// commit (`Tool::announce_signal_event`, `Tool::commit_signal_event`).
    async fn handle_inbound_signal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> Result<Option<SigWrapper>, Errno> {
        let stop = self.inbound_stop(guest);
        let Some(timer_entry) = self.inbound_dequeued(guest, signal).await? else {
            return Ok(None);
        };
        let turn = self
            .inbound_turn(guest, signal, stop, TurnScope::Delivery)
            .await;
        self.inbound_delivered(guest, signal, turn, timer_entry)
            .await
    }

    /// What a delivery knows before anything of it can hand the thread to
    /// the scheduler.
    fn inbound_stop<G: Guest<Self>>(&self, guest: &mut G) -> tool_local::InboundStop {
        // Whether this stop comes before any scheduling point of the thread
        // since its previous handler's delivery was granted, or right after a
        // reported `rt_sigreturn` where reports are read
        // (`ThreadState::returned_from_sigreturn`).
        let reported = std::mem::take(&mut guest.thread_state_mut().returned_from_sigreturn)
            && crate::syscalls::signal_shadow::observes_sigreturns(&self.cfg);
        // The thread's grants so far: a grant before this delivery's request
        // (a slice end, a schedule-replay trace, any other hand-off) means
        // other threads may have run, so the delivery continues nothing.
        let grants_at_stop = guest.thread_state().scheduler_grants;
        tool_local::InboundStop {
            reported,
            grants_at_stop,
        }
    }

    #[cfg(test)]
    fn note_test_phase(phase: &'static str) {
        signal_announcement_tests::note_phase(phase);
    }

    /// What the kernel's dequeue of `signal` settles before the delivery's
    /// turn: an operator's SIGINT, the `ITIMER_REAL` re-arm, a duplicate
    /// child-exit `SIGCHLD`, a stale POSIX timer entry. `None` when the
    /// delivery is dropped; otherwise whether it is a POSIX timer's entry.
    async fn inbound_dequeued<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
    ) -> Result<Option<bool>, Errno> {
        if signal.signal() == Some(Signal::SIGINT) && self.cfg.sigint_instakill {
            warn!("Fatal: Exiting hermit container immediately upon SIGINT");
            // ⚠️ NOT A REFUSAL. The operator interrupted the run; hermit examined
            // nothing and decided nothing. Reporting `128 + SIGINT` is what every
            // other tool reports for this, and it keeps 122 meaning one thing.
            unrecoverable_shutdown(guest, detcore_model::HERMIT_SIGINT_DEATH_EXIT).await
        }
        if signal.signal() == Some(Signal::SIGALRM) {
            self.normalize_reported_itimer_real(guest).await;
        }
        if signal.signal() == Some(Signal::SIGCHLD)
            && !self.cfg.backend.reports_kernel_child_exit_signals
        {
            self.sigchld_delivered_with_cpu_times(guest).await;
        }
        if signal.signal() == Some(Signal::SIGCHLD)
            && self.cfg.backend.reports_kernel_child_exit_signals
            && !self.child_exit_sigchld_delivers(guest).await
        {
            // A claimed copy that is dropped has no delivery to place, but
            // the claim may have held this duplicate while the claimed copy
            // is still pending (`syscalls::signal::claim_still_pending`).
            let claimed =
                crate::syscalls::claim_still_pending(guest.thread_state().claimed_sigchld, || {
                    crate::syscalls::read_guest_thread_signal_state(guest)
                });
            guest.thread_state_mut().claimed_sigchld = claimed;
            self.keep_timer_across_dropped_signal(guest);
            return Ok(None);
        }
        // The test-only claim fault drops the claimed copy here, as the
        // ledger drops a duplicate above (`syscalls::signal::take_claim_fault`).
        if signal.signal() == Some(Signal::SIGCHLD)
            && guest.thread_state().claimed_sigchld
            && crate::syscalls::take_claim_fault(crate::syscalls::ClaimFault::DropClaimed)
        {
            warn!(
                "[dtid {}] claim fault hook: dropped the claimed SIGCHLD",
                guest.thread_state().dettid
            );
            guest.thread_state_mut().claimed_sigchld = false;
            self.keep_timer_across_dropped_signal(guest);
            return Ok(None);
        }
        // A POSIX timer's entry: delivered with its own siginfo, or, if its
        // timer was set again since it was queued, skipped as Linux skips
        // it inside the dequeue, with no turn
        // (<https://github.com/rrnewton/hermit/issues/4262>).
        let mut timer_entry = false;
        let stop_time = guest.thread_state().thread_logical_time.as_nanos();
        if scheduler::discarded_at_send::records(&self.cfg) && (1..32).contains(&signal.raw()) {
            use scheduler::discarded_at_send::DiscardedSignalAnswer;
            use scheduler::discarded_at_send::DiscardedSignalControl;
            use scheduler::posix_timer_coalesce::DeliveryAnswer;
            let control = DiscardedSignalControl::Dequeue {
                signal: signal.raw(),
                at: stop_time,
            };
            let answer = tool_global::discarded_signal(guest, control).await;
            timer_entry = answer == DiscardedSignalAnswer::Delivery(DeliveryAnswer::TimerEntry);
            match answer {
                DiscardedSignalAnswer::Delivery(DeliveryAnswer::Suppress) => {
                    info!(
                        "[dtid {}] signal {} is a stale POSIX timer entry, or a copy Linux discarded as it was sent; skipped",
                        guest.thread_state().dettid,
                        signal
                    );
                    self.keep_timer_across_dropped_signal(guest);
                    return Ok(None);
                }
                DiscardedSignalAnswer::Delivery(DeliveryAnswer::Rewrite(info)) => {
                    if let Err(errno) = guest.set_signal_info(info.to_user()) {
                        warn!(
                            "[dtid {}] signal {} keeps its physical siginfo: {}",
                            guest.thread_state().dettid,
                            signal,
                            errno
                        );
                    }
                }
                _ => {}
            }
        }
        #[cfg(test)]
        Self::note_test_phase("dequeued");
        Ok(Some(timer_entry))
    }

    /// The delivery's turn: its hooks, its count and trace, and its
    /// `InboundSignal` request. For an announcement
    /// ([`TurnScope::Announcement`]) it is the request and its hooks alone:
    /// what only a delivery justifies (ending the sender's hold, the count
    /// and trace, a claimed `SIGCHLD`'s placement, marking a handler as run)
    /// waits for the commit ([`Self::inbound_turn_settled`]).
    async fn inbound_turn<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
        stop: tool_local::InboundStop,
        scope: TurnScope,
    ) -> tool_local::InboundTurn {
        let tool_local::InboundStop {
            reported,
            grants_at_stop,
        } = stop;
        let delivery = scope == TurnScope::Delivery;
        // A reported sigreturn since the last event ends its delivery
        // interval before this stop's turn can be chosen for.
        if reported {
            crate::tool_global::pop_delivery_mask(guest).await;
        }
        // The kernel dequeued `signal` before this stop: a hold for it ends
        // here, and this stop's hooks may end the slice
        // (`own_signal_turn_hold`).
        if delivery && guest.thread_state().own_signal_turn_hold == Some(signal.raw()) {
            guest.thread_state_mut().own_signal_turn_hold = None;
        }
        let timeslice = guest.thread_state().stats.timeslice_count;
        let mut boundary_token = self
            .pre_handler_hook_observed(
                guest,
                false,
                CheckIn::Event,
                Some(slice_boundary::callbacks::Callback::Signal {
                    signal,
                    announced: !delivery,
                }),
            )
            .await;
        // The delivery continues the thread's turn only while the slice
        // its previous delivery ran in is still open. A stop that ends the
        // slice is Linux's TIF_NEED_RESCHED case: other threads run
        // (`schedule()`) before this one resumes and delivers, so the
        // delivery waits its place behind them instead of being taken
        // right after the yield. And at most
        // `MAX_SIGRETURN_CONTINUATIONS` in a row
        // (`consecutive_continuations`): in every mode, that cap is what
        // stops a handler that raises its own signal from holding the
        // CPU for ever.
        let slice_open = guest.thread_state().stats.timeslice_count == timeslice;

        // For `hermit run --verify`: a guest that faulted on an illegal
        // instruction may have run code that made syscalls Detcore never
        // saw, so the run reports `/`, the ancestor of every path, and
        // names no host input change. A false alarm only withholds a name.
        // The case this was written for no longer reaches here: on ptrace,
        // a syscall issued from the untraced stub of Reverie's private page
        // is followed by a `ud2`, and Reverie now ends the run at that
        // SIGILL (`UntracedStubSyscall`, a policy refusal) before any Tool
        // sees it. A stub syscall that never returns to the `ud2` (execve,
        // exit, rt_sigreturn) raises no SIGILL at all
        // (https://github.com/rrnewton/reverie/issues/1064). This stays as
        // the conservative answer for any other illegal instruction. A
        // guest that first rewrites or replaces the page's code is reported
        // when it does so (`record_untraced_code_change`).
        if signal.signal() == Some(Signal::SIGILL) && self.cfg.record_host_inputs {
            tool_global::record_host_mutation(guest, String::from("/")).await;
        }

        let dettid = guest.thread_state().dettid;
        let mycount = guest.thread_state().stats.signal_count;
        if delivery {
            info!(
                "[dtid {}] handling inbound signal (#{}) {}",
                dettid, mycount, signal
            );
            guest.thread_state_mut().stats.count_signal();
            preemptions::callback_history::delivered_signal(&mut boundary_token, signal, mycount)
                .expect("actual signal delivery must link to its entry");
        } else {
            // Counted, and logged with its ordinal, at its commit
            // (`inbound_turn_settled`).
            info!("[dtid {}] announcing inbound signal {}", dettid, signal);
        }
        let time = &guest.thread_state().thread_logical_time;
        let nanos = time.as_nanos();

        if delivery && self.cfg.sequentialize_threads && self.cfg.observes_schedevents() {
            let access = self.access_trace_signal(guest, signal);
            trace_schedevent_with_access(
                guest,
                SchedEvent {
                    dettid,
                    op: Op::SignalReceived(signal),
                    count: 1,
                    start_rip: None,
                    end_rip: None,
                    end_time: Some(nanos),
                    stopless: false,
                    instruction_offset: None,
                },
                true,
                access,
            )
            .await;
        }

        // The delivery of a `SIGCHLD` this thread claimed is placed, so its
        // turn is not deferred behind runnable work
        // (`ThreadState::claimed_sigchld`).
        if delivery
            && signal.signal() == Some(Signal::SIGCHLD)
            && std::mem::take(&mut guest.thread_state_mut().claimed_sigchld)
        {
            tool_global::child_exit_sigchld(
                guest,
                scheduler::child_exit_sigchld::ChildExitSigchldControl::ClaimedDelivery,
            )
            .await;
        }
        // Read-write marks this as the delivery itself, which the
        // scheduler's write-only wakes of a signaled sleeper are not
        // (`Scheduler::thread_timer_copies`).
        let mut request = guest
            .thread_state_mut()
            .mk_request(ResourceID::InboundSignal(signal), Permission::RW);
        // Decided here, after every await of this stop that can hand the
        // thread to the scheduler (the hooks above, the trace), from the
        // window as it stands now.
        // An announcement continues as the delivery before it at the same
        // return would let it on ptrace, when the announcements come in the
        // order the kernel delivers them: an outstanding announcement whose
        // delivery runs a handler stands for the `delivered_since_request` its
        // commit will set. When a signal arrives between them and changes that
        // order, or an announcement that consumed `returned_from_sigreturn` is
        // withdrawn, the turns differ from ptrace's: the named difference of a
        // signal arriving between a delivery's turn and its final read.
        let announced_handler = !delivery
            && guest
                .thread_state()
                .signal_announcements
                .iter()
                .any(|held| delivery_runs_handler(guest, held.signal));
        request.continues_sigreturn =
            (guest.thread_state().delivered_since_request || reported || announced_handler)
                && guest.thread_state().scheduler_grants == grants_at_stop
                && guest.thread_state().consecutive_continuations
                    < crate::tool_local::MAX_SIGRETURN_CONTINUATIONS
                && signal.signal() != Some(Signal::SIGCHLD)
                && slice_open;
        resource_request(guest, request).await;
        // The delivery is granted; if it runs a handler, a stop that
        // comes before the thread files another request continues it.
        if delivery && delivery_runs_handler(guest, signal.raw()) {
            guest.thread_state_mut().delivered_since_request = true;
        }
        tool_local::InboundTurn {
            dettid,
            mycount,
            boundary_token,
        }
    }

    /// What an announced delivery's turn left for its commit
    /// ([`TurnScope::Announcement`]), in the order a whole delivery does it:
    /// the sender's hold ends, the delivery is counted and traced, a claimed
    /// `SIGCHLD` is placed, and a handler that runs marks the thread's next
    /// request as continuing it.
    /// Returns the delivery's ordinal, the thread's signal count before it.
    async fn inbound_turn_settled<G: Guest<Self>>(&self, guest: &mut G, signal: SigWrapper) -> u64 {
        if guest.thread_state().own_signal_turn_hold == Some(signal.raw()) {
            guest.thread_state_mut().own_signal_turn_hold = None;
        }
        let mycount = guest.thread_state().stats.signal_count;
        info!(
            "[dtid {}] handling inbound signal (#{}) {}",
            guest.thread_state().dettid,
            mycount,
            signal
        );
        guest.thread_state_mut().stats.count_signal();
        if self.cfg.sequentialize_threads && self.cfg.observes_schedevents() {
            let dettid = guest.thread_state().dettid;
            let nanos = guest.thread_state().thread_logical_time.as_nanos();
            let access = self.access_trace_signal(guest, signal);
            trace_schedevent_with_access(
                guest,
                SchedEvent {
                    dettid,
                    op: Op::SignalReceived(signal),
                    count: 1,
                    start_rip: None,
                    end_rip: None,
                    end_time: Some(nanos),
                    stopless: false,
                    instruction_offset: None,
                },
                true,
                access,
            )
            .await;
        }
        if signal.signal() == Some(Signal::SIGCHLD)
            && std::mem::take(&mut guest.thread_state_mut().claimed_sigchld)
        {
            tool_global::child_exit_sigchld(
                guest,
                scheduler::child_exit_sigchld::ChildExitSigchldControl::ClaimedDelivery,
            )
            .await;
        }
        if delivery_runs_handler(guest, signal.raw()) {
            guest.thread_state_mut().delivered_since_request = true;
        }
        mycount
    }

    /// What the granted delivery of `signal` settles: a fatal delivery's
    /// group exit, a timer entry's siginfo, robust-list wakes, the handler's
    /// restore mask, and the post-handler hook.
    async fn inbound_delivered<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: SigWrapper,
        turn: tool_local::InboundTurn,
        timer_entry: bool,
    ) -> Result<Option<SigWrapper>, Errno> {
        let tool_local::InboundTurn {
            dettid,
            mycount,
            boundary_token,
        } = turn;
        // A delivery that ends the process is committed in this turn
        // (`Scheduler::commit_fatal_delivery`). Under `--pipe-wake-latency`
        // or `--virtual-timeout` the doom feeds the hand-off scan
        // (`scheduler::pipe_wake`) and the bound (`thread_is_doomed`). Where the
        // kernel's signal state is the guest's own (ptrace), the process's
        // other threads also leave the scheduler now, as Linux kills them at
        // this delivery, instead of at their host-timed exit reports. That
        // needs the kernel to carry out the default action when it resumes
        // this thread, as its signal state says now: the signal is unblocked
        // (`ptrace_signal` requeues a blocked one) and no gdbserver client
        // can change or cancel it at the resume.
        let may_retire_others = crate::syscalls::retires_others_at_fatal_delivery(&self.cfg);
        let asks_about_fatal_delivery = may_retire_others
            || self.cfg.pipe_wake_latency_in_effect().is_some()
            || self.cfg.virtual_timeout.is_some();
        let input_facility = crate::reserved_input::capability(guest).is_some();
        let fatal_observation = if input_facility {
            crate::syscalls::fatal_delivery_observation(guest, signal.raw(), may_retire_others)
        } else if asks_about_fatal_delivery {
            match crate::syscalls::fatal_default_delivery(guest, signal.raw(), may_retire_others) {
                Some(may_retire_others) => {
                    crate::syscalls::FatalDeliveryObservation::Fatal { may_retire_others }
                }
                None => crate::syscalls::FatalDeliveryObservation::Nonfatal,
            }
        } else {
            crate::syscalls::FatalDeliveryObservation::Unknown
        };
        if input_facility
            && fatal_observation != crate::syscalls::FatalDeliveryObservation::Nonfatal
        {
            crate::reserved_input::freeze_group(guest).unwrap_or_else(|error| {
                panic!("reserved-input pre-delivery ownership failure: {error}")
            });
        }
        let retired_the_others = asks_about_fatal_delivery
            && match fatal_observation {
                crate::syscalls::FatalDeliveryObservation::Fatal {
                    may_retire_others: retire_others,
                } => tool_global::commit_fatal_delivery(guest, retire_others).await,
                _ => false,
            };
        crate::reserved_input::after_fatal_commit(guest, fatal_observation, retired_the_others)
            .unwrap_or_else(|error| {
                panic!("reserved-input post-delivery ownership failure: {error}")
            });
        // A timer entry's siginfo, with its overrun counted now that the
        // delivery's turn is granted, where the handler's time begins.
        if timer_entry {
            use scheduler::discarded_at_send::DiscardedSignalAnswer;
            use scheduler::posix_timer_coalesce::DeliveryAnswer;
            let control = scheduler::discarded_at_send::DiscardedSignalControl::DeliveryInfo {
                signal: signal.raw(),
                at: guest.thread_state().thread_logical_time.as_nanos(),
            };
            if let DiscardedSignalAnswer::Delivery(DeliveryAnswer::Rewrite(info)) =
                tool_global::discarded_signal(guest, control).await
                && let Err(errno) = guest.set_signal_info(info.to_user())
            {
                warn!(
                    "[dtid {}] signal {} keeps its physical siginfo: {}",
                    guest.thread_state().dettid,
                    signal,
                    errno
                );
            }
        }
        if self
            .end_thread_group_before_fatal_delivery(guest, signal)
            .await
        {
            // As an exit_group does after its grant, file nothing more:
            // the group's turns are held until it has ended, which needs
            // this thread to die (Claude review of
            // https://github.com/rrnewton/hermit/pull/4387, finding 4).
            info!(
                "[dtid {}] finish delivering signal (#{}) {}",
                dettid, mycount, signal
            );
            return Ok(Some(signal));
        }
        // Where no Linux exit walks the robust lists (KVM), a delivery whose
        // default action ends the thread group walks them now, storing and
        // waking, in this turn.
        let walked = self
            .walk_robust_lists_before_fatal_delivery(guest, signal)
            .await;
        // A delivered signal may be caught, ignored, or terminate the
        // thread group. Reading the lists is harmless; the collected
        // wakes remain inert unless the ptrace exit callback later reports
        // that this exact signal caused physical exit.
        self.stage_thread_group_robust_list_wakes(
            guest,
            tool_local::RobustListExit::Signal(signal.raw()),
        )
        .await;
        info!(
            "[dtid {}] finish delivering signal (#{}) {}",
            dettid, mycount, signal
        );
        if retired_the_others {
            // As an exit_group does after its grant, file nothing more: turn
            // selection waits for the retired threads' deaths
            // (`Scheduler::sigkill_fence_holds`), which only this delivery
            // causes, so a request filed here would never be granted.
            return Ok(Some(signal));
        }
        if walked {
            // The delivery ends the thread group: nothing here may end this
            // turn, or a thread of the dying group could run guest code after
            // its list was walked and lock or unlock a robust mutex no walk
            // then sees. So the post-handler hook, which can end the turn at
            // its slice end, is not run: the backend carries the default
            // action out as soon as this hook returns (Claude review of the
            // robust-futex owner-word change, P3-2).
            return Ok(Some(signal));
        }
        self.record_handler_restore_mask(guest, signal).await;

        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
        #[cfg(test)]
        Self::note_test_phase("delivered");
        #[cfg(test)]
        signal_announcement_tests::grant_during_commit_if_asked(guest.thread_state_mut());
        Ok(Some(signal))
    }

    /// Take back the POSIX timer copies a successful exec flushes
    /// (`Scheduler::take_exec_timer_flush`), one zero-timeout
    /// `rt_sigtimedwait` each, before the new image runs. Linux discards a
    /// queued timer signal at exec (`flush_itimer_signals`) and keeps every
    /// other pending signal; Hermit sends a timer's expiration as an ordinary
    /// signal, which exec would keep
    /// (<https://github.com/rrnewton/hermit/issues/4184>). A copy that cannot
    /// be singled out refuses the run by name.
    async fn flush_exec_timer_copies<G: Guest<Self>>(&self, guest: &mut G) {
        let dettid = guest.thread_state().dettid;
        let refusal = match tool_global::exec_timer_flush(guest).await {
            Err(reason) => Some(reason),
            Ok(flush) => {
                let mut refusal = None;
                // The thread's own queue is dequeued first, as Linux does.
                for set in [flush.own, flush.shared] {
                    for signo in
                        (1..=64).filter(|signo| set & scheduler::kernel_signal_bit(*signo) != 0)
                    {
                        match syscalls::take_pending_signal(guest, signo).await {
                            Ok(taken) if taken == signo as i64 => info!(
                                "[detcore, dtid {}] exec flushed a POSIX timer's pending signal {}",
                                dettid, signo
                            ),
                            other => {
                                refusal = Some(format!(
                                    "taking back a POSIX timer's pending signal {signo} at exec answered {other:?}"
                                ));
                                break;
                            }
                        }
                    }
                }
                refusal
            }
        };
        if let Some(reason) = refusal {
            let message = format!(
                "hermit: thread {dettid} exec'd with a POSIX timer's signal possibly pending: {reason}; Linux discards a queued timer signal at exec, and Detcore cannot single this one out, so the run is refused (https://github.com/rrnewton/hermit/issues/4184)"
            );
            error!("{message}");
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
            tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
                .await;
        }
    }

    /// After a dropped signal's delivery stop, which made no other hook run:
    /// request the thread's timer event again for the same point of its
    /// branch clock as the last handler armed it (`post_handler_hook`). The
    /// stop is a Tool callback, which cancels the event, and nothing else
    /// re-arms it, so a thread spinning in user code would run on unpreempted
    /// until its next system call: measured, a chaos schedule whose sibling
    /// took a dropped kernel `SIGCHLD` spun about 4e10 branches past its
    /// 2e7-branch slice (https://github.com/rrnewton/hermit/issues/4304). The
    /// point is fixed by the clock value of that handler, not by when the
    /// host-timed stop came, and no logical time is charged here, so the stop
    /// stays invisible to the schedule.
    fn keep_timer_across_dropped_signal<G: Guest<Self>>(&self, guest: &mut G) {
        if !self.cfg.use_preemption_timer() {
            return;
        }
        if let Some(end) = guest.thread_state().lone_slice_end {
            let now = guest.read_clock().expect("Couldn't read clock");
            arm_lone_backstop(guest, end.saturating_sub(now));
            return;
        }
        let thread_state = guest.thread_state();
        let Some(armed) = thread_state.last_rcb_timer else {
            return;
        };
        let thread_state_committed = thread_state.committed_clock_value;
        let armed_offset = thread_state.armed_instruction_offset;
        // The stop cancelled the event: an unreadable clock leaves the thread
        // unpreempted, so it fails closed, as every handler's clock read does.
        let now = guest.read_clock().expect("Couldn't read clock");
        assert!(thread_state_committed <= now);
        let kept = kept_timer_schedule(thread_state_committed, armed, armed_offset, now);
        // The host-timed stop came during the steps toward the delivery
        // point, and how many had run is not known here, so the event
        // cannot be placed where the guest alone decides. Fail closed
        // with the retryable marker, as a late PMU interrupt does.
        if let KeptTimer::InsideOffset { target } = kept {
            report_rcb_overshoot(
                self.cfg.panic_on_rcb_overshoot,
                guest.tid(),
                target,
                now,
                now - thread_state_committed,
                target - thread_state_committed,
            );
        }
        let schedule = rearm_kept_timer(guest.thread_state_mut(), kept, now);
        let armed = if guest.config().imprecise_timers {
            guest.set_timer(schedule)
        } else {
            guest.set_timer_precise(schedule)
        };
        armed.expect("Failed to set timer");
    }

    /// Install Linux timer metadata only for the exact first kept expiry
    /// claimed before this callback advances logical time.
    async fn normalize_reported_itimer_real<G: Guest<Self>>(&self, guest: &mut G) {
        use scheduler::discarded_at_send::DiscardedSignalAnswer;
        use scheduler::discarded_at_send::DiscardedSignalControl;
        if !scheduler::discarded_at_send::records(&self.cfg) {
            return;
        }
        let Some(info) = guest.signal_info() else {
            return;
        };
        if info == scheduler::discarded_at_send::itimer_real_siginfo() {
            // A claimed copy may have requeued after a blocked resume. Its
            // canonical payload is already installed; do not claim a newer
            // publication that arrived while this copy was in flight.
            return;
        }
        if tool_global::discarded_signal(guest, DiscardedSignalControl::ClaimItimerReal).await
            != DiscardedSignalAnswer::ItimerReal(true)
        {
            return;
        }
        if let Err(errno) =
            guest.set_signal_info(scheduler::discarded_at_send::itimer_real_siginfo())
        {
            tool_global::report_determinism_loss(
                guest,
                format!("ITIMER_REAL_SIGINFO_UNAVAILABLE: owned timer delivery cannot install Linux siginfo: {errno}"),
            ).await;
            guest_log::flush_unsent();
            match guest
                .tail_inject(
                    reverie::syscalls::ExitGroup::new()
                        .with_status(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
                )
                .await {}
        }
    }

    /// Whether a `SIGCHLD` that stopped this thread is delivered, on a backend
    /// that reports child-exit publication, where both the kernel and the
    /// scheduler send a child's exit `SIGCHLD` (`scheduler::child_exit_sigchld`).
    /// The first one delivered for a child's exit stands for it, and a copy
    /// of either kind that arrives after it is not delivered. The scheduler's
    /// copy (`SI_USER` from this tracer) is delivered with the siginfo Linux
    /// gives the parent. Any other `SIGCHLD` is delivered as it is.
    async fn child_exit_sigchld_delivers<G: Guest<Self>>(&self, guest: &mut G) -> bool {
        use scheduler::child_exit_sigchld::ChildExitSigchldAnswer;
        use scheduler::child_exit_sigchld::OwnCopy;
        let Some(info) = guest.signal_info() else {
            return true;
        };
        // A delivery stop: a kept copy's `InboundSignal` request follows.
        let control = scheduler::child_exit_sigchld::taken_control(&info, true);
        let delivered = match tool_global::child_exit_sigchld(guest, control).await {
            ChildExitSigchldAnswer::Claimed(true)
            | ChildExitSigchldAnswer::OwnCopy(OwnCopy::Duplicate) => return false,
            ChildExitSigchldAnswer::OwnCopy(OwnCopy::Deliver(own))
            | ChildExitSigchldAnswer::ClaimedFor(own) => own.to_bytes(),
            _ => info,
        };
        // Its CPU times are Hermit's logical ones, never the host's
        // (`syscalls::signal::sigchld_info_with_cpu_times`).
        let delivered = crate::syscalls::sigchld_info_with_cpu_times(guest, delivered).await;
        if delivered != info
            && let Err(errno) = guest.set_signal_info(delivered)
        {
            warn!(
                "[dtid {}] a SIGCHLD keeps its siginfo: {}",
                guest.thread_state().dettid,
                errno
            );
        }
        true
    }

    /// A `SIGCHLD` delivered on a backend whose kernel copy of a child's exit
    /// does not reach the child-exit ledger
    /// (`BackendCapabilities::reports_kernel_child_exit_signals`), with
    /// Hermit's logical CPU times in its siginfo, as the ledger's deliveries
    /// get them (`Self::child_exit_sigchld_delivers`).
    async fn sigchld_delivered_with_cpu_times<G: Guest<Self>>(&self, guest: &mut G) {
        let Some(info) = guest.signal_info() else {
            return;
        };
        let delivered = crate::syscalls::sigchld_info_with_cpu_times(guest, info).await;
        if delivered != info
            && let Err(errno) = guest.set_signal_info(delivered)
        {
            warn!(
                "[dtid {}] a SIGCHLD keeps the kernel's CPU times: {}",
                guest.thread_state().dettid,
                errno
            );
        }
    }

    #[cfg(test)]
    async fn pre_handler_hook<G: Guest<Self>>(
        &self,
        guest: &mut G,
        precise_branch: bool,
        boundary: CheckIn,
    ) {
        self.pre_handler_hook_observed(guest, precise_branch, boundary, None)
            .await;
    }

    async fn pre_handler_hook_observed<G: Guest<Self>>(
        &self,
        guest: &mut G,
        precise_branch: bool,
        boundary: CheckIn,
        entry: Option<slice_boundary::callbacks::Callback>,
    ) -> Option<preemptions::callback_history::Token> {
        // Before the call or trap: an armed crash handler that has returned
        // disarms before this hook can end the slice or hand the turn over
        // (`post_crash`).
        post_crash::note_stop(guest).await;
        let mut token = preemptions::callback_history::begin(guest.thread_state_mut(), entry)
            .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error));
        // A handler that left early (an error return) may not have cleared
        // these; no request made by this new handler belongs to that syscall,
        // and a wake that syscall made no longer ends the slice.
        guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
        guest.thread_state_mut().yield_after_futex_wake = false;
        // A reported sigreturn since the last event ends its delivery
        // interval here too: a timeslice can expire after the return and
        // before any syscall or inbound stop, and clearing the report
        // without popping would leave the frame deciding indefinitely.
        if std::mem::take(&mut guest.thread_state_mut().returned_from_sigreturn)
            && crate::syscalls::signal_shadow::observes_sigreturns(&self.cfg)
        {
            crate::tool_global::pop_delivery_mask(guest).await;
        }
        let dettid = guest.thread_state().dettid;
        let timer_event = matches!(entry, Some(slice_boundary::callbacks::Callback::PmuTimer));
        let evs = self
            .update_logical_time_rcbs(guest, precise_branch, timer_event)
            .await;

        if guest.thread_state().replaying_lone_slice_end.is_some() {
            // The guest is stopped later, not at this end: its registers are
            // not this end's.
            detlog_debug!(
                "(pre) registers [dtid {}][rcbs {}]. not read: slice end taken without a stop",
                dettid,
                guest.thread_state().thread_logical_time.rcbs(),
            );
        } else if guest.thread_state().guest_past_first_execve() {
            detlog_debug!(
                "(pre) registers [dtid {}][rcbs {}]. {}",
                dettid,
                guest.thread_state().thread_logical_time.rcbs(),
                self.observed_regs(guest).await.display()
            );
        }
        trace!(
            "prehook [dtid {}] Updating rcbs and checking time remaining.",
            dettid
        );
        if let Some(vec) = evs {
            for ev in vec {
                trace_schedevent(guest, ev, false).await;
            }
        }

        // The semantic entry is observed after the original guest-RCB update,
        // before any existing path can reset the slice. The owned token stays
        // with this handler across nested callbacks and awaits.
        preemptions::callback_history::pre(guest.thread_state_mut(), &mut token)
            .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error));
        self.pipe_hand_off_if_due(guest).await;
        self.end_timeslice_if_needed(
            guest,
            boundary,
            &mut token,
            preemptions::callback_history::Site::Prehook,
        )
        .await;
        token
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    /// Yield when accumulated logical time reaches the syscall-boundary target deadline.
    async fn end_timeslice_if_needed<G: Guest<Self>>(
        &self,
        guest: &mut G,
        boundary: CheckIn,
        token: &mut Option<preemptions::callback_history::Token>,
        site: preemptions::callback_history::Site,
    ) {
        if let Some(ends) = slice_boundary::replay_expiration(guest.thread_state())
            .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error))
        {
            if ends {
                self.end_timeslice(guest).await;
            }
            return;
        }
        let thread_state = guest.thread_state();
        // A thread that sent a signal to its own process keeps its turn until
        // it dequeues that signal (`own_signal_turn_hold`).
        if let Some(signal) = thread_state.own_signal_turn_hold {
            trace!(
                "[dtid {}] keeps its turn until it takes signal {}",
                thread_state.dettid, signal
            );
            return;
        }
        if self
            .replay_callback_checkpoint(guest, boundary, token, site)
            .await
            .decides()
        {
            return;
        }
        // An annotated priority-history row ends only at its recorded
        // callback endpoint, never at the first stop that reaches its RCBs.
        if self
            .priority_checkpoint_at(guest, boundary, token, site)
            .await
        {
            return;
        }
        let thread_state = guest.thread_state();
        let Some(slice_end) = thread_state.end_of_timeslice else {
            return;
        };
        let ends = match boundary {
            CheckIn::Event => thread_state.timeslice_expired(),
            #[cfg(target_arch = "x86_64")]
            CheckIn::InstructionTrap => thread_state.instruction_trap_ends_timeslice(&self.cfg),
        };
        if !ends {
            // The slice continues: note whether it is continuing past
            // where the plain bound would have ended it, for this run's
            // own uncapped-slices evidence.
            guest.thread_state_mut().note_slice_continuation();
            return;
        }

        trace!(
            "[dtid {}] logical time {} reached timeslice target {}",
            thread_state.dettid,
            thread_state.thread_logical_time.as_nanos(),
            slice_end
        );
        let origin = self.record_callback_origin(guest, token, site);
        let checkin = PriorityCheckin {
            token: token.as_ref(),
            site,
        };
        self.end_timeslice_with_checkpoint(guest, false, origin, boundary, Some(checkin))
            .await;
    }

    fn record_callback_origin<G: Guest<Self>>(
        &self,
        guest: &G,
        token: &Option<preemptions::callback_history::Token>,
        site: preemptions::callback_history::Site,
    ) -> Option<preemptions::callback_history::Origin> {
        if !preemptions::callback_history::recording_enabled(&self.cfg) {
            return None;
        }
        let thread = guest.thread_state();
        thread.callback_history.origin(thread, token, site)
    }

    /// Under a schedule replay, let the recorded callback checkpoints decide
    /// whether the slice ends at `site`, and say how they did
    /// (`ReplayCheckpoint`): the next checkpoint ended the slice here, or it
    /// ends it later, at a later site of the running callback
    /// (`callback_history::State::ends_later_in_callback`). When it ends it
    /// later, the caller must not end the slice here either: a timer
    /// preemption the record ended in its post-hook, within one RCB of the PMU
    /// maximum, already reaches its replayed branch count in the pre-hook, and
    /// ending it at both would give the replay a scheduler turn, and a turn's
    /// charge of virtual time, that the record does not have.
    async fn replay_callback_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        boundary: CheckIn,
        token: &mut Option<preemptions::callback_history::Token>,
        site: preemptions::callback_history::Site,
    ) -> ReplayCheckpoint {
        if self.cfg.replay_schedule_from.is_none()
            || self.cfg.strict_schedule_boundaries
            || guest.thread_state().own_signal_turn_hold.is_some()
        {
            return ReplayCheckpoint::Undecided;
        }
        let thread = guest.thread_state();
        if let Some(token) = token {
            token.note_cut(thread.callback_history.progress(), site);
        }
        let Some(actual) = thread.callback_history.origin(thread, token, site) else {
            return ReplayCheckpoint::Undecided;
        };
        let Some(origin) = self
            .take_callback_checkpoint(guest, actual.clone(), token.as_ref())
            .await
        else {
            let history = &guest.thread_state().callback_history;
            return if history.ends_later_in_callback(&actual) {
                ReplayCheckpoint::EndsLater
            } else {
                ReplayCheckpoint::Undecided
            };
        };
        self.end_timeslice_with_checkpoint(guest, false, Some(origin), boundary, None)
            .await;
        ReplayCheckpoint::Ended
    }

    /// Priority-history replay of a callback-annotated record
    /// (`Config::annotated_priority_replay`): decide this actual check-in
    /// for the thread's active recorded row. True when it decided: the row
    /// ended at its recorded endpoint, or that endpoint is still ahead and the
    /// slice must not end here. False when the active row has no checkpoint,
    /// and the legacy expiry decides. A refusal ends the run.
    async fn priority_checkpoint_at<G: Guest<Self>>(
        &self,
        guest: &mut G,
        boundary: CheckIn,
        token: &mut Option<preemptions::callback_history::Token>,
        site: preemptions::callback_history::Site,
    ) -> bool {
        if !self.cfg.annotated_priority_replay
            || guest.thread_state().active_priority_row().is_none()
        {
            return false;
        }
        if let Some(token) = token.as_mut() {
            token.note_cut(guest.thread_state().callback_history.progress(), site);
        }
        match self.decide_priority_row(guest, token.as_ref(), Some(site)) {
            preemptions::callback_history::RowDecision::NoCheckpoint => false,
            preemptions::callback_history::RowDecision::Pending => true,
            preemptions::callback_history::RowDecision::Match(checkpoint) => {
                let checkin = PriorityCheckin {
                    token: token.as_ref(),
                    site,
                };
                self.end_timeslice_with_checkpoint(
                    guest,
                    false,
                    Some(checkpoint.origin),
                    boundary,
                    Some(checkin),
                )
                .await;
                true
            }
            preemptions::callback_history::RowDecision::Refuse {
                refusal,
                checkpoint,
                actual,
            } => {
                self.refuse_priority_checkpoint(guest, refusal, checkpoint, actual)
                    .await;
                unreachable!("a priority-history refusal ends the run")
            }
        }
    }

    /// The decision for the thread's active recorded row at a check-in of
    /// `token`'s callback at `site` (`None`: no callback identity), with
    /// progress, time and RCBs observed now.
    fn decide_priority_row<G: Guest<Self>>(
        &self,
        guest: &mut G,
        token: Option<&preemptions::callback_history::Token>,
        site: Option<preemptions::callback_history::Site>,
    ) -> preemptions::callback_history::RowDecision {
        let thread = guest.thread_state();
        let Some(active) = thread.active_priority_row() else {
            return preemptions::callback_history::RowDecision::NoCheckpoint;
        };
        let actual = site.and_then(|site| thread.callback_history.observed(thread, token, site));
        let rcbs = thread.committed_clock_value;
        guest
            .thread_state_mut()
            .callback_history
            .decide_row(active, actual, token, rcbs)
    }

    /// Refuse a recorded callback checkpoint of priority-history replay by
    /// name. With an actual origin, the scheduler first pops its own copy of
    /// the same checkpoint and records the DESYNC line, so both custodies
    /// consume it; a check-in without a callback identity has only the local
    /// one, and the refusal says so. Never returns.
    async fn refuse_priority_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        refusal: preemptions::callback_history::Refusal,
        checkpoint: preemptions::callback_history::Checkpoint,
        actual: Option<preemptions::callback_history::Origin>,
    ) {
        let dettid = guest.thread_state().dettid;
        let observed = match &actual {
            Some(actual) => format!("observed {actual:?}"),
            None => "observed a check-in with no callback identity (scheduler custody not \
                     reported)"
                .to_owned(),
        };
        let message = format!(
            "{}: dtid {} priority-history row {}: expected {:?}, {observed}",
            refusal.name(),
            dettid,
            checkpoint.history_index,
            checkpoint.origin,
        );
        if let Some(actual) = actual {
            let (time, response) = tool_global::send_and_update_time(
                guest,
                tool_global::GlobalRequest::CallbackCheckpointMismatch {
                    checkpoint,
                    hard: true,
                    actual,
                },
            )
            .await;
            assert_eq!(
                (time, response),
                (
                    None,
                    tool_global::GlobalResponse::CallbackCheckpointMismatch(())
                )
            );
        }
        crate::scheduler::exit_on_replay_refusal(&message)
    }

    fn callback_checkpoint_expiry_due<G: Guest<Self>>(
        &self,
        guest: &G,
        boundary: CheckIn,
        site: preemptions::callback_history::Site,
    ) -> bool {
        let thread = guest.thread_state();
        if thread.own_signal_turn_hold.is_some() {
            return false;
        }
        if site == preemptions::callback_history::Site::PosthookPmuEpsilon {
            let epsilon = thread.pmu_epsilon(guest.config());
            return thread.replay_rcb_end.is_none()
                && thread.max_timeslice_end.is_some_and(|maximum| {
                    thread.thread_logical_time.as_nanos() + epsilon > maximum
                });
        }
        thread.end_of_timeslice.is_some()
            && match boundary {
                CheckIn::Event => thread.timeslice_expired(),
                #[cfg(target_arch = "x86_64")]
                CheckIn::InstructionTrap => thread.instruction_trap_ends_timeslice(&self.cfg),
            }
    }

    async fn take_callback_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        actual: preemptions::callback_history::Origin,
        token: Option<&preemptions::callback_history::Token>,
    ) -> Option<preemptions::callback_history::Origin> {
        loop {
            match guest
                .thread_state_mut()
                .callback_history
                .check_at(actual.clone(), token)
            {
                preemptions::callback_history::Decision::Wait => return None,
                preemptions::callback_history::Decision::Act(origin) => return Some(origin),
                preemptions::callback_history::Decision::Mismatch {
                    checkpoint,
                    hard,
                    actual,
                } => {
                    let (time, response) = tool_global::send_and_update_time(
                        guest,
                        tool_global::GlobalRequest::CallbackCheckpointMismatch {
                            checkpoint,
                            hard,
                            actual,
                        },
                    )
                    .await;
                    assert_eq!(
                        (time, response),
                        (
                            None,
                            tool_global::GlobalResponse::CallbackCheckpointMismatch(())
                        )
                    );
                }
            }
        }
    }

    /// A common hook called at the end of *every* handler, just before returning control
    /// to the guest. This enforces the logical target and resets the PMU maximum timer.
    ///
    /// However, note that the thread's timeslice (turn) may have expired DURING this handler.
    /// Therefore the timeslice can end in the posthook as well as in the prehook.
    #[cfg(test)]
    async fn post_handler_hook<G: Guest<Self>>(&self, guest: &mut G, boundary: CheckIn) {
        self.post_handler_hook_observed(guest, boundary, None).await;
    }

    async fn post_handler_hook_observed<G: Guest<Self>>(
        &self,
        guest: &mut G,
        boundary: CheckIn,
        mut token: Option<preemptions::callback_history::Token>,
    ) {
        preemptions::callback_history::post(guest.thread_state_mut(), &token)
            .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error));
        // After the call or trap: an armed crash handler that has returned
        // (the call itself may have unblocked its signal) disarms before
        // this hook can end the slice or hand the turn to another thread
        // (`post_crash`).
        post_crash::note_stop(guest).await;
        // Only `kill` and `rt_sigqueueinfo` set the hold, and they wake no
        // futex waiter (https://github.com/rrnewton/hermit/issues/4034).
        assert!(
            guest.thread_state().own_signal_turn_hold.is_none()
                || !guest.thread_state().yield_after_futex_wake,
            "a futex wake must not end the turn a signal to the sender's own process holds"
        );
        if std::mem::take(&mut guest.thread_state_mut().yield_after_futex_wake) {
            // A turn of its own, outside the timeslice bookkeeping: the slice
            // keeps its deadlines, draws nothing from the thread's chaos PRNG
            // and consumes no recorded preemption point, so a replay that
            // makes the same decision stays aligned with its record. (Under
            // a random `--sched-heuristic` the turn's selection draws from the
            // run queue's generator, as every turn does, identically in record
            // and replay.)
            trace!(
                "posthook [dtid {}] FUTEX_WAKE woke a waiter; yielding to it",
                guest.thread_state().dettid
            );
            let request = Self::yield_request(guest);
            resource_request(guest, request).await;
        }
        self.pipe_hand_off_if_due(guest).await;
        self.end_timeslice_if_needed(
            guest,
            boundary,
            &mut token,
            preemptions::callback_history::Site::Posthook,
        )
        .await;
        self.replay_callback_checkpoint(
            guest,
            boundary,
            &mut token,
            preemptions::callback_history::Site::PosthookPmuEpsilon,
        )
        .await;
        // A row recorded as ending within one RCB of the PMU maximum ends at
        // the same posthook site here; the recorded site is the authority,
        // not a re-derived epsilon test. The signal hold stays authoritative.
        if guest.thread_state().own_signal_turn_hold.is_none() {
            self.priority_checkpoint_at(
                guest,
                boundary,
                &mut token,
                preemptions::callback_history::Site::PosthookPmuEpsilon,
            )
            .await;
        }

        let dettid = guest.thread_state().dettid;
        let mut current_time = guest.thread_state().thread_logical_time.as_nanos();

        if let Some(mut max_timeslice_end) = guest.thread_state().max_timeslice_end {
            assert!(guest.config().max_timeslice.is_some());
            let mut replay_rcb_end = guest.thread_state().replay_rcb_end;
            // TODO: get rid of fractional NANOS_PER_RCB so it's clear that this does not lose precision:
            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-1151)
            let mut clock_multiplier = guest.thread_state().clock_multiplier(guest.config());
            let mut epsilon = guest.thread_state().pmu_epsilon(guest.config());

            if replay_rcb_end.is_none() && current_time + epsilon > max_timeslice_end {
                if guest.thread_state().own_signal_turn_hold.is_some() {
                    // No guest instruction runs before the delivery stop that
                    // ends the hold, and that stop's post-hook ends this slice
                    // and sets the next timer (`own_signal_turn_hold`).
                    trace!(
                        "posthook [dtid {}] past PMU maximum {} while it keeps its turn",
                        dettid, max_timeslice_end
                    );
                    return;
                }
                trace!(
                    "posthook [dtid {}] less than one RCB remains before PMU maximum {}; ending slice",
                    dettid, max_timeslice_end
                );
                let origin = self.record_callback_origin(
                    guest,
                    &token,
                    preemptions::callback_history::Site::PosthookPmuEpsilon,
                );
                let checkin = PriorityCheckin {
                    token: token.as_ref(),
                    site: preemptions::callback_history::Site::PosthookPmuEpsilon,
                };
                self.end_timeslice_with_checkpoint(guest, false, origin, boundary, Some(checkin))
                    .await;
                max_timeslice_end = guest
                    .thread_state()
                    .max_timeslice_end
                    .expect("ending a PMU-backed timeslice must install a new maximum");
                current_time = guest.thread_state().thread_logical_time.as_nanos();
                replay_rcb_end = guest.thread_state().replay_rcb_end;
                if guest.config().replay_edited_preemptions {
                    // The slice ending path chose the new slice with the
                    // margin at the chaos slowdown it installed, which can
                    // differ from the one before; check against that one.
                    // A faithful replay keeps the earlier values for this
                    // check and the timer below, as its recording did, so
                    // that existing records replay unchanged.
                    clock_multiplier = guest.thread_state().clock_multiplier(guest.config());
                    epsilon = guest.thread_state().pmu_epsilon(guest.config());
                }
            }
            if replay_rcb_end.is_none() && current_time + epsilon > max_timeslice_end {
                panic!(
                    "Ended time slice, but current time {} is still beyond PMU maximum {}",
                    current_time, max_timeslice_end
                );
            }

            let current_rcbs = guest.thread_state().thread_logical_time.rcbs();
            let current_pmu_rcbs = guest.thread_state().committed_clock_value;
            // A callback-annotated priority history (`annotated_priority_replay`)
            // holds a row whose recorded endpoint is still ahead: its RCBs,
            // and whether the recorded endpoint is the PMU timer's own stop.
            let pending_checkpoint = if self.cfg.annotated_priority_replay {
                guest.thread_state().pending_checkpoint().map(|checkpoint| {
                    (
                        checkpoint.origin.rcbs,
                        checkpoint.origin.callback == slice_boundary::callbacks::Callback::PmuTimer,
                    )
                })
            } else {
                None
            };
            let pending_checkpoint_rcbs = pending_checkpoint.map(|(rcbs, _)| rcbs);
            if let Some(replay_rcb_end) = replay_rcb_end
                && self.cfg.annotated_priority_replay
                && guest.thread_state().own_signal_turn_hold.is_some()
                && current_pmu_rcbs >= pending_checkpoint_rcbs.unwrap_or(replay_rcb_end)
            {
                // As at the PMU maximum above: no guest instruction runs
                // before the delivery stop that ends the hold, and that stop's
                // hooks decide the row and set the next timer. The hold, the
                // request and the pending checkpoint are left as they are.
                trace!(
                    "posthook [dtid {}] at its recorded RCB deadline {} while it keeps its turn",
                    dettid, replay_rcb_end
                );
                return;
            }
            // The timer aims one RCB past an annotated row's endpoint unless
            // the recorded endpoint is the timer's own stop, and always once
            // the thread waits at the endpoint's RCBs. The recorded path
            // reaches a software endpoint with no stop at those RCBs, and
            // with no further conditional branch, so the timer fires only
            // for a replay that branches past the endpoint, whose next
            // check-in refuses it; the recording saw no stop there, and
            // neither does a faithful replay. This is a physical arm target
            // only; the recorded endpoint is unchanged.
            let replay_rcb_end = match (replay_rcb_end, pending_checkpoint) {
                (Some(end), Some((endpoint, timer_endpoint)))
                    if !timer_endpoint || endpoint == current_pmu_rcbs =>
                {
                    assert_eq!(end, endpoint, "a checkpoint's RCBs are its row's");
                    Some(endpoint.checked_add(1).unwrap_or_else(|| {
                        crate::scheduler::exit_on_scheduler_refusal(&format!(
                            "{}: dtid {} has no RCB beyond its recorded endpoint {} to aim at",
                            preemptions::callback_history::Refusal::Overshot.name(),
                            dettid,
                            endpoint
                        ))
                    }))
                }
                (other, _) => other,
            };
            // With an annotated row pending, a target that is not ahead of the
            // committed RCBs means the thread is already past the recorded
            // endpoint: refuse that by name. The assertion below still guards
            // every other path.
            if let (Some(target), Some((endpoint, _))) = (replay_rcb_end, pending_checkpoint)
                && target <= current_pmu_rcbs
            {
                crate::scheduler::exit_on_scheduler_refusal(&format!(
                    "{}: dtid {} is at RCB {}, past its recorded endpoint {}",
                    preemptions::callback_history::Refusal::Overshot.name(),
                    dettid,
                    current_pmu_rcbs,
                    endpoint
                ));
            }
            let mut replay_offset = guest.thread_state().replay_instruction_offset;
            let (ns_remaining, max_rcbs_remaining) = if let Some(replay_rcb_end) = replay_rcb_end {
                // A timeslice recorded past its branch target is armed exactly
                // as it was recorded: its end can lie up to one branch per step
                // beyond that target. Decided before the deadline check below,
                // because the recorded end of an offset within straight-line
                // code is the target itself, which a replay stopped inside the
                // offset has reached.
                let target =
                    match replay_timer_target(replay_offset, replay_rcb_end, current_pmu_rcbs) {
                        ReplayTimer::Recorded(target) => target,
                        ReplayTimer::InsideOffset(offset) => {
                            report_replay_inside_offset(
                                self.cfg.panic_on_rcb_overshoot,
                                offset,
                                current_pmu_rcbs,
                            );
                            replay_offset = None;
                            // Nothing recorded is left to arm: the slice ends
                            // at the next branch, in a run already marked.
                            current_pmu_rcbs + 1
                        }
                    };
                assert!(
                    target > current_pmu_rcbs,
                    "recorded PMU RCB deadline {} is not ahead of current {}",
                    target,
                    current_pmu_rcbs
                );
                let logical_remaining = if max_timeslice_end > current_time {
                    max_timeslice_end - current_time
                } else {
                    LogicalTime::ZERO
                };
                (logical_remaining, target - current_pmu_rcbs)
            } else if let Some(offset) =
                replay_offset.filter(|_| self.cfg.replay_schedule_from.is_some())
            {
                // A schedule replay of a preemption recorded past its branch
                // target (`trace_schedevent`): the replayer's timeslice runs
                // to the end of the recorded batch of branches, which can lie
                // up to one branch per step beyond the target, so the timer is
                // armed at the recorded target and steps instead, exactly as
                // it was recorded. At or past the target, the recorded point
                // can no longer be reached, as in a preemption replay.
                let logical_remaining = max_timeslice_end - current_time;
                let rcbs =
                    match replay_timer_target(Some(offset), offset.rcb_target, current_pmu_rcbs) {
                        ReplayTimer::Recorded(target) => target - current_pmu_rcbs,
                        ReplayTimer::InsideOffset(offset) => {
                            report_replay_inside_offset(
                                self.cfg.panic_on_rcb_overshoot,
                                offset,
                                current_pmu_rcbs,
                            );
                            replay_offset = None;
                            guest.thread_state_mut().replay_instruction_offset = None;
                            // The timer fires at the next branch, without
                            // steps, and the slice runs on to the replayer's
                            // deadline, in a run already marked.
                            1
                        }
                    };
                (logical_remaining, rcbs)
            } else {
                let logical_remaining = max_timeslice_end - current_time;
                (
                    logical_remaining,
                    logical_remaining.into_rcbs_with_multiplier(clock_multiplier),
                )
            };
            let next_interrupt = self
                .cfg
                .use_rcb_time()
                .then(|| {
                    guest
                        .thread_state()
                        .interrupt_at
                        .range((current_rcbs + 1)..)
                        .next()
                        .copied()
                })
                .flatten();
            let (rcbs_remaining, timer_is_max) =
                choose_rcb_timer(max_rcbs_remaining, current_rcbs, next_interrupt);
            if let Some(next_interrupt) = next_interrupt {
                debug!(
                    "[dtid: {}] current rcbs: {}, next interrupt_at: {}",
                    dettid, current_rcbs, next_interrupt
                )
            }

            trace!(
                "posthook [dtid {}] {} remaining before PMU maximum ({} rcbs).",
                dettid, ns_remaining, rcbs_remaining,
            );

            if replay_rcb_end.is_none() && ns_remaining.is_zero() {
                panic!(
                    "Timer invariant broken: we should not exit a handler with 0 timeslice remaining."
                );
            }
            assert!(rcbs_remaining > 0);
            // The maximum also governs logical expiry and instruction traps.
            // Delivery capability gates only the physical arm and its record.
            if guest.config().use_preemption_timer() {
                trace!(
                    "posthook [dtid {}] Resetting timer to {:?} RCBs in the future (current {})",
                    dettid,
                    rcbs_remaining,
                    guest.thread_state().thread_logical_time.rcbs()
                );
                // The timeslice's own end may be armed past its branch
                // target (`--chaos-instruction-offset`); a manual interrupt
                // never is.
                let armed_offset = if !timer_is_max {
                    None
                } else if replay_rcb_end.is_some() || self.cfg.replay_schedule_from.is_some() {
                    // A preemption replay's row, or a schedule replay's
                    // recorded batch of branches (`None` for one recorded at
                    // its branch target).
                    replay_offset
                } else {
                    let instructions = guest.thread_state().slice_instruction_offset;
                    (instructions > 0).then_some(InstructionOffset {
                        rcb_target: current_pmu_rcbs + rcbs_remaining,
                        instructions,
                    })
                };
                let replaying = guest.thread_state().replaying_lone_slice_end.is_some();
                let end = current_pmu_rcbs + rcbs_remaining;
                // A slice end armed past its branch target is never taken
                // without a stop (`Config::slice_ends_need_a_stop`): the
                // offset's steps run from that stop.
                if armed_offset.is_none()
                    && (replaying || self.skips_lone_slice_end(guest, timer_is_max, end))
                {
                    // No stop at this slice end: the thread's next entry into
                    // Detcore processes it at this branch count. While a
                    // skipped end is processed, the next one is only noted;
                    // the counter has already passed it or the caller arms.
                    let thread_state = guest.thread_state_mut();
                    thread_state.lone_slice_end = Some(end);
                    thread_state.last_rcb_timer = None;
                    thread_state.last_rcb_timer_is_max = false;
                    thread_state.armed_instruction_offset = None;
                    if !replaying {
                        arm_lone_backstop(guest, rcbs_remaining);
                    }
                } else {
                    {
                        let thread_state = guest.thread_state_mut();
                        thread_state.lone_slice_end = None;
                        thread_state.last_rcb_timer = Some(rcbs_remaining);
                        thread_state.last_rcb_timer_is_max = timer_is_max;
                        thread_state.armed_instruction_offset = armed_offset;
                    }

                    if guest.config().imprecise_timers {
                        guest
                            .set_timer(TimerSchedule::Rcbs(rcbs_remaining))
                            .expect("Failed to set timer");
                    } else {
                        let schedule = match armed_offset {
                            Some(offset) => TimerSchedule::RcbsAndInstructions(
                                rcbs_remaining,
                                offset.instructions,
                            ),
                            None => TimerSchedule::Rcbs(rcbs_remaining),
                        };
                        guest
                            .set_timer_precise(schedule)
                            .expect("Failed to set timer");
                    }
                }
            } else {
                guest.thread_state_mut().last_rcb_timer = None;
                guest.thread_state_mut().last_rcb_timer_is_max = false;
                guest.thread_state_mut().armed_instruction_offset = None;
            }
        } else {
            assert!(guest.config().max_timeslice.is_none());
            guest.thread_state_mut().last_rcb_timer = None;
            guest.thread_state_mut().last_rcb_timer_is_max = false;
            guest.thread_state_mut().armed_instruction_offset = None;
        }

        if guest.thread_state().replaying_lone_slice_end.is_some() {
            detlog_debug!(
                "(post) registers [dtid {}][rcbs {}]. not read: slice end taken without a stop",
                guest.thread_state().dettid,
                guest.thread_state().thread_logical_time.rcbs(),
            );
        } else if guest.thread_state().guest_past_first_execve() {
            detlog_debug!(
                "(post) registers [dtid {}][rcbs {}]. {}",
                dettid,
                guest.thread_state().thread_logical_time.rcbs(),
                self.observed_regs(guest).await.display(),
            );
        }
    }

    /// End this logical timeslice and talk to the scheduler before continuing.
    ///
    /// Effects
    ///  - ends timeslice (mutating thread stats and both deadlines)
    ///  - priority change / yield RPC
    async fn end_timeslice<G: Guest<Self>>(&self, guest: &mut G) {
        self.end_timeslice_with_sched_yield(guest, false).await;
    }

    async fn end_timeslice_for_sched_yield<G: Guest<Self>>(&self, guest: &mut G) {
        self.end_timeslice_with_sched_yield(guest, true).await;
    }

    async fn end_timeslice_with_sched_yield<G: Guest<Self>>(
        &self,
        guest: &mut G,
        explicit_sched_yield: bool,
    ) {
        self.end_timeslice_with_checkpoint(guest, explicit_sched_yield, None, CheckIn::Event, None)
            .await;
    }

    async fn end_timeslice_with_checkpoint<G: Guest<Self>>(
        &self,
        guest: &mut G,
        mut explicit_sched_yield: bool,
        mut checkpoint: Option<preemptions::callback_history::Origin>,
        check_in: CheckIn,
        checkin: Option<PriorityCheckin<'_>>,
    ) {
        let chaos = guest.config().chaos_draws_schedule();
        loop {
            let thread_state = guest.thread_state();
            let dettid = thread_state.dettid;
            let end_time = thread_state.thread_logical_time.as_nanos();
            if let Some(origin) = &checkpoint {
                checkpoint = Some(thread_state.callback_history.refresh(thread_state, origin));
            }
            info!(
                "[detcore, dtid {}] ending timeslice T{}. {} syscalls and {} signals this timeslice.",
                dettid,
                thread_state.stats.timeslice_count,
                thread_state.stats.timeslice_syscall_count,
                thread_state.stats.timeslice_signal_count,
            );
            let replay_checkpoint = checkpoint.is_some() && self.cfg.replay_schedule_from.is_some();
            // Read the live cursor authority after checkpoint acquisition and
            // any replay handoff. The administrative turn subsumes an expiry
            // already due at this exact site, including its original reset.
            let expiry_due = replay_checkpoint
                && self.callback_checkpoint_expiry_due(
                    guest,
                    check_in,
                    checkpoint.as_ref().unwrap().site,
                );
            // The recorded row this slice end acknowledges, read before
            // `next_timeslice` installs the next one.
            let priority_row = if self.cfg.annotated_priority_replay {
                match guest.thread_state().active_priority_row() {
                    Some(preemptions::callback_history::ActiveRow::Row(row)) => {
                        Some(u64::try_from(row).expect("row index fits in u64"))
                    }
                    _ => None,
                }
            } else {
                None
            };
            // Where the timer of the timeslice this ends was armed, for one
            // armed with `--chaos-instruction-offset`: taken only where the
            // slice really ends, and published for the change point that
            // ends it, which records it. A later pass of this loop ends no
            // armed slice.
            let mut ended_offset = None;
            let (maybe_prio, boundary) = {
                let thread = guest.thread_state_mut();
                if replay_checkpoint && !expiry_due {
                    // The event cursor may just have installed a future deadline,
                    // including through a TraceReplay resume. This administrative
                    // pass does not draw a slice end or close the slice; it only
                    // restarts the backstop, as the recorded run's new slice
                    // had it. Later real grants may update that authority
                    // normally; do not snapshot it here.
                    // Recording began a slice here, including its slowdown
                    // epoch. The cursor's future deadline is not this boundary.
                    // With no logical slice, recording skipped that refresh too.
                    if self
                        .cfg
                        .target_timeslice
                        .or(self.cfg.max_timeslice)
                        .is_some()
                    {
                        thread.refresh_chaos_epoch(&self.cfg, end_time);
                    }
                    thread.restart_replay_backstop(&self.cfg);
                    (None, None)
                } else if let Some(mut observed) = thread.slice_boundary.take() {
                    ended_offset = thread.take_ended_slice_offset();
                    let result =
                        observed.close_slice(thread, &self.cfg, explicit_sched_yield, None);
                    thread.slice_boundary = Some(observed);
                    let closed = result.unwrap_or_else(|error| {
                        crate::scheduler::exit_on_scheduler_refusal(&error)
                    });
                    (closed.next_priority, Some(Box::new(closed.boundary)))
                } else {
                    ended_offset = thread.take_ended_slice_offset();
                    (thread.next_timeslice(&self.cfg), None)
                }
            };

            // A preemption replay's change point at or before the thread's
            // last one means the thread left its record (a slice closed with
            // no time in it). Filed, it was never granted and the replay
            // stalled until `--timeout`. Report it and run on without the
            // record's remaining ends for this thread: the run ends in the
            // replay-departure refusal instead. Publication is acknowledged before
            // abandonment, even if no other resource request follows.
            if !replay_checkpoint && maybe_prio.is_some() {
                let thread = guest.thread_state_mut();
                if let Err(last) = thread.file_replay_change_point(&self.cfg, end_time) {
                    tool_local::report_stale_replay_filing(
                        self.cfg.panic_on_rcb_overshoot,
                        dettid,
                        thread.stats.timeslice_count,
                        end_time,
                        last,
                    );
                    let slice = thread.stats.timeslice_count;
                    tool_global::replay_departure::publish(guest, last, end_time, slice).await;
                    guest.thread_state_mut().abandon_replayed_slices(&self.cfg);
                    break;
                }
            }

            // Only a change point records an offset; nothing is sent for a
            // timeslice armed without one.
            if let Some(offset) = ended_offset
                && !replay_checkpoint
                && (maybe_prio.is_some() || chaos)
            {
                tool_global::publish_instruction_offset(guest, offset).await;
            }

            // Depending on chaos mode, a received timer event is either a preemption or a changepoint
            let mut req = if replay_checkpoint {
                // The selected scheduler operation reads its current replay
                // band. This placeholder never changes that band at filing.
                Self::priority_changepoint_request(
                    guest,
                    end_time,
                    scheduler::runqueue::DEFAULT_PRIORITY,
                )
            } else if let Some(prio) = maybe_prio {
                Self::priority_changepoint_request(guest, end_time, prio)
            } else if chaos {
                Self::random_priority_changepoint_request(guest, end_time)
            } else if explicit_sched_yield && self.cfg.replay_schedule_from.is_none() {
                Self::sched_yield_request(guest)
            } else {
                Self::yield_request(guest)
            };
            req.slice_boundary = boundary;
            req.callback_checkpoint = checkpoint.clone().map(Box::new);
            req.priority_row = priority_row;
            req.slice_expired = !explicit_sched_yield;
            resource_request(guest, req).await;

            if self.cfg.replay_schedule_from.is_some()
                && let Some(origin) = &checkpoint
            {
                let thread = guest.thread_state();
                let actual = thread.callback_history.refresh(thread, origin);
                checkpoint = self.take_callback_checkpoint(guest, actual, None).await;
                if checkpoint.is_some() {
                    continue;
                }
                break;
            }

            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-1151)
            // Multiple scheduler commits can occur without an intervening
            // conditional branch. Exact-RCB replay represents those as
            // adjacent zero-RCB slices, which must be consumed before the
            // guest resumes.
            let ends = match slice_boundary::replay_expiration(guest.thread_state())
                .unwrap_or_else(|error| crate::scheduler::exit_on_scheduler_refusal(&error))
            {
                Some(ends) => ends,
                // A callback-annotated priority history decides each row
                // this check-in installs from the same actual callback and
                // site, with refreshed progress. Only an unannotated row
                // takes the legacy expiry, and it inherits no origin.
                None if self.cfg.annotated_priority_replay => {
                    let (token, site) = match checkin {
                        Some(checkin) => (checkin.token, Some(checkin.site)),
                        None => (None, None),
                    };
                    match self.decide_priority_row(guest, token, site) {
                        preemptions::callback_history::RowDecision::NoCheckpoint => {
                            checkpoint = None;
                            guest.thread_state().timeslice_expired()
                        }
                        preemptions::callback_history::RowDecision::Pending => false,
                        preemptions::callback_history::RowDecision::Match(next) => {
                            checkpoint = Some(next.origin);
                            true
                        }
                        preemptions::callback_history::RowDecision::Refuse {
                            refusal,
                            checkpoint,
                            actual,
                        } => {
                            self.refuse_priority_checkpoint(guest, refusal, checkpoint, actual)
                                .await;
                            unreachable!("a priority-history refusal ends the run")
                        }
                    }
                }
                None => guest.thread_state().timeslice_expired(),
            };
            if !ends {
                break;
            }
            explicit_sched_yield = false;
        }
    }

    /// Hash the guest REGISTER FILE and log it.
    ///
    /// # The sampling boundary: GUEST-LOGICAL CONTROL, never handler interior
    ///
    /// This is called from exactly one place -- immediately after a syscall has finished and its
    /// result has been written back, before the guest resumes. At that instant the guest
    /// LOGICALLY HAS CONTROL: the architectural state is what the guest itself would observe at
    /// its own RIP, and it is the same instant at which stack and heap are already hashed.
    ///
    /// It is deliberately NOT sampled anywhere inside a tool handler. A backend that runs its
    /// handler IN-GUEST (sabre, liteinst, e9patch) executes instructions the ptrace reference
    /// never executes, using guest registers as scratch while it does. Registers there
    /// legitimately differ across backends, so comparing them would report correct behaviour as a
    /// divergence and burn the prefix-depth ratchet on artifacts. Handler-interior state is out of
    /// the domain, not excluded from it by a filter -- the same "define the domain" rule the heap
    /// definition follows.
    ///
    /// # What is in the hash, and what is deliberately not
    ///
    /// Included: the general-purpose registers the guest can observe, `rip`, `rsp`, `rflags`,
    /// `orig_rax`, and the TLS bases `fs_base`/`gs_base`.
    ///
    /// EXCLUDED, with reasons rather than by convenience:
    /// * `rcx` and `r11` -- architecturally clobbered by the `SYSCALL` instruction, which stores
    ///   the return RIP and RFLAGS in them. They carry no information beyond `rip`/`eflags`, which
    ///   ARE hashed, and a patching backend that reaches the kernel by some route other than a
    ///   bare `SYSCALL` will leave different values there for a reason that is not a determinism
    ///   defect.
    /// * The segment selectors `cs`/`ss`/`ds`/`es`/`fs`/`gs` -- constant for a 64-bit userspace
    ///   guest, so they add no signal; the TLS BASES are what a guest actually observes and those
    ///   are hashed.
    ///
    /// That is the x86_64 list. On aarch64 the hash covers `x0`-`x30` except `x7`, then `sp`,
    /// `pc` and `pstate`; `x7` holds the kernel's ptrace entry/exit marker at a syscall stop, not
    /// guest state (`arch::detlog_register_words`).
    fn detlog_registers<G: Guest<Self>>(
        &self,
        guest: &mut G,
        regs: &libc::user_regs_struct,
        seq: u64,
    ) {
        if !self.cfg.detlog_regs {
            return;
        }
        // COST TIER: cadence 1 == full (every control point); N > 1 == spot-check every Nth.
        // The cadence index is a PER-THREAD counter, NOT a shared one: a global atomic would be
        // incremented in whatever order threads happen to reach it, so the cadence -- and
        // therefore which points got sampled -- would itself be nondeterministic. A determinism
        // instrument must not have a nondeterministic sampling schedule.
        //
        // It is `stats.syscall_count`, which starts at ZERO, rather than the syscall ORDINAL used
        // in the log (which starts at 2). With the ordinal, a guest whose control points never
        // land on a multiple of the cadence emitted NOTHING and the run still reported PASS -- a
        // spot-tier green backed by zero samples. Indexing from zero makes the first control point
        // of every thread always sampled, so a spot-tier run can never be silently empty.
        let cadence = self.cfg.detlog_regs_cadence.max(1);
        let index = {
            let stats = &mut guest.thread_state_mut().stats;
            let i = stats.regs_sample_index;
            stats.regs_sample_index = i.saturating_add(1);
            i
        };
        let _ = seq;
        if !index.is_multiple_of(cadence) {
            return;
        }
        let tier = if cadence == 1 {
            "full".to_string()
        } else {
            format!("spot-1/{cadence}")
        };
        let words = arch::detlog_register_words(regs);
        let mut bytes = Vec::with_capacity(words.len() * 8);
        for v in words {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        detlog!(
            "[registers][dtid {}] control_point=syscall-exit tier={} {}",
            guest.thread_state().dettid,
            tier,
            Digest::new(&bytes)
        );
    }

    fn detlog_memory_maps<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), reverie::Error> {
        if !(self.cfg.detlog_stack || self.cfg.detlog_heap || self.cfg.detlog_anon.is_some()) {
            // Don't incur the *significant* performance penalty for reading
            // /proc/maps unless one of these flags is enabled.
            return Ok(());
        }
        // ...and don't incur it when nothing would observe the record either.
        //
        // The hash below is an argument to `detlog!`, so `tracing` already skips
        // it when INFO is disabled. Enumerating the maps is NOT: it happens
        // before the macro, on every syscall, whether or not a record is ever
        // written. Measured on a QEMU/Linux boot with `RUST_LOG` unset, where
        // each run emitted 123 bytes of log in total: no flag 43.71s,
        // `--detlog-stack` 190.37s (4.36x), `--detlog-heap` 207.90s (4.76x).
        // `--detlog-regs` was already inert because everything it does before
        // its own `detlog!` is trivial; this restores the same property here.
        //
        // Skipping is invisible to the guest: enumerating maps and hashing guest
        // memory are host-side observations of the tracee that neither issue a
        // guest syscall nor advance virtual time, so a run that skips them
        // executes the same guest instruction stream as one that does not.
        if !detlog_observed!() {
            return Ok(());
        }
        // Out-of-process backends (e.g. KVM) report their guest memory regions
        // directly, because `guest.pid()` is the host VMM process there and its
        // `/proc/<pid>/maps` describes the VMM, not the guest address space.
        // Reading those host addresses through `guest.memory()` (guest-address
        // space) would fault and abort the syscall. When the backend supplies
        // regions, hash those guest ranges; otherwise fall back to the ptrace
        // path of parsing `/proc/<pid>/maps`.
        if let Some(regions) = guest.detlog_memory_regions() {
            for region in regions {
                let want = match region.kind {
                    reverie::DetlogRegionKind::Stack => self.cfg.detlog_stack,
                    reverie::DetlogRegionKind::Heap => self.cfg.detlog_heap,
                };
                if !want {
                    continue;
                }
                let dettid = guest.thread_state().dettid;
                detlog!(
                    "[memory][dtid {}] {:?} {:#x}-{:#x}->{}",
                    dettid,
                    region.kind,
                    region.start,
                    region.end,
                    procmaps::compute_hash_range(guest, region.start, region.end)?
                )
            }
            return Ok(());
        }
        // Where Detcore answers brk from its model (a launcher run), the
        // kernel's `[heap]` is the launcher's, not the guest's.
        let modeled_brk = guest
            .thread_state()
            .memory_metadata
            .lock()
            .expect("memory metadata mutex poisoned")
            .brk_model
            .is_some();
        let mut labelled_heap = false;
        let anon = self.cfg.detlog_anon;
        for mmap in procmaps::from_pid(guest.pid(), |map| match map.pathname {
            procmaps::MMapPath::Stack if self.cfg.detlog_stack => true,
            procmaps::MMapPath::Heap if self.cfg.detlog_heap && !modeled_brk => true,
            _ => anon.is_some() && procmaps::is_hashed_anonymous(map),
        })? {
            labelled_heap |= matches!(mmap.pathname, procmaps::MMapPath::Heap);
            let dettid = guest.thread_state().dettid;
            if !procmaps::is_hashed_anonymous(&mmap) {
                detlog!(
                    "[memory][dtid {}] {}->{}",
                    dettid,
                    procmaps::display(&mmap),
                    procmaps::compute_hash(guest, &mmap)?
                );
                continue;
            }
            // `--detlog-anon`: a mapping another thread of the process unmaps
            // between the listing and the read (threads not sequentialized)
            // is recorded as unreadable rather than failing the guest's call.
            let pages = anon == Some(detcore_model::config::DetlogAnon::Pages);
            match procmaps::compute_hash_and_pages(guest, mmap.address.0, mmap.address.1, pages) {
                Ok(procmaps::AnonHash::Hashed(digest, Some(pages))) => detlog!(
                    "[memory][dtid {}] {}->{} pages={}",
                    dettid,
                    procmaps::display(&mmap),
                    digest,
                    pages
                ),
                Ok(procmaps::AnonHash::Hashed(digest, None)) => detlog!(
                    "[memory][dtid {}] {}->{}",
                    dettid,
                    procmaps::display(&mmap),
                    digest
                ),
                Ok(procmaps::AnonHash::TooLarge(size)) => detlog!(
                    "[memory][dtid {}] {}->too large ({size} bytes)",
                    dettid,
                    procmaps::display(&mmap)
                ),
                Err(error) => detlog!(
                    "[memory][dtid {}] {}->unreadable ({error})",
                    dettid,
                    procmaps::display(&mmap)
                ),
            }
        }

        // The kernel labels `[heap]` only for `[mm->start_brk, mm->brk)`. Under a
        // backend that loads the guest itself (DynamoRIO) that break belongs to
        // the loader, so the guest's heap is an unlabelled anonymous mapping and
        // the filter above matches nothing. Emitting no record there is worse
        // than a wrong one: downstream a zero-record heap comparison reads as
        // "compared and matched" rather than "never measured". Fall back to the
        // brk range Detcore observed, which identifies the heap on every backend.
        // Where Detcore models the break, the observed range is the model's.
        if self.cfg.detlog_heap && !labelled_heap {
            self.detlog_brk_heap(guest)?;
        }
        Ok(())
    }

    /// Emit the `[heap]` record from the observed program break, for backends
    /// where the kernel does not label the guest's heap.
    ///
    /// Reports `[start_brk, brk)` -- the range Detcore observed -- taking the
    /// non-address columns from the enclosing anonymous mapping, so the record
    /// is textually comparable with the labelled record another backend
    /// produces for the same guest.
    ///
    /// ⚠️ THE EXTENT IS THE OBSERVED BREAK, NOT THE MAPPING THAT CONTAINS IT,
    /// and the two are not the same region. The selector below admits any
    /// anonymous mapping with `address.0 <= start && end <= address.1`, which
    /// is a SUPERSET by construction. Reporting that mapping instead would make
    /// the comparability claim above true only when the arena happens to
    /// coincide with the break, and would fold non-heap bytes into the digest.
    /// On the backend this path exists for, the premise is that the LOADER owns
    /// the break, so those extra bytes are loader arena -- the least
    /// reproducible region in the process. A silently empty record would become
    /// a loudly divergent one, for a reason that is not the guest's heap.
    ///
    /// The labelled path above hashes its mapping directly, which is correct
    /// there because the kernel defines `[heap]` as exactly `[start_brk, brk)`.
    /// Both paths therefore report the same quantity.
    fn detlog_brk_heap<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), reverie::Error> {
        let Some((start, end)) = guest
            .thread_state()
            .memory_metadata
            .lock()
            .expect("memory metadata mutex poisoned")
            .brk_heap_range()
        else {
            return Ok(());
        };
        let modeled = guest
            .thread_state()
            .memory_metadata
            .lock()
            .expect("memory metadata mutex poisoned")
            .brk_model
            .is_some();
        if modeled {
            return self.detlog_modeled_brk_heap(guest, start, end);
        }
        let enclosing = procmaps::from_pid(guest.pid(), |map| {
            matches!(map.pathname, procmaps::MMapPath::Anonymous)
                && map.address.0 <= start
                && end <= map.address.1
        })?;
        let Some(mmap) = enclosing.into_iter().next() else {
            return Ok(());
        };
        let dettid = guest.thread_state().dettid;
        detlog!(
            "[memory][dtid {}] {}->{}",
            dettid,
            procmaps::display_range_as(&mmap, start, end, "[heap]"),
            procmaps::compute_hash_range(guest, start, end)?
        );
        Ok(())
    }

    /// The heap records where Detcore models the break (a launcher run): one
    /// per anonymous mapping that holds part of the modeled `[start, end)`,
    /// clipped to it, as Linux's `[heap]` is one mapping per piece once an
    /// mprotect splits it, and up to the break's page-aligned end, where the
    /// kernel's `[heap]` mapping ends. So the records are the ones the
    /// kernel's `[heap]` mappings give where the kernel's break is the
    /// guest's, and a heap whose pages the guest unmapped gives none, as
    /// Linux's label goes with its last page.
    fn detlog_modeled_brk_heap<G: Guest<Self>>(
        &self,
        guest: &mut G,
        start: u64,
        end: u64,
    ) -> Result<(), reverie::Error> {
        // The page brk(2) rounds the break up to.
        let page_mask = crate::page::page_size() - 1;
        let end = end
            .checked_add(page_mask)
            .map_or(end, |end| end & !page_mask);
        let pieces = procmaps::from_pid(guest.pid(), |map| {
            matches!(map.pathname, procmaps::MMapPath::Anonymous)
                && map.address.0 < end
                && start < map.address.1
        })?;
        let dettid = guest.thread_state().dettid;
        for piece in pieces {
            let (from, to) = (piece.address.0.max(start), piece.address.1.min(end));
            detlog!(
                "[memory][dtid {}] {}->{}",
                dettid,
                procmaps::display_range_as(&piece, from, to, "[heap]"),
                procmaps::compute_hash_range(guest, from, to)?
            );
        }
        Ok(())
    }
}

/// A syscall's six argument registers as the access trace records them.
fn raw_syscall_args(args: reverie::syscalls::SyscallArgs) -> [u64; 6] {
    [
        args.arg0 as u64,
        args.arg1 as u64,
        args.arg2 as u64,
        args.arg3 as u64,
        args.arg4 as u64,
        args.arg5 as u64,
    ]
}

/// Render a finished syscall for the `finish syscall` DETLOG line.
///
/// Output pointers are dereferenced only when the kernel can have written
/// them. Linux leaves the output buffer of the syscalls listed in
/// [`failure_leaves_outputs_unwritten`] untouched when they fail with any errno
/// other than EFAULT, so rendering it would publish whatever the guest
/// happened to have there -- typically uninitialized stack -- as if it were a
/// result, and two otherwise identical runs would diverge on it
/// (<https://github.com/rrnewton/hermit/issues/3153>). For those syscalls such
/// a failure renders the pointer arguments without their pointees; the errno
/// is printed next to this rendering from the result itself.
///
/// EFAULT keeps the outputs rendered, because it is also the error of a copy
/// that faulted part way: `copy_to_user()` may already have stored a prefix of
/// the struct, which the guest can read and DETLOG must show. A tool error is
/// not a guest errno and proves nothing about the buffer, so it keeps them
/// rendered too.
///
/// Every other syscall keeps rendering its outputs on failure, because some
/// Linux syscalls do write an output on an error return (for example
/// `gettimeofday` stores `tv` before it faults on a bad `tz`). Hiding such an
/// output would remove real evidence from DETLOG.
fn display_syscall_finished<'a, M: MemoryAccess>(
    syscall: &'a Syscall,
    memory: &'a M,
    result: &Result<i64, Error>,
) -> reverie::syscalls::Display<'a, M, Syscall> {
    match syscall {
        // Address only: the whole `fstat` structure is hashed and every field
        // decoded in the call's `[iobuf]` record (`io_buffers::stat_fields`),
        // which is where it is compared, so it is not printed twice. That
        // record retires T136880615 ("fstat structure isn't fully deterministic
        // yet"): strict verify of `fstat` on stdio, a pipe, a socketpair, an
        // eventfd, a memfd and an unlinked file passes on ptrace (review of
        // https://github.com/rrnewton/hermit/pull/4559), and a procfs root
        // reports one link on every backend (`determinize_stat`).
        Syscall::Fstat(_) => syscall.display(memory),
        _ if failure_proves_outputs_unwritten(result)
            && failure_leaves_outputs_unwritten(syscall) =>
        {
            syscall.display(memory)
        }
        _ => syscall.display_with_outputs(memory),
    }
}

/// Syscalls whose output buffer Linux does not write when the syscall fails
/// with an errno other than EFAULT, restricted to those whose output the pinned Reverie formatter dereferences.
///
/// This is deliberately a list of syscalls PROVEN not to write on failure,
/// rather than a list of exceptions that do: a syscall missing from it keeps
/// its outputs rendered, which can at worst show stale guest memory, whereas a
/// syscall wrongly missing from an exception list would silently hide a value
/// the kernel really wrote.
///
/// Kernel behaviour (Linux `fs/stat.c`, `kernel/time/posix-timers.c`):
///
/// - `stat`, `lstat`, `fstat`, `newfstatat`: `vfs_stat()`, `vfs_lstat()`,
///   `vfs_fstat()` and `vfs_fstatat()` return their error before
///   `cp_new_stat()` is called, so the `struct stat` is never copied out.
///   Hermit's `handle_stat_family` likewise returns the injected syscall's
///   error before it rewrites the buffer.
/// - `statx`: `do_statx()` returns the `vfs_statx()` error before
///   `cp_statx()` copies the `struct statx` out.
/// - `clock_gettime`: `put_timespec64()` runs only when
///   `kc->clock_get_timespec()` succeeded (`if (!error && put_timespec64(..))`),
///   and an unknown clock returns `-EINVAL` before that. Hermit's
///   `handle_clock_gettime` writes `tp` only on its success path.
///
/// In every case the one failure that follows a copy attempt is the `-EFAULT`
/// from the copy itself, where `copy_to_user()` may have stored a prefix of
/// the struct before faulting. [`failure_proves_outputs_unwritten`] therefore
/// keeps rendering EFAULT failures, so that partial prefix stays visible.
///
/// `gettimeofday` is intentionally absent: `SYSCALL_DEFINE2(gettimeofday)` in
/// `kernel/time/time.c` stores `tv` and then returns `-EFAULT` if copying
/// `tz` faults, so its rendered output can be kernel-written on failure.
fn failure_leaves_outputs_unwritten(syscall: &Syscall) -> bool {
    match syscall {
        Syscall::Fstat(_) | Syscall::Statx(_) | Syscall::ClockGettime(_) => true,
        #[cfg(target_arch = "x86_64")]
        Syscall::Stat(_) | Syscall::Lstat(_) | Syscall::Newfstatat(_) => true,
        #[cfg(target_arch = "aarch64")]
        Syscall::Fstatat(_) => true,
        _ => false,
    }
}

/// Whether `result` is a failure that, for a syscall listed in
/// [`failure_leaves_outputs_unwritten`], proves Linux stored no output: a
/// guest errno other than EFAULT. EFAULT can follow a partial copy, and a
/// tool error is not the syscall's result.
fn failure_proves_outputs_unwritten(result: &Result<i64, Error>) -> bool {
    matches!(result, Err(Error::Errno(errno)) if *errno != Errno::EFAULT)
}

/// Whether `pkey_mprotect(start, len, prot, key)`, which returned `result`,
/// may have applied a protection key to some pages
/// (`MemoryMetadata::protection_keys`). It cannot have when:
/// - `key` is -1: that is plain `mprotect` (`mprotect` is
///   `do_mprotect_pkey(start, len, prot, -1)`, mm/mprotect.c), which applies
///   no key a writable page can carry (on x86 it can give a mapping that is
///   only `PROT_EXEC` the kernel's execute-only key, a page Detcore's
///   write-back refuses anyway, and Linux resets that key when the mapping
///   leaves execute-only protection, arch/x86/mm/pkeys.c);
/// - it returned ENOSYS: it never ran (a backend that refuses the
///   protection-key calls answers every pkey_mprotect so);
/// - `len` is 0: Linux returns 0 or EINVAL having changed nothing;
/// - it failed, and its arguments are ones `do_mprotect_pkey` refuses before
///   it takes the mmap lock, so before it changes any mapping: both
///   `PROT_GROWSDOWN` and `PROT_GROWSUP`, a start that is not page-aligned
///   (untagging an address changes only its high bits), or a `prot` bit other
///   than `PROT_READ`, `PROT_WRITE`, `PROT_EXEC`, `PROT_SEM` and those two
///   (x86-64 has the generic `arch_validate_prot`).
///
/// Any other call may have, failures included: one that fails part way
/// (ENOMEM, EACCES, or EINVAL from a check of a later VMA) can have applied
/// the key to the VMAs before, and Linux does not say which; nor can an
/// EINVAL for a key never allocated, which Linux returns before it changes
/// anything, be told from those by its result.
fn pkey_mprotect_may_apply_a_key(
    start: usize,
    len: usize,
    prot: usize,
    key: usize,
    result: &Result<i64, Error>,
) -> bool {
    /// `PROT_SEM` (include/uapi/asm-generic/mman-common.h).
    const PROT_SEM: usize = 0x8;
    /// x86-64's page size.
    const PAGE: usize = 4096;
    let grows = (libc::PROT_GROWSDOWN | libc::PROT_GROWSUP) as usize;
    let known = (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) as usize | PROT_SEM | grows;
    let refused_before_any_change =
        (prot & grows) == grows || !start.is_multiple_of(PAGE) || (prot & !known) != 0;
    let never_applied = key as i32 == -1
        || len == 0
        || matches!(result, Err(Error::Errno(Errno::ENOSYS)))
        || (result.is_err() && refused_before_any_change);
    !never_applied
}

/// The happens-before request a syscall entry makes once its result is
/// decided, for the posthook anchors it reached at its prehook (`anchors`), or
/// `None` (<https://github.com/rrnewton/hermit/issues/3929>):
/// - a value or a guest errno other than an internal restart code is a
///   completion: Linux returns it unchanged, so the anchors fire
///   ([`ResourceID::HappensBeforeSyscallCheckpoint`]);
/// - an internal restart code (`ERESTARTSYS`, `ERESTARTNOINTR`,
///   `ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`) is refused
///   ([`ResourceID::HappensBeforePosthookInterrupted`]): the kernel decides
///   only at signal delivery, after this point, whether the guest sees `EINTR`
///   or the entry is restarted and never returns, so neither firing nor not
///   firing would keep the anchor's promise;
/// - a tool or backend failure is not a result the guest receives; nothing
///   fires, and the failure ends the run on its own path.
fn posthook_checkpoint(
    count: u64,
    anchors: Vec<String>,
    result: &Result<i64, Error>,
) -> Option<ResourceID> {
    if anchors.is_empty() {
        return None;
    }
    match result {
        Err(Error::Errno(
            errno @ (Errno::ERESTARTSYS
            | Errno::ERESTARTNOINTR
            | Errno::ERESTARTNOHAND
            | Errno::ERESTART_RESTARTBLOCK),
        )) => Some(ResourceID::HappensBeforePosthookInterrupted {
            count,
            anchors,
            code: errno
                .name()
                .map_or_else(|| errno.to_string(), str::to_owned),
        }),
        Ok(_) | Err(Error::Errno(_)) => {
            Some(ResourceID::HappensBeforeSyscallCheckpoint { count, anchors })
        }
        Err(_) => None,
    }
}

#[reverie::tool]
impl<T: RecordOrReplay> Tool for Detcore<T> {
    type GlobalState = GlobalState;
    type ThreadState = ThreadState<T::ThreadState>;

    fn stream_role() -> reverie::ToolStreamRole {
        T::stream_role()
    }

    fn observes_native_syscalls(config: &Config) -> bool {
        matches!(
            config.guest_ids,
            detcore_model::pid::GuestIds::Chosen { .. }
        )
    }

    fn observe_native_syscall(
        &self,
        _state: &Self::ThreadState,
        facts: &dyn reverie::native_syscall::NativeSyscallFacts,
        call: &reverie::native_syscall::NativeSyscallCall,
    ) -> Result<Option<std::sync::Arc<dyn reverie::native_syscall::NativeSyscallObserver>>, Error>
    {
        crate::reserved_input::observe_native_syscall(facts, call)
    }

    fn facility_admission(config: &Config) -> Result<(), reverie::Error> {
        // This is an operational pre-start hook. subscriptions and the
        // capability queries remain pure, including when called by another
        // Tool to decide whether its own guarantees hold.
        //
        // `subscriptions` leaves the untrapped calls out whenever the mode is
        // on, so its prerequisites are checked here, where every launch
        // passes, and not only by `hermit run`'s validation.
        untrap_passthrough_admission(config)
            .map_err(|refusal| reverie::Error::Tool(anyhow::Error::new(refusal)))?;
        if let Err(refusal) =
            crate::record_or_replay::require_chosen_input_stream(config, T::stream_role())
        {
            crate::scheduler::exit_on_scheduler_refusal(&refusal);
        }
        // Rewriting exclusive loops in the guest's memory needs a host
        // that executes the rewritten instructions and threads that
        // cannot run the code while it is written. The CLI refuses both
        // for its own launches; this is the same admission for every
        // other launch path.
        if let Some(refusal) =
            config.rewrite_exclusives_in_memory_refusal(crate::aarch64_lse::host_has_lse_atomics())
        {
            return Err(reverie::Error::Tool(anyhow::anyhow!(refusal)));
        }
        // Under --strict on KVM, where no guest descriptor's identity can be
        // read, a host that offers binder in any form refuses the run before
        // it starts, a temporary conservative policy
        // (`syscalls::binder::kvm_strict_binder_admission`).
        if let Some(refusal) = crate::syscalls::binder::kvm_strict_binder_admission(config) {
            crate::scheduler::exit_on_scheduler_refusal(&refusal);
        }
        T::facility_admission(config)
    }

    fn reserved_input_requirement(
        config: &Config,
    ) -> Option<reverie::reserved_input::ReservedInputRequirement> {
        matches!(
            config.guest_ids,
            detcore_model::pid::GuestIds::Chosen { .. }
        )
        .then(reverie::reserved_input::ReservedInputRequirement::sealed_page)
    }

    fn native_mm_ownership(config: &Config) -> reverie::NativeMmOwnership {
        // Guest-local initialization and callback polling use the backend's
        // managed runtime. Scheduler/controller workers execute in another MM;
        // the native fatal-core worker is called only by the ptrace tracer.
        // io_uring remains intercepted and refused, including passthru_opt.
        // This guarantee must also be supplied by the inner Tool: recording,
        // replay, and arbitrary extensions do not inherit it implicitly.
        T::native_mm_ownership(config)
    }

    /// Only a sequentialized run on a backend with process signal control
    /// can install that control. Whether this run observes dequeues is
    /// decided after installation by [`GlobalState`]'s
    /// `GlobalTool::observe_signal_dequeues`.
    fn may_observe_signal_dequeues(config: &Config) -> bool {
        config.backend.provides_process_signal_control && config.sequentialize_threads
    }

    /// The same runs require the control: real-timer signals on such a run
    /// travel only through acknowledged shared dequeues. Reverie refuses it
    /// before any guest code, with ENOSYS on a runner that offers no control,
    /// as Detcore's own installation did before this check moved into
    /// Reverie, and with EINVAL on a runner whose offer was not taken. So
    /// Detcore's scheduler needs no refusal of its own for a capable backend
    /// without a control.
    fn requires_signal_control(config: &Config) -> bool {
        config.backend.provides_process_signal_control && config.sequentialize_threads
    }

    /// A sequentialized run lets one guest thread run guest code at a time,
    /// and Detcore never lets a guest install a seccomp filter in the kernel:
    /// `seccomp(2)` (`handle_seccomp`) and `prctl(PR_SET_SECCOMP)`
    /// (`handle_prctl_seccomp`) keep the guest's filters in Detcore's own
    /// record, which Detcore enforces at each syscall's entry
    /// (`guest_seccomp`), or refuse them. Both need the call intercepted, so
    /// the declaration also requires both in the subscriptions. The ptrace
    /// backend then keeps the guest's SIGTRAP action and mask across its own
    /// single-steps (<https://github.com/rrnewton/hermit/issues/4409>).
    ///
    /// One exception to "one at a time": a call the scheduler runs in the
    /// background (`BlockingExternalIO`, `BlockingRtSigsuspend`) is injected
    /// with a returning `inject`, so its thread runs only that syscall, in the
    /// kernel, and stops before any guest instruction. It can install no
    /// filter. Its injection is single-stepped, though, and that step's trap,
    /// at a host-timed moment, can reset the process's shared SIGTRAP action
    /// while another thread's injection is kept. An ignored, or caught and
    /// blocked, SIGTRAP can then end at `SIG_DFL`, where an undeclared run
    /// always leaves it; the blocked mask is per thread and is not affected.
    fn enforces_serialized_execution(config: &Config) -> bool {
        let subscriptions = Self::subscriptions(config);
        config.sequentialize_threads
            && subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::seccomp)
            && subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::prctl)
    }

    async fn handle_signal_dequeue<G: Guest<Self>>(
        &self,
        guest: &mut G,
        dequeue: reverie::SignalDequeue,
    ) -> Result<(), Errno> {
        tool_global::signal_dequeued(guest, dequeue).await
    }

    /// Constructor for Detcore process-local state.
    fn new(pid: Pid, cfg: &Config) -> Self {
        let detpid = DetPid::from_raw(pid.into()); // TODO(T78538674): virtualize pid.
        cfg.validate_invariants();
        if let Some(policy) = &cfg.in_guest_detlog_forward_policy {
            // This image's forwarder was set up before the Tool (SaBRe's
            // connect, the LiteInst constructor); without one, or with another
            // policy, refuse.
            detlog::require_forwarding(policy);
        }
        if cfg.in_guest_site_patching_off {
            // Record the host's request; the preload constructor compares it
            // with the settings the runtime captured once installation
            // returns (see in_guest_site_patching).
            in_guest_site_patching::require_site_patching_off();
        }
        // Read before any guest syscall, so a readlink of another process's
        // pipe or socket never depends on the tracer's descriptors then. The
        // outcome is kept; a failure is reported only if a guest needs it.
        let _ = syscalls::anonymous_object_devices();
        // The host root and working directory that host paths are looked up
        // from (`host_fs`), opened before any guest code can move the root or
        // mount namespace of the thread a backend runs this Tool on.
        crate::host_fs::init();
        Self {
            detpid,
            cfg: cfg.clone(),
            record_or_replay: T::new(pid, cfg),
        }
    }

    /// The signal-state copy follows handler returns from the backend's
    /// reports where it has them (`syscalls::signal_shadow`).
    fn observes_sigreturns(config: &Config) -> bool {
        crate::syscalls::signal_shadow::observes_sigreturns(config)
    }

    /// The in-guest delivery gate exactly as the host prepared it
    /// (`Config::in_guest_signal_delivery`): Hermit sets it only where the
    /// whole protocol holds, and clears it in every other run.
    fn in_guest_signal_delivery(config: &Config) -> bool {
        config.in_guest_signal_delivery
    }

    fn handle_sigreturn(
        &self,
        thread_state: &mut Self::ThreadState,
        report: reverie::SigreturnReport,
    ) {
        // This process's detpid is the host pid its tool was created for.
        crate::syscalls::signal_shadow::record_sigreturn_report(
            thread_state,
            Pid::from_raw(self.detpid.as_raw()),
            report,
        );
        thread_state.returned_from_sigreturn = true;
    }

    /// A restart code the backend could not hand to the kernel is refused by
    /// name, or answered `EINTR` and listed as unsupported under
    /// `--allow-unsupported-syscalls` ([`unresolved_restart_answer`]).
    async fn handle_unresolved_restart<R: GlobalRPC<Self::GlobalState>>(
        &self,
        rpc: &R,
        tid: reverie::Tid,
        syscall: reverie::syscalls::Sysno,
        code: Errno,
        reason: reverie::UnresolvedRestart,
    ) -> Result<i64, Error> {
        let answer = unresolved_restart_answer(&self.cfg, syscall, code, reason);
        if self.cfg.allow_unresolved_restart_codes {
            let name = admitted_restart_name(syscall, &format!("{reason:?}"));
            tool_global::report_admitted_restart_code(rpc, tid, name).await;
        }
        answer
    }

    /// Linux's outcome for a restart code under a pending temporary mask's
    /// restore; a case that cannot decide is refused by name, or answered
    /// `EINTR` and listed as unsupported under `--allow-unsupported-syscalls`
    /// ([`pending_mask_restore_outcome`]).
    async fn resolve_restart_under_pending_mask_restore<R: GlobalRPC<Self::GlobalState>>(
        &self,
        rpc: &R,
        facts: reverie::PendingMaskRestore,
    ) -> Result<reverie::MaskRestoreOutcome, Error> {
        let outcome = pending_mask_restore_outcome(&self.cfg, &facts);
        if self.cfg.allow_unresolved_restart_codes
            && let Err(reason) = linux_mask_restore_outcome(&facts)
        {
            let name = admitted_restart_name(facts.syscall, &format!("{reason:?}"));
            tool_global::report_admitted_restart_code(rpc, facts.tid, name).await;
        }
        outcome
    }

    /// Counts each signal the backend passes on without reporting it, which
    /// could reach a guest handler, so the delivery counters show what no
    /// delivery check saw (A5 step 3.2b).
    fn note_unreported_signal(
        &self,
        thread_state: &mut Self::ThreadState,
        signal: &reverie::UnreportedSignal,
        kept: bool,
    ) {
        if kept && self.copy_misses_unreported(signal.number()) {
            let dettid = thread_state.dettid;
            thread_state
                .delivery_counters
                .count_unreported(dettid, signal.reason());
        }
    }

    /// NOTE: these subscriptions are used ONLY for hermit run mode.  Hermit record has its own
    /// subscriptions specified in recorder/mod.rs.
    fn subscriptions(config: &Config) -> Subscription {
        let do_sched =
            config.sched_heuristic != SchedHeuristic::None || config.sequentialize_threads;

        if !config.passthru_opt {
            // Fail closed by default in every build profile. Besides allowing syscall-specific
            // handlers to run, interception is what charges generic syscall logical time.
            //
            // `cpuid` is the one exception. With CPUID virtualization off the handler only
            // re-executes the host instruction, so trapping does not change what the guest
            // sees, but the subscription makes Reverie probe and enable CPUID faulting and log
            // an ERROR for each exec on hosts that lack it
            // (https://github.com/rrnewton/hermit/issues/3460). No backend installs a CPUID
            // table of its own, so an untrapped guest CPUID is the host's on every backend.
            let mut subscription = Subscription::all_syscalls();
            subscription.rdtsc();
            // A number the pinned table cannot name must reach Detcore as a
            // raw syscall (`handle_unknown_syscall`), never execute natively
            // unobserved: the host kernel may implement it, and its result
            // would be host state no replay reproduces.
            subscription.set_unknown_syscall_policy(UnknownSyscallPolicy::TrapToTool);
            if config.virtualize_cpuid {
                subscription.cpuid();
            }
            // Explicit performance opt-in: these calls run without a stop, so
            // Detcore neither charges them virtual time nor logs or counts
            // them.
            if config.untrap_passthrough_syscalls {
                subscription.disable_syscalls(
                    crate::syscall_classification::UNTRAPPED_PASSTHROUGH
                        .iter()
                        .copied(),
                );
            }
            subscription
        } else {
            // Explicit performance opt-in: unlisted syscalls bypass Detcore entirely. Keep this
            // path separate so its allow-list can be tightened without weakening the default.
            let mut subscription = Subscription::none();
            subscription.syscalls([
                Sysno::write,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#547)
                Sysno::writev,
                // Timer-slack procfs virtualization must see every scalar and
                // vectored read/write form that Linux accepts for the file.
                Sysno::readv,
                Sysno::preadv,
                Sysno::preadv2,
                Sysno::pwritev,
                Sysno::pwritev2,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#683)
                Sysno::pwrite64,
                Sysno::openat,
                // Detcore answers access and extended-attribute requests on the
                // procfs files it renders
                // (https://github.com/rrnewton/hermit/issues/4213); a backend
                // keeps no copy of them, so these must not bypass Detcore.
                Sysno::faccessat,
                Sysno::faccessat2,
                Sysno::getxattr,
                Sysno::lgetxattr,
                Sysno::setxattr,
                Sysno::lsetxattr,
                Sysno::removexattr,
                Sysno::lremovexattr,
                Sysno::listxattr,
                Sysno::llistxattr,
                Sysno::close,
                Sysno::read,
                Sysno::pread64,
                Sysno::lseek,
                Sysno::fadvise64,
                Sysno::mmap,
                Sysno::madvise,
                Sysno::munmap,
                Sysno::mremap,
                Sysno::fcntl,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-2150): Timer-slack prctl state is
                // virtual and must not bypass Detcore under passthru_opt.
                Sysno::prctl,
                Sysno::ioctl,
                Sysno::futex,
                Sysno::clone,
                Sysno::clone3,
                Sysno::wait4,
                Sysno::waitid,
                Sysno::setsid,
                Sysno::uname,
                Sysno::exit_group,
                Sysno::exit,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // The scheduler must observe changes to the address used for
                // its modeled CHILD_CLEARTID wake, including record/replay's
                // passthrough optimization.
                Sysno::set_tid_address,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // Rare (once per thread) but load-bearing: without it the exit
                // hook cannot replay `exit_robust_list()` and robust-mutex
                // waiters are never woken.
                Sysno::set_robust_list,
                Sysno::dup,
                Sysno::dup3,
                Sysno::pipe2,
                Sysno::getrandom,
                Sysno::utimensat,
                Sysno::socket,
                Sysno::socketpair,
                Sysno::eventfd2,
                Sysno::sched_getaffinity,
                Sysno::sched_setaffinity,
                Sysno::signalfd4,
                Sysno::timerfd_create,
                Sysno::timerfd_settime,
                Sysno::timerfd_gettime,
                Sysno::inotify_init1,
                Sysno::inotify_add_watch,
                Sysno::inotify_rm_watch,
                // Inotify fault recovery leaves a faulted read's bytes alone
                // once the address space has used protection keys, which it
                // learns only from the first two calls
                // (`MemoryMetadata::protection_keys`). All three still pass
                // through; a backend's refusal of any of them is named
                // (`Detcore::report_backend_refusal`).
                Sysno::pkey_alloc,
                Sysno::pkey_mprotect,
                Sysno::pkey_free,
                Sysno::memfd_create,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-862): Keep modeled pidfd creation intercepted.
                Sysno::pidfd_open,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-1175): Keep pidfd signal/get-fd
                // determinization from being bypassed under the passthru opt-in.
                Sysno::pidfd_send_signal,
                Sysno::pidfd_getfd,
                Sysno::userfaultfd,
                Sysno::io_uring_setup,
                Sysno::io_uring_enter,
                Sysno::io_uring_register,
                Sysno::accept,
                Sysno::accept4,
                Sysno::nanosleep,
                Sysno::clock_nanosleep,
                Sysno::sched_yield,
                Sysno::ppoll,
                Sysno::prlimit64,
                Sysno::epoll_create1,
                Sysno::epoll_ctl,
                Sysno::epoll_pwait,
                Sysno::recvfrom,
                Sysno::rt_sigsuspend,
                Sysno::rt_sigtimedwait,
                Sysno::execve,
                Sysno::execveat,
                Sysno::rseq,
                Sysno::getpid,
                Sysno::gettid,
                Sysno::getcpu,
                Sysno::rt_sigprocmask,
                Sysno::rt_sigaction,
                Sysno::getrusage,
                Sysno::sysinfo,
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#686): Review scratch fd sets and scheduler polling.
                Sysno::pselect6,
                // `select` is included by the Determinized sweep below;
                // T137258824 tracks improving its implementation.
            ]);
            // The same calls under their x86_64-only legacy numbers.
            #[cfg(target_arch = "x86_64")]
            subscription.syscalls([
                Sysno::open,
                Sysno::creat,
                Sysno::access,
                Sysno::arch_prctl,
                Sysno::fork,
                Sysno::vfork,
                Sysno::dup2,
                Sysno::pipe,
                Sysno::utime,
                Sysno::utimes,
                Sysno::futimesat,
                Sysno::eventfd,
                Sysno::signalfd,
                Sysno::inotify_init,
                Sysno::poll,
                Sysno::epoll_create,
                Sysno::epoll_wait,
                Sysno::epoll_wait_old,
                Sysno::epoll_ctl_old,
            ]);

            // TODO: some of the above could probably move to this bucket.
            // aarch64 has neither `alarm` nor `pause`; its libc builds them
            // from `setitimer` and `ppoll`, which are listed above.
            #[cfg(target_arch = "x86_64")]
            if do_sched {
                subscription.syscalls([Sysno::alarm, Sysno::pause]);
            }

            // Detcore's exclusive-loop scan (aarch64) follows every call that
            // changes where executable file text is, and the in-memory
            // rewrite every call that makes some; `mmap`, `munmap`, `mremap`
            // and `madvise` are listed above.
            // Only where the scan runs: under record or replay it does not, and
            // their event stream stays as it was.
            #[cfg(target_arch = "aarch64")]
            if crate::store_exclusive::reads_guest_tasks(config) {
                subscription.syscalls([Sysno::mprotect, Sysno::pkey_mprotect]);
            }

            if config.virtualize_metadata {
                subscription.syscalls([Sysno::getdents64, Sysno::fstat, Sysno::statx]);
                #[cfg(target_arch = "x86_64")]
                subscription.syscalls([
                    Sysno::getdents,
                    Sysno::stat,
                    Sysno::lstat,
                    Sysno::newfstatat,
                ]);
                #[cfg(target_arch = "aarch64")]
                subscription.syscall(Sysno::fstatat);
            }

            if true
            // TODO: could introduce a flag for this:
            /* config.virtualize_keys */
            {
                subscription.syscalls([Sysno::add_key, Sysno::request_key, Sysno::keyctl]);
            }

            // Where Detcore renders a process's `smaps` from the backend's
            // memory map, a rendered file refuses a listed mapping once a lock
            // may have set flags the map does not list
            // (`MemoryMetadata::mapping_flags_changed`), which Detcore learns
            // only from these calls; they still pass through. Elsewhere the
            // kernel's file is served and nothing reads that record.
            if !crate::procfs_inode::tool_can_name_guest_descriptors(&config.backend) {
                subscription.syscalls([Sysno::mlock, Sysno::mlock2, Sysno::mlockall]);
            }

            if do_sched {
                subscription.syscall(Sysno::connect);
            }
            if do_sched || config.warn_non_zero_binds {
                subscription.syscall(Sysno::bind);
            }

            if config.warn_non_zero_binds {
                subscription.syscall(Sysno::bind);
            }

            if config.virtualize_time {
                subscription.rdtsc();
                subscription.syscalls([
                    Sysno::gettimeofday,
                    Sysno::clock_gettime,
                    Sysno::clock_getres,
                ]);
                #[cfg(target_arch = "x86_64")]
                subscription.syscall(Sysno::time);
            }

            if config.virtualize_cpuid {
                subscription.cpuid();
            }

            // AUTONOMOUS-BOT-IMPLEMENTED
            // TODO-HUMAN-REVIEW(PR-978): Keep the passthru-opt allow-list in sync
            // with the complete Determinized classification AND with the
            // Unsupported set. Even under the performance opt-in, Detcore must
            // see every syscall that its audited policy says it models or
            // deterministically refuses. Otherwise record/replay can bypass a
            // Detcore handler and execute the syscall natively against the host.
            //
            // `Determinized` and `Unsupported` are disjoint classifications, so
            // the determinized filter alone leaves the Unsupported set
            // unsubscribed: record/replay would silently execute an unsupported
            // syscall on the live host instead of invalidating its determinism
            // claim. Both halves are required; neither implies the other.
            // NOTE: `all_pinned_syscalls()`, not `Sysno::iter()`. The latter
            // stops one short of the end of the table, which silently dropped
            // `lsm_list_modules` out of this sweep.
            subscription.syscalls(crate::all_pinned_syscalls().filter(|sysno| {
                crate::is_determinized_syscall(*sysno) || crate::is_unsupported_syscall(*sysno)
            }));

            // The passthrough opt-in narrows which *named* syscalls stop; it
            // must not restore native execution for numbers the table cannot
            // name, so the raw-number policy is chosen before the merge
            // below (the merge keeps an explicitly chosen policy).
            subscription.set_unknown_syscall_policy(UnknownSyscallPolicy::TrapToTool);

            // Make sure we also intercept everything that the record-or-replay tool
            // wants.
            subscription | T::subscriptions(config)
        }
    }

    #[cfg(target_arch = "x86_64")]
    async fn handle_cpuid_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        eax: u32,
        ecx: u32,
    ) -> Result<CpuIdResult, Errno> {
        self.catch_up_lone_slice_ends(guest).await;
        trace!("handle_cpuid_event: eax: {}, ecx: {}", eax, ecx);
        // A trapped instruction stops the guest in user code (A5 step 3.2).
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::NotInSyscall);
        if self.cfg.backend.virtualizes_guest_sigalrm && guest.thread_state().sigalrm_handled {
            self.sync_sigalrm_eligibility(guest).await;
        }
        let boundary_entry = slice_boundary::callbacks::Callback::Cpuid;
        let boundary_token = self
            .pre_handler_hook_observed(guest, false, CheckIn::InstructionTrap, Some(boundary_entry))
            .await;
        let res = if self.cfg.virtualize_cpuid {
            let dettid = guest.thread_state().dettid;
            let time = &mut guest.thread_state_mut().thread_logical_time;
            let intercepted = self.virtual_cpuid();
            time.add_cpuid();
            let nanos = time.as_nanos();
            trace!(
                "[dtid {}] inbound cpuid, new logical time: {:?}",
                dettid, time
            );
            if self.cfg.observes_schedevents() {
                trace_schedevent(
                    guest,
                    SchedEvent {
                        dettid,
                        op: Op::Cpuid,
                        count: 1,
                        start_rip: None,
                        end_rip: None,
                        end_time: Some(nanos),
                        stopless: false,
                        instruction_offset: None,
                    },
                    true,
                )
                .await;
            }
            match intercepted.cpuid(eax, ecx) {
                // Under `--virtual-cpus` each thread executes on its own
                // virtual CPU, whose APIC IDs the answer names.
                Some(result)
                    if let Some(cpus) = self.cfg.virtual_cpus
                        && cpuid::names_executing_cpu(eax) =>
                {
                    let cpu = self.virtual_cpu(guest, cpus.get()).await;
                    cpuid::on_virtual_cpu(eax, result, cpu)
                }
                Some(result) => result,
                None => {
                    warn!(
                        "[dtid {}] cpuid leaf 0x{:x} subleaf 0x{:x} not in deterministic table; returning zero result",
                        dettid, eax, ecx
                    );
                    CpuIdResult {
                        eax: 0,
                        ebx: 0,
                        ecx: 0,
                        edx: 0,
                    }
                }
            }
        } else {
            cpuid!(eax, ecx)
        };
        self.post_handler_hook_observed(guest, CheckIn::InstructionTrap, boundary_token)
            .await;
        Ok(res)
    }

    #[cfg(target_arch = "x86_64")]
    async fn handle_rdtsc_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        request: Rdtsc,
    ) -> Result<RdtscResult, Errno> {
        self.catch_up_lone_slice_ends(guest).await;
        trace!("handle_rdtsc_event: {:?}", request);
        // A trapped instruction stops the guest in user code (A5 step 3.2).
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::NotInSyscall);
        if self.cfg.backend.virtualizes_guest_sigalrm && guest.thread_state().sigalrm_handled {
            self.sync_sigalrm_eligibility(guest).await;
        }
        let boundary_entry = slice_boundary::callbacks::Callback::Rdtsc;
        let boundary_token = self
            .pre_handler_hook_observed(guest, false, CheckIn::InstructionTrap, Some(boundary_entry))
            .await;
        let result = if guest.config().virtualize_time {
            let dettid = guest.thread_state().dettid;
            guest.thread_state_mut().thread_logical_time.add_rdtsc();
            crate::ordered_info!(
                "[dtid {}] inbound rdtsc, new logical time: {:?}",
                dettid,
                guest.thread_state().thread_logical_time
            );
            // The guest TSC must name the same instant as `clock_gettime`. Both
            // now read the coordinator's clock through the shared per-process
            // floor, so a guest comparing the two -- a clocksource watchdog, a
            // delay loop calibrated against a device timer, a second vCPU
            // reading the TSC -- sees one time base instead of two.
            //
            // The `add_rdtsc()` charge above is folded into global time by the
            // same RPC that reads it back (`send_and_update_time` updates the
            // coordinator before dispatching the request), so consecutive reads
            // from one thread still advance.
            //
            // Read it before the event is traced. Under `--replay-schedule-from`
            // tracing the event is where the replayer hands the CPU to the next
            // recorded thread when this read was the last event of a slice, so
            // reading after it would see the time those threads ran. The
            // recording read the clock here, before its slice ended in the post
            // hook, and so does the replay now.
            let tsc = guest_clock_time(guest).await;
            if self.cfg.observes_schedevents() {
                let ev = with_guest_time(
                    guest,
                    SchedEvent {
                        dettid,
                        op: Op::Rdtsc,
                        count: 1,
                        start_rip: None,
                        end_rip: None,
                        end_time: None,
                        stopless: false,
                        instruction_offset: None,
                    },
                );
                trace_schedevent(guest, ev, true).await;
            }
            Ok(RdtscResult {
                // We treat virtual cycles as equivalent to virtual nanoseconds.
                tsc: tsc.as_nanos(),
                aux: None,
            })
        } else {
            self.record_or_replay
                .handle_rdtsc_event(&mut guest.into_guest(), request)
                .await
        };
        self.post_handler_hook_observed(guest, CheckIn::InstructionTrap, boundary_token)
            .await;
        result
    }

    // Note: we will not see SIGSTKFLT used for timers.
    async fn handle_signal_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: Signal,
    ) -> Result<Option<Signal>, Errno> {
        // A signal whose moment host timing decided, delivered to a handler,
        // to its default action, or ignored (a traced process still reports an
        // ignored signal), ends the run by name
        // (`Self::host_timed_signal_refusal`).
        let code = guest
            .signal_info()
            .and_then(|info| crate::host_timed_producers::siginfo_code(&info));
        if let Some(refusal) = self
            .host_timed_signal_refusal(guest, signal as i32, code)
            .await
        {
            self.end_run_for_host_timed_signal(guest, &refusal).await
        }
        self.catch_up_lone_slice_ends(guest).await;
        let delivered = self
            .handle_inbound_signal(guest, SigWrapper::from(signal))
            .await?;
        if scheduler::discarded_at_send::records(&self.cfg)
            && let Some(control) = consumed_signal_control(
                || crate::syscalls::read_guest_signal_state(guest),
                signal as i32,
                delivered.is_some(),
            )
        {
            tool_global::discarded_signal(guest, control).await;
        }
        if delivered.is_some() {
            // Before the copy of the dispositions applies the delivery, so a
            // one-shot (`SA_RESETHAND`) handler still counts as caught.
            post_crash::note_delivery(guest, signal as i32).await;
            crate::syscalls::signal_shadow::check_and_record_delivery(guest, signal as i32).await;
        }
        // After the callback's last scheduling point: a delivery at the
        // return of a woken wait, checked against its settlement.
        if let Some(refusal) = crate::syscalls::helpers::check_woken_wait_delivery(
            guest,
            signal as i32,
            delivered.is_some(),
        )
        .await
        {
            Self::refuse_at_woken_return(guest, &refusal).await
        }
        Ok(delivered.map(|_| signal))
    }

    /// A realtime signal (32 to 64), which `Signal` cannot name: handled as
    /// any other (`handle_inbound_signal`), so it takes its turn in the
    /// schedule (<https://github.com/rrnewton/reverie/issues/207>).
    async fn handle_raw_signal_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: i32,
    ) -> Result<Option<i32>, Errno> {
        // A realtime signal `F_SETSIG` chose for a descriptor the outside
        // feeds, as for the standard signals (`handle_signal_event`).
        let code = guest
            .signal_info()
            .and_then(|info| crate::host_timed_producers::siginfo_code(&info));
        if let Some(refusal) = self.host_timed_signal_refusal(guest, signal, code).await {
            self.end_run_for_host_timed_signal(guest, &refusal).await
        }
        self.catch_up_lone_slice_ends(guest).await;
        let delivered = self
            .handle_inbound_signal(guest, SigWrapper(signal))
            .await?;
        if delivered.is_some() {
            // As for the standard signals: before the copy of the
            // dispositions applies the delivery (`handle_signal_event`).
            post_crash::note_delivery(guest, signal).await;
            crate::syscalls::signal_shadow::check_and_record_delivery(guest, signal).await;
        }
        if let Some(refusal) =
            crate::syscalls::helpers::check_woken_wait_delivery(guest, signal, delivered.is_some())
                .await
        {
            Self::refuse_at_woken_return(guest, &refusal).await
        }
        Ok(delivered.map(|signal| signal.raw()))
    }

    /// The first half of a delivery a backend announces before the kernel
    /// dequeues it (an in-guest backend's prediction at a return to guest
    /// code): the delivery's turn alone (`inbound_turn` with
    /// `TurnScope::Announcement`), kept under the announcement's token
    /// (`ThreadState::signal_announcements`). Detcore never suppresses here:
    /// its drop decisions (a duplicate child-exit `SIGCHLD`, a stale POSIX
    /// timer entry) exist only in configurations it refuses. A signal outside
    /// 1 to 64 is `EINVAL`. A configuration in which the commit could not
    /// keep the protocol, or a thread holding a claimed `SIGCHLD`, is refused
    /// here, before any turn, with `EPROTONOSUPPORT` (`two_phase_refusal`):
    /// Detcore has opted in, and `EOPNOTSUPP` is left to mean that a Tool has
    /// not (Reverie's contract, step 4).
    async fn announce_signal_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        signal: i32,
    ) -> Result<Option<reverie::SignalAnnouncement>, Errno> {
        self.catch_up_lone_slice_ends(guest).await;
        if !(1..=64).contains(&signal) {
            return Err(Errno::EINVAL);
        }
        let refusal = two_phase_refusal(&self.cfg).or_else(|| {
            guest
                .thread_state()
                .claimed_sigchld
                .then_some("a claimed SIGCHLD must be placed before its delivery's turn")
        });
        if let Some(reason) = refusal {
            warn!(
                "[dtid {}] refusing a two-phase delivery of signal {}: {}",
                guest.thread_state().dettid,
                signal,
                reason
            );
            return Err(Errno::EPROTONOSUPPORT);
        }
        // A5 step 3c.1e A, IR-15: under the in-guest delivery gate, no
        // default-action delivery is predicted for a process that is the init
        // of a PID namespace it created (`SIGNAL_UNKILLABLE`: such a signal is
        // ignored at send unless blocked, kernel/signal.c:92-94 via :104-120,
        // and a blocked one is discarded at dequeue, :2843-2845 at v6.12;
        // SIGKILL and SIGSTOP too, unless the send is forced, from an
        // ancestor PID namespace or the kernel, `force && sig_kernel_only`,
        // :93 and :1217-1224, which the hook cannot tell); a caught signal is
        // announced as for any process
        // (`pid_namespace_init_refused`). Refused before any turn, by name;
        // nothing is asked with the gate off.
        if self.cfg.in_guest_signal_delivery
            && delivery_takes_default_action(guest, signal)
            && self
                .pid_namespace_init_refused(guest, "announce_signal_event", signal)
                .await
        {
            return Err(Errno::EPROTONOSUPPORT);
        }
        let stop = self.inbound_stop(guest);
        let turn = self
            .inbound_turn(guest, SigWrapper(signal), stop, TurnScope::Announcement)
            .await;
        let state = guest.thread_state_mut();
        let token = state.next_signal_announcement;
        state.next_signal_announcement = token.wrapping_add(1);
        state
            .signal_announcements
            .push(tool_local::SignalAnnouncementState {
                token,
                signal,
                turn,
            });
        Ok(Some(reverie::SignalAnnouncement::new(signal, token)))
    }

    /// The second half of an announced delivery, once the backend's final
    /// read confirmed it, in ptrace's order: what the dequeue settles
    /// (`inbound_dequeued`), what the announcement's turn left
    /// (`inbound_turn_settled`, which also gives the delivery its ordinal),
    /// what the granted delivery settles (`inbound_delivered`), the delivery
    /// check (`check_delivery_to_record`, whose `Guest::deliver_signal` is
    /// the backend's check of its prediction and whose siginfo read gets
    /// none), and, if the check approves, the record
    /// (`record_checked_delivery`). An announcement this thread does not
    /// hold, signal and token both, is `EINVAL`; a drop decision, which only
    /// refused configurations make, is `EPROTO`.
    ///
    /// It must not wait for a turn. The announcement refused every
    /// configuration in which one of its parts files a scheduler request; if
    /// the thread was granted a turn all the same, the backend's final read
    /// no longer holds, so the commit fails closed with `EDEADLK`, before the
    /// delivery is recorded. It checks twice: after `inbound_delivered`'s
    /// effects, before the delivery check, and after the delivery check
    /// (whose `Guest::deliver_signal` must not wait for a turn), before the
    /// record. Any `Err` ends the run.
    async fn commit_signal_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        announcement: reverie::SignalAnnouncement,
    ) -> Result<(), Errno> {
        self.catch_up_lone_slice_ends(guest).await;
        let Some(index) = guest
            .thread_state()
            .signal_announcements
            .iter()
            .position(|held| {
                held.token == announcement.token() && held.signal == announcement.signal()
            })
        else {
            return Err(Errno::EINVAL);
        };
        let held = guest.thread_state_mut().signal_announcements.remove(index);
        let grants = guest.thread_state().scheduler_grants;
        let signal = SigWrapper(held.signal);
        let Some(timer_entry) = self.inbound_dequeued(guest, signal).await? else {
            warn!(
                "[dtid {}] announced signal {} was dropped at its commit",
                guest.thread_state().dettid,
                held.signal
            );
            return Err(Errno::EPROTO);
        };
        let mycount = self.inbound_turn_settled(guest, signal).await;
        let mut boundary_token = held.turn.boundary_token;
        preemptions::callback_history::delivered_signal(&mut boundary_token, signal, mycount)
            .expect("committed announcement must link to its actual delivery ordinal");
        let turn = tool_local::InboundTurn {
            dettid: held.turn.dettid,
            mycount,
            boundary_token,
        };
        self.inbound_delivered(guest, signal, turn, timer_entry)
            .await?;
        if guest.thread_state().scheduler_grants != grants {
            warn!(
                "[dtid {}] the commit of announced signal {} was granted a turn; \
                 the backend's final read no longer holds",
                guest.thread_state().dettid,
                held.signal
            );
            return Err(Errno::EDEADLK);
        }
        let record =
            crate::syscalls::signal_shadow::check_delivery_to_record(guest, held.signal).await;
        if guest.thread_state().scheduler_grants != grants {
            warn!(
                "[dtid {}] checking announced signal {} was granted a turn",
                guest.thread_state().dettid,
                held.signal
            );
            return Err(Errno::EDEADLK);
        }
        if record {
            crate::syscalls::signal_shadow::record_checked_delivery(guest, held.signal);
        }
        Ok(())
    }

    /// An announced delivery that does not happen at the backend's return:
    /// its turn stays taken (one more turn than ptrace, which never reports a
    /// delivery that does not happen), and nothing else was done for it, so
    /// the signal, still pending, is announced again at a later return.
    fn withdraw_signal_event(
        &self,
        thread_state: &mut Self::ThreadState,
        announcement: reverie::SignalAnnouncement,
    ) {
        thread_state.signal_announcements.retain(|held| {
            held.token != announcement.token() || held.signal != announcement.signal()
        });
    }

    /// A death the backend's final read predicted, after its commits (A5
    /// design 16.30; Reverie's contract, step 3): the thread keeps its turn
    /// for its group's exit (`Scheduler::hold_turn_for_group_exit`), so no
    /// other thread takes a turn between the decision and the grant, then
    /// files the group `Exit`, which that hold grants at the very next turn
    /// and which starts the physical-exit hold. This is what DBT's fatal
    /// default action does (`end_thread_group_before_fatal_delivery`), here
    /// at the in-guest runtime's return, where the kernel then ends the
    /// group.
    ///
    /// Robust-futex owner-death wakes are not claimed: the group's robust
    /// lists are not walked here, which stays the named gap of
    /// <https://github.com/rrnewton/hermit/issues/4268> (D24, IR-11).
    ///
    /// Refused with `EPROTONOSUPPORT` before anything is filed when the run
    /// does not take in-guest delivery (`Config::in_guest_signal_delivery`,
    /// the gate this protocol needs), and when the thread does not hold the
    /// turn, which leaves the decision unprotected: Detcore has opted in, so
    /// `EOPNOTSUPP` stays Reverie's "not opted in". A status that is not a
    /// death by a signal is `EINVAL`.
    async fn exit_for_predicted_death<G: Guest<Self>>(
        &self,
        guest: &mut G,
        status: ExitStatus,
    ) -> Result<(), Errno> {
        self.catch_up_lone_slice_ends(guest).await;
        if !matches!(
            status,
            ExitStatus::Signaled(..) | ExitStatus::SignaledRaw(..)
        ) {
            return Err(Errno::EINVAL);
        }
        let dettid = guest.thread_state().dettid;
        if !self.cfg.in_guest_signal_delivery {
            warn!(
                "[dtid {dettid}] refusing a predicted death ({status:?}): this run does not \
                 take in-guest signal delivery"
            );
            return Err(Errno::EPROTONOSUPPORT);
        }
        // A5 step 3c.1e A, IR-15: a predicted death is a default action, and
        // a PID namespace's init is not killed by one (`SIGNAL_UNKILLABLE`:
        // ignored at send unless blocked, kernel/signal.c:92-94 via :104-120,
        // a blocked one discarded at dequeue, :2843-2845 at v6.12), so no
        // death is predicted for it: refused before the turn is held.
        let signal = match status {
            ExitStatus::Signaled(signal, _) => signal as i32,
            ExitStatus::SignaledRaw(signal, _) => signal,
            ExitStatus::Exited(_) => unreachable!("checked above"),
        };
        if self
            .pid_namespace_init_refused(guest, "exit_for_predicted_death", signal)
            .await
        {
            return Err(Errno::EPROTONOSUPPORT);
        }
        if !tool_global::hold_turn_for_group_exit(guest, dettid).await {
            warn!(
                "[dtid {dettid}] refusing a predicted death ({status:?}): the thread does not \
                 hold the turn its group's exit needs"
            );
            return Err(Errno::EPROTONOSUPPORT);
        }
        debug!("[dtid {dettid}] predicted death ({status:?}) ends its thread group");
        // The zombie keeps the death's wait status as its exit code (the
        // signal, with `0x80` where it dumps core), recorded in this turn,
        // before the group's `Exit` (`Scheduler::record_exit_code`).
        if let Some(process) = guest.thread_state().detpid {
            tool_global::record_exit_code(guest, process, status.into_raw()).await;
        }
        let state = guest.thread_state();
        let request = state.mk_request(
            ResourceID::Exit {
                group: true,
                process: state.detpid.expect("detpid unset"),
                mm: state.mm_id,
            },
            Permission::RW,
        );
        tool_global::resource_request(guest, request).await;
        Ok(())
    }

    /// A `SIGCHLD` the backend passes on without reporting it is dropped when
    /// it is the kernel's copy of a child-exit notification the scheduler
    /// sends itself (`scheduler::child_exit_sigchld`). A copy the scheduler
    /// sent is kept, with the siginfo the tracer gave it: this hook cannot
    /// replace it.
    ///
    /// Either way, the scheduler's record of copies Linux discarded when they
    /// were sent learns what became of the copy (`consumed_signal_control`,
    /// <https://github.com/rrnewton/hermit/issues/4293>).
    async fn filter_unreported_signal<R: GlobalRPC<Self::GlobalState>>(
        &self,
        rpc: &R,
        unreported: reverie::UnreportedSignal,
    ) -> bool {
        if unreported.signal() == Some(Signal::SIGALRM)
            && scheduler::discarded_at_send::records(&self.cfg)
        {
            let tid = DetTid::from_raw(unreported.tid().as_raw());
            rpc.send_rpc((
                DetTime::default(),
                MmId::initial(tid),
                tool_global::GlobalRequest::DiscardedSignal(
                    scheduler::discarded_at_send::DiscardedSignalControl::UnreportedAlarm,
                ),
            ))
            .await;
        }
        // A POSIX timer's stale entry is skipped, as Linux skips it inside the
        // dequeue (<https://github.com/rrnewton/hermit/issues/4262>).
        let stale_timer_entry = scheduler::discarded_at_send::records(&self.cfg)
            && (1..32).contains(&unreported.number())
            && {
                let tid = DetTid::from_raw(unreported.tid().as_raw());
                let control = scheduler::discarded_at_send::DiscardedSignalControl::Unreported {
                    signal: unreported.number(),
                };
                // Carries no logical time; answered before any clock accounting.
                let (_, response) = rpc
                    .send_rpc((
                        DetTime::default(),
                        MmId::initial(tid),
                        tool_global::GlobalRequest::DiscardedSignal(control),
                    ))
                    .await;
                matches!(
                    response,
                    tool_global::GlobalResponse::DiscardedSignal(
                        scheduler::discarded_at_send::DiscardedSignalAnswer::Delivery(
                            scheduler::posix_timer_coalesce::DeliveryAnswer::Suppress
                        )
                    )
                )
            };
        let kept = !stale_timer_entry && async {
            // The test-only claim fault drops the claimed copy here too, where a
            // relative `nanosleep`'s restart code makes the backend pass it on
            // unreported (`syscalls::signal::take_claim_fault`).
            if unreported.signal() == Some(Signal::SIGCHLD)
                && crate::syscalls::take_claim_fault(crate::syscalls::ClaimFault::DropClaimed)
            {
                warn!(
                    "[tid {}] claim fault hook: dropped the claimed SIGCHLD",
                    unreported.tid()
                );
                return false;
            }
            if unreported.signal() != Some(Signal::SIGCHLD)
                || !self.cfg.backend.reports_kernel_child_exit_signals
            {
                return true;
            }
            let Some(info) = unreported.siginfo() else {
                return true;
            };
            let tid = DetTid::from_raw(unreported.tid().as_raw());
            // Passed on unreported, a kept copy makes no `InboundSignal` request.
            match scheduler::child_exit_sigchld::control_for(&info, std::process::id(), false) {
                None => true,
                Some(control) => {
                    use scheduler::child_exit_sigchld::ChildExitSigchldAnswer;
                    use scheduler::child_exit_sigchld::OwnCopy;
                    // The control message carries no logical time; the scheduler answers
                    // it before any clock accounting.
                    let (_, response) = rpc
                        .send_rpc((
                            DetTime::default(),
                            MmId::initial(tid),
                            tool_global::GlobalRequest::ChildExitSigchld(control),
                        ))
                        .await;
                    match response {
                        tool_global::GlobalResponse::ChildExitSigchld(
                            ChildExitSigchldAnswer::Claimed(dropped),
                        ) => !dropped,
                        tool_global::GlobalResponse::ChildExitSigchld(
                            ChildExitSigchldAnswer::OwnCopy(OwnCopy::Duplicate),
                        ) => false,
                        tool_global::GlobalResponse::ChildExitSigchld(
                            ChildExitSigchldAnswer::OwnCopy(OwnCopy::Deliver(own))
                            | ChildExitSigchldAnswer::ClaimedFor(own),
                        ) => {
                            warn!(
                                "[dtid {}] the SIGCHLD for child {} passed on unreported keeps its delivered siginfo",
                                tid, own.pid
                            );
                            true
                        }
                        _ => true,
                    }
                }
            }

        }
        .await;
        if scheduler::discarded_at_send::records(&self.cfg)
            // Only the ptrace backend passes signals on unreported, and its
            // guest threads are host tasks, so `/proc` is the thread's own.
            && let Some(control) = consumed_signal_control(
                || syscalls::read_kernel_signal_state(unreported.pid(), unreported.tid()),
                unreported.number(),
                kept,
            )
        {
            let tid = DetTid::from_raw(unreported.tid().as_raw());
            // Carries no logical time; answered before any clock accounting.
            rpc.send_rpc((
                DetTime::default(),
                MmId::initial(tid),
                tool_global::GlobalRequest::DiscardedSignal(control),
            ))
            .await;
        }
        // The signal-state copy lives in this process wherever it is kept
        // (`syscalls::signal_shadow`); a signal that reaches a handler
        // unreported is one it never saw.
        let signal = unreported.number();
        if kept && self.copy_misses_unreported(signal) {
            crate::syscalls::signal_shadow::note_unreported(
                unreported.pid().as_raw(),
                unreported.tid().as_raw(),
                signal,
            );
        }
        kept
    }

    fn init_thread_state(
        &self,
        tid: Tid,
        parent: Option<(Tid, &Self::ThreadState)>,
    ) -> Self::ThreadState {
        trace!("[tid {}] detcore init new thread state", tid);

        let record_or_replay = self
            .record_or_replay
            .init_thread_state(tid, parent.map(|(ptid, ts)| (ptid, ts.as_ref())));

        // TODO(T78538674): virtualize tid, extend tid<=>dettid mapping here.
        match parent {
            None => ThreadState::new(DetPid::from_raw(tid.into()), &self.cfg, record_or_replay),
            Some(pts) => {
                let clone_flags = pts
                    .1
                    .clone_flags
                    .expect("clone_flags must be set by parent");
                let dettid = DetPid::from_raw(tid.into());

                // If we had mutable access to the parent state, we could update it here, but
                // instead we leave that to the clone/fork handling.
                let (_next_parent_pedigree, child_pedigree) = pts.1.pedigree.fork();
                let child_logical_time = pts.1.thread_logical_time.clone_for_child();
                let last_accounted_user_time = child_logical_time.user_cpu_time();
                let last_accounted_system_time = child_logical_time.system_cpu_time();
                if !clone_flags.contains(CloneFlags::CLONE_THREAD) {
                    pts.1.prepare_child_process_cpu_time(dettid);
                }
                let guest_clock = Arc::clone(&pts.1.guest_clock);
                let unix_connections = Arc::clone(&pts.1.unix_connections);
                // Every task of the run shares one record of its tasks
                // (`tool_local::LiveTasks`); the creator's clone, not this,
                // adds the child to it.
                let live_tasks = Arc::clone(&pts.1.live_tasks);
                // A pending unreported signal may already have changed the
                // parent's actions unseen: the child gets no copy then.
                let child_signal_shadow = pts
                    .1
                    .signal_shadow
                    .as_ref()
                    .filter(|_| !crate::syscalls::signal_shadow::unreported_pending())
                    .and_then(|shadow| shadow.for_clone(clone_flags.bits()));
                // A child sharing the actions without a copy could change them
                // unrecorded: they become unknown to every sharer.
                if child_signal_shadow.is_none()
                    && clone_flags.contains(CloneFlags::CLONE_SIGHAND)
                    && let Some(shadow) = pts.1.signal_shadow.as_ref()
                {
                    shadow.forget_dispositions();
                }
                if child_signal_shadow.is_some() {
                    trace!(
                        "[dtid {}] signal-state copy: child {} gets a copy",
                        pts.1.dettid, dettid
                    );
                } else if pts.1.signal_shadow.is_some() {
                    debug!(
                        "[dtid {}] signal-state copy: child {} gets none (created inside a \
                         handler, an unreported signal pending, or the actions unknown)",
                        pts.1.dettid, dettid
                    );
                } else if pts.1.signal_shadow_lost {
                    debug!(
                        "[dtid {}] signal-state copy: child {} gets none (its creator's was lost)",
                        pts.1.dettid, dettid
                    );
                }
                debug!(
                    "[init_thread-state, parent dtid = {}] child thread {}, clone_flags = {:x?}",
                    pts.0, tid, clone_flags
                );
                // The table's holders count the child, of its creator's
                // process if it is a thread and of its own otherwise, here,
                // as its creator's `clone` makes it
                // (`tool_local::FileMetadata::holders`).
                let holder = if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                    pts.1.detpid.unwrap_or(pts.1.dettid)
                } else {
                    dettid
                };
                let file_metadata = if clone_flags.contains(CloneFlags::CLONE_FILES) {
                    pts.1.file_metadata.lock().unwrap().join_holder(holder);
                    pts.1.file_metadata.clone()
                } else {
                    let mut copy = pts.1.file_metadata.lock().unwrap().fork_for(dettid);
                    copy.hold_alone(holder);
                    Arc::new(Mutex::new(copy))
                };
                // A thread is of its creator's process. A new process leads a
                // thread group of its own, whose table is the one it starts
                // with: its creator's under CLONE_FILES, a copy otherwise.
                let process_files = if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                    pts.1.process_files
                } else {
                    Some(file_metadata.lock().unwrap().files_id)
                };

                let child = ThreadState {
                    dettid,
                    // Boundary production is not enabled yet; a child must
                    // never inherit its parent's occurrence/hint ownership.
                    slice_boundary: None,
                    callback_history: Default::default(),
                    schedule_replay_over: pts.1.schedule_replay_over,
                    detpid: None, // Initialized later.
                    thread_start_entered: false,
                    vfork_origin: if clone_flags.contains(CloneFlags::CLONE_VFORK) {
                        pts.1.pending_vfork.as_ref().map(|pending| pending.op)
                    } else {
                        None
                    },
                    physical_tid: None,
                    signal_task_identity: None,
                    open_file_creator: None,
                    receive_geometry: None,
                    flock_waiting_description: None,
                    entry_import: None,
                    send_inspection: None,
                    inotify_queue: None,
                    call_parts: None,
                    traced_call: Default::default(),
                    // Debug registers are not inherited.
                    watch: Default::default(),
                    mm_id: MmId::for_clone(
                        pts.1.mm_id,
                        dettid,
                        clone_flags.contains(CloneFlags::CLONE_VM),
                    ),
                    memory_metadata: if clone_flags.contains(CloneFlags::CLONE_VM) {
                        Arc::clone(&pts.1.memory_metadata)
                    } else {
                        Arc::new(Mutex::new(
                            pts.1
                                .memory_metadata
                                .lock()
                                .expect("memory metadata mutex poisoned")
                                .clone(),
                        ))
                    },
                    pedigree: child_pedigree.clone(),
                    initialized_random_auxv: None,
                    stats: ThreadStats::new(),
                    file_metadata,
                    process_files,
                    tool_shares_guest_descriptor_table: pts.1.tool_shares_guest_descriptor_table,
                    // Linux copies the creating thread's current timer slack
                    // into both fields of every new task (thread or process).
                    timer_slack_ns: pts.1.timer_slack_ns,
                    default_timer_slack_ns: pts.1.timer_slack_ns,
                    // A new process created with CLONE_NEWPID is the init of
                    // a namespace below its creator's, and one created after
                    // its creator's unshare(CLONE_NEWPID) lives in the
                    // namespace that made for its children; everything else
                    // lives in its creator's.
                    nested_pid_namespace: pts.1.nested_pid_namespace
                        || ((clone_flags.contains(CloneFlags::CLONE_NEWPID)
                            || pts.1.pid_for_children_unshared)
                            && !clone_flags.contains(CloneFlags::CLONE_THREAD)),
                    // A new task's children namespace is its own: Linux
                    // refuses a thread of a task whose differs (EINVAL).
                    pid_for_children_unshared: false,
                    // A task made in a guest-made user namespace, or as a new
                    // process with one of its own, answers credential queries
                    // from that namespace.
                    in_guest_user_namespace: pts.1.in_guest_user_namespace
                        || (clone_flags.contains(CloneFlags::CLONE_NEWUSER)
                            && !clone_flags.contains(CloneFlags::CLONE_THREAD)),
                    // A task made with a namespace of its own, or by a task
                    // whose links may differ, has links of the record's.
                    namespaces_differ: pts.1.namespaces_differ
                        || pts.1.pid_for_children_unshared
                        || clone_flags.intersects(
                            CloneFlags::CLONE_NEWUTS
                                | CloneFlags::CLONE_NEWIPC
                                | CloneFlags::CLONE_NEWPID
                                | CloneFlags::CLONE_NEWCGROUP
                                | CloneFlags::CLONE_NEWNET
                                | CloneFlags::CLONE_NEWUSER,
                        ),
                    // A new task lives in its creator's network namespace,
                    // or in the new one its clone makes, which the record
                    // numbers in the creator's turn.
                    net_namespace: pts
                        .1
                        .net_namespace
                        .for_child(u64::from(clone_flags.bits() as u32)),
                    // A new task starts in its creator's root, and with
                    // CLONE_FS keeps sharing it.
                    changed_root: if clone_flags.contains(CloneFlags::CLONE_FS) {
                        Arc::clone(&pts.1.changed_root)
                    } else {
                        Arc::new(std::sync::atomic::AtomicBool::new(
                            pts.1.changed_root.load(std::sync::atomic::Ordering::SeqCst),
                        ))
                    },
                    procfs_instance_call: Default::default(),
                    // A thread shares its leader's filesystem information
                    // where it and every thread before it in its line were
                    // created with CLONE_FS; a new process leads its own.
                    fs_apart_from_leader: clone_flags.contains(CloneFlags::CLONE_THREAD)
                        && (pts.1.fs_apart_from_leader
                            || !clone_flags.contains(CloneFlags::CLONE_FS)),
                    // A new task runs its creator's image.
                    exe: pts.1.exe.clone(),
                    // No exec is in flight in a new task.
                    exec_effective_ids: None,
                    exec_permitted_before: None,
                    holds_parent_death_signal: false,
                    // POSIX timers are shared among threads of a process but are
                    // NOT inherited across fork(2). Share the table for a new
                    // thread (CLONE_THREAD); give a new process a fresh, empty
                    // one.
                    posix_timers: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        Arc::clone(&pts.1.posix_timers)
                    } else {
                        Arc::new(Mutex::new(PosixTimers::default()))
                    },
                    // Resource limits are process state: threads share them,
                    // while a forked process inherits a snapshot.
                    resource_limits: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        Arc::clone(&pts.1.resource_limits)
                    } else {
                        Arc::new(Mutex::new(
                            pts.1
                                .resource_limits
                                .lock()
                                .expect("resource limits mutex poisoned")
                                .clone(),
                        ))
                    },
                    process_cpu_time: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        Arc::clone(&pts.1.process_cpu_time)
                    } else {
                        Arc::new(Mutex::new(ProcessCpuTime::default()))
                    },
                    // Wall time belongs to the traced process tree, not to an
                    // individual process. Forked processes and cloned threads
                    // therefore retain one monotonic view of raw logical time.
                    guest_clock,
                    // So do the connections waiting for an accept.
                    unix_connections,
                    live_tasks,
                    // The child starts with its creator's filters and
                    // no_new_privs (`copy_seccomp`), in the run's one record.
                    guest_seccomp: {
                        let process = if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                            pts.1.detpid.unwrap_or(pts.1.dettid)
                        } else {
                            dettid
                        };
                        pts.1.guest_seccomp.inherit(pts.1.dettid, dettid, process);
                        Arc::clone(&pts.1.guest_seccomp)
                    },
                    guest_seccomp_cache: Default::default(),
                    // A fork child copies its parent's oom_score_adj and minimum
                    // (`copy_signal`); a thread shares its process's.
                    oom: {
                        if !clone_flags.contains(CloneFlags::CLONE_THREAD) {
                            pts.1.oom.inherit(
                                pts.1.detpid.unwrap_or(pts.1.dettid),
                                dettid,
                                MmId::for_clone(
                                    pts.1.mm_id,
                                    dettid,
                                    clone_flags.contains(CloneFlags::CLONE_VM),
                                ),
                                clone_flags.contains(CloneFlags::CLONE_VFORK),
                            );
                        }
                        Arc::clone(&pts.1.oom)
                    },
                    // One record for the run: System V objects belong to
                    // an IPC namespace, not to a task.
                    sysv_ipc: Arc::clone(&pts.1.sysv_ipc),
                    parent_process_cpu_time: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        pts.1.parent_process_cpu_time.clone()
                    } else {
                        Some(Arc::clone(&pts.1.process_cpu_time))
                    },
                    // The whole process tree shares the record of who holds
                    // each child's final-CPU publication.
                    child_cpu_owners: Arc::clone(&pts.1.child_cpu_owners),
                    parent_cpu_publication: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        pts.1.parent_cpu_publication.clone()
                    } else if self.cfg.backend.emulates_child_waits
                        && self.cfg.sequentialize_threads
                    {
                        Some(pts.1.prepare_child_cpu_publication(dettid))
                    } else {
                        None
                    },
                    // A new thread has made no syscall yet.
                    restart_block: None,
                    woken_wait: Default::default(),
                    syscall_cwd: None,
                    // A fork child inherits its parent's signal dispositions.
                    sigalrm_handled: pts.1.sigalrm_handled,
                    signal_shadow: child_signal_shadow.clone(),
                    // A parent whose shared actions were unknown gives its
                    // child no copy, and that child is never seeded either.
                    // Only a divergence marks a lineage as never to be seeded
                    // again; a child denied a copy for a quiet reason is
                    // seeded at its exec.
                    signal_shadow_lost: pts.1.signal_shadow_lost,
                    // A new thread's first stop is at the exit of the call
                    // that made it, which Detcore did not finish for it.
                    delivery_interruption: None,
                    // A new thread has no wait in progress.
                    wait_signal_end: None,
                    // A new thread is in no `pidfd_send_signal` handler.
                    pidfd_respelling: None,
                    delivery_frame_handler: 0,
                    delivery_frame_signal: 0,
                    delivery_frame_orig_ax: 0,
                    delivery_counters: Default::default(),
                    // The threads of a process share the record of what the
                    // scheduler holds for it; a new process has nothing
                    // published.
                    // The scheduler holds no mask for a new thread.
                    published_mask: Some(None),
                    published_dispositions: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        Arc::clone(&pts.1.published_dispositions)
                    } else {
                        Arc::default()
                    },
                    sigalrm_blocked_published: pts.1.sigalrm_blocked_published,
                    sigalrm_restarts: pts.1.sigalrm_restarts,
                    // A new thread has made no syscall yet.
                    sigalrm_interrupts_completion: false,
                    sigalrm_admitted_pipe_read: None,
                    handler_restore_rt_reported: pts.1.handler_restore_rt_reported,
                    signal_register_projection: None,
                    last_accounted_user_time,
                    last_accounted_system_time,
                    thread_cpu_start_user_time: last_accounted_user_time,
                    thread_cpu_start_system_time: last_accounted_system_time,
                    clone_flags: None,
                    pending_vfork: pts.1.pending_vfork.clone(),
                    restarted_clone_id: None,
                    procfs_sequence_taken: None,

                    // Child RNG identity follows the deterministic creation
                    // pedigree, never the backend/host Tid. Guest-visible IDs
                    // and scheduler targeting continue to use `dettid`.
                    prng: tool_local::thread_rng_from_parent_pedigree(
                        "USER RAND",
                        &pts.1.prng,
                        &child_pedigree,
                        tool_local::ChildRngStream::User,
                    ),
                    chaos_prng: tool_local::thread_rng_from_parent_pedigree(
                        "CHAOSRAND",
                        &pts.1.chaos_prng,
                        &child_pedigree,
                        tool_local::ChildRngStream::Chaos,
                    ),

                    // For comparing progress to other threads, it is important that our
                    // child thread start at a sensible place, rather than starting back
                    // at zero:
                    thread_logical_time: child_logical_time,
                    // A new thread gets a new clock, so we've committed 0 ticks
                    committed_clock_value: 0,
                    // A new thread or process is never the backend runtime's
                    // bootstrapping thread, so it starts outside any window.
                    uncharged_bootstrap_syscalls: 0,
                    in_uncharged_bootstrap_syscall: false,
                    // The parent reports its own export with its next request.
                    passed_descriptors_out_unreported: false,
                    passed_descriptors_out_reported: false,
                    nonblocking_result_normalized: false,
                    yield_after_futex_wake: false,
                    pipe_handoff_due: None,
                    own_signal_turn_hold: None,
                    delivered_since_request: false,
                    returned_from_sigreturn: false,
                    delivery_entered: false,
                    loader_cpu_abort: None,
                    // A child starts with no announcement: its parent
                    // settles its own before it returns from the clone.
                    signal_announcements: Vec::new(),
                    next_signal_announcement: 0,
                    consecutive_continuations: 0,
                    scheduler_grants: 0,
                    host_timed_binder_loss_recorded: false,
                    shared_binder_loss_recorded: false,
                    unrecorded_binder_loss_recorded: false,

                    end_of_timeslice: None,
                    replay_rcb_end: None,
                    last_replay_change_point: None,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-1151)
                    chaos_epoch: tool_local::chaos_epoch_sentinel(),
                    chaos_slowdown_factor: RcbTimeMultiplier::ONE,
                    chaos_slowdown_active: false,
                    claimed_sigchld: false,
                    pending_chaos_epochs: Vec::new(),
                    max_timeslice_end: None,
                    slice_bound_end: None,
                    post_crash_bound: None,
                    crash_armed: None,
                    // A new thread's first slice begins before it traces an
                    // event of its own, so it starts from its parent's.
                    uncapped_backstop: pts.1.uncapped_backstop,
                    last_grant_deadline: None,
                    published_runtime_private_memory: None,
                    published_cpu: None,
                    external_parent_checked: false,
                    last_rcb_timer: None,
                    last_rcb_timer_is_max: false,
                    lone_grant: false,
                    lone_slice_end: None,
                    replaying_lone_slice_end: None,
                    lone_slice_end_at_check_in: false,
                    lone_replay_unsound: false,
                    replayed_stopless_end: None,
                    armed_instruction_offset: None,
                    slice_instruction_offset: 0,
                    replay_instruction_offset: None,
                    chaos_instruction_offset_draws: 0,
                    replay_backstop: None,

                    record_or_replay,
                    preemption_points: None,

                    // We only get to the point of creating child threads if we're past the first execve.
                    past_global_first_execve: true,
                    interrupt_at: self.cfg.interrupts_for_thread(dettid),

                    // `copy_process()` sets `p->robust_list = NULL` for every
                    // new task, thread or process alike. The child re-registers
                    // its own head before it can own a robust futex.
                    robust_list_head: None,
                    robust_list_process: if clone_flags.contains(CloneFlags::CLONE_THREAD) {
                        Arc::clone(&pts.1.robust_list_process)
                    } else {
                        Arc::new(Mutex::new(tool_local::RobustListProcessState::default()))
                    },
                    // A new task has no exec in flight.
                    exec_robust_commit: None,
                };
                child.register_file_table();
                // A fork child holds its parent's shared memory attachments.
                if !clone_flags.contains(CloneFlags::CLONE_VM) {
                    child.sysv_ipc.fork_attachments(
                        pts.1.detpid.unwrap_or(pts.1.dettid),
                        DetPid::from_raw(dettid.as_raw()),
                    );
                }
                child
            }
        }
    }

    fn on_initial_image_attached(
        &self,
        tid: Tid,
        state: &mut Self::ThreadState,
    ) -> Result<(), Error> {
        state.bind_initial_current_image(DetTid::from_raw(tid.as_raw()))?;
        self.record_or_replay
            .on_initial_image_attached(tid, state.as_mut())
    }

    async fn handle_thread_start<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Error> {
        guest.thread_state_mut().thread_start_entered = true;
        self.decide_cpuinfo_placeholders(guest)?;
        let new_dettid = DetTid::from_raw(guest.tid().into()); // TODO(T78538674): virtualize pid/tid:
        assert_eq!(new_dettid, guest.thread_state().dettid);
        let detpid = select_thread_start_detpid(guest.thread_state().detpid, guest.pid());
        let needs_registration = thread_start_needs_registration(
            guest.is_root_process(),
            guest.thread_state().past_global_first_execve,
            new_dettid,
            detpid,
        );
        trace!(
            "[tid {}] detcore handle_thread_start, pid={}",
            guest.tid(),
            detpid
        );
        // Pairing for offline joins at every thread start: backend
        // (Reverie) per-event lines carry guest tids and must not
        // name dtids, so this one Detcore line joins them to this
        // dtid. The guest ids are OS ids on ptrace, where the
        // backend's per-event guest_tid is the OS tid; on KVM they
        // are emulated guest-namespace ids, which is likewise the
        // key its backend lines carry. A non-leader exec retargets
        // the backend identity without a fresh thread start, so
        // handle_post_exec re-emits this pairing there.
        debug!(
            "[detcore, dtid {}] thread registration: dtid={} guest_tid={} guest_pid={}",
            new_dettid,
            new_dettid,
            guest.tid(),
            guest.pid()
        );

        // Delayed initialization of thread_state for this new thread:
        let thread_state = guest.thread_state_mut();
        thread_state.detpid = Some(detpid);
        if thread_state.recover_process_mm_id(detpid) {
            debug!(
                "[detcore, dtid {}] recovered process memory identity {} for unparented thread state",
                new_dettid, detpid
            );
        }

        if let Some(vfork) = guest.thread_state_mut().pending_vfork.take() {
            // The vfork that made this process made a user namespace whose
            // creator's effective ID may differ from its real one: noted for
            // that namespace now that the clone has made it, in the turn of
            // this process's own registration (`scheduler::user_namespaces`).
            let note_owner = vfork.user_namespace_owner_may_differ
                && vfork.flags.contains(CloneFlags::CLONE_NEWUSER);
            create_vfork_child_thread(guest, new_dettid, vfork).await;
            if note_owner {
                tool_global::note_user_namespace_owner_may_differ(guest, new_dettid).await;
            }
        } else if needs_registration {
            // A root has no parent registration. A fresh runtime after exec
            // also needs this handshake, even when the Guest has an in-tree
            // parent: the global owner consumes its prepared exec and returns
            // the replacement MmId before any ordinary image request. State
            // inherited from a parent is already past the first exec and does
            // not register a second birth here.
            debug!(
                "[detcore, dtid {}] thread start registration, scheduling.. full config:\n {:?}",
                &new_dettid,
                guest.config()
            );
            let physical_ids = if guest
                .config()
                .backend
                .requires_thread_directed_process_signals
            {
                Some((
                    guest.pid().as_raw(),
                    guest
                        .thread_state()
                        .physical_tid
                        .expect("backend requires a host thread ID before registration"),
                ))
            } else {
                None
            };
            if let Some(post_exec_mm) =
                create_child_thread(guest, guest.tid(), 0, None, libc::SIGCHLD, physical_ids).await
            {
                guest.thread_state_mut().mm_id = post_exec_mm;
            }
        }
        if new_dettid.as_raw() == detpid.as_raw() {
            // A process's first thread, with its final address space: a forked
            // child's copy of its parent's unsent warning count is not its own.
            guest_log::starts_new_process(guest.thread_state().mm_id);
        }

        // The table this thread holds, for the terminal receipt of its
        // process's death by a fatal signal to let go of
        // (`Detcore::name_table_for_death`), before it runs. Boxed, so that its
        // request does not grow this future.
        Box::pin(self.name_table_for_death(guest)).await;

        // Except for the root task, let's block until it's our turn to go:
        let (th, first_slice) = tool_global::thread_start_request(&self.cfg, guest, detpid).await;

        tool_global::finish_thread_start(&self.cfg, guest, th, first_slice);

        // The prehook is a noop for a thread just starting.  Can't end the timeslice.  There's no
        // RCB progress to record.  However, we call it for consistency with all the other handlers.
        let boundary_entry = slice_boundary::callbacks::Callback::ThreadStart;
        let boundary_token = self
            .pre_handler_hook_observed(guest, true, CheckIn::Event, Some(boundary_entry))
            .await;
        // ^ precise_branch=true: There should have been ZERO prior instructions before this,
        // because the thread hasn't done anything yet.

        self.record_or_replay
            .handle_thread_start(&mut guest.into_guest())
            .await?;

        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
        // A --strict run never holds a binder descriptor: the run's first
        // process is checked for one it was started with, before the guest's
        // first instruction (`Self::refuse_binder_held_at_start`).
        if guest.is_root_process()
            && guest.tid() == guest.pid()
            && !guest.thread_state().past_global_first_execve
        {
            Box::pin(self.refuse_binder_held_at_start(guest)).await;
        }
        Ok(())
    }

    /// An exec this thread's handler injected can no longer fail, and the old
    /// image is still mapped: make the robust-list walk Linux makes there
    /// (`Detcore::commit_exec_robust_lists`). Only a backend that carries
    /// exec out itself calls this (KVM), and only Detcore's owner-death path
    /// for such a backend leaves a walk for it to make.
    async fn handle_exec_commit<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Errno> {
        self.commit_exec_robust_lists(guest).await;
        Ok(())
    }

    async fn handle_post_exec<G: Guest<Self>>(&self, guest: &mut G) -> Result<(), Errno> {
        // The exec's own entry processed the ends the old image ran past; the
        // new image's first slice is installed fresh, by the exec continuation.
        guest.thread_state_mut().lone_slice_end = None;
        // A replayed end is named by the old image's branch count.
        guest.thread_state_mut().replayed_stopless_end = None;
        // The new image's first stop is at the exit of the exec Detcore did not
        // finish (A5 step 3.2). The old image's delivery counts are logged
        // under the identity they were taken under, and the new image counts
        // afresh.
        guest.thread_state_mut().delivery_interruption = None;
        // The new image is in no `pidfd_send_signal` handler.
        guest.thread_state_mut().pidfd_respelling = None;
        let dettid = guest.thread_state().dettid;
        let counters = std::mem::take(&mut guest.thread_state_mut().delivery_counters);
        counters.log(dettid);
        // The new image's table may hold placeholders it rediscovered before
        // this, the image's first guest callback.
        self.decide_cpuinfo_placeholders(guest)?;
        // Exec resets caught signals to their defaults, on a private copy of
        // the actions; a thread without a copy (the first image, or one given
        // up quietly) is seeded instead. Before any request: a nonleader
        // exec's reconnect asks for a turn, and every request first publishes
        // the process's dispositions, which must be the new image's.
        crate::syscalls::signal_shadow::at_exec(guest);
        // Linux cleared the thread's debug registers; one that was told the
        // watches are due arms again here, before the new image runs
        // (`crate::watch`).
        guest.thread_state_mut().watch.exec();
        crate::watch::rearm_after_exec(guest);
        // A nonleader exec preserves the survivor's state and PMU counter, but
        // Linux changes its TID. Bind that state before any image callback RPC.
        let seccomp_former = guest.thread_state().dettid;
        match tool_global::reconnect_exec(guest).await {
            Err(Errno::EOPNOTSUPP) => {
                let message = "unsupported: preemption recording and replay across nonleader exec";
                error!("{message}");
                // Report even when logging is disabled or redirected. The
                // ordinary refusal helper preserves the policy exit class;
                // reconnect already bound identity, so its diagnostic RPC is
                // authenticated and cannot silently retire an unbound owner.
                let _ = writeln!(crate::util::RetryingStderr, "{message}");
                tool_global::unrecoverable_shutdown(
                    guest,
                    detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
                )
                .await;
            }
            result => result?,
        }
        // The exec keeps the task's seccomp filters and no_new_privs, under
        // the identity it now has; the other threads of its process are gone
        // (`GuestSeccomp::at_exec`).
        let seccomp_current = guest.thread_state().dettid;
        guest
            .thread_state()
            .guest_seccomp
            .at_exec(seccomp_former, seccomp_current);
        // The exec ends a vfork child's sharing and keeps its oom_score_adj.
        let oom_process = guest.thread_state().detpid.unwrap_or(seccomp_current);
        let oom_mm = guest.thread_state().mm_id;
        guest.thread_state().oom.at_exec(oom_process, oom_mm);
        // Re-emit the registration pairing under the identity the exec
        // bound: a non-leader exec retargets the backend guest_tid to
        // the leader's tid with no fresh thread start, so backend
        // per-event lines after this point join to this dtid through
        // this line, not the registration one.
        // Re-read the dtid after binding: on a non-leader exec it is
        // the leader identity now, not the pre-exec local captured
        // above.
        let dettid = guest.thread_state().dettid;
        debug!(
            "[detcore, dtid {}] thread registration after exec: dtid={} guest_tid={} guest_pid={}",
            dettid,
            dettid,
            guest.tid(),
            guest.pid()
        );
        // A successful exec while a caught crash signal's handler runs takes
        // the post-crash switch (`crate::post_crash`).
        post_crash::note_exec(guest).await;
        // Every non-default profile requires Detcore's CPUID answers. Ptrace
        // verifies faulting before each new image; this backend-independent
        // guard also refuses a missing interception capability before the
        // image executes. Native CPUID must never leak hardware randomness
        // under host-no-rdrand (https://github.com/rrnewton/hermit/issues/4534).
        if !self.cfg.cpu_profile.is_default() && !guest.has_cpuid_interception() {
            let message = format!(
                "--cpu-profile {} refused: CPUID faulting is not active for this image, \
                 so the guest would see the host's CPUID; use a host and kernel with CPUID faulting",
                self.cfg.cpu_profile
            );
            error!("{message}");
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
            tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
                .await;
        }
        // Refuse an invalid profile configuration before the guest's first
        // instruction, instead of reaching its CPUID provider.
        if let Some(why) = cpu_profile_admission_refusal(&self.cfg) {
            let message = format!("--cpu-profile {} refused: {why}", self.cfg.cpu_profile);
            error!("{message}");
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
            tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
                .await;
        }
        // Refuse an image that declares it needs more of the CPU than the
        // profile presents, before its loader can refuse it by exiting
        // ("Fatal glibc error: CPU does not support x86-64-v3", status 127)
        // or execute instructions the virtual CPU denies having. Only a
        // successful exec reaches this callback, so a failed one keeps the
        // kernel's error.
        if let Some(message) = self.isa_refusal(guest) {
            error!("{message}");
            let _ = writeln!(crate::util::RetryingStderr, "{message}");
            tool_global::unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT)
                .await;
        }
        // A loader that declares nothing can still be built for more than
        // the profile presents, and say so only by exiting 127 with glibc's
        // message: watch this exec's interpreter for exactly that abort, to
        // refuse it by name instead (`crate::loader_cpu_abort`). Every exec
        // replaces the previous image's watch, or ends it.
        #[cfg(target_arch = "x86_64")]
        {
            let watch = self.loader_cpu_abort_watch(guest);
            guest.thread_state_mut().loader_cpu_abort = watch;
        }
        // Exec gives the task filesystem information of its own
        // (`unshare_fs_struct`): a root it shared through CLONE_FS is now its
        // own, as it stands.
        let changed_root = guest
            .thread_state()
            .changed_root
            .load(std::sync::atomic::Ordering::SeqCst);
        guest.thread_state_mut().changed_root =
            Arc::new(std::sync::atomic::AtomicBool::new(changed_root));
        // The exec'ing thread leads its process now, so its filesystem
        // information is the leader's.
        guest.thread_state_mut().fs_apart_from_leader = false;
        // The exec'ing thread is its process's only thread now, and leads
        // it, so the table it holds is the process's. (Where Detcore handles
        // the execve, `handle_execveat` already installed it; a backend that
        // runs execve natively, as DBT does, reaches only this callback.)
        guest.thread_state_mut().adopt_process_files();
        // The run's first image declares the signal state it starts with,
        // before the guest runs an instruction (`Self::declare_initial_signals`).
        if !guest.thread_state().past_global_first_execve {
            self.declare_initial_signals(guest).await;
            Self::declare_inherited_cpu_limits(guest);
        }
        // The guest's first image is entered by an execve. A backend that traces
        // the guest from before it (ptrace) intercepts that execve and counts it
        // as the guest's first syscall. A backend that starts the guest already
        // executing its image (DBT under DynamoRIO, SaBRe) reaches this callback
        // with nothing counted, so under DBT, which then sees every later
        // syscall, numbers and virtual time ran exactly one syscall behind
        // ptrace's. Count that execve here, at its own cost. (SaBRe also misses
        // the dynamic loader's syscalls before its plugin starts; this closes
        // only the execve's share of that gap.)
        let thread = guest.thread_state_mut();
        if !thread.past_global_first_execve && thread.stats.syscall_count == 0 {
            thread.stats.count_syscall(Sysno::execve);
            thread
                .thread_logical_time
                .add_syscall_with_cost(syscall_time::cost_ns(Sysno::execve));
        }
        guest.thread_state_mut().past_global_first_execve = true;
        // exec resets a handled signal to its default action.
        guest.thread_state_mut().sigalrm_handled = false;
        guest.thread_state_mut().sigalrm_blocked_published = false;
        guest.thread_state_mut().sigalrm_restarts = false;
        // Only a successful exec reaches this callback. Delete the old image's
        // POSIX timer IDs while exec still owns its scheduler turn; the global
        // notification below cancels their deadlines before the pre-handler
        // can yield. alarm()/ITIMER_REAL and the continuous clock survive exec.
        guest
            .thread_state()
            .posix_timers
            .lock()
            .unwrap()
            .clear_for_exec();
        // A successful exec clears the kernel's clear_child_tid registration.
        // Mirror that reset before any replacement-image syscall can run.
        if guest.config().sequentialize_threads {
            tool_global::set_child_tid_address(guest, 0).await;
        }
        // Where Detcore walks the robust lists itself (KVM), the exec's walk
        // runs at its point of no return, which the backend reports through
        // `Tool::handle_exec_commit`; one still owed here never ran.
        if guest.thread_state().exec_robust_commit.is_some() {
            self.refuse_unwalked_exec(guest).await;
        }
        // The exec walked the old thread group's robust lists; wake one waiter
        // per owner word it marked FUTEX_OWNER_DIED.
        let robust_wakes = guest.thread_state().take_robust_list_wakes_for_exec();
        if self.exec_starts_a_new_robust_list_process() {
            guest
                .thread_state_mut()
                .start_robust_list_process_for_exec();
        }
        let identities: Vec<_> = robust_wakes
            .iter()
            .map(|(owner, wake)| (*owner, wake.futex))
            .collect();
        let counts = robust_list_wakes_after_exec(guest, robust_wakes).await;
        for ((owner, futex), count) in identities.into_iter().zip(counts) {
            info!(
                "[detcore, dtid {}] robust-list owner death woke {} waiter(s) on futex {:?} at exec",
                owner, count, futex,
            );
        }

        // In a run that declares a launcher, an exec Detcore did not prepare
        // leaves the new image without a record: resolve it here from the
        // path the exec was given.
        let unprepared_exe = if self.declares_launcher() {
            self.exec_image_from_execfn(guest)
        } else {
            None
        };
        tool_global::mark_past_first_execve(guest, unprepared_exe).await;
        // Here, after `mark_past_first_execve`: its request re-publishes the
        // execution authority the new image already owns
        // (`Scheduler::publish_reserved_input_exec_authority`), which the
        // exec's replacement of the native input generation withdrew, and the
        // permitted-set read below injects a `capget`. Where Hermit chooses the
        // guest's process ids (`GuestIds::Chosen`, which runs the backend's
        // reserved-input facility), a native call without that authority is
        // refused ("reserved-input native effect lacks an explicit background
        // operation owner") and ends the run. The exec still owns its turn
        // here, so the clearing below still precedes any parent's death.
        // Linux's `commit_creds` at the exec (fs/exec.c:1263) clears the
        // exec'ing task's parent-death signal under the rule a credential
        // setter's follows (`commit_creds::clears_parent_death`): where the
        // exec moves an effective id, as a set-id image does for Detcore's
        // virtual root, or grows the permitted set, as an ordinary exec by
        // root does when it restores capabilities the task had dropped. An
        // exec in secure-execution mode clears it too (`begin_new_exec`,
        // "Make sure parent cannot signal privileged process"), the mode the
        // new image's `AT_SECURE` reports (`create_elf_tables` copies
        // `bprm->secureexec`). Detcore decided the new effective ids before
        // the exec (`Detcore::exec_effective_ids`), and read the permitted set
        // then wherever it holds a signal the comparison could clear
        // (`ThreadState::exec_permitted_before`); here it reads the new
        // image's permitted set and compares the image's own `AT_SECURE`
        // (`secure_exec::outcome`). The task is the survivor `reconnect_exec`
        // bound under the leader's tid, which carries its own value
        // (`transfer_exec_parent_death`); Detcore clears the value it holds
        // while the exec still owns its turn, before any parent can die. A
        // backend that ran a secure exec without secure-execution mode (its
        // loader applies no set-id bits) leaves the new image with other
        // credentials and another auxiliary vector than Linux's, so the run
        // ends by name.
        let effective_ids = guest.thread_state_mut().exec_effective_ids.take();
        let permitted_before = guest.thread_state_mut().exec_permitted_before.take();
        let commit_clears = match permitted_before {
            Some(before) => {
                let (euid, egid) = effective_ids.unwrap_or((0, 0));
                let after = match Self::inject_permitted_capabilities(guest).await {
                    Ok(Some(after)) => after,
                    // Refused by name, as before the exec: a fail-closed run
                    // ends here; one that allows unsupported operations goes
                    // on with the signal kept and the reason in its log.
                    Ok(None) => {
                        let message =
                            format!("unsupported: {}", commit_creds::UNREADABLE_PERMITTED_SET);
                        error!("{message}");
                        let _ = writeln!(crate::util::RetryingStderr, "{message}");
                        if self.cfg.panic_on_unsupported_syscalls {
                            tool_global::unrecoverable_shutdown(
                                guest,
                                detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
                            )
                            .await;
                        }
                        before
                    }
                    // The borrowed scratch could not be put back: the failure
                    // policy has been applied (`Detcore::inject_capget`), and
                    // the callback's error ends the run, a recording included.
                    Err(error) => return Err(error.into_errno().unwrap_or(Errno::EOPNOTSUPP)),
                };
                commit_creds::clears_parent_death(
                    &commit_creds::CommittedCredentials::virtual_root(before),
                    &commit_creds::CommittedCredentials {
                        euid,
                        egid,
                        fsuid: euid,
                        fsgid: egid,
                        permitted: after,
                    },
                )
            }
            None => false,
        };
        let expected = effective_ids.map(|ids| ids != (0, 0));
        match secure_exec::outcome(expected, guest.auxv().at_secure()) {
            secure_exec::SecureExecOutcome::Ordinary => {
                if commit_clears {
                    tool_global::parent_death_signal(guest, Some(0)).await;
                }
            }
            secure_exec::SecureExecOutcome::Secure => {
                tool_global::parent_death_signal(guest, Some(0)).await;
            }
            secure_exec::SecureExecOutcome::Unsupported => {
                tool_global::parent_death_signal(guest, Some(0)).await;
                let message = "unsupported: an exec that Linux runs in secure-execution mode, \
                               because the image's set-user-ID or set-group-ID bit changes the \
                               effective ids; this backend ran it without that mode (AT_SECURE 0)";
                error!("{message}");
                let _ = writeln!(crate::util::RetryingStderr, "{message}");
                if self.cfg.panic_on_unsupported_syscalls {
                    tool_global::unrecoverable_shutdown(
                        guest,
                        detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
                    )
                    .await;
                }
            }
        }
        // The files the kernel opened for this exec, the image and its
        // program interpreter, join the run's host inputs (`host_inputs`).
        if guest.config().record_host_inputs {
            self.record_exec_host_inputs(guest).await;
        }
        // The task's name for its rendered `/proc/<pid>/stat` where the tool
        // cannot read the kernel's (`procfs::task_stat`): the one the new
        // image's `AT_EXECFN` (`bprm->filename`) gives, under the leader's
        // tid, which the exec'ing thread holds now. Where it cannot be read
        // the previous name stands.
        let detpid = guest.thread_state().detpid.expect("detpid unset");
        if let Some(comm) = self.execfn_comm(guest) {
            tool_global::set_task_comm(guest, DetTid::from_raw(detpid.as_raw()), comm).await;
        }
        // That request took the process out of its old descriptor table in
        // `procfs::locks::LockLedger`, whose descriptions that hold a
        // placeholder `flock` its new table references until now; name the
        // descriptions whose locks Detcore follows that survived the exec (its
        // close-on-exec slots are gone from this table): also none, where the
        // exec closed one it follows, so that the ledger releases a
        // placeholder lock the exec closed. A process that followed none has
        // nothing to name. A failed exec reaches neither.
        let surviving = guest.thread_state().lock_tracked_slots();
        if !surviving.is_empty() || guest.thread_state().exec_dropped_lock_tracked() {
            tool_global::note_table_exec(guest, surviving).await;
        }
        // The descriptors of the table the exec replaced go now, in the
        // exec's turn, the close-on-exec ones as the exec dropped them, with
        // what the queues of their sockets held
        // (`Detcore::release_exec_dropped_descriptors`): a copy in flight to a
        // receiving socket the exec closed is released, as Linux releases it
        // at the exec, and the lock ledger stops counting its locks. A failed
        // exec never reaches this callback, and its kept table went with it.
        self.release_exec_dropped_descriptors(guest).await;
        // The table the exec gave this thread, in place of the one it named
        // at its start (`Detcore::name_table_for_death`). Boxed, as below.
        Box::pin(self.name_table_for_death(guest)).await;
        // The new image's auxiliary vector, as it finds it on its initial
        // stack, for its `/proc/<pid>/auxv` (package K slice K2 of
        // https://github.com/rrnewton/hermit/issues/4213). Not under record
        // and replay, where Detcore renders no procfs file.
        // Boxed, so its injected calls do not grow the post-exec future,
        // which a backend may poll on a small stack.
        if !self.cfg.recordreplay_modes {
            Box::pin(self.record_process_auxv(guest)).await;
        }
        // The new image's program-break model, checked against the kernel's
        // once its exec record is in place.
        self.check_brk_model(guest).await;
        // The new image's exclusive pairs (store-exclusive retry loops).
        // Boxed, so its scan does not grow the post-exec future either.
        #[cfg(target_arch = "aarch64")]
        Box::pin(store_exclusive::report_after_exec(guest)).await;
        // Linux discards every queued POSIX timer signal at exec
        // (`flush_itimer_signals`), and Hermit's are ordinary signals it sent:
        // take them back before the new image runs
        // (https://github.com/rrnewton/hermit/issues/4184).
        if scheduler::timer_copies_recorded() || scheduler::real_time_expiration_kept_pending() {
            self.flush_exec_timer_copies(guest).await;
        }
        let boundary_entry = slice_boundary::callbacks::Callback::Exec;
        let boundary_token = self
            .pre_handler_hook_observed(guest, false, CheckIn::Event, Some(boundary_entry))
            .await;

        let auxv = guest.auxv();
        let initialized = guest
            .thread_state_mut()
            .complete_initial_random_auxv(auxv.at_random().map(|p| p.as_raw()))
            .expect("authenticated initial random handoff no longer matches this image");
        // A backend that wrote AT_RANDOM before this callback (the loader
        // handoff) emitted no record: emit it here from the bytes it wrote, with
        // no second draw or write, so the record sits where every backend puts
        // it, after the root thread's seeding records. The loader's getrandom
        // fills (glibc's early initialization makes one) and resource-limit
        // reads (glibc's startup reads RLIMIT_STACK) emitted none either: their
        // records follow, in order, as when this thread's own handlers serve
        // them after this callback.
        if let Some((bytes, early_requests)) = initialized {
            let dettid = guest.thread_state().dettid;
            random::record_initial_auxv(dettid, &bytes);
            for request in early_requests {
                match request {
                    random::EarlyRequest::Getrandom(fill) => {
                        random::record_early_getrandom(dettid, fill)
                    }
                    random::EarlyRequest::LimitRead {
                        call,
                        resource,
                        current,
                        maximum,
                    } => {
                        syscalls::sysinfo::record_early_limit_read(call, resource, current, maximum)
                    }
                }
            }
        } else if let Some(ptr) = auxv.at_random() {
            // It is safe to mutate this address since libc has not yet had a
            // chance to modify or copy the auxv table.
            let memory = guest.memory();
            let dettid = guest.thread_state().dettid;
            let ptr = unsafe { ptr.into_mut() };
            random::initialize_auxv(
                guest.thread_state_mut().thread_prng(),
                memory,
                ptr.cast(),
                dettid,
            )?;
        }

        // Successful exec never returns through handle_syscall_event, so the
        // nested recorder/replayer needs this callback to commit or retire its
        // pending exec state before the replacement image issues another exec.
        self.record_or_replay
            .handle_post_exec(&mut guest.into_guest())
            .await?;

        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
        Ok(())
    }

    /// A timer fires to preempt the guest and give other threads a turn.
    async fn handle_timer_event<G: Guest<Self>>(&self, guest: &mut G) {
        if guest.thread_state().lone_slice_end.is_some() {
            // While a thread runs alone the only timer armed is the backstop
            // (`arm_lone_backstop`): no slice ends here. Process the ends it
            // ran past, and keep running alone or arm the next end. The DEBUG
            // line lets a test see the backstop fire on any backend; where it
            // lands changes no INFO record.
            tracing::debug!(
                target: "detcore::lone_backstop",
                "[detcore, dtid {}] lone backstop timer event",
                guest.thread_state().dettid
            );
            self.catch_up_lone_slice_ends(guest).await;
            if let Some(end) = guest.thread_state().lone_slice_end {
                let now = guest.read_clock().expect("Couldn't read clock");
                arm_lone_backstop(guest, end.saturating_sub(now));
            }
            return;
        }
        self.take_timer_event(guest).await;
    }

    async fn handle_syscall_event<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        // A new call serves no name below a procfs instance yet
        // (`procfs_inode::InstanceCall`), unless it names one's root, its
        // system-wide names or the reader's own task there.
        guest.thread_state().procfs_instance_call.clear();
        self.enter_instance_call_for(guest, &call);
        // Before anything this callback changes: the slice ends a lone thread
        // ran past came first (`catch_up_lone_slice_ends`).
        self.catch_up_lone_slice_ends(guest).await;
        // During a program interpreter's startup, each call advances the
        // watch for its CPU-level abort, which ends the run with a refusal
        // at the loader's exit (`crate::loader_cpu_abort`). The call is then
        // handled as it would be. Boxed: it runs for a few calls per exec,
        // and must not grow this future (`hot_path_futures_stay_small`).
        #[cfg(target_arch = "x86_64")]
        if guest.thread_state().loader_cpu_abort.is_some() {
            Box::pin(self.watch_loader_cpu_abort(guest, &call)).await;
        }
        #[cfg(feature = "dispatch-observer")]
        if let Some(observer) = dispatch_observer::installed() {
            // This is the genuine incoming event. An entry record does not
            // establish that subsequent signal gates or handling completed.
            let registers = guest.regs().await;
            let (number, arguments) = call.into_parts();
            observer(dispatch_observer::Entry {
                pid: guest.pid().as_raw(),
                tid: guest.tid().as_raw(),
                dettid: guest.thread_state().dettid.as_raw(),
                number: number as u64,
                instruction_pointer: registers.rip,
                arguments: [
                    arguments.arg0 as u64,
                    arguments.arg1 as u64,
                    arguments.arg2 as u64,
                    arguments.arg3 as u64,
                    arguments.arg4 as u64,
                    arguments.arg5 as u64,
                ],
            });
        }
        // A FIFO open's path page that a killed task of this address space
        // left mapped goes before this call runs (and, below, before a call
        // that was waiting returns). The flag is the load the cleanup tests
        // first; read here, it also spares building the cleanup's future
        // while no page is left.
        if crate::fifo_peer::any_orphaned_page() {
            Self::unmap_orphaned_staging_pages(guest).await;
        }
        // A reported `rt_sigreturn` since the last event ends its
        // delivery interval here, at the thread's next syscall entry, on
        // every backend (the ordinary syscall route to it is one no
        // backend exposes; `Tool::handle_sigreturn` reports it instead).
        if std::mem::take(&mut guest.thread_state_mut().returned_from_sigreturn)
            && crate::syscalls::signal_shadow::observes_sigreturns(&self.cfg)
        {
            crate::tool_global::pop_delivery_mask(guest).await;
        }
        // A delivery the copy recorded since the last event is entered
        // now: a queued wake's wait interval hands off to its delivery
        // frame before this syscall's first scheduler request.
        if std::mem::take(&mut guest.thread_state_mut().delivery_entered) {
            crate::tool_global::record_delivery_entry(guest).await;
        }
        crate::syscalls::signal_shadow::at_syscall_entry(guest);
        // An armed crash handler that has returned disarms before this call
        // runs (`post_crash`).
        post_crash::note_stop(guest).await;
        // Until Detcore finishes it, the kernel may run it (A5 step 3.2).
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::KernelRun {
            syscall: call.number() as i64,
        });
        // Signal controls an in-guest runtime refused since this process's
        // last report, which Detcore did not see as calls.
        crate::refused_signal_controls::report(guest).await;
        // Signal phase 1: before this syscall's first scheduler request. A
        // delivery prepared here runs the guest's handler before the syscall,
        // which then starts again; what this returns is discarded.
        if self.cfg.backend.virtualizes_guest_sigalrm
            && guest.thread_state().sigalrm_handled
            && self.sigalrm_at_syscall_entry(guest).await
        {
            return Ok(0);
        }

        // A thread that keeps its turn for a signal it sent its own process
        // takes that signal before it can make another syscall.
        if let Some(signal) = guest.thread_state_mut().own_signal_turn_hold.take() {
            tracing::error!(
                "[detcore, dtid {}] reached a syscall without taking signal {} it sent to its own \
                 process (https://github.com/rrnewton/hermit/issues/4034)",
                guest.thread_state().dettid,
                signal
            );
        }
        // A claimed `SIGCHLD` stays claimed only while it is still pending for
        // this thread (`syscalls::signal::claim_still_pending`).
        let claimed =
            crate::syscalls::claim_still_pending(guest.thread_state().claimed_sigchld, || {
                crate::syscalls::read_guest_thread_signal_state(guest)
            });
        guest.thread_state_mut().claimed_sigchld = claimed;
        let boundary_entry = slice_boundary::callbacks::Callback::Syscall(call.number());
        let boundary_token = self
            .pre_handler_hook_observed(guest, false, CheckIn::Event, Some(boundary_entry))
            .await;

        // Bind this exact callback after its original grant. Nested backend
        // signal callbacks receive the backend Guest, never this operation.
        // Namespace runs use the forwarding None arm without capability checks.
        let input_operation = crate::reserved_input::NativeCallOperation::begin(guest, call)?;
        let mut native_guest = reverie::NativeOperationGuest::<_, Self>::optional(
            guest,
            input_operation
                .as_ref()
                .map(|operation| operation.binding()),
        )?;
        let guest = &mut native_guest;
        let result = Box::pin(async {
            // Linux's restart of an interrupted wait is the thread's very next syscall,
            // so the record a wait kept for it lives only until then
            // (`handle_restart_syscall`).
            let restart_block = guest.thread_state_mut().restart_block.take();
            // Only this call's own woken wait is settled at its return
            // (`settle_woken_wait_at_return`, below), and checked against the
            // deliveries there (`check_woken_wait_delivery`).
            guest.thread_state_mut().woken_wait = Default::default();
            // A working directory read for the previous syscall may be stale by
            // now (`ThreadState::syscall_cwd`).
            guest.thread_state_mut().syscall_cwd = None;

            let dettid = guest.thread_state().dettid;

            if guest.thread_state().guest_past_first_execve() {
                detlog!(
                    event = crate::detlog::DetLogEvent::Syscall;
                    "[syscall][detcore, dtid {}] inbound syscall: {} = ?",
                    dettid,
                    call.display(&guest.memory())
                );
            }

            // The hot syscall path only reads a few Copy flags from the config, so copy
            // just those out instead of cloning the entire Config on every intercepted
            // syscall (previously flagged inline as an unnecessary copy). guest.config()
            // borrows guest immutably; bind the flags in a tight scope so the borrow ends
            // before the later thread_state_mut()/&mut guest borrows below.
            let (sequentialize_threads, virtualize_time, panic_on_unsupported_syscalls) = {
                let config = guest.config();
                (
                    config.sequentialize_threads,
                    config.virtualize_time,
                    config.panic_on_unsupported_syscalls,
                )
            };

            if sequentialize_threads && self.cfg.observes_schedevents() {
                let access = self.access_trace_entry(guest, &call);
                trace_schedevent_with_access(
                    guest,
                    with_guest_time(
                        guest,
                        SchedEvent::syscall(dettid, call.number(), SyscallPhase::Prehook),
                    ),
                    true,
                    access,
                )
                .await;
                // Its descriptors as the call reaches them: after this thread's
                // turn at its prehook event.
                self.begin_traced_call(guest, &call);
            }

            let syscall_cost_ns = syscall_time::cost_ns(call.number());
            // The backend-runtime bootstrap window. A backend-resident runtime (the
            // LiteInst preload constructor) issues hundreds to thousands of syscalls
            // on one thread (315 for a small C program, 6,970 for emacs; see
            // `syscall_time::MAX_UNCHARGED_BOOTSTRAP_SYSCALLS`) between its validated
            // begin trap and the trap that ends its bootstrap: the ready report, or
            // the report that preparation failed.
            // Reverie reports that window only for the bootstrapping thread; every
            // other thread and every forked process sees no window.
            //
            // What is withheld: the per-syscall cost below, for the bootstrapping
            // thread only, for each syscall it makes inside the window that does not
            // observe virtual time, up to
            // `syscall_time::MAX_UNCHARGED_BOOTSTRAP_SYSCALLS` per window. That
            // includes syscalls made by guest code the runtime calls into, such as
            // an interposed malloc or open64. Charging the runtime's own syscalls
            // would make guest-visible virtual time (uptime, CLOCK_MONOTONIC, CPU
            // time) depend on which backend ran the program. Every withheld syscall
            // is still counted and fully handled below, so Detcore keeps tracking
            // the fds, mappings and inodes it creates.
            //
            // What is always charged, inside the window too: syscalls that observe
            // virtual time (`syscall_time::observes_virtual_time`), so two clock
            // reads on the bootstrapping thread differ by at least one syscall cost
            // exactly as outside the window; and every syscall past the cap, so a
            // loop inside the window, or a runtime that never reports ready, again
            // advances the clock at each syscall.
            //
            // When it matters: with a syscall-driven clock (no PMU, or
            // --max-timeslice=disabled, which Hermit selects when perf counters are
            // unavailable, or --no-rcb-time) these charges are the thread's only
            // per-syscall progress, and with sequentialized threads the 500x no-RCB
            // multiplier makes each one large. With RCB time on a PMU host, retired
            // branches still advance the thread's clock inside the window and only
            // the syscall costs are withheld.
            //
            // The decision depends only on the window the backend reports (opened
            // and closed by trap instructions the runtime executes), the syscall
            // number and the count of earlier uncharged syscalls in the same
            // window: all functions of the guest's own execution. Record/replay and
            // both --verify runs therefore make the same decisions. The clock is
            // never reset: the first syscall after the window continues from the
            // value the window left. See https://github.com/rrnewton/hermit/issues/3338
            // and https://github.com/rrnewton/hermit/pull/3430#issuecomment-5928691696.
            //
            // The scheduler turns such a syscall needs are withheld the same way.
            // Handling an uncharged syscall can still commit scheduler turns (for
            // example the file resources of a read of /proc/self/maps), and each
            // committed turn normally advances global time by the per-turn
            // scheduler cost. While the syscall is being handled the thread is
            // marked `in_uncharged_bootstrap_syscall`, `tool_global::resource_request`
            // copies that mark into the request, and the scheduler does not
            // advance global time for a marked turn unless it is an IO-polling
            // retry, whose time enforces timeouts. Without this, a LiteInst run of
            // the clock-trajectory fixture reached its first clock read 11.5 ms of
            // virtual time later than with it, and each exec added 12.0 ms more
            // (measured locally), which was enough for its sysinfo uptime to
            // differ from the ptrace backend's on the hosted runner
            // (https://github.com/rrnewton/hermit/issues/3517). A charged syscall
            // (one that observes virtual time, or any past the cap) is not marked,
            // so its turns advance the clock as everywhere else.
            let in_backend_runtime_bootstrap = guest.is_backend_runtime_bootstrap();
            let new_count = {
                // which results from not being able to borrow guest twice.
                let thread_state = guest.thread_state_mut();
                thread_state.stats.count_syscall(call.number());

                // Every intercepted syscall advances logical time, including configurations that do
                // not serialize threads. This keeps virtual clocks productive during syscall loops.
                // The one exception is the bootstrap window described above: on the bootstrapping
                // thread, up to MAX_UNCHARGED_BOOTSTRAP_SYSCALLS syscalls per window that do not
                // observe virtual time are left uncharged.
                let charged =
                    thread_state.charge_syscall_time(in_backend_runtime_bootstrap, call.number());
                if charged {
                    thread_state
                        .thread_logical_time
                        .add_syscall_with_cost(syscall_cost_ns);
                }
                thread_state.in_uncharged_bootstrap_syscall = !charged;
                // This only folds the thread's new user and system time into the process total.
                // An uncharged syscall added none, so it needs no guard.
                thread_state.account_process_cpu_time();
                thread_state.stats.syscall_count
            };
            // The backend's injection count at entry: the histogram's outcome
            // compares it with the count at the result (`syscall_histogram`).
            let injected_at_entry = guest.injected_syscalls();

            // Happens-before enforcement checkpoint. When the run carries a
            // happens-before program and an anchor at exactly
            // `Position::SyscallCount(new_count)` names this thread (by dettid, or by
            // a spawn ordinal only the scheduler can resolve), this syscall checks in
            // with the scheduler at its prehook, carrying this thread's running
            // syscall count.
            // The scheduler fires any anchor at that count on this thread and parks
            // the thread (out of the run queue) when that anchor is the AFTER
            // endpoint of a Hard edge whose BEFORE endpoint has not fired yet. For
            // any other (thread, count) the scheduler would find no anchor and do
            // nothing, so the request is skipped: one scheduler round trip per anchor
            // the thread reaches rather than per syscall
            // (https://github.com/rrnewton/hermit/issues/3877), and threads the spec
            // does not name keep their schedule.
            // This is the gate that makes an authored partial order reproduce a known
            // race deterministically (see detcore-model `happens_before`). It
            // requires sequentialized threads (enforced by the CLI) so the scheduler
            // owns ordering.
            //
            // A syscall-occurrence anchor ("the thread's Nth writev to fd 9") is
            // counted here, in this thread's own counters, once per syscall entry;
            // the thread checks in only when a call is some such anchor's nth
            // occurrence, naming the anchors it reached.
            let hb_checkpoint = if guest.config().happens_before.is_some() {
                let dettid = guest.thread_state().dettid;
                let mut counters =
                    std::mem::take(&mut guest.thread_state_mut().stats.hb_occurrences);
                let program = guest
                    .config()
                    .happens_before
                    .as_ref()
                    .expect("checked above");
                // A posthook anchor this entry reaches checks in when the call
                // completes, below, not here
                // (https://github.com/rrnewton/hermit/issues/3929).
                let mut reached = if program.has_syscall_occurrence_anchors() {
                    let (sysno, args) = call.into_parts();
                    program.count_syscall_occurrences(
                        &mut counters,
                        dettid,
                        sysno,
                        [args.arg0, args.arg1],
                        new_count,
                    )
                } else {
                    Vec::new()
                };
                let posthook: Vec<String> = reached
                    .extract_if(.., |name| {
                        program
                            .anchors
                            .get(name)
                            .is_some_and(|a| a.fires_at_posthook())
                    })
                    .collect();
                let checkpoint = if !reached.is_empty() {
                    Some(ResourceID::HappensBeforeSyscallCheckpoint {
                        count: new_count,
                        anchors: reached,
                    })
                } else if program.may_have_syscall_count_anchor_at(dettid, new_count) {
                    Some(ResourceID::HappensBeforeCheckpoint(new_count))
                } else {
                    None
                };
                guest.thread_state_mut().stats.hb_occurrences = counters;
                guest.thread_state_mut().stats.hb_pending_posthook = posthook;
                checkpoint
            } else {
                None
            };
            if let Some(checkpoint) = hb_checkpoint {
                let request = guest.thread_state().mk_request(checkpoint, Permission::R);
                resource_request(guest, request).await;
            }

            // A seccomp filter the guest installed judges the call first, as
            // Linux's `__seccomp_filter` does at syscall entry: a call it does
            // not allow is never handled (`guest_seccomp`). One atomic load
            // while no task of the run has a filter.
            let seccomp_check = {
                let state = guest.thread_state_mut();
                let dettid = state.dettid;
                state
                    .guest_seccomp
                    .entry_check(dettid, &mut state.guest_seccomp_cache)
            };
            if let Some(check) = seccomp_check {
                let (sysno, args) = call.into_parts();
                let args = [
                    args.arg0 as u64,
                    args.arg1 as u64,
                    args.arg2 as u64,
                    args.arg3 as u64,
                    args.arg4 as u64,
                    args.arg5 as u64,
                ];
                if let Some(res) =
                    Box::pin(self.guest_seccomp_entry(guest, sysno, sysno.id(), args, check)).await
                {
                    return Box::pin(self.finish_seccomp_skipped_call(
                        guest,
                        &call,
                        res,
                        new_count,
                        injected_at_entry,
                        boundary_token,
                    ))
                    .await;
                }
            }

            // For `hermit run --verify`: a name the guest itself rebinds is not a
            // host input change (see `detcore_model::host_input`). Reported before
            // the call runs, whatever its outcome, so that a change the kernel
            // commits is never missing from the record, even if the run ends
            // before this handler returns.
            if self.cfg.record_host_inputs {
                self.record_host_namespace_change(guest, &call).await;
                self.record_untraced_code_change(guest, &call).await;
            }

            // The file and descriptor checks below act only on a call that may
            // name a file or a descriptor; for any other (getpid, futex,
            // clock_gettime, ...) each answers its trivial value with no effect,
            // so they are skipped, futures and all. The test reads the syscall
            // number only (`may_name_file_or_descriptor`); no scheduler request,
            // logical-time update or turn moves.
            let may_name_files = crate::syscalls::may_name_file_or_descriptor(call.number());
            // The inodes whose last name this call removes, stat'ed before it runs
            // and retired once it succeeds, so that a host reusing one cannot hand
            // a new file the old file's number
            // (https://github.com/rrnewton/hermit/issues/3840). For a rename the
            // same lookups tell whether it can change any name (`entry_mtime`).
            let crate::syscalls::NameRemovals {
                retired: removed_inodes,
                rename_target,
            } = if may_name_files {
                self.last_names_removed_by(guest, &call).await
            } else {
                crate::syscalls::NameRemovals::default()
            };
            // The guest-made FIFOs whose name this call removes, forgotten once it
            // succeeds (https://github.com/rrnewton/hermit/issues/2203).
            let removed_guest_fifos = if may_name_files {
                self.guest_made_fifos_removed_by(guest, &call).await
            } else {
                Vec::new()
            };

            // Only an emulated RNG readv supplies authoritative imported geometry.
            // A generic pre-dispatch snapshot would become stale across pipe waits.
            let mut rng_readv_output = None;
            // A vectored call's memory as it began, if its handler keeps it
            // (`ThreadState::entry_import`): never an earlier call's.
            guest.thread_state_mut().entry_import = None;
            // Signal phase 1: a process that handles SIGALRM runs only the calls
            // its table places (`sigalrm_phase1`).
            let sigalrm_refusal = if guest.thread_state().sigalrm_handled {
                Box::pin(self.sigalrm_phase1_gate(guest, call)).await
            } else {
                None
            };
            // A `/proc` name outside the run's `--proc` level does not exist. A
            // procfs file Detcore renders answers, as Linux does, the calls that
            // would reach the placeholder standing in for it.
            // A rendered procfs descriptor that reached this table over
            // SCM_RIGHTS is adopted as the file it is before anything answers a
            // call through it.
            let adoption = if sigalrm_refusal.is_none() && may_name_files {
                self.adopt_received_placeholders(guest, &call).await
            } else {
                Ok(())
            };
            let rendered_procfs_answer = if let Err(error) = adoption {
                Some(Err(error))
            } else if sigalrm_refusal.is_none()
                && Self::looks_up_below_placeholders(&call)
                && let Some(refusal) =
                    Box::pin(self.refuse_lookup_below_placeholder(guest, &call)).await
            {
                // An exec or an `AF_UNIX` address below a `/proc` directory
                // Detcore serves on a placeholder (`descriptor_directory`).
                Some(refusal)
            } else if sigalrm_refusal.is_none() && !may_name_files {
                // The `/proc` device is still taken where the level check would
                // have taken it first.
                crate::syscalls::take_proc_device();
                None
            } else if sigalrm_refusal.is_none()
                && let Some(answer) = Box::pin(self.answer_placeholder_call(guest, &call)).await
            {
                Some(answer)
            } else if sigalrm_refusal.is_none() {
                match self
                    .refuse_procfs_name_outside_level(guest, &call)
                    .await
                    .transpose()
                {
                    Some(refusal) => {
                        syscall_histogram::mark_refused::<T, _>(guest);
                        Some(refusal)
                    }
                    // Another guest process's `cmdline`, descriptor link or
                    // `fdinfo`, where the backend's `/proc/<pid>` is not the
                    // guest's process: decided here, never by a host lookup
                    // (`other_process_procfs`).
                    None => match self.other_process_procfs_answer(guest, &call).await {
                        Some(answer) => Some(answer),
                        // A thread's `status` that no one renders here
                        // (`descriptor_directory`, package K slice K10).
                        None => match Box::pin(self.refuse_unrendered_thread_status(guest, &call))
                            .await
                        {
                            Some(refusal) => Some(refusal),
                            None => match self.answer_rendered_procfs_operation(guest, &call).await
                            {
                                Some(answer) => Some(answer),
                                None => {
                                    match self.answer_rendered_procfs_mapping(guest, &call).await {
                                        Some(answer) => Some(answer),
                                        None => self
                                            .answer_rendered_procfs_path_call(guest, &call)
                                            .await
                                            .transpose(),
                                    }
                                }
                            },
                        },
                    },
                }
            } else {
                None
            };
            // A guest overlay's work directory, where overlayfs names files from a
            // host-wide counter, is not read until Detcore presents its names
            // (`refuse_overlay_work_access`). The test reads the syscall number
            // only; the check sends one query, which moves no clock, and only for
            // a listing or a name that can be a temporary one.
            let overlay_work_refusal = if sigalrm_refusal.is_none()
                && rendered_procfs_answer.is_none()
                && crate::syscalls::guest_mounts::may_read_overlay_work(call.number())
            {
                Box::pin(self.refuse_overlay_work_access(guest, &call)).await
            } else {
                None
            };
            // This handler's future is as large as the largest future it awaits,
            // and every syscall moves the whole of it once, into the box the Tool
            // trait returns it in, whichever arm runs. `handle_openat`'s future is
            // the outlier (about 7.5 KiB, against about 6.2 KiB for the next,
            // `handle_write`), so the open family runs in its own box, allocated
            // only when one of those calls is made, which already does far more
            // work than one allocation. The hot read and write arms stay inline:
            // boxing them too would cost those calls an allocation each.
            // Box::pin(f).await polls `f` exactly as `f.await` does: no await
            // moves and no arm changes behaviour. `syscall_hot_path_tests` bounds
            // the result.
            let res = match classify_syscall(call.number()) {
                _ if sigalrm_refusal.is_some() => {
                    syscall_histogram::mark_refused::<T, _>(guest);
                    Err(sigalrm_refusal.expect("checked").into())
                }
                _ if overlay_work_refusal.is_some() => overlay_work_refusal.expect("checked"),
                _ if rendered_procfs_answer.is_some() => rendered_procfs_answer.expect("checked"),
                SyscallClassification::PassThrough if call.number() == Sysno::chroot => {
                    // The new root, identified from the old one before the
                    // call, so the mount model can resolve the task's later
                    // mount-family calls from it.
                    let (_, args) = call.into_parts();
                    let root = Box::pin(self.identify_chroot_root(guest, args.arg0)).await;
                    let result = self.passthrough(guest, call).await;
                    if result.is_ok() {
                        guest
                            .thread_state()
                            .changed_root
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        // Another process's view of this one's mount table
                        // follows its root (`Detcore::rendered_procfs_at`).
                        crate::tool_global::mark_changed_root(guest).await;
                        crate::tool_global::guest_mounts(
                            guest,
                            crate::guest_mounts::MountRpc::Chroot { root },
                        )
                        .await;
                    }
                    result
                }
                // Outbound TCP channels under a network trace mode; never with no
                // mode. In its own box, allocated only under a network trace
                // mode, since it carries the restart record into `poll` and its
                // wait on a recorded socket (`syscall_hot_path_tests` bounds this
                // handler's future).
                _ if self.network_trace_owns(guest, &call) => {
                    Box::pin(self.handle_network_trace_syscall(guest, call, restart_block)).await
                }
                // Rseq is not type-safe in the pinned Reverie revision. Dispatch by Sysno so a
                // future typed representation preserves this explicit policy.
                SyscallClassification::Determinized if call.number() == Sysno::rseq => {
                    if panic_on_unsupported_syscalls {
                        Err(Error::Errno(Errno::ENOSYS))
                    } else {
                        let (_, args) = call.into_parts();
                        // RSEQ_FLAG_UNREGISTER is the only known non-registering
                        // operation. Unknown flags are not disjointness evidence.
                        if args.arg2 != 1 {
                            crate::reserved_input::expose_local_overlap(
                                guest,
                                args.arg0 as u64,
                                args.arg1 as u64,
                                "rseq-reserved-reference",
                            )?;
                            crate::reserved_input::expose_local(
                                guest,
                                "native-rseq-reference-unverified",
                            )?;
                        }
                        self.passthrough(guest, call).await
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#663)
                // The pinned Reverie revision exposes process_madvise only as a raw call.
                SyscallClassification::Determinized if call.number() == Sysno::process_madvise => {
                    match call {
                        Syscall::Other(_, args) => {
                            Self::handle_process_madvise(args.arg0, args.arg4)
                        }
                        _ => unreachable!("process_madvise unexpectedly gained a typed variant"),
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-1175): The pinned Reverie revision exposes
                // pidfd_send_signal/pidfd_getfd only as raw calls, so dispatch on the
                // Sysno. See the handlers in syscalls/files.rs for the determinism
                // argument.
                SyscallClassification::Determinized
                    if call.number() == Sysno::pidfd_send_signal =>
                {
                    match call {
                        Syscall::Other(_, args) => {
                            let result = self
                                .handle_pidfd_send_signal(
                                    guest,
                                    call,
                                    args.arg0 as RawFd,
                                    args.arg1 as i32,
                                    args.arg3 as u32,
                                )
                                .await;
                            if args.arg1 as i32 == libc::SIGALRM && result.is_ok() {
                                self.note_guest_sigalrm(guest, GuestSigalrmTarget::Unclassified)
                                    .await;
                            }
                            result
                        }
                        _ => unreachable!("pidfd_send_signal unexpectedly gained a typed variant"),
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-1175): pidfd_getfd, likewise untyped.
                SyscallClassification::Determinized if call.number() == Sysno::pidfd_getfd => {
                    match call {
                        Syscall::Other(_, args) => {
                            self.handle_pidfd_getfd(
                                guest,
                                call,
                                args.arg0 as RawFd,
                                args.arg1 as RawFd,
                                args.arg2 as u32,
                            )
                            .await
                        }
                        _ => unreachable!("pidfd_getfd unexpectedly gained a typed variant"),
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#715): Deterministic ENOSYS for syscalls the pinned
                // x86_64 kernel leaves unimplemented (sys_ni_syscall). A fixed -ENOSYS is
                // deterministic by construction and identical to the modern kernel's own
                // return, so no guest-visible behavior changes versus the legacy
                // pass-through. These are untyped (Syscall::Other) in the pinned Reverie,
                // so dispatch on the Sysno before the typed match below.
                SyscallClassification::Determinized
                    if is_unimplemented_enosys_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-852): Review the futex2 fallback contract.
                // Detcore models legacy futex but not the newer vector/sized futex2
                // ABI. Match a kernel without futex2 so runtimes take their
                // established legacy-futex fallback without consulting the host.
                SyscallClassification::Determinized if is_futex2_enosys_syscall(call.number()) => {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-836): Host filesystem and mount
                // introspection are outside the deterministic model. Return the
                // portable feature-absence errno so callers use /proc fallbacks.
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-859): Extend this boundary to obsolete ustat
                // host-filesystem capacity counters.
                SyscallClassification::Determinized
                    if is_mount_introspection_enosys_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-848): Hide unmodeled shared keyrings and
                // request-key upcalls behind the portable CONFIG_KEYS-absent errno.
                // TODO-HUMAN-REVIEW(PR-916): Fail closed whenever the
                // panic-on-unsupported policy is active; ordinary runs select that
                // policy by default. The explicit compatibility opt-out keeps the
                // pre-848 host pass-through so the guest observes a real working
                // keyring, restoring the enabled rr `keyctl` compatibility test.
                // Under fail-closed execution the deterministic ENOSYS boundary is
                // preserved.
                SyscallClassification::Determinized if is_kernel_keyring_syscall(call.number()) => {
                    if panic_on_unsupported_syscalls {
                        Err(Error::Errno(Errno::ENOSYS))
                    } else {
                        self.passthrough(guest, call).await
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-855): Fail-closed runs cannot expose
                // unmodeled pipe-buffer ownership or vmsplice page pinning, but
                // preserve host pass-through under the explicit compatibility
                // opt-out, `hermit run --allow-unsupported-syscalls`. splice and tee
                // refuse with EINVAL, the errno Linux returns when a descriptor
                // pair cannot be spliced and the one callers fall back to
                // read/write on: GNU grep 3.12 drains a pipe into /dev/null with
                // splice and falls back on EINVAL, but on ENOSYS it reports a read
                // error and exits 2. vmsplice keeps ENOSYS.
                SyscallClassification::Determinized if is_zero_copy_pipe_syscall(call.number()) => {
                    if panic_on_unsupported_syscalls {
                        syscall_histogram::mark_refused::<T, _>(guest);
                        if call.number() == Sysno::vmsplice {
                            Err(Error::Errno(Errno::ENOSYS))
                        } else {
                            Err(Error::Errno(Errno::EINVAL))
                        }
                    } else if let Syscall::Splice(splice) = call
                        && (self.netlink_audit_fd(guest, splice.fd_in())
                            || self.netlink_audit_fd(guest, splice.fd_out()))
                    {
                        // A forwarded splice neither classifies audit writes
                        // nor sanitizes audit replies, so the compatibility
                        // opt-out must not carry one through an audit socket
                        // (crate::netlink_audit).
                        tracing::warn!(
                            "[dtid {}] splice: guest NETLINK_AUDIT splice refused by name; \
                             a forwarded splice bypasses audit classification and sanitization",
                            guest.thread_state().dettid
                        );
                        Err(Error::Errno(Errno::EPERM))
                    } else {
                        // A splice/tee FROM a procfs snapshot descriptor
                        // would copy live kernel bytes, bypassing the
                        // mediated read path — and, for a refused
                        // snapshot, serve the very bytes the refusal
                        // withholds. In this allow branch a refused
                        // snapshot fails by name with EIO, like its
                        // reads; under the fail-closed policy above
                        // splice/tee themselves refuse EINVAL and the
                        // named stop arrives at the fallback read. Any
                        // other procfs input refuses with EINVAL so
                        // callers fall back to read/write, exactly as
                        // under that policy. (Tee's input must be a pipe on Linux,
                        // so its check never fires for a real procfs
                        // descriptor; it is spelled the same way.)
                        let zero_copy_in = match call {
                            Syscall::Splice(splice) => Some(splice.fd_in()),
                            Syscall::Tee(tee) => Some(tee.fd_in()),
                            _ => None,
                        };
                        if let Some(fd_in) = zero_copy_in {
                            self.procfs_sanitize_refusal_gate(guest, fd_in).await?;
                            let in_is_procfs = guest.thread_state().with_detfd(fd_in, |detfd| {
                                detfd.record_sequence_unknown() || detfd.procfs_position().is_some()
                            })?;
                            if in_is_procfs {
                                return Err(Error::Errno(Errno::EINVAL));
                            }
                        }
                        let result = self.passthrough(guest, call).await;
                        // A forwarded splice from a socket may take a message
                        // whose descriptors Linux releases unseen, and one into a
                        // socket sends messages Detcore does not count.
                        if let Syscall::Splice(splice) = call {
                            let read = crate::syscalls::scm_rights::ReceiveWithoutControl {
                                peek: false,
                                request: crate::syscalls::scm_rights::Request::Spliced(
                                    splice.len(),
                                ),
                                returns_at_once_when_empty: true,
                                address_out: false,
                                takes: crate::syscalls::scm_rights::Takes::One,
                                // Forwarded in the caller's turn; its result
                                // depends on no guest memory either way.
                                in_turn: true,
                                noted_by_recordings: true,
                            };
                            self.note_receive_without_control(guest, splice.fd_in(), &result, read);
                            self.note_spliced_send(guest, splice.fd_out(), &result);
                        }
                        result
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-860): Host LSM attributes are outside
                // Detcore's model. Present a stable feature-absence boundary
                // instead of forwarding probes.
                SyscallClassification::Determinized
                    if is_host_security_identity_probe_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // Guest-controlled mounts (plan 2026-11-19-hermit-guest-mounts,
                // steps M1 and M4b): mount, umount2, pivot_root and an
                // unshare with CLONE_NEWNS go through the mount model, which
                // admits, refuses with Linux's errno, or refuses by name; the
                // new mount API answers ENOSYS. In its own box, allocated only
                // for these calls (`syscall_hot_path_tests` bounds this
                // handler's future).
                //
                // Only where the guest runs in hermit-cli's container
                // (`DetConfig::in_hermit_container`), whose user and mount
                // namespaces Hermit created and the model assumes (the guest
                // is root in its user namespace, and the launch namespace is
                // the container's). Without it (`--no-namespace`, a library
                // caller) the guest runs in its launcher's namespaces, where a
                // performed call would change the host's mount table: these
                // calls then keep the named refusal of the arms below.
                SyscallClassification::Determinized
                    if self.cfg.in_hermit_container
                        && (crate::syscalls::guest_mounts::is_guest_mount_call(call.number())
                            || (call.number() == Sysno::unshare
                                && call.into_parts().1.arg0 as u64
                                    & crate::syscalls::guest_mounts::CLONE_NEWNS
                                    != 0)) =>
                {
                    Box::pin(self.handle_guest_mount_call(guest, call)).await
                }
                // Namespace, mount, root-change and UTS-name operations Detcore
                // does not model yet are refused BY NAME (the call, its decoded
                // flags and path operands): the run stops under the default
                // fail-closed policy, and with --allow-unsupported-syscalls the
                // name is logged and the guest receives EPERM
                // (`syscalls::namespace_refusal`; docs/ARCHITECTURE.md
                // principle 6). Ahead of the privileged-admin and
                // mount-namespace arms below, which would answer a bare EPERM.
                // setns(2) through the nsfs files Detcore saw opened
                // (`syscalls::unshare_namespaces`, `Detcore::handle_setns`),
                // where the guest runs in hermit-cli's container, whose
                // namespaces the records start from. In its own box, as the
                // mount calls are.
                SyscallClassification::Determinized
                    if call.number() == Sysno::setns && self.cfg.in_hermit_container =>
                {
                    Box::pin(self.handle_setns(guest, call)).await
                }
                SyscallClassification::Determinized
                    if crate::syscalls::namespace_refusal::is_named_namespace_refusal(
                        call.number(),
                    ) =>
                {
                    self.refuse_namespace_operation(guest, call).await
                }
                // The new mount API answers ENOSYS, what a kernel without it
                // returns, so util-linux and crun fall back to mount(2), whose
                // refusal is named above (the 2026-11-19 guest-mounts design,
                // step M1).
                SyscallClassification::Determinized
                    if crate::syscalls::namespace_refusal::is_new_mount_api(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#722): Deterministic EPERM for privileged
                // system-administration syscalls (module load/unload, kexec, reboot,
                // swap, raw I/O ports, root-mount pivot, host/domain name, tty
                // hangup, disk quotas). The deterministic guest does not hold the
                // capabilities these require against the host kernel, so a fixed
                // -EPERM matches the unprivileged errno, never perturbs global host
                // state, and is identical across --verify and record/replay. These
                // are untyped (Syscall::Other) in the pinned Reverie, so dispatch on
                // the Sysno before the typed match below.
                SyscallClassification::Determinized
                    if is_privileged_admin_refused_syscall(call.number()) =>
                {
                    syscall_histogram::mark_refused::<T, _>(guest);
                    Err(Error::Errno(Errno::EPERM))
                }
                // The caller's UTS namespace's host and domain names: set by
                // the kernel, recorded by Detcore per namespace
                // (`syscalls::unshare_namespaces`). Untyped (Syscall::Other)
                // in the pinned Reverie.
                SyscallClassification::Determinized
                    if syscall_classification::is_detcore_kept_state_syscall(call.number()) =>
                {
                    self.handle_set_uts_name(guest, call).await
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-844): Enforce a deterministic boundary
                // around host-global process accounting and cross-process memory.
                SyscallClassification::Determinized
                    if is_process_isolation_refused_syscall(call.number()) =>
                {
                    syscall_histogram::mark_refused::<T, _>(guest);
                    Err(Error::Errno(Errno::EPERM))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-876): Guest performance events
                // expose host PMU availability, policy, and asynchronous counter
                // state that Detcore does not model. A fixed ENOSYS preserves the
                // portable feature-probe fallback without creating an untracked fd.
                SyscallClassification::Determinized
                    if is_perf_event_enosys_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-853): Refuse nested tracing, host-object
                // comparison at the deterministic boundary.
                SyscallClassification::Determinized
                    if is_privileged_observation_refused_syscall(call.number()) =>
                {
                    match call {
                        // AUTONOMOUS-BOT-IMPLEMENTED
                        // Errors and equality from the kernel, the order of
                        // two descriptions from Detcore's model
                        // (`syscalls::kcmp`).
                        Syscall::Kcmp(kcmp)
                            if kcmp.typ() == syscalls::kcmp::KCMP_FILE
                                && self.serves_kcmp_file() =>
                        {
                            self.handle_kcmp_file(guest, kcmp).await
                        }
                        _ => {
                            syscall_histogram::mark_refused::<T, _>(guest);
                            Err(Error::Errno(Errno::EPERM))
                        }
                    }
                }
                // Detcore presents a kernel built without NUMA
                // (https://github.com/rrnewton/hermit/issues/5269): every
                // memory-policy syscall is a `cond_syscall` stub there and
                // returns ENOSYS before its arguments are looked at. One gate
                // by Sysno, before the typed match, so the typed calls and
                // the untyped set_mempolicy_home_node all take it (in
                // Linux their compat entry points are the same stubs).
                SyscallClassification::Determinized if is_memory_policy_syscall(call.number()) => {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // `unshare` validates its flags before its refusal, as Linux's
                // `ksys_unshare` validates them before any permission check
                // (`check_unshare_flags`, kernel/fork.c:3116 in v7.1.3): a bit
                // no unshare flag uses is EINVAL, and a mask of nothing
                // succeeds, changing nothing (`unshare_answer`). Never
                // forwarded; one answer on every backend.
                SyscallClassification::Determinized if call.number() == Sysno::unshare => {
                    let (_, args) = call.into_parts();
                    let flags = args.arg0 as u64;
                    let result = match unshare_answer(flags) {
                        UnshareAnswer::NoOp => Ok(0),
                        UnshareAnswer::Invalid => Err(Error::Errno(Errno::EINVAL)),
                        // Outside hermit-cli's container
                        // (`DetConfig::in_hermit_container`: `--no-namespace`,
                        // a library caller) a mask that makes a namespace
                        // whose records assume that container (user, mount,
                        // time) is refused by name, as such a `clone` and
                        // `clone3` are: one decision,
                        // `unshare_namespaces::refused_outside_hermit_container`
                        // (seat A, round 2, G1). The PID, UTS, IPC, cgroup
                        // and network kinds are decided below, as in the
                        // container. A mask of the task-sharing flags alone
                        // makes no namespace and keeps its answer.
                        UnshareAnswer::Refused
                            if !self.cfg.in_hermit_container
                                && crate::syscalls::unshare_namespaces::refused_outside_hermit_container(
                                    flags
                                        & crate::syscalls::unshare_namespaces::NAMESPACE_MAKING_FLAGS,
                                ) != 0 =>
                        {
                            self.refuse_namespace_operation(guest, call).await
                        }
                        // TEMPORARY (nested-containers lane, d2): a mask
                        // without CLONE_NEWNS is decided, performed and
                        // committed by `syscalls::unshare_namespaces` until
                        // the mount model's arm routes every mask through
                        // `decide_other_namespaces` and
                        // `commit_other_namespaces`.
                        UnshareAnswer::Refused
                            if flags
                                & crate::syscalls::unshare_namespaces::MOUNT_NAMESPACE_FLAGS
                                == 0 =>
                        {
                            self.handle_unshare_without_mount(guest, call, flags).await
                        }
                        // Refused by name (`syscalls::namespace_refusal`).
                        UnshareAnswer::Refused => {
                            self.refuse_namespace_operation(guest, call).await
                        }
                    };
                    // A private descriptor table drops the caller's reference
                    // to the shared one, whose last reference releases the
                    // caller's record locks (`unshare_fd`, kernel/fork.c).
                    if result.is_ok() && flags & libc::CLONE_FILES as u64 != 0 {
                        self.note_record_lock_activity(guest).await;
                    }
                    result
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#724): Deterministic EPERM for privileged mount
                // and namespace administration syscalls (mount/umount2/mount_setattr/
                // move_mount/open_tree/fsopen/fsmount/fsconfig/fspick, unshare, setns,
                // open_by_handle_at, fanotify_init/fanotify_mark, settimeofday). A
                // deterministic container pins the guest's namespaces, mount
                // hierarchy, and virtual clock for the whole run, so these are
                // refused with a fixed -EPERM: the unprivileged errno for the
                // capability-gated operations and a deliberate deterministic refusal
                // otherwise. Never forwarded to the host; identical across --verify
                // and record/replay. Untyped (Syscall::Other) in the pinned Reverie,
                // so dispatch on the Sysno before the typed match below.
                SyscallClassification::Determinized
                    if is_mount_ns_admin_refused_syscall(call.number()) =>
                {
                    syscall_histogram::mark_refused::<T, _>(guest);
                    Err(Error::Errno(Errno::EPERM))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#731): Deterministic ENOSYS for the
                // asynchronous and message-passing I/O and IPC interfaces Detcore
                // does not model: Linux native AIO (io_setup/io_destroy/io_submit/
                // io_cancel/io_getevents/io_pgetevents); System V IPC and POSIX
                // message queues are served below (handle_msg*, handle_sem*,
                // handle_shm*, handle_mq_*). AIO completion is
                // kernel-driven and lives outside logical time; the message-queue
                // families operate on global, key/name-addressed kernel objects
                // shared with the whole host. A fixed -ENOSYS is the errno a kernel
                // built without AIO/CONFIG_POSIX_MQUEUE/CONFIG_SYSVIPC returns, is
                // never forwarded to the host, and is identical across --verify and
                // record/replay (mirrors the io_uring refusal). Untyped
                // (Syscall::Other) in the pinned Reverie, so dispatch on the Sysno
                // before the typed match below.
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-859): Include System V semaphore and shared-
                // memory objects in the existing CONFIG_SYSVIPC refusal boundary.
                SyscallClassification::Determinized
                    if is_unsupported_async_ipc_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-882): Legacy nonlinear page
                // remapping has host-dependent kernel support and VMA behavior that
                // Detcore does not model. Preserve the documented mmap fallback.
                SyscallClassification::Determinized
                    if is_remap_file_pages_enosys_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#787): BATCH 38. openat2 is untyped (Syscall::Other)
                // in the pinned Reverie revision. It is a superset of openat whose
                // callers must fall back to openat when it returns ENOSYS (kernels
                // before 5.6 lack openat2), so a fixed -ENOSYS routes them onto the
                // already-determinized openat path with no host dependency and behavior
                // identical across --verify and record/replay.
                SyscallClassification::Determinized if call.number() == Sysno::openat2 => {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // In a user namespace the guest made, the identity queries are
                // the kernel's answers there (`ThreadState::in_guest_user_namespace`),
                // so `setfsuid` and `setfsgid`, still no-ops, return the
                // kernel's current fs-id there, as their previous one: an
                // injected setfsuid(-1) or setfsgid(-1) reports it and changes
                // nothing (`__sys_setfsuid`: an id the namespace does not map
                // returns the old fs-id). Elsewhere the virtual root's 0, below.
                SyscallClassification::Determinized
                    if matches!(call.number(), Sysno::setfsuid | Sysno::setfsgid)
                        && guest.thread_state().in_guest_user_namespace =>
                {
                    // An id the namespace does not map commits nothing
                    // (`setter_ids`), so it leaves the parent-death signal.
                    match self.credential_setter_precheck(guest, &call).await {
                        Err(refusal) => Err(refusal),
                        Ok(setter_ids::SetterPrecheck::Fails(errno)) => Err(Error::Errno(errno)),
                        Ok(precheck) => {
                            if precheck == setter_ids::SetterPrecheck::Proceeds {
                                self.reset_parent_death_on_credential_change(guest, &call)
                                    .await;
                            }
                            let query = Syscall::from_raw(
                                call.number(),
                                reverie::syscalls::SyscallArgs::new(
                                    u32::MAX as usize,
                                    0,
                                    0,
                                    0,
                                    0,
                                    0,
                                ),
                            );
                            guest.inject(query).await.map_err(Error::from)
                        }
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#787): BATCH 38. The credential-setting family
                // (setuid/setgid and their re-/res-/fs- variants, and setgroups) is
                // untyped (Syscall::Other) in the pinned Reverie. Detcore presents a
                // fixed virtual-root identity (getuid/geteuid/getgid/getegid are
                // virtualized to 0) and never tracks a credential change, so these
                // succeed as deterministic no-ops returning 0 -- the value a real root
                // process gets for a permitted credential change (and the previous
                // fs-id, virtual 0, for setfsuid/setfsgid). That lets privilege-
                // dropping programs proceed instead of fail-closing and is identical
                // across --verify and record/replay. A setter that moves an
                // effective or filesystem id also clears the caller's
                // parent-death signal, as Linux's `commit_creds` does
                // (`Detcore::reset_parent_death_on_credential_change`).
                // TODO-HUMAN-REVIEW(nested-containers-setid): before that,
                // Linux's id checks reach the guest (`setter_ids`): EINVAL for
                // an id the caller's user namespace does not map (Hermit's
                // container maps only 0), and setfsuid and setfsgid of one
                // commit nothing. The virtual root passes every permission
                // check, setgroups' included, which Hermit's container denies.
                SyscallClassification::Determinized
                    if is_credential_identity_noop_syscall(call.number()) =>
                {
                    match self.credential_setter_precheck(guest, &call).await {
                        Ok(setter_ids::SetterPrecheck::Proceeds) => {
                            self.reset_parent_death_on_credential_change(guest, &call)
                                .await;
                            Ok(0)
                        }
                        Ok(setter_ids::SetterPrecheck::CommitsNothing) => Ok(0),
                        Ok(setter_ids::SetterPrecheck::Fails(errno)) => Err(Error::Errno(errno)),
                        Err(refusal) => Err(refusal),
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#1851): The file-ownership mutation family
                // (chown/fchown/fchownat/lchown) completes the fixed virtual-root
                // identity that the credential query (#1549) and credential set
                // (#787) families already implement. A real root process's chown
                // succeeds for any uid, so 0 is the value the virtual identity must
                // observe; forwarding instead returned the errno of whatever host
                // identity the backend happened to run under (EPERM with no user
                // namespace, EINVAL for an unmapped uid inside a one-uid map, and
                // backend-dependent for in-process backends).
                //
                // The emulation covers the IDENTITY half only. Root privilege
                // waives the ownership permission check; it does not waive pathname,
                // descriptor, or flag errors, so handle_ownership_change
                // translates the target arguments into a side-effect-free metadata
                // lookup and returns 0 only if that validation succeeds. ENOENT,
                // EBADF, EFAULT, ENOTDIR and the fchownat flag EINVAL therefore
                // still reach the guest; the host-identity-dependent EPERM/EINVAL
                // cannot be produced at all. The kernel applies the rest of a
                // chown (set-id clearing, ctime) through the same call with
                // (-1, -1), so host ownership is never modified.
                //
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(nested-containers-M8): the identity itself is
                // no longer dropped. With virtual metadata, the ids the call names
                // go to Detcore's ownership table (crate::file_owner), keyed by the
                // changed file's deterministic inode number, and a later stat or
                // statx shows them; each change is a DETLOG record. See
                // is_ownership_change_noop_syscall (its name predates the table and
                // is kept for the generated syscall pages) and
                // handle_ownership_change for the full boundary, and
                // hermit-cli/tests/chown_virtual_root_identity.rs for the
                // brackets (the virtual-root cases, and the table's case).
                SyscallClassification::Determinized
                    if is_ownership_change_noop_syscall(call.number()) =>
                {
                    self.handle_ownership_change(guest, call).await
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#827): Deterministic ENOSYS for the Landlock
                // unprivileged-sandbox syscalls (landlock_create_ruleset,
                // landlock_add_rule, landlock_restrict_self). Landlock availability
                // and ABI version depend on the host kernel build
                // (CONFIG_SECURITY_LANDLOCK) and runtime LSM stacking, so forwarding
                // them (the legacy pass-through) is host-dependent and, because a
                // ruleset restricts the whole thread tree, a global-state isolation
                // hole. A fixed -ENOSYS is the errno a kernel built without Landlock
                // returns, so the guest sees a consistent "sandbox unavailable"
                // answer regardless of host; never forwarded to the host and
                // bitwise-identical across --verify and record/replay. Untyped
                // (Syscall::Other) in the pinned Reverie, so dispatch on the Sysno
                // before the typed match below.
                SyscallClassification::Determinized
                    if is_landlock_sandbox_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-847): Refuse unmodeled host-kernel probes
                // with a fixed ENOSYS so guest behavior does not depend on BPF/LSM
                // configuration or mutable page-cache state.
                SyscallClassification::Determinized
                    if is_host_kernel_probe_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-838): Review close_range descriptor-table
                // synchronization. The pinned Reverie exposes close_range as a raw
                // call, so dispatch by Sysno before the typed match.
                SyscallClassification::Determinized if call.number() == Sysno::close_range => {
                    self.note_record_lock_activity(guest).await;
                    self.handle_close_range(guest, call).await
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-839): Optional modern memory APIs vary with
                // host kernel configuration, CET support, and pidfd lifecycle.
                // Present the portable feature-absence result instead.
                SyscallClassification::Determinized
                    if is_optional_memory_feature_syscall(call.number()) =>
                {
                    Err(Error::Errno(Errno::ENOSYS))
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(#773): epoll_pwait2 is untyped (Syscall::Other)
                // in the pinned Reverie revision. It is epoll_pwait with a
                // `struct timespec *` timeout; recent glibc routes epoll_wait/
                // epoll_pwait through it. Handled identically to epoll_pwait
                // (scheduler yield + record/replay forwarding).
                SyscallClassification::Determinized if call.number() == Sysno::epoll_pwait2 => {
                    self.handle_epoll_pwait2(guest, call).await
                }
                SyscallClassification::Determinized => match call {
                    Syscall::Getpid(_) | Syscall::Gettid(_) => {
                        // Keep the inner Tool's syscall observation/injection and
                        // all errors, then project a successful own ID from shared
                        // state. Do not return early past the normal posthooks.
                        self.passthrough(guest, call)
                            .await
                            .map(|result| self.project_own_getter_result(guest, call, result))
                    }
                    Syscall::Write(w) => {
                        let send = self.send_without_control(
                            guest,
                            w.fd(),
                            |guest| self.completes_in_turn(guest, w),
                            false,
                            false,
                        );
                        let result = self.handle_write(guest, w).await;
                        self.note_send_without_control(guest, send, &result);
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#547)
                    // The vectored handlers keep the call's entry import
                    // across their retries, so they are boxed like the open
                    // family (`hot_path_futures_stay_small`).
                    Syscall::Writev(w) => {
                        let send = self.send_without_control(
                            guest,
                            w.fd(),
                            |guest| self.completes_in_turn(guest, w),
                            false,
                            false,
                        );
                        let result = Box::pin(self.handle_writev(guest, w)).await;
                        self.note_send_without_control(guest, send, &result);
                        result
                    }
                    Syscall::Openat(o) => Box::pin(self.handle_openat(guest, o)).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Open(o) => Box::pin(self.handle_openat(guest, o.into())).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Creat(o) => Box::pin(self.handle_openat(guest, o.into())).await,
                    Syscall::Close(s) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_close(guest, s).await
                    }
                    Syscall::Read(s) if self.sock_diag_reply_fd(guest, s.fd()) => {
                        self.handle_sock_diag_read(guest, s).await
                    }
                    Syscall::Read(s) => {
                        let in_turn = self.receives_in_turn(guest, s.fd(), s);
                        let result = self.handle_read(guest, s).await;
                        let read = crate::syscalls::scm_rights::ReceiveWithoutControl {
                            peek: false,
                            request: crate::syscalls::scm_rights::Request::Bytes(
                                s.buf().map_or(0, |buf| buf.as_raw()),
                                s.len(),
                            ),
                            returns_at_once_when_empty: true,
                            address_out: false,
                            takes: crate::syscalls::scm_rights::Takes::Counted,
                            in_turn,
                            noted_by_recordings: true,
                        };
                        self.note_receive_without_control(guest, s.fd(), &result, read);
                        result
                    }
                    Syscall::Pread64(s) => self.handle_pread64(guest, s).await,
                    Syscall::Lseek(s) => self.handle_lseek(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-838): Review regular-file sendfile mediation.
                    Syscall::Sendfile(s) => self.handle_sendfile(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(nested-containers-copy-file-range): the
                    // kernel's copy in the caller's turn, the destination ordered
                    // as a write (`handle_copy_file_range`); before, a fixed ENOSYS.
                    Syscall::CopyFileRange(s) => self.handle_copy_file_range(guest, s).await,
                    // TODO-HUMAN-REVIEW(#794): vectored scatter/gather I/O, mirroring
                    // read/pread64/pwrite64/writev.
                    Syscall::Readv(s) if self.sock_diag_reply_fd(guest, s.fd()) => {
                        self.handle_sock_diag_readv(guest, s).await
                    }
                    Syscall::Readv(s) => {
                        let in_turn = self.receives_in_turn(guest, s.fd(), s);
                        let result = self
                            .handle_readv_with_output(guest, s, &mut rng_readv_output)
                            .await;
                        let read = crate::syscalls::scm_rights::ReceiveWithoutControl {
                            peek: false,
                            request: crate::syscalls::scm_rights::Request::Iovecs(
                                s.iov().map_or(0, |iov| iov.as_raw()),
                                s.len(),
                            ),
                            returns_at_once_when_empty: true,
                            address_out: false,
                            takes: crate::syscalls::scm_rights::Takes::Counted,
                            in_turn,
                            noted_by_recordings: true,
                        };
                        self.note_receive_without_control(guest, s.fd(), &result, read);
                        result
                    }
                    Syscall::Preadv(s) => {
                        self.handle_preadv_with_output(guest, s, &mut rng_readv_output)
                            .await
                    }
                    Syscall::Preadv2(s) => {
                        let current = crate::syscalls::vectored_offset(s.pos_l(), s.pos_h()) == -1;
                        let in_turn = current && self.receives_in_turn(guest, s.fd(), s);
                        let result = self
                            .handle_preadv2_with_output(guest, s, &mut rng_readv_output)
                            .await;
                        // At the current offset it reads a socket as `readv` does.
                        if current {
                            let read = crate::syscalls::scm_rights::ReceiveWithoutControl {
                                peek: false,
                                request: crate::syscalls::scm_rights::Request::Iovecs(
                                    s.iov().map_or(0, |iov| iov.as_raw()),
                                    s.iov_len() as usize,
                                ),
                                returns_at_once_when_empty: true,
                                address_out: false,
                                takes: crate::syscalls::scm_rights::Takes::Counted,
                                in_turn,
                                // Recordings made before saw `preadv2` take
                                // nothing from a socket's queue.
                                noted_by_recordings: false,
                            };
                            self.note_receive_without_control(guest, s.fd(), &result, read);
                        }
                        result
                    }
                    Syscall::Pwritev(s) => Box::pin(self.handle_pwritev(guest, s)).await,
                    Syscall::Pwritev2(s) => {
                        // At the current offset it writes a socket as `writev`
                        // does.
                        let send =
                            (crate::syscalls::vectored_offset(s.pos_l(), s.pos_h()) == -1)
                                .then(|| {
                                    self.send_without_control(
                                        guest,
                                        s.fd(),
                                        |guest| {
                                            matches!(
                                        crate::syscalls::helpers::ioaction_based_on_fd(
                                            guest,
                                            s.fd()
                                        ),
                                        Ok(crate::syscalls::helpers::IOAction::NonblockizeRetry
                                            | crate::syscalls::helpers::IOAction::PassThru)
                                    )
                                        },
                                        false,
                                        false,
                                    )
                                })
                                .flatten();
                        let result = Box::pin(self.handle_pwritev2(guest, s)).await;
                        self.note_send_without_control(guest, send, &result);
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#683)
                    Syscall::Pwrite64(s) => self.handle_pwrite64(guest, s).await,
                    // This syscall is advisory; fixed success preserves its API contract.
                    Syscall::Fadvise64(_) => Ok(0),
                    Syscall::Mmap(s) => self.handle_mmap(guest, s).await,
                    Syscall::Madvise(s) => self.handle_madvise(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#775)
                    Syscall::Mincore(s) => self.handle_mincore(guest, s).await,
                    Syscall::Munmap(s) => self.handle_munmap(guest, s).await,
                    Syscall::Mremap(s) => self.handle_mremap(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Stat(s) => self.handle_stat_family(guest, s.into()).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Lstat(s) => self.handle_stat_family(guest, s.into()).await,
                    Syscall::Fstat(s) => self.handle_stat_family(guest, s.into()).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Newfstatat(s) => self.handle_stat_family(guest, s.into()).await,
                    #[cfg(target_arch = "aarch64")]
                    Syscall::Fstatat(s) => self.handle_stat_family(guest, s.into()).await,
                    Syscall::Statx(s) => self.handle_statx(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#877)
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Readlink(s) => self.handle_readlink(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    Syscall::Readlinkat(s) => self.handle_readlinkat(guest, s).await,
                    Syscall::Fcntl(s) => {
                        let result = self.handle_fcntl(guest, s).await;
                        // A record lock or unlock that succeeded can change the
                        // caller's record locks (`record_lock_waits`).
                        if result.is_ok()
                            && matches!(
                                s.cmd(),
                                reverie::syscalls::FcntlCmd::F_SETLK(_)
                                    | reverie::syscalls::FcntlCmd::F_SETLK64(_)
                                    | reverie::syscalls::FcntlCmd::F_SETLKW(_)
                                    | reverie::syscalls::FcntlCmd::F_SETLKW64(_)
                            )
                        {
                            self.note_record_lock_activity(guest).await;
                        }
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-912)
                    Syscall::Ioctl(s)
                        if syscalls::socket_timestamp_ioctl::is_socket_timestamp_ioctl(s) =>
                    {
                        self.handle_socket_timestamp_ioctl(guest, s).await
                    }
                    Syscall::Ioctl(s) => self.handle_ioctl(guest, s).await,
                    Syscall::Futex(s) => self.handle_futex(guest, s).await,

                    Syscall::Clone(s) => self.handle_clone_family(guest, s.into()).await,
                    Syscall::Clone3(s) => self.handle_clone_family(guest, s.into()).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Fork(s) => self.handle_clone_family(guest, s.into()).await,

                    // Forward vfork as vfork (rather than rewriting to fork) so the
                    // kernel enforces the CLONE_VFORK parent-blocking contract while the
                    // child registers itself and runs to exec/exit.
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Vfork(s) => self.handle_clone_family(guest, s.into()).await,
                    Syscall::Wait4(s) => self.handle_wait4(guest, s).await,
                    Syscall::Waitid(s) => self.handle_waitid(guest, s).await,

                    Syscall::Setpgid(s) => self.handle_setpgid(guest, s).await,
                    Syscall::Setsid(s) => self.handle_setsid(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Getpgrp(_) => self.handle_group_or_session_getter(guest, call).await,
                    Syscall::Getpgid(_) | Syscall::Getsid(_) => {
                        self.handle_group_or_session_getter(guest, call).await
                    }
                    // Without virtual time the guest reads the host clock. Each of these
                    // must have a record/replay handler: a recording captures the value
                    // the guest observed, and replay returns it without reading the host.
                    Syscall::Gettimeofday(s) => {
                        if virtualize_time {
                            self.handle_gettimeofday(guest, s).await
                        } else {
                            self.passthrough(guest, call).await
                        }
                    }
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Time(s) => {
                        if virtualize_time {
                            self.handle_time(guest, s).await
                        } else {
                            self.passthrough(guest, call).await
                        }
                    }
                    Syscall::ClockGettime(s) => {
                        if virtualize_time {
                            self.handle_clock_gettime(guest, s).await
                        } else {
                            self.passthrough(guest, call).await
                        }
                    }
                    Syscall::ClockGetres(s) => {
                        if virtualize_time {
                            self.handle_clock_getres(guest, s).await
                        } else {
                            self.passthrough(guest, call).await
                        }
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::ClockSettime(_) => Err(Error::Errno(Errno::EPERM)),
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-892)
                    Syscall::Getitimer(s) => self.handle_getitimer(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Setitimer(s) => self.handle_setitimer(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-857): Virtual NTP query and fixed mutation refusal.
                    Syscall::Adjtimex(s) => {
                        if virtualize_time {
                            self.handle_adjtimex(guest, s).await
                        } else {
                            self.handle_unsupported_syscall(
                                guest,
                                call,
                                dettid,
                                panic_on_unsupported_syscalls,
                            )
                            .await
                        }
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-857): Clock-id form of virtual NTP query.
                    Syscall::ClockAdjtime(s) => {
                        if virtualize_time {
                            self.handle_clock_adjtime(guest, s).await
                        } else {
                            self.handle_unsupported_syscall(
                                guest,
                                call,
                                dettid,
                                panic_on_unsupported_syscalls,
                            )
                            .await
                        }
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-857): Empty virtual kernel ring buffer.
                    Syscall::Syslog(s) => self.handle_syslog(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::ArchPrctl(s) => self.handle_arch_prctl(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    Syscall::Seccomp(s) => self.handle_seccomp(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Prctl(s) => self.handle_prctl(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Getpriority(s) => self.handle_getpriority(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Setpriority(s) => self.handle_setpriority(guest, s).await,
                    Syscall::Uname(s) => self.handle_uname(guest, s).await,
                    Syscall::ExitGroup(s) => {
                        self.note_record_lock_activity(guest).await;
                        self.reconcile_mounts_at_exit(guest).await?;
                        self.handle_exit_group(guest, s).await
                    }
                    Syscall::Exit(s) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_exit(guest, s).await
                    }

                    Syscall::Dup(w) => self.handle_dup(guest, w).await.map_err(Into::into),
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Dup2(w) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_dup2(guest, w).await
                    }
                    Syscall::Dup3(w) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_dup3(guest, w).await
                    }
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Pipe(w) => self.handle_pipe2(guest, w.into()).await,
                    Syscall::Pipe2(w) => self.handle_pipe2(guest, w).await,
                    Syscall::Getrandom(s) => self.handle_getrandom(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Utime(s) => self.handle_utime(guest, s).await.map_err(Into::into),
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Utimes(s) => self.handle_utimes(guest, s).await.map_err(Into::into),
                    // NB: lutimes is a libc function not a syscall
                    Syscall::Utimensat(s) => {
                        self.handle_utimensat(guest, s).await.map_err(Into::into)
                    }
                    // NB: futimes/futimens are libc functions not a syscall,
                    // futimesat is obsolete, return -ENOSYS for simplicity.
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Futimesat(_s) => Err(Error::Errno(Errno::ENOSYS)),
                    // io_uring completion and memory-sharing semantics are not deterministic.
                    Syscall::IoUringSetup(_)
                    | Syscall::IoUringEnter(_)
                    | Syscall::IoUringRegister(_) => Err(Error::Errno(Errno::ENOSYS)),
                    Syscall::Socket(s) => self.handle_socket(guest, s).await,
                    Syscall::Socketpair(s) => self.handle_socketpair(guest, s).await,
                    Syscall::Connect(s) => self.handle_connect(guest, s).await,
                    Syscall::Bind(s) => self.handle_bind(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Setsockopt(s) => {
                        let result = self.handle_setsockopt(guest, s).await;
                        // Credentials passing names the socket at its next send.
                        if result.is_ok()
                            && s.level() == libc::SOL_SOCKET
                            && matches!(s.optname(), libc::SO_PASSCRED | libc::SO_PASSPIDFD)
                        {
                            self.note_unix_socket_reachable(guest, s.fd());
                        }
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Listen(s) => self.handle_listen(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Getsockname(s) => self.handle_getsockname(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Getpeername(s) => self.handle_getpeername(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Getsockopt(s) => self.handle_getsockopt(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#818): shutdown is the lone remaining
                    // socket-family syscall; half-closes a tracked socket and
                    // forwards via record_or_replay (KVM ratchet round 12).
                    Syscall::Shutdown(s) => self.handle_shutdown(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Eventfd(s) => self.handle_eventfd2(guest, s.into()).await,
                    Syscall::Eventfd2(s) => self.handle_eventfd2(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Signalfd(s) => self.handle_signalfd4(guest, s.into()).await,
                    Syscall::Signalfd4(s) => self.handle_signalfd4(guest, s).await,
                    Syscall::TimerfdCreate(s) => self.handle_timerfd_create(guest, s).await,
                    Syscall::TimerfdSettime(s) => self.handle_timerfd_settime(guest, s).await,
                    Syscall::TimerfdGettime(s) => self.handle_timerfd_gettime(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::InotifyInit(s) => {
                        self.handle_inotify_init1(guest, InotifyInit1::from(s))
                            .await
                    }
                    Syscall::InotifyInit1(s) => self.handle_inotify_init1(guest, s).await,
                    Syscall::InotifyAddWatch(s) => self.handle_inotify_add_watch(guest, s).await,
                    Syscall::InotifyRmWatch(s) => self.handle_inotify_rm_watch(guest, s).await,
                    Syscall::MemfdCreate(s) => self.handle_memfd_create(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-862): Record/replay and register pidfds.
                    Syscall::PidfdOpen(s) => self.handle_pidfd_open(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-899): Host object handles and mount IDs
                    // are outside Detcore's filesystem identity model.
                    Syscall::NameToHandleAt(_) => Err(Error::Errno(Errno::EOPNOTSUPP)),
                    Syscall::Userfaultfd(s) => self.handle_userfaultfd(guest, s).await,
                    Syscall::Accept(s) => self.handle_accept4(guest, s.into()).await,
                    Syscall::Accept4(s) => self.handle_accept4(guest, s).await,

                    Syscall::Nanosleep(s) => self.handle_nanosleep_family(guest, s.into()).await,
                    Syscall::ClockNanosleep(s) => {
                        self.handle_nanosleep_family(guest, s.into()).await
                    }
                    Syscall::SchedYield(s) => self.handle_sched_yield(guest, s).await,

                    // NB: getdents is not recommended, (g)libc should call getdents64 only
                    // see: sysdeps/unix/sysv/linux/getdents.c.
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Getdents(s) => self.handle_getdents(guest, s).await,
                    Syscall::Getdents64(s) => self.handle_getdents64(guest, s).await,

                    #[cfg(target_arch = "x86_64")]
                    Syscall::Poll(s) => self.handle_poll(guest, s, restart_block).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#686): Review scratch fd sets and scheduler polling.
                    Syscall::Pselect6(s) => self.handle_pselect6(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#800): select is the timeval sibling of pselect6.
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Select(s) => self.handle_select(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    Syscall::Ppoll(s) => self.handle_ppoll(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::EpollCreate(s) => {
                        self.handle_epoll_create1(guest, EpollCreate1::from(s))
                            .await
                    }
                    Syscall::EpollCreate1(s) => self.handle_epoll_create1(guest, s).await,
                    Syscall::EpollCtl(s) => self.handle_epoll_ctl(guest, s).await,
                    Syscall::EpollPwait(s) => self.handle_epoll_pwait(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::EpollWait(s) => self.handle_epoll_wait(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::EpollWaitOld(s) => panic!(
                        "Not handling deprecated syscall: {}",
                        s.display(&guest.memory())
                    ),
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#549)
                    // The obsolete x86_64 entry point is absent from modern Linux kernels.
                    #[cfg(target_arch = "x86_64")]
                    Syscall::EpollCtlOld(_) => Err(Error::Errno(Errno::ENOSYS)),

                    Syscall::SchedGetaffinity(s) => self.handle_sched_getaffinity(guest, s).await,
                    Syscall::SchedSetaffinity(s) => self.handle_sched_setaffinity(guest, s).await,

                    // ===== BATCH 3: Linux CPU-scheduling policy. Detcore
                    // replaces the Linux scheduler with its own, so these are
                    // inoperative and are virtualized to fixed,
                    // host-independent results (see the determinism argument
                    // in syscall_classification.rs). Setters are no-ops;
                    // getters emulate the default SCHED_OTHER answer. The
                    // NUMA memory-policy calls of this batch never reach
                    // here: the `is_memory_policy_syscall` gate above refuses
                    // them with ENOSYS, as a kernel without NUMA does.
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#720)
                    Syscall::SchedSetscheduler(_) => Ok(0),
                    Syscall::SchedSetparam(_) => Ok(0),
                    // Report the fixed default policy SCHED_OTHER (0).
                    Syscall::SchedGetscheduler(_) => Ok(0),
                    Syscall::SchedGetparam(s) => self.handle_sched_getparam(guest, s).await,
                    Syscall::SchedRrGetInterval(s) => {
                        self.handle_sched_rr_get_interval(guest, s).await
                    }

                    // ===== BATCH 51: fail-closed utility syscalls, re-enabling chrt,
                    // ionice, and flock under --strict. Detcore replaces the Linux
                    // scheduler, exposes a single virtual CPU, and serializes guest
                    // threads, so a thread's Linux scheduling attributes (sched_getattr)
                    // and I/O priority (ioprio_set) are inert: those two have no
                    // deterministic effect and are emulated to fixed, host-independent
                    // results (see syscall_classification.rs).
                    //
                    // flock is NOT in that inert group and is not emulated. This comment
                    // used to claim it "is never contended inside the serialized
                    // container"; that was measured false -- two open file descriptions
                    // in ONE process both held the same LOCK_EX under the old no-op,
                    // where native Linux excluded the second -- and the no-op was
                    // removed. Serializing THREADS does not make a whole-file lock
                    // uncontended, because flock conflicts are between OPEN FILE
                    // DESCRIPTIONS. flock is now forwarded to the kernel, like fcntl's
                    // POSIX record locks; handle_flock carries the determinism argument
                    // and the one case Detcore refuses (a contended BLOCKING request,
                    // which it cannot park a thread on deterministically).
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#791)
                    Syscall::SchedGetattr(s) => self.handle_sched_getattr(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-841): Review virtual sched_setattr no-op policy.
                    Syscall::SchedSetattr(s) => self.handle_sched_setattr(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#791)
                    Syscall::IoprioSet(s) => self.handle_ioprio_set(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-881): Review virtual ioprio_get defaults.
                    Syscall::IoprioGet(s) => self.handle_ioprio_get(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#2373)
                    Syscall::Flock(s) => self.handle_flock(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // System V message queues, served by the kernel in the
                    // container's own IPC namespace and determinized by
                    // Detcore (`syscalls::sysv_ipc`).
                    Syscall::Msgget(s) => self.handle_msgget(guest, s).await,
                    Syscall::Msgsnd(s) => self.handle_msgsnd(guest, s).await,
                    Syscall::Msgrcv(s) => self.handle_msgrcv(guest, s).await,
                    Syscall::Msgctl(s) => self.handle_msgctl(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // System V semaphores, likewise.
                    Syscall::Semget(s) => self.handle_semget(guest, s).await,
                    Syscall::Semop(s) => self.handle_semop(guest, s).await,
                    Syscall::Semtimedop(s) => self.handle_semtimedop(guest, s).await,
                    Syscall::Semctl(s) => self.handle_semctl(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // System V shared memory, likewise.
                    Syscall::Shmget(s) => self.handle_shmget(guest, s).await,
                    Syscall::Shmat(s) => self.handle_shmat(guest, s).await,
                    Syscall::Shmdt(s) => self.handle_shmdt(guest, s).await,
                    Syscall::Shmctl(s) => self.handle_shmctl(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // POSIX message queues, likewise (`syscalls::sysv_ipc`).
                    Syscall::MqOpen(s) => self.handle_mq_open(guest, s).await,
                    Syscall::MqUnlink(s) => self.handle_mq_unlink(guest, s).await,
                    Syscall::MqTimedsend(s) => self.handle_mq_timedsend(guest, s).await,
                    Syscall::MqTimedreceive(s) => self.handle_mq_timedreceive(guest, s).await,
                    Syscall::MqNotify(s) => self.handle_mq_notify(guest, s).await,
                    Syscall::MqGetsetattr(s) => self.handle_mq_getsetattr(guest, s).await,

                    // TODO-HUMAN-REVIEW(PR-1064): recvfrom/read/readv/recvmmsg reach
                    // a NETLINK_SOCK_DIAG dump exactly as recvmsg does. Until they
                    // were routed through the same sanitizer, four of the five
                    // usable receive syscalls returned raw host socket inode
                    // numbers, which made the determinization optional from the
                    // guest's point of view: `socket.recv()` alone was enough to
                    // skip it. Non-socket-diag descriptors take the same path as
                    // before; the predicate is checked inside.
                    Syscall::Recvfrom(s) if self.sock_diag_reply_fd(guest, s.fd()) => {
                        self.handle_sock_diag_recvfrom(guest, s).await
                    }
                    Syscall::Recvfrom(s) => {
                        let in_turn = self.receives_in_turn(guest, s.fd(), s);
                        let result = self.handle_socket_receive(guest, s, s.fd(), true).await;
                        let read = crate::syscalls::scm_rights::ReceiveWithoutControl {
                            peek: s.flags() & libc::MSG_PEEK != 0,
                            request: crate::syscalls::scm_rights::Request::Bytes(
                                s.buf().map_or(0, |buf| buf.as_raw()),
                                s.len(),
                            ),
                            returns_at_once_when_empty: false,
                            address_out: s.addr().is_some(),
                            takes: crate::syscalls::scm_rights::Takes::Counted,
                            in_turn,
                            noted_by_recordings: true,
                        };
                        self.note_receive_without_control(guest, s.fd(), &result, read);
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(PR-901)
                    Syscall::Recvmsg(s) => Box::pin(self.handle_recvmsg(guest, s)).await,
                    Syscall::Sendto(s) => {
                        let send = self.send_without_control(
                            guest,
                            s.fd(),
                            |guest| self.completes_in_turn(guest, s),
                            s.addr().is_some() && s.addr_len() != 0,
                            s.flags() & libc::MSG_OOB as u32 != 0,
                        );
                        let result = if self.audit_send_outside_turn(guest, s.fd(), s) {
                            Self::audit_send_refused(
                                guest,
                                Sysno::sendto,
                                "guest NETLINK_AUDIT send would execute outside the \
                                 caller's turn, where its bytes cannot be classified \
                                 before delivery"
                                    .to_owned(),
                            )
                        } else {
                            let datagram =
                                [vec![(s.buf().map_or(0, |buf| buf.as_raw()), s.size())]];
                            match self.audit_write_refusal(guest, s.fd(), Sysno::sendto, &datagram)
                            {
                                Some(refusal) => refusal,
                                None => match self
                                    .link_creation_refusal(guest, s.fd(), Sysno::sendto, &datagram)
                                    .await
                                {
                                    Some(refusal) => refusal,
                                    None => self.handle_sendrecv(guest, s).await,
                                },
                            }
                        };
                        self.note_send_without_control(guest, send, &result);
                        result
                    }
                    Syscall::Sendmsg(s) => Box::pin(self.handle_sendmsg(guest, s)).await,
                    Syscall::Sendmmsg(s) => Box::pin(self.handle_sendmmsg(guest, s)).await,

                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#788): recvmmsg is the multi-message form of
                    // recvmsg and shares its NonblockableSyscall impl. The fd is made
                    // temporarily nonblocking, the kernel fills the mmsghdr array
                    // atomically, and the Detcore scheduler owns any blocking.
                    // `handle_recvmmsg` checks the timeout argument the way Linux
                    // does (EINVAL for one it cannot use) before any of that.
                    // TODO-HUMAN-REVIEW(PR-901): Review batched ancillary timestamp rewriting.
                    Syscall::Recvmmsg(s) if self.sock_diag_reply_fd(guest, s.fd()) => {
                        self.handle_sock_diag_recvmmsg(guest, s).await
                    }
                    Syscall::Recvmmsg(s) => Box::pin(self.handle_recvmmsg(guest, s)).await,
                    Syscall::RtSigtimedwait(s) => self.handle_rt_sigtimedwait(guest, s).await,
                    Syscall::RtSigsuspend(s) => self.handle_rt_sigsuspend(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::RtSigpending(s) => self.handle_rt_sigpending(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Kill(s) => {
                        let result = self.handle_kill(guest, s).await;
                        let result = self
                            .report_backend_signal_refusal(guest, Sysno::kill, result)
                            .await;
                        if s.sig() == libc::SIGALRM && result.is_ok() {
                            let target = if guest.thread_state().nested_pid_namespace {
                                Some(GuestSigalrmTarget::Unclassified)
                            } else {
                                match s.pid() {
                                    pid if pid > 0 => {
                                        Some(GuestSigalrmTarget::Process(DetPid::from_raw(pid)))
                                    }
                                    0 => Some(GuestSigalrmTarget::Group(None)),
                                    -1 => Some(GuestSigalrmTarget::All),
                                    libc::pid_t::MIN => None,
                                    pid => Some(GuestSigalrmTarget::Group(Some(DetPid::from_raw(
                                        -pid,
                                    )))),
                                }
                            };
                            if let Some(target) = target {
                                self.note_guest_sigalrm(guest, target).await;
                            }
                        }
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Tgkill(s) => {
                        let result = self.handle_tgkill(guest, s).await;
                        self.report_backend_signal_refusal(guest, Sysno::tgkill, result)
                            .await
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#812)
                    Syscall::Tkill(s) => {
                        let result = self.handle_tkill(guest, s).await;
                        self.report_backend_signal_refusal(guest, Sysno::tkill, result)
                            .await
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#812)
                    Syscall::RtSigqueueinfo(s) => {
                        let result = self.handle_rt_sigqueueinfo(guest, s).await;
                        let result = self
                            .report_backend_signal_refusal(guest, Sysno::rt_sigqueueinfo, result)
                            .await;
                        if s.sig() == libc::SIGALRM && result.is_ok() {
                            let target = if guest.thread_state().nested_pid_namespace {
                                GuestSigalrmTarget::Unclassified
                            } else {
                                GuestSigalrmTarget::Process(DetPid::from_raw(s.tgid()))
                            };
                            self.note_guest_sigalrm(guest, target).await;
                        }
                        result
                    }
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#812)
                    Syscall::RtTgsigqueueinfo(s) => {
                        let result = self.handle_rt_tgsigqueueinfo(guest, s).await;
                        self.report_backend_signal_refusal(guest, Sysno::rt_tgsigqueueinfo, result)
                            .await
                    }

                    Syscall::Execve(s) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_execveat(guest, s.into()).await
                    }
                    Syscall::Execveat(s) => {
                        self.note_record_lock_activity(guest).await;
                        self.handle_execveat(guest, s).await
                    }

                    Syscall::Getcpu(s) => self.handle_getcpu(guest, s).await,

                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#1549): Credential-query
                    // family emulated to the fixed virtual-root identity (0). See
                    // syscall_classification.rs for the determinism rationale.
                    // getuid/geteuid/getgid/getegid return the constant directly;
                    // getresuid/getresgid write the constant to each provided result
                    // pointer. Never forwarded to the host, so the answer no longer
                    // depends on whether the backend runs the guest in a
                    // CLONE_NEWUSER namespace.
                    // In a user namespace a guest made, the kernel's answer in
                    // that namespace, whose maps only the guest writes
                    // (`ThreadState::in_guest_user_namespace`).
                    Syscall::Getuid(_)
                    | Syscall::Geteuid(_)
                    | Syscall::Getgid(_)
                    | Syscall::Getegid(_)
                        if guest.thread_state().in_guest_user_namespace =>
                    {
                        self.passthrough(guest, call).await
                    }
                    Syscall::Getuid(_)
                    | Syscall::Geteuid(_)
                    | Syscall::Getgid(_)
                    | Syscall::Getegid(_) => Ok(0),
                    Syscall::Getresuid(s) => self.handle_getresuid(guest, s).await,
                    Syscall::Getresgid(s) => self.handle_getresgid(guest, s).await,
                    Syscall::RtSigprocmask(s) => self.handle_rt_sigprocmask(guest, s).await,
                    Syscall::RtSigaction(s) => {
                        let result = self.handle_rt_sigaction(guest, s).await;
                        // Rule 5, decided from the installed disposition: an
                        // old-action fault after the install still installed it
                        // (https://github.com/rrnewton/hermit/issues/4139).
                        if s.signum() == libc::SIGALRM
                            && s.action().is_some()
                            && guest.config().sequentialize_threads
                        {
                            crate::tool_global::note_sigalrm_event(
                                guest,
                                crate::tool_global::GlobalRequest::NoteSigalrmDisposition,
                            )
                            .await;
                        }
                        result
                    }
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Alarm(s) => self.handle_alarm(guest, s).await,
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Pause(s) => self.handle_pause(guest, s).await,

                    Syscall::Getrusage(s) => self.handle_getrusage(guest, s).await,
                    Syscall::Sysinfo(s) => self.handle_sysinfo(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    Syscall::Times(s) => self.handle_times(guest, s).await,
                    Syscall::Prlimit64(s) => self.handle_prlimit64(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Getrlimit(s) => self.handle_getrlimit(guest, s).await,
                    // AUTONOMOUS-BOT-IMPLEMENTED
                    // TODO-HUMAN-REVIEW(#663)
                    Syscall::Setrlimit(s) => self.handle_setrlimit(guest, s).await,

                    // POSIX per-process timers use the virtual clock and scheduler
                    // for deterministic arming and supported signal delivery.
                    Syscall::TimerCreate(s) => self.handle_timer_create(guest, s).await,
                    Syscall::TimerSettime(s) => self.handle_timer_settime(guest, s).await,
                    Syscall::TimerGettime(s) => self.handle_timer_gettime(guest, s).await,
                    Syscall::TimerGetoverrun(s) => self.handle_timer_getoverrun(guest, s).await,
                    Syscall::TimerDelete(s) => self.handle_timer_delete(guest, s).await,

                    // Serialized threads share a total memory order, so process-wide
                    // memory barriers are trivially satisfied and can be no-ops.
                    Syscall::Membarrier(s) => self.handle_membarrier(guest, s).await,

                    // Filesystem statistics: passthrough is record/replay-aware so the
                    // (otherwise host-dependent) result is captured and reproduced.
                    // statfs/fstatfs run the real syscall, then canonicalize the
                    // host-varying fields (free blocks/inodes, fsid) so the result is
                    // deterministic under --verify (a bare passthrough diverged, e.g.
                    // for tar).
                    Syscall::Statfs(s) => self.handle_statfs(guest, s).await,
                    Syscall::Fstatfs(s) => self.handle_fstatfs(guest, s).await,

                    unexpected => {
                        self.handle_unsupported_syscall(
                            guest,
                            unexpected,
                            dettid,
                            panic_on_unsupported_syscalls,
                        )
                        .await
                    }
                },
                // Where the run declares a launcher, the kernel's program break
                // is the launcher's: Detcore answers brk from its model of the
                // guest's (`Detcore::handle_brk`).
                SyscallClassification::PassThrough
                    if call.number() == Sysno::brk && self.declares_launcher() =>
                {
                    self.handle_brk(guest, call).await
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-2985): Review scheduler tracking of set_tid_address.
                // Linux and the backend own the pass-through call. Detcore also
                // mirrors its successful registration into the scheduler because
                // the scheduler supplies the logical CHILD_CLEARTID wake.
                SyscallClassification::PassThrough if call.number() == Sysno::set_tid_address => {
                    match call {
                        Syscall::SetTidAddress(s) => self.handle_set_tid_address(guest, s).await,
                        _ => unreachable!("set_tid_address unexpectedly lost its typed variant"),
                    }
                }
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-2223): Review observing
                // the robust-list registration without changing its pass-through
                // classification. This is still a pass-through — Linux owns the
                // registration and supplies its result — but Detcore remembers the
                // head address so thread exit can replay `exit_robust_list()`
                // against its own futex waiter pool.
                SyscallClassification::PassThrough if call.number() == Sysno::set_robust_list => {
                    match call {
                        Syscall::SetRobustList(s) => self.handle_set_robust_list(guest, s).await,
                        _ => self.passthrough(guest, call).await,
                    }
                }
                // faccessat2 and fchmodat2 are untyped in the pinned Reverie revision; the
                // reviewed classification table routes them, and every other reviewed
                // PassThrough syscall, through the blanket arm below.
                // AUTONOMOUS-BOT-IMPLEMENTED
                // TODO-HUMAN-REVIEW(PR-644): Keep dispatch aligned with the reviewed classification.
                // A pass-through whose restored mask may deliver a pending real-time
                // timer expiration (https://github.com/rrnewton/hermit/issues/4089).
                SyscallClassification::PassThrough if call.number() == Sysno::rt_sigreturn => {
                    crate::syscalls::signal_shadow::record_rt_sigreturn(guest).await;
                    self.observe_sigreturn_mask(guest).await;
                    self.passthrough(guest, call).await
                }
                // The protection-key calls, boxed: their state is not carried by
                // every other call's future (`syscall_hot_path_tests`).
                SyscallClassification::PassThrough
                    if matches!(
                        call.number(),
                        Sysno::pkey_alloc | Sysno::pkey_mprotect | Sysno::pkey_free
                    ) =>
                {
                    Box::pin(self.handle_protection_key_call(guest, call)).await
                }
                // The memory-lock calls, boxed for the same reason.
                SyscallClassification::PassThrough
                    if matches!(
                        call.number(),
                        Sysno::mlock | Sysno::mlock2 | Sysno::mlockall
                    ) =>
                {
                    Box::pin(self.handle_memory_lock_call(guest, call)).await
                }
                SyscallClassification::PassThrough => self.passthrough(guest, call).await,
                // The kernel's restart of a wait Detcore emulates, or ran in the
                // kernel as the guest made it, resumes it; any other
                // `restart_syscall` keeps the unsupported-syscall policy below.
                // AUTONOMOUS-BOT-IMPLEMENTED
                SyscallClassification::Unsupported if call.number() == Sysno::restart_syscall => {
                    self.handle_restart_syscall(
                        guest,
                        call,
                        restart_block,
                        dettid,
                        panic_on_unsupported_syscalls,
                    )
                    .await
                }
                SyscallClassification::Unsupported => {
                    self.handle_unsupported_syscall(
                        guest,
                        call,
                        dettid,
                        panic_on_unsupported_syscalls,
                    )
                    .await
                }
            };
            // A Tool error/cancellation deliberately retains an unresolved import.
            // The restart checkpoint (A5 step 3c.1c, design D40, placed by IR-2):
            // under the in-guest delivery gate, a wait a signal ended gets the
            // result the guest sees here, before anything below observes `res`.
            // With the gate off it changes nothing.
            let (res, interrupted) = self.wait_end_checkpoint(guest, &call, res).await;
            // The same position for a due guest-handled SIGALRM (dh-ru056
            // slice 2): a restart code it interrupts becomes `-EINTR` here.
            let res = self.sigalrm_restart_checkpoint(guest, &call, res).await;

            // A call Detcore injected that the backend left to the Tool
            // (`UnsupportedOperation::ToolDecided`), such as the getpgrp a clone3
            // race passes through (https://github.com/rrnewton/hermit/issues/4531),
            // ends the run as an internal failure before its ENOSYS can reach the
            // guest, when it is the event's last injection. The check reads only
            // the handler's latest refusal, and only if no consumer took it
            // first; it is not a general guard (see
            // `fail_on_tool_decided_injection`).
            //
            // A call the backend refused because it cannot keep it below a
            // root the task changed with chroot
            // (`UnsupportedOperation::ChangedRoot`), or because its path
            // reaches a procfs instance other than the run's own
            // (`UnsupportedOperation::Procfs`), is refused by name through the
            // unsupported-operation policy, never handed to the guest as
            // Linux's answer ([`claims_backend_refusal`]). The rule is keyed
            // on the refusal, not on a backend.
            let refusal = guest.take_unsupported_refusal();
            let procfs_refusal = refusal
                .as_ref()
                .is_some_and(|refusal| refusal.operation == reverie::UnsupportedOperation::Procfs);
            let through_bind = procfs_refusal && self.call_reaches_procfs_bind(guest, &call);
            let renders_procfs = !procfs_refusal || self.renders_procfs(guest);
            let res = match refusal {
                Some(refusal)
                    if claims_backend_refusal(
                        &refusal,
                        &res,
                        procfs_inode::run_procfs_device(),
                        through_bind,
                        renders_procfs,
                    ) =>
                {
                    if renders_procfs {
                        self.refuse_backend_declined_call(guest, call.number(), refusal)
                            .await
                    } else {
                        self.refuse_unrendered_procfs_lookup(guest, call.number(), refusal)
                            .await
                    }
                }
                refusal => {
                    crate::syscalls::helpers::judge_backend_refusal::<T, _>(
                        guest,
                        refusal,
                        call.number(),
                    );
                    res
                }
            };
            syscall_histogram::finish::<T, _>(guest, call.number(), &res, injected_at_entry);

            // A copy may already have changed guest memory before reporting a
            // terminal backend error. Do not perform even the syscall-result
            // display's memory reads, or later observers/posthooks/timer effects.
            // Random-device reads have completed their release RPC before returning;
            // getrandom acquired no file resource. Physical cleanup belongs to the
            // backend failure owner, not to this observer fence.
            if res.as_ref().is_err_and(crate::random::is_copy_failure) {
                return res;
            }

            // A lookup that looped under an autofs mount the container holds
            // unbindable: explain it once on Hermit's stderr
            // (`Detcore::note_autofs_eloop`). Boxed: it reads guest memory
            // across an await, kept out of every syscall's future
            // (`hot_path_futures_stay_small`).
            if matches!(res, Err(Error::Errno(Errno::ELOOP)))
                && self.cfg.notice_autofs_eloop
                && !self.cfg.autofs_roots.is_empty()
            {
                Box::pin(self.note_autofs_eloop(guest, &call)).await;
            }

            // A `write`, `writev` or `sendto` through a datagram socket whose
            // connected peer has gone purged the socket's receive queue
            // (`Detcore::note_send_refused`; `sendmsg` and `sendmmsg` note it
            // themselves).
            if crate::syscalls::scm_rights::found_its_peer_gone(&res) {
                self.note_send_refused(guest, &call);
            }
            // What the call made Linux release from `SCM_RIGHTS` queues (the
            // close of a receiving socket's last descriptor, a receive, a purge)
            // is released now, in the call's turn, before any observer, posthook
            // or turn hand-off (`Detcore::settle_released_rights`).
            if guest.thread_state().holds_released_rights() {
                Box::pin(self.settle_released_rights(guest)).await;
            }

            if res.is_ok() && !removed_inodes.is_empty() {
                self.retire_removed_inodes(guest, removed_inodes).await;
            }
            // A call that created, removed or renamed a name moves its
            // directory's virtual mtime, and gives a new object its creation
            // time, in this turn (`entry_mtime`; an open does so in
            // `handle_openat`). Not boxed here: it returns at once where the
            // model is off, and boxes its own lookups where it is on, so that
            // no other call's future carries them
            // (`hot_path_futures_stay_small`).
            if matches!(res, Ok(ret) if ret >= 0) && crate::syscalls::changes_entries(call.number())
            {
                self.touch_entries_changed_by(guest, &call, rename_target)
                    .await;
            }
            if res.is_ok() {
                for fifo in removed_guest_fifos {
                    crate::fifo_peer::forget_guest_made(fifo);
                }
                self.note_guest_made_fifo(guest, &call).await;
            }
            // A read or write that moved bytes through a pipe or FIFO readies the
            // threads polling its other direction (`--pipe-wake-latency`).
            if let Ok(moved) = res
                && moved > 0
                && let Some((fd, wants)) = crate::pipe_wake::progress_of(&call)
            {
                self.note_fd_readied(guest, fd, wants).await;
            }
            if crate::fifo_peer::any_orphaned_page() {
                // Boxed: a rare cleanup, kept out of every syscall's future
                // (`hot_path_futures_stay_small`).
                Box::pin(Self::unmap_orphaned_staging_pages(guest)).await;
            }

            // With asynchronous exit completion, a descriptor that would make this
            // guest serve another guest's exit ends the run before anything
            // observes the result (crate::exit_dependencies), as a binder
            // descriptor does under --strict
            // (`Detcore::refuse_strict_binder_descriptors`).
            // It reads a received message's descriptors from the call's header,
            // so it reads it as the kernel's view holds it (`EntryImport`).
            // Boxed: it keeps the view across an await, which would otherwise
            // grow every syscall's future (`hot_path_futures_stay_small`).
            if let Ok(ret) = res
                && let Err(error) =
                    Box::pin(self.refuse_arrived_descriptors_in_view(guest, &call, ret)).await
            {
                return Box::pin(self.complete_after_posthook(
                    guest,
                    &call,
                    new_count,
                    Err(error),
                    interrupted,
                ))
                .await;
            }
            // A new executable file mapping's exclusive pairs (store-exclusive
            // retry loops). Boxed, so this rare path does not grow every
            // syscall's future.
            #[cfg(target_arch = "aarch64")]
            if let Ok(ret) = res
                && let Some(range) = store_exclusive::range_to_scan(guest, &call, ret)
            {
                Box::pin(store_exclusive::report_new_mapping(guest, range)).await;
            }

            // The guest resumes with this result in its return register (A5 step
            // 3.2). An error that is not an errno names no register value.
            let finished = match &res {
                Ok(value) => Some(*value),
                Err(Error::Errno(errno)) => Some(-(errno.into_raw() as i64)),
                Err(_) => None,
            };
            if let Some(result) = finished {
                guest.thread_state_mut().delivery_interruption =
                    Some(reverie::Interruption::Return {
                        syscall: call.number() as i64,
                        result,
                    });
            }
            detlog!(
                event = crate::detlog::DetLogEvent::SyscallResult {
                    finished_syscall_number: new_count,
                };
                "[syscall][detcore, dtid {}] finish syscall #{}: {} = {:?}",
                dettid,
                new_count,
                display_syscall_finished(&call, &guest.memory(), &res),
                res
            );

            // Same guest-logical-control point that already anchors the stack/heap hashes: the
            // syscall is complete and its result written back, so the guest logically has control.
            // Reading registers is itself backend work, so keep the disabled path inert.  In
            // particular, a run that does not request register evidence must not be perturbed by
            // collecting data that will immediately be discarded.
            if self.cfg.detlog_regs {
                let control_point_regs = guest.regs().await;
                let regs_seq = guest.thread_state().stats.syscall_count;
                self.detlog_registers(guest, &control_point_regs, regs_seq);
            }

            // brk is PassThrough, so nothing else records where the guest's heap is.
            // Both brk(NULL) and brk(addr) return the break in effect afterwards.
            if let Syscall::Brk(_) = &call
                && let Ok(brk) = res
                && brk > 0
            {
                guest
                    .thread_state()
                    .memory_metadata
                    .lock()
                    .expect("memory metadata mutex poisoned")
                    .observe_brk(brk as u64);
            }

            if let Err(error) = self.detlog_memory_maps(guest) {
                return Box::pin(self.complete_after_posthook(
                    guest,
                    &call,
                    new_count,
                    Err(error),
                    interrupted,
                ))
                .await;
            }
            // Same control point again, for the bytes this syscall moved through a guest buffer.
            // Unlike the two mapping hashes above, the extent comes from the syscall's OWN
            // arguments, so it does not matter whether the buffer lives on the stack, in the brk
            // heap, in BSS or in an anonymous mmap -- the last two of which neither mapping hash
            // can see. Only successful calls moved anything.
            // Incoming readv/recvmsg observation uses complete geometry captured
            // for the successful attempt, when available, but hashes the actual
            // returned guest bytes without reinstating metadata over the payload.
            // Outbound observation retains its entry-metadata overlay: the call
            // may have sent those reinstated bytes. Exit-dependency readers keep
            // their separate existing overlay contract.
            if let Ok(ret) = &res
                && self.cfg.detlog_io_buffers
            {
                // Boxed: the entry view it holds would otherwise grow every
                // syscall's future (`hot_path_futures_stay_small`).
                if let Some(done) = Box::pin(self.detlog_io_buffers_in_entry_view(
                    guest,
                    &call,
                    *ret,
                    dettid,
                    rng_readv_output.as_deref(),
                    new_count,
                    interrupted,
                ))
                .await
                {
                    return done;
                }
            }

            if sequentialize_threads && self.cfg.observes_schedevents() {
                let access =
                    self.access_trace_exit(guest, &call, finished, rng_readv_output.as_deref());
                trace_schedevent_with_access(
                    guest,
                    with_guest_time(
                        guest,
                        SchedEvent::syscall(dettid, call.number(), SyscallPhase::Posthook),
                    ),
                    true,
                    access,
                )
                .await;
            }

            // Posthook happens-before anchors this call reached fire now that its
            // result is decided and before the guest resumes
            // (https://github.com/rrnewton/hermit/issues/3929).
            self.publish_posthook_checkpoint(guest, new_count, &res, interrupted)
                .await;

            // The syscall is finished; a turn the post-hook takes (a timeslice
            // end) is the thread's own and advances global time as usual.
            guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
            self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
                .await;

            // Signal phase 1, step I4: a due SIGALRM entry is delivered here.
            let res = self.complete_syscall(guest, &call, res).await;
            // The last step, after every await of this handler: a call a signal
            // woke settles its errno from what the backend's return to user mode
            // delivers, with no scheduling point between this read and that
            // return on KVM (`settle_woken_wait_at_return`); a refusal ends the
            // run instead.
            match crate::syscalls::helpers::settle_woken_wait_at_return(guest, call.number(), res) {
                crate::syscalls::helpers::Settlement::Return(res) => res,
                // Boxed: a rare, terminal path, kept out of every syscall's
                // future (`hot_path_futures_stay_small`).
                crate::syscalls::helpers::Settlement::Refuse(refusal) => {
                    Box::pin(Self::refuse_at_woken_return(guest, &refusal)).await
                }
            }
        })
        .await;
        // Every return in the body above has finished decoder/copyout and its
        // existing posthook. No later physical call may use this operation.
        if let Some(operation) = &input_operation {
            operation.close();
            if result.is_ok() || matches!(&result, Err(Error::Errno(_))) {
                operation.readmitted()?;
            }
        }
        // Tool failure/cancellation retains unresolved access and history.
        result
    }

    /// A guest syscall whose number the pinned table cannot name, trapped
    /// under `UnknownSyscallPolicy::TrapToTool` (see `subscriptions`).
    ///
    /// The call never executes in the kernel: the host may implement the
    /// number (it is newer than the table, or the guest invented it), and
    /// either way its result would be host state no replay reproduces.
    /// Instead it is accounted exactly like a named deterministic-`ENOSYS`
    /// call — counted, charged the fallback syscall cost, DETLOGged at
    /// entry and finish, and finished in the histogram as `Refused` — and
    /// then answered:
    ///
    /// - ordinarily, the fixed `ENOSYS` a kernel without the number
    ///   returns, so feature probes take their portable fallback;
    /// - under `--strict` (`Config::strict_unknown_syscalls`), a policy
    ///   refusal naming the number ends the run, with no passthrough and
    ///   no guest-visible errno.
    ///
    /// What a named syscall gets that this one does not, and why. Every
    /// item below is fused to a `Sysno`/`Syscall` this call cannot have,
    /// and none of them can change this call's own result, which is fixed
    /// before any argument is looked at:
    ///
    /// - the slice-boundary observer record (`Callback::Syscall(Sysno)`):
    ///   the pre/post handler hooks still run (with no boundary entry), so
    ///   scheduler check-in, slice accounting and turn hand-off are the
    ///   same as any event's; only the observer's per-syscall record,
    ///   which needs the `Sysno`, is absent;
    /// - `SchedEvent` syscall traces and the dispatch observer: tracing
    ///   only, keyed by `Sysno`;
    /// - happens-before anchors: an occurrence anchor names a `Sysno`, so
    ///   it cannot name this call; a syscall-*count* anchor landing
    ///   exactly on this call's count does not fire here (the count still
    ///   advances, so later anchors keep their numbers);
    /// - `complete_syscall`'s due-`SIGALRM` delivery and the signal-phase
    ///   gates: a `SIGALRM` due at this boundary is delivered at the next
    ///   event instead of this one, on backends that virtualize guest
    ///   `SIGALRM`; it is deferred, never dropped, and this call's result
    ///   cannot be a wait it interrupts;
    /// - the file/descriptor, reserved-input, host-input and FIFO checks:
    ///   they decode a typed call's arguments, and this call names no file
    ///   or descriptor in Detcore's model because it never runs;
    /// - DETLOG register/memory/IO-buffer snapshots: no bytes move and no
    ///   mapping changes, so there is nothing new for them to hash.
    async fn handle_unknown_syscall<G: Guest<Self>>(
        &self,
        guest: &mut G,
        raw: reverie::syscalls::RawSyscall,
    ) -> Result<i64, Error> {
        // The slice ends a lone thread ran past came first, as at a named
        // syscall's entry.
        self.catch_up_lone_slice_ends(guest).await;
        let nr = detcore_model::syscall_histogram::raw_syscall_number_key(raw.nr);
        let name = crate::syscall_classification::unknown_syscall_name(nr);
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::KernelRun {
            syscall: i64::from(nr),
        });
        let boundary_token = self
            .pre_handler_hook_observed(guest, false, CheckIn::Event, None)
            .await;

        let dettid = guest.thread_state().dettid;
        if guest.thread_state().guest_past_first_execve() {
            detlog!(
                event = crate::detlog::DetLogEvent::Syscall;
                "[syscall][detcore, dtid {}] inbound syscall: {}({:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}) = ?",
                dettid,
                name,
                raw.args.arg0 as u64,
                raw.args.arg1 as u64,
                raw.args.arg2 as u64,
                raw.args.arg3 as u64,
                raw.args.arg4 as u64,
                raw.args.arg5 as u64
            );
        }
        let in_backend_runtime_bootstrap = guest.is_backend_runtime_bootstrap();
        let new_count = {
            let thread_state = guest.thread_state_mut();
            thread_state.stats.count_syscall_raw(nr);
            let charged = thread_state.charge_syscall_time_raw(in_backend_runtime_bootstrap);
            if charged {
                thread_state
                    .thread_logical_time
                    .add_syscall_with_cost(syscall_time::cost_ns_raw());
            }
            thread_state.in_uncharged_bootstrap_syscall = !charged;
            thread_state.account_process_cpu_time();
            thread_state.stats.syscall_count
        };
        let injected_at_entry = guest.injected_syscalls();

        // A seccomp filter the guest installed judges the call first, as
        // Linux's does before any kernel could find the number unknown
        // (`guest_seccomp`): what it does not allow takes its verdict, with
        // no refusal of the number.
        let seccomp_check = {
            let state = guest.thread_state_mut();
            let dettid = state.dettid;
            state
                .guest_seccomp
                .entry_check(dettid, &mut state.guest_seccomp_cache)
        };
        if let Some(check) = seccomp_check {
            let args = [
                raw.args.arg0 as u64,
                raw.args.arg1 as u64,
                raw.args.arg2 as u64,
                raw.args.arg3 as u64,
                raw.args.arg4 as u64,
                raw.args.arg5 as u64,
            ];
            if let Some(res) = Box::pin(self.guest_seccomp_entry(
                guest,
                Sysno::seccomp,
                raw.nr as i32,
                args,
                check,
            ))
            .await
            {
                syscall_histogram::finish_raw::<T, _>(guest, nr, &res, injected_at_entry);
                if let Some(result) = match &res {
                    Ok(value) => Some(*value),
                    Err(Error::Errno(errno)) => Some(-i64::from(errno.into_raw())),
                    Err(_) => None,
                } {
                    guest.thread_state_mut().delivery_interruption =
                        Some(reverie::Interruption::Return {
                            syscall: i64::from(nr),
                            result,
                        });
                }
                detlog!(
                    event = crate::detlog::DetLogEvent::SyscallResult {
                        finished_syscall_number: new_count,
                    };
                    "[syscall][detcore, dtid {}] finish syscall #{}: {} = {:?}",
                    dettid,
                    new_count,
                    name,
                    res
                );
                guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
                self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
                    .await;
                return res;
            }
        }

        if self.cfg.strict_unknown_syscalls {
            // First-class accounting before the run ends: the DETLOG finish
            // record is the durable evidence, as the histogram itself does
            // not survive the shutdown.
            let res: Result<i64, Error> = Err(Error::Errno(Errno::ENOSYS));
            syscall_histogram::mark_refused::<T, _>(guest);
            syscall_histogram::finish_raw::<T, _>(guest, nr, &res, injected_at_entry);
            detlog!(
                event = crate::detlog::DetLogEvent::SyscallResult {
                    finished_syscall_number: new_count,
                };
                "[syscall][detcore, dtid {}] finish syscall #{}: {} = {:?}",
                dettid,
                new_count,
                name,
                res
            );
            guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
            // No post-handler hook: the shutdown below ends the process, as
            // in `handle_unsupported_syscall`'s fail-closed path, whose
            // posthook likewise never runs.
            let reason = format!(
                "unknown syscall {nr} ({name}): the number is not in the pinned syscall \
                 table, so Detcore cannot service it deterministically; refused under \
                 --strict"
            );
            crate::syscalls::helpers::report_refusal_reason(true, &reason);
            crate::tool_global::report_policy_refusal(guest, reason).await;
            unrecoverable_shutdown(guest, detcore_model::HERMIT_POLICY_REFUSAL_EXIT).await;
        }

        let res: Result<i64, Error> = Err(Error::Errno(Errno::ENOSYS));
        syscall_histogram::finish_raw::<T, _>(guest, nr, &res, injected_at_entry);
        guest.thread_state_mut().delivery_interruption = Some(reverie::Interruption::Return {
            syscall: i64::from(nr),
            result: -i64::from(Errno::ENOSYS.into_raw()),
        });
        detlog!(
            event = crate::detlog::DetLogEvent::SyscallResult {
                finished_syscall_number: new_count,
            };
            "[syscall][detcore, dtid {}] finish syscall #{}: {} = {:?}",
            dettid,
            new_count,
            name,
            res
        );
        guest.thread_state_mut().in_uncharged_bootstrap_syscall = false;
        self.post_handler_hook_observed(guest, CheckIn::Event, boundary_token)
            .await;
        res
    }

    async fn on_exit_thread<G: GlobalRPC<Self::GlobalState>>(
        &self,
        tid: Tid,
        global_state: &G,
        mut thread_state: Self::ThreadState,
        exit_status: ExitStatus,
    ) -> Result<(), Error> {
        let dettid = thread_state.dettid;
        // A backend that runs a thread's exit past `mm_release` before it
        // calls this (`BackendCapabilities::runs_exit_robust_list`) reports
        // it complete: the kernel's writes for the thread (its robust list's
        // futex words, its `clear_child_tid` word) are done, so an off-turn
        // binder call waiting on them may go (`LiveTasks::unreported`). First,
        // before anything else this hook does.
        if self.cfg.backend.runs_exit_robust_list {
            thread_state
                .live_tasks
                .lock()
                .expect("live tasks mutex poisoned")
                .exit_reported(dettid);
        }
        thread_state.delivery_counters.log(dettid);
        // Its kept /proc status file reads only ESRCH from now on.
        crate::syscalls::forget_thread_status(Pid::from_raw(tid.as_raw()));
        // Cancellation can consume the backend's transferred state before the
        // successful-exec callback has rebound its logical identity.
        let current = DetTid::from_raw(tid.as_raw());
        let transferred_exec = current != dettid;
        debug!(
            "[detcore, dtid {}] thread exit hook, deregistering from scheduler.",
            dettid
        );
        // Close the final in-progress timeslice so this thread contributes its
        // last (partial) slice to the run report, even if it never exhausted a
        // full slice.
        let now = thread_state.thread_logical_time.as_nanos();
        thread_state.stats.close_final_timeslice(now);
        // Ptrace invokes this hook after consuming the final kernel exit status,
        // when the kernel has closed the thread's descriptors. KVM runs this
        // owner hook after worker joins and child waitability publication.
        // Publish final CPU in this synchronous prefix: serial KVM waitid waits
        // for that owned notification before consuming, not for the hook tail.
        // DETERMINISTIC RECOVERY (TODO-HUMAN-REVIEW(PR-1147)). `ThreadState::detpid`
        // is `Option` and starts as `None` ("Initialized later" at the clone site),
        // so a thread that reaches the exit hook before its per-thread identity is
        // populated used to `.expect()` here. That panic fires inside a Reverie
        // teardown callback, while the backend still owns the exit event, which is
        // the worst place to abort: it can wedge the supervisor rather than fail one
        // thread. Fall back to the PROCESS-level `self.detpid`, which is
        // non-optional and preserves the identity source selected for this
        // backend: virtual for the current DBT ABI, physical for ABI v1. Warn so
        // the exceptional window is observable instead of silently papered over.
        //
        // CORRECTED BY #2348, and stated rather than quietly dropped: the normal
        // current-ABI DBT path pre-populates `thread_state.detpid` with the
        // client-published virtual process identity, so thread start and exit
        // agree on that value. This recovery is only for a thread that exits
        // before that initialization. In that exceptional window thread start
        // would fall back to `guest.pid()` (the physical host pid for `DbtGuest`),
        // while this exit path uses `self.detpid`. ABI v1 also intentionally keeps
        // physical callback identities. The warning makes either compatibility
        // or recovery path observable; this comment does not claim those fallback
        // identities are virtual or independently deterministic.
        let (detpid, used_process_detpid) =
            select_thread_exit_detpid(thread_state.detpid, self.detpid);
        if used_process_detpid {
            tracing::warn!(
                "[detcore, dtid {}] thread exited before its per-thread detpid was \
                 initialized; falling back to the process detpid {}",
                dettid,
                self.detpid
            );
        }
        // The transferred survivor is the final leader even if cancellation
        // precedes local rebinding. Its snapshot includes the worker's tail;
        // the earlier displaced-leader snapshot is only a prefix.
        if current == detpid {
            if !thread_state.record_exited_child_process_cpu_time(detpid) {
                return Err(Error::Tool(anyhow::anyhow!(
                    "child CPU publication ownership changed before final exit"
                )));
            }
        } else {
            thread_state.account_process_cpu_time();
        }
        let mm_id = thread_state.mm_id;
        let exit_signal = match &exit_status {
            ExitStatus::Signaled(signal, _) => Some(*signal as i32),
            ExitStatus::SignaledRaw(signal, _) => Some(*signal),
            ExitStatus::Exited(_) => None,
        };
        // Publish each owner's final clock under its own RPC identity before
        // counting that owner in the complete physical-exit barrier. Otherwise
        // the group's maximum could be charged to whichever callback finishes
        // last, followed by a backwards update from its real deregistration.
        // Exec preparation already cleared the old image's robust list. An
        // unbound transfer must authenticate its consuming cleanup before any
        // ordinary RPC can publish the survivor's clock under the leader TID.
        let exit_time_accounted = !transferred_exec
            && (!thread_state.has_matching_robust_list_exit(exit_signal)
                || acknowledge_robust_list_exit_time(
                    thread_state.thread_logical_time.clone(),
                    global_state,
                    mm_id,
                )
                .await);
        if !exit_time_accounted {
            // Preserve benign cleanup for a retired incarnation without
            // acknowledging an unaccounted owner or releasing its staged wakes.
            thread_state.drop_robust_list_head_at_exit();
        }
        if exit_time_accounted
            && let Some((_group_time, ready)) = thread_state.take_robust_list_wakes_after_exit(
                exit_signal,
                thread_state.thread_logical_time.clone(),
            )
        {
            let identities: Vec<_> = ready
                .iter()
                .map(|(owner, wake)| (*owner, wake.futex))
                .collect();
            let counts = robust_list_wakes_after_exit(
                thread_state.thread_logical_time.clone(),
                global_state,
                mm_id,
                ready,
            )
            .await;
            for ((owner, futex), count) in identities.into_iter().zip(counts) {
                info!(
                    "[detcore, dtid {}] robust-list owner death woke {} waiter(s) on futex {:?} after physical exit",
                    owner, count, futex,
                );
            }
        }
        // A SIGKILL sent by a guest thread ended this one without a stop where
        // its robust list could be read: its sender recorded the list.
        if !transferred_exec {
            self.sigkill_robust_list_wakes(global_state, &thread_state, exit_signal)
                .await;
        }
        // Warnings this address space could not send, this hook's own among
        // them, go out while the hook's connection still serves it
        // (`crate::guest_log`).
        guest_log::flush_unsent_through(global_state).await;
        let pending_chaos_epochs = thread_state.take_pending_chaos_epochs();
        let deregistration = ThreadDeregistration {
            dettid,
            detpid,
            mm: mm_id,
            thread_start_entered: thread_state.thread_start_entered,
            vfork_origin: thread_state.vfork_origin,
            timeslice_stats: thread_state.stats.timeslice_stats,
            slice_ran_past_bound: thread_state.stats.ran_past_bound,
            syscall_count: thread_state.stats.syscall_count,
            syscall_histogram: (&thread_state.stats.syscall_histogram).into(),
            chaos_epochs: pending_chaos_epochs,
            killed_by_group_signal: signal_ends_thread_group(&exit_status),
            passed_descriptors_out: thread_state.passed_descriptors_out_unreported,
            wait_status: exit_status.into_raw(),
        };
        if transferred_exec {
            tool_global::retire_exec(
                thread_state.thread_logical_time.clone(),
                global_state,
                deregistration,
                exit_status.signal().is_some(),
            )
            .await?;
        } else {
            deregister_thread(
                thread_state.thread_logical_time.clone(),
                &self.cfg,
                global_state,
                deregistration,
            )
            .await;
        }
        // Only once the thread has left the scheduler, which then no longer
        // finds it in its process, does its id stop naming a CPU clock; until
        // then its clock reads its final time.
        thread_state.release_thread_cpu_time_at_exit(current, detpid);

        self.record_or_replay
            .on_exit_thread(
                tid,
                global_state,
                thread_state.record_or_replay,
                exit_status,
            )
            .await?;

        // The thread's state is released when this returns, and with it a
        // descriptor table it may be the last to hold, where Detcore did not
        // let that table go at the exit (`Detcore::release_table_at_exit`,
        // docs/RACE_PROBES.md).
        #[cfg(debug_assertions)]
        crate::race_probe::delay_on_any_backend(
            crate::race_probe::EXIT_HOOK_TAIL,
            self.cfg.backend.tool_shares_guest_descriptor_table,
        )
        .await;
        Ok(())
    }
}

/// Whether a thread that ended with `status` took its whole thread group with
/// it. A thread reported killed by a signal died in a group exit: Linux ends
/// every thread of the group when a signal's default action is fatal
/// (`get_signal` calls `do_group_exit`, which queues SIGKILL to the others and
/// gives each the same status). The one exception is SIGSYS, which seccomp's
/// `SECCOMP_RET_KILL_THREAD` uses to end a single thread (`__seccomp_filter`
/// calls `do_exit(SIGSYS)`), so a SIGSYS death never makes the scheduler wait
/// for the rest of the group (`Scheduler::note_signal_killed_group`). A
/// death by a signal nix cannot name (`SignaledRaw`, a real-time signal) is a
/// group exit too: the test is on the signal's number, whichever form the
/// status takes.
fn signal_ends_thread_group(status: &ExitStatus) -> bool {
    status
        .signal()
        .is_some_and(|signal| signal != Signal::SIGSYS as i32)
}

/// Whether the end of a syscall event refuses `refusal`, the typed refusal
/// the backend recorded for the event, by name
/// (`Detcore::refuse_backend_declined_call`) rather than handing the guest
/// its errno as Linux's answer. Only where the event's `result` is that
/// errno, and only for:
/// - `ChangedRoot`: a call the backend cannot keep below the root the task
///   changed with chroot;
/// - `Procfs` on a procfs instance other than the run's own (`run_procfs`,
///   `procfs_inode::run_procfs_device`), such as a lookup below a procfs the
///   guest mounted with `mount -t proc`, which has a device of its own. There
///   the backend's EACCES stands where Linux finds the file: a silent
///   divergence, after which a run that goes on is already wrong.
///
/// - `Procfs` for a call whose path reaches the run's own procfs through a
///   bind of it the guest made (`through_bind`,
///   `Detcore::call_reaches_procfs_bind`): Detcore decides about such a path
///   as its `/proc` spelling, so a lookup the provider still refused there is
///   one Detcore does not serve through the bind (a file the provider
///   synthesizes only at its `/proc` spelling, such as `self/maps`), not one
///   of `/proc`'s known gaps.
///
/// - `Procfs` for a task Detcore renders no procfs file for
///   (`renders_procfs` false, `Detcore::renders_procfs`): one that changed its
///   root with chroot, or a run under record and replay. Nothing then serves
///   the lookup: before such a task's chroot, Detcore answers its `/proc`
///   files itself, and after it the provider's EACCES stands for every one of
///   them, where Linux reads the file (buildah's chroot child read
///   `/proc/sys/kernel/cap_last_cap` and exited 1). A refusal that names no
///   object is claimed there too, as no procfs is served.
///
/// - `Procfs` at ELOOP: a procfs link the backend does not follow (a task's
///   `cwd`, `root` or descriptor link that a lookup goes on through), where
///   Linux follows it into the file it names. Detcore follows no such link
///   either, so nothing serves the lookup, and the backend's ELOOP would
///   stand in for Linux's file. A refusal at EACCES whose object is a link
///   (an `lstat` of `/proc/mounts`, whose object is the link itself) is not
///   one: it keeps the backend's answer, as below.
///
/// A `Procfs` refusal on the run's own procfs keeps the backend's answer
/// otherwise.
/// That procfs includes its bind mounts and its copies in other mount
/// namespaces, which have its device. Those are lookups below the guest's own
/// `/proc` that Detcore does not serve, each a known gap with its own issue
/// (`chdir("/proc/sys")` is EACCES on KVM,
/// <https://github.com/rrnewton/hermit/issues/5062>). A refusal that names
/// no object keeps the backend's answer too, as Detcore cannot tell which
/// procfs it reached.
fn claims_backend_refusal(
    refusal: &reverie::UnsupportedRefusal,
    result: &Result<i64, Error>,
    run_procfs: Option<u64>,
    through_bind: bool,
    renders_procfs: bool,
) -> bool {
    let claimed = match refusal.operation {
        reverie::UnsupportedOperation::ChangedRoot => true,
        reverie::UnsupportedOperation::Procfs => {
            through_bind
                || !renders_procfs
                || refusal.errno == Errno::ELOOP
                || refusal
                    .object
                    .is_some_and(|reached| run_procfs != Some(reached.device))
        }
        _ => false,
    };
    claimed && matches!(result, Err(Error::Errno(errno)) if *errno == refusal.errno)
}

#[cfg(test)]
mod backend_refusal_claim_tests {
    use super::*;

    const RUN_PROCFS: u64 = 0x99;

    fn refusal(operation: reverie::UnsupportedOperation) -> reverie::UnsupportedRefusal {
        reverie::UnsupportedRefusal::new(operation, Errno::EACCES, "the backend's diagnostic")
    }

    fn eacces() -> Result<i64, Error> {
        Err(Error::Errno(Errno::EACCES))
    }

    /// A chroot refusal is claimed whenever the call ended with its errno.
    #[test]
    fn a_changed_root_refusal_is_claimed_at_its_errno() {
        let changed_root = refusal(reverie::UnsupportedOperation::ChangedRoot);
        assert!(claims_backend_refusal(
            &changed_root,
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(claims_backend_refusal(
            &changed_root,
            &eacces(),
            None,
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &changed_root,
            &Ok(0),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &changed_root,
            &Err(Error::Errno(Errno::ENOENT)),
            Some(RUN_PROCFS),
            false,
            true
        ));
    }

    /// A procfs refusal is claimed only on another procfs instance than the
    /// run's own, and only when the call ended with its errno. On the run's
    /// own procfs (its binds and namespace copies have its device), or with
    /// no object named, the backend's answer stands.
    #[test]
    fn a_procfs_refusal_is_claimed_only_on_another_instance() {
        let procfs = refusal(reverie::UnsupportedOperation::Procfs);
        let on = |device| {
            procfs.with_object(reverie::RefusedObject::new(
                device,
                libc::S_IFDIR | 0o555,
                Some(7),
                false,
            ))
        };
        assert!(claims_backend_refusal(
            &on(0x9a),
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(claims_backend_refusal(
            &on(0x9a),
            &eacces(),
            None,
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &on(RUN_PROCFS),
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &procfs,
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &procfs,
            &eacces(),
            None,
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &on(0x9a),
            &Ok(0),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &on(0x9a),
            &Err(Error::Errno(Errno::ENOENT)),
            Some(RUN_PROCFS),
            false,
            true
        ));
    }

    /// A procfs refusal of a call whose path reaches the run's procfs through
    /// a guest's bind is claimed even on the run's own device, at its errno.
    #[test]
    fn a_procfs_refusal_through_a_bind_is_claimed() {
        let procfs = refusal(reverie::UnsupportedOperation::Procfs).with_object(
            reverie::RefusedObject::new(RUN_PROCFS, libc::S_IFREG | 0o444, Some(7), false),
        );
        assert!(claims_backend_refusal(
            &procfs,
            &eacces(),
            Some(RUN_PROCFS),
            true,
            true
        ));
        assert!(!claims_backend_refusal(
            &procfs,
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &procfs,
            &Ok(0),
            Some(RUN_PROCFS),
            true,
            true
        ));
    }

    /// A procfs refusal at ELOOP, a link of the run's own procfs the backend
    /// does not follow where Linux does, is claimed at that errno; a refusal
    /// at EACCES naming a link there (an `lstat` of `/proc/mounts`, whose
    /// object is the link itself) is not.
    #[test]
    fn a_procfs_refusal_of_an_unfollowed_link_is_claimed() {
        let link = reverie::RefusedObject::new(RUN_PROCFS, libc::S_IFLNK | 0o777, Some(7), false);
        let unfollowed = reverie::UnsupportedRefusal::new(
            reverie::UnsupportedOperation::Procfs,
            Errno::ELOOP,
            "the backend's diagnostic",
        )
        .with_object(link);
        assert!(claims_backend_refusal(
            &unfollowed,
            &Err(Error::Errno(Errno::ELOOP)),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &unfollowed,
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
        assert!(!claims_backend_refusal(
            &refusal(reverie::UnsupportedOperation::Procfs).with_object(link),
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
    }

    /// Other refusals are left to `judge_backend_refusal`.
    #[test]
    fn other_refusals_are_not_claimed_here() {
        let other = refusal(reverie::UnsupportedOperation::MountNamespace);
        assert!(!claims_backend_refusal(
            &other,
            &eacces(),
            Some(RUN_PROCFS),
            false,
            true
        ));
    }

    /// For a task Detcore renders no procfs file for (after its chroot, or
    /// under record and replay), a procfs refusal is claimed on the run's own
    /// procfs too, and with no object named, but still only at its errno:
    /// nothing serves the lookup there.
    #[test]
    fn a_procfs_refusal_where_detcore_renders_no_procfs_is_claimed() {
        let procfs = refusal(reverie::UnsupportedOperation::Procfs);
        let own = procfs.with_object(reverie::RefusedObject::new(
            RUN_PROCFS,
            libc::S_IFREG | 0o444,
            Some(7),
            false,
        ));
        for refusal in [&own, &procfs] {
            assert!(!claims_backend_refusal(
                refusal,
                &eacces(),
                Some(RUN_PROCFS),
                false,
                true
            ));
            assert!(claims_backend_refusal(
                refusal,
                &eacces(),
                Some(RUN_PROCFS),
                false,
                false
            ));
            assert!(!claims_backend_refusal(
                refusal,
                &Ok(0),
                Some(RUN_PROCFS),
                false,
                false
            ));
            assert!(!claims_backend_refusal(
                refusal,
                &Err(Error::Errno(Errno::ENOENT)),
                Some(RUN_PROCFS),
                false,
                false
            ));
        }
    }
}

#[cfg(test)]
mod group_signal_tests {
    use super::*;

    #[test]
    fn a_fatal_signal_ends_the_group_except_seccomps_sigsys() {
        for signal in [
            Signal::SIGKILL,
            Signal::SIGSEGV,
            Signal::SIGABRT,
            Signal::SIGTERM,
        ] {
            assert!(
                signal_ends_thread_group(&ExitStatus::Signaled(signal, true)),
                "{signal:?}"
            );
        }
        assert!(!signal_ends_thread_group(&ExitStatus::Signaled(
            Signal::SIGSYS,
            true
        )));
        // A real-time signal's default action (terminate) ends the group too.
        assert!(signal_ends_thread_group(&ExitStatus::SignaledRaw(
            libc::SIGRTMIN() + 1,
            false
        )));
        assert!(!signal_ends_thread_group(&ExitStatus::Exited(0)));
        assert!(!signal_ends_thread_group(&ExitStatus::Exited(1)));
    }
}

/// The memory `call` copied when it began, if its handler kept it because
/// another thread has rewritten it since (`ThreadState::entry_import`), for a
/// reader of the call's arguments after it returns.
fn entry_view<T: crate::record_or_replay::RecordOrReplay, G: Guest<Detcore<T>>>(
    guest: &G,
    call: &Syscall,
) -> Option<Box<crate::syscalls::entry_import::EntryImport>> {
    let entry = guest.thread_state().entry_import.clone()?;
    if entry.call() != *call {
        tracing::debug!(
            "dropping the entry view of {:?}, which is not {:?}",
            entry.call(),
            call
        );
        return None;
    }
    Some(entry)
}

/// Restore another thread's rewrite of a call's memory after a reader that
/// saw the kernel's view of it (`EntryImport::reinstate_returned`). A failure
/// leaves the guest's memory as the call began, so it is logged and ends the
/// call.
fn restore_entry_view<G: Guest<T>, T: Tool>(
    guest: &mut G,
    view: Option<(
        &crate::syscalls::entry_import::EntryImport,
        crate::syscalls::entry_import::Displaced,
    )>,
) -> Result<(), Error> {
    let Some((entry, displaced)) = view else {
        return Ok(());
    };
    entry
        .put_back(&mut guest.memory(), displaced, false)
        .map_err(|errno| {
            tracing::error!(
                "Detcore could not restore the guest's rewrite of {:?} after reading the call: {errno}",
                entry.call()
            );
            Error::from(errno)
        })
}

#[cfg(test)]
mod subscription_tests {
    use super::*;

    fn strict_config(passthru_opt: bool) -> Config {
        Config {
            sequentialize_threads: true,
            deterministic_io: true,
            passthru_opt,
            ..Default::default()
        }
    }

    /// The last row of the pinned table is the one a `Sysno::iter()` sweep
    /// drops. `file_setattr` is Unsupported, so without the fix it would
    /// execute natively against the host under `--passthru-opt` — which is the
    /// default for `hermit record` and `hermit replay` — instead of being
    /// reported and failing closed.
    #[test]
    fn passthru_opt_covers_the_final_row_of_the_pinned_table() {
        let last = Sysno::last();
        // Guard the premise: if the table endpoint moves, this test must be
        // re-derived rather than silently passing on a different syscall.
        assert_eq!(last, Sysno::file_setattr);
        assert!(crate::is_unsupported_syscall(last));
        // The bug this pins: the final row is absent from `Sysno::iter()`.
        assert!(!Sysno::iter().any(|sysno| sysno == last));

        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        assert!(
            subscriptions.iter_syscalls().any(|sysno| sysno == last),
            "{last} must be intercepted under passthru_opt; it is unsupported"
        );
    }

    /// Both subscription branches trap numbers the pinned table cannot
    /// name to Detcore's `handle_unknown_syscall`: an `AllowNative` leak
    /// here would let a syscall newer than the table execute on the host
    /// unobserved, in the default branch and under `passthru_opt` (hence
    /// in every `hermit record`/`replay`) alike.
    #[test]
    fn unknown_syscall_numbers_trap_to_the_tool() {
        for passthru_opt in [false, true] {
            let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(passthru_opt));
            assert_eq!(
                subscriptions.unknown_syscall_policy(),
                UnknownSyscallPolicy::TrapToTool,
                "passthru_opt={passthru_opt} must trap unknown syscall numbers to Detcore"
            );
        }
    }

    #[test]
    fn passthru_opt_intercepts_every_unsupported_syscall() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        let unsupported: Vec<Sysno> = crate::all_pinned_syscalls()
            .filter(|sysno| crate::is_unsupported_syscall(*sysno))
            .collect();

        assert_eq!(
            unsupported,
            [
                Sysno::restart_syscall,
                #[cfg(target_arch = "x86_64")]
                Sysno::uretprobe,
                #[cfg(target_arch = "x86_64")]
                Sysno::uprobe,
                Sysno::mseal,
                Sysno::setxattrat,
                Sysno::getxattrat,
                Sysno::listxattrat,
                Sysno::removexattrat,
                Sysno::file_getattr,
                Sysno::file_setattr,
            ]
        );
        for syscall in unsupported {
            assert!(
                subscriptions
                    .iter_syscalls()
                    .any(|subscribed| subscribed == syscall),
                "passthru_opt allowed unsupported {syscall} to bypass Detcore"
            );
        }
    }

    /// `passthru_opt` is not a niche flag: `record_or_replay_config` turns it on
    /// for every `hermit record` / `hermit replay`, so this covers the record
    /// and replay subscription too.
    #[test]
    fn passthru_opt_subscribes_every_determinized_syscall() {
        let determinized: Vec<Sysno> = crate::all_pinned_syscalls()
            .filter(|sysno| crate::is_determinized_syscall(*sysno))
            .collect();
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        let delivered: Vec<Sysno> = subscriptions.iter_syscalls().collect();
        let missing = determinized
            .iter()
            .filter(|sysno| !delivered.contains(sysno))
            .copied()
            .collect::<Vec<_>>();

        assert!(
            missing.is_empty(),
            "passthru_opt let Determinized syscalls bypass Detcore: {}",
            missing
                .iter()
                .map(|sysno| sysno.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert!(
            delivered.contains(&Sysno::syslog),
            "syslog must reach its deterministic Detcore handler"
        );
        for sysno in [
            // x86_64 only: aarch64 has faccessat and faccessat2 alone.
            #[cfg(target_arch = "x86_64")]
            Sysno::access,
            Sysno::faccessat,
            Sysno::faccessat2,
            Sysno::getxattr,
            Sysno::lgetxattr,
            Sysno::setxattr,
            Sysno::lsetxattr,
            Sysno::removexattr,
            Sysno::lremovexattr,
            Sysno::listxattr,
            Sysno::llistxattr,
        ] {
            assert!(
                delivered.contains(&sysno),
                "{sysno} must reach Detcore, which answers it for the procfs files it renders"
            );
        }
    }

    #[test]
    fn passthru_opt_intercepts_thread_exit_registrations() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        for syscall in [Sysno::set_tid_address, Sysno::set_robust_list] {
            assert!(
                subscriptions
                    .iter_syscalls()
                    .any(|subscribed| subscribed == syscall),
                "passthru_opt allowed {syscall} to bypass Detcore's thread-exit state"
            );
        }
    }

    /// A restart code the backend could not hand to the kernel ends the run
    /// with Detcore's named refusal under the default configuration, which
    /// an embedder gets unless it opts in, and the opt-in
    /// (`allow_unresolved_restart_codes`, `--allow-unsupported-syscalls`)
    /// gives the guest `EINTR`, never the code.
    #[test]
    fn an_unresolved_restart_code_is_refused_by_name_unless_admitted() {
        use reverie::UnresolvedRestart;
        use reverie::syscalls::Sysno;
        assert!(
            !Config::default().allow_unresolved_restart_codes,
            "strict by default"
        );
        let admitted = Config {
            allow_unresolved_restart_codes: true,
            ..Config::default()
        };
        for reason in [
            UnresolvedRestart::TracerMayBeFiltered,
            UnresolvedRestart::GuestSeccompFilter,
        ] {
            match unresolved_restart_answer(
                &Config::default(),
                Sysno::ppoll,
                Errno::ERESTARTNOHAND,
                reason,
            ) {
                Err(reverie::Error::Tool(error)) => {
                    let refusal = error
                        .downcast_ref::<UnresolvedRestartRefusal>()
                        .unwrap_or_else(|| panic!("{error:?}"));
                    assert_eq!(
                        *refusal,
                        UnresolvedRestartRefusal {
                            syscall: Sysno::ppoll,
                            code: Errno::ERESTARTNOHAND,
                            reason,
                        }
                    );
                    let text = refusal.to_string();
                    assert!(text.contains("depends on the host"), "{text}");
                    assert!(text.contains("--allow-unsupported-syscalls"), "{text}");
                    assert_eq!(
                        text.contains("--unsafe-ignore-host-seccomp"),
                        reason == UnresolvedRestart::TracerMayBeFiltered,
                        "only a filtered tracer names the override that admits one: {text}"
                    );
                }
                other => panic!("{reason:?}: {other:?}"),
            }
            for code in [
                Errno::ERESTARTSYS,
                Errno::ERESTARTNOINTR,
                Errno::ERESTARTNOHAND,
                Errno::ERESTART_RESTARTBLOCK,
            ] {
                match unresolved_restart_answer(&admitted, Sysno::rt_sigsuspend, code, reason) {
                    Err(reverie::Error::Errno(errno)) => assert_eq!(errno, Errno::EINTR),
                    other => panic!("{reason:?} {code}: {other:?}"),
                }
            }
        }
    }

    /// Facts for a `ppoll` answered with `code` under a pending temporary
    /// mask's restore.
    fn mask_restore_facts(
        code: Errno,
        delivered: Option<i32>,
        in_effect: u64,
        caught: u64,
        pending: u64,
    ) -> reverie::PendingMaskRestore {
        reverie::PendingMaskRestore::new(
            reverie::Tid::from_raw(7),
            reverie::syscalls::Sysno::ppoll,
            code,
            delivered,
            in_effect,
            caught,
            pending,
        )
    }

    /// Linux's outcome for each restart code under a pending temporary
    /// mask's restore, by whether a handler runs at the resume, and the two
    /// cases that cannot decide (arch/arm64/kernel/signal.c:1395-1464 at
    /// v6.12.9).
    #[test]
    fn linux_mask_restore_outcomes_follow_do_signal() {
        use reverie::MaskRestoreOutcome;
        let (usr1, usr2) = (libc::SIGUSR1, libc::SIGUSR2);
        let (bit1, bit2) = (signal_bit(usr1), signal_bit(usr2));
        let interrupted = |handler_runs| Ok(MaskRestoreOutcome::Interrupted { handler_runs });
        let restart = |handler_runs| Ok(MaskRestoreOutcome::Restart { handler_runs });
        let outcome = |code, delivered, in_effect, caught, pending| {
            linux_mask_restore_outcome(&mask_restore_facts(
                code, delivered, in_effect, caught, pending,
            ))
        };
        // A delivered signal with a handler.
        assert_eq!(
            outcome(Errno::ERESTARTNOHAND, Some(usr1), 0, bit1, 0),
            interrupted(true)
        );
        assert_eq!(
            outcome(Errno::ERESTART_RESTARTBLOCK, Some(usr1), 0, bit1, 0),
            interrupted(true)
        );
        assert_eq!(
            outcome(Errno::ERESTARTNOINTR, Some(usr1), 0, bit1, 0),
            restart(true)
        );
        // None runs a handler: every code restarts.
        for code in [
            Errno::ERESTARTNOHAND,
            Errno::ERESTARTSYS,
            Errno::ERESTARTNOINTR,
            Errno::ERESTART_RESTARTBLOCK,
        ] {
            assert_eq!(outcome(code, Some(usr1), 0, 0, 0), restart(false), "{code}");
            assert_eq!(outcome(code, None, 0, 0, 0), restart(false), "{code}");
        }
        // A dropped held signal, and a pending one the mask lets through
        // with a handler: it runs.
        assert_eq!(
            outcome(Errno::ERESTARTNOHAND, None, 0, bit2, bit2),
            interrupted(true)
        );
        // A pending one the mask in effect blocks runs none.
        assert_eq!(
            outcome(Errno::ERESTARTNOHAND, None, bit2, bit2, bit2),
            restart(false)
        );
        // SIGKILL and SIGSTOP never run a handler.
        let kill = signal_bit(libc::SIGKILL) | signal_bit(libc::SIGSTOP);
        assert_eq!(
            outcome(Errno::ERESTARTNOHAND, None, 0, kill, kill),
            restart(false)
        );
        // The two cases that cannot decide.
        assert_eq!(
            outcome(Errno::ERESTARTSYS, Some(usr1), 0, bit1, 0),
            Err(UndecidableRestart::ErestartsysWithHandlerUnderPendingRestore)
        );
        assert_eq!(
            outcome(Errno::ERESTARTSYS, None, 0, bit2, bit2),
            Err(UndecidableRestart::ErestartsysWithHandlerUnderPendingRestore)
        );
        for code in [Errno::ERESTARTNOHAND, Errno::ERESTARTNOINTR] {
            assert_eq!(
                outcome(code, Some(usr1), bit1, bit1, 0),
                Err(UndecidableRestart::DeliveredSignalBlockedUnderPendingRestore),
                "{code}"
            );
        }
    }

    /// A delivered signal the mask in effect blocks is queued again rather
    /// than delivered, so it runs no handler even when it has one; only a
    /// pending signal the mask lets through can.
    #[test]
    fn a_caught_signal_the_mask_in_effect_blocks_runs_no_handler() {
        let (usr1, usr2) = (libc::SIGUSR1, libc::SIGUSR2);
        let (bit1, bit2) = (signal_bit(usr1), signal_bit(usr2));
        let blocked = mask_restore_facts(Errno::ERESTARTNOHAND, Some(usr1), bit1, bit1, 0);
        assert!(!mask_restore_handler_runs(&blocked));
        let blocked_with_another =
            mask_restore_facts(Errno::ERESTARTNOHAND, Some(usr1), bit1, bit1 | bit2, bit2);
        assert!(mask_restore_handler_runs(&blocked_with_another));
        let delivered = mask_restore_facts(Errno::ERESTARTNOHAND, Some(usr1), 0, bit1, 0);
        assert!(mask_restore_handler_runs(&delivered));
    }

    /// Under a pending temporary mask's restore Detcore takes Linux's outcome,
    /// refuses a case that cannot decide by name by default, and answers it
    /// `EINTR` under the opt-in, restoring the saved mask unless a handler
    /// runs.
    #[test]
    fn a_pending_mask_restore_outcome_is_linuxs_and_refuses_what_cannot_decide() {
        use reverie::MaskRestoreOutcome;
        use reverie::syscalls::Sysno;
        let usr1 = libc::SIGUSR1;
        let bit1 = signal_bit(usr1);
        let handled = mask_restore_facts(Errno::ERESTARTNOHAND, Some(usr1), 0, bit1, 0);
        assert_eq!(
            pending_mask_restore_outcome(&Config::default(), &handled).unwrap(),
            MaskRestoreOutcome::Interrupted { handler_runs: true }
        );
        let erestartsys = mask_restore_facts(Errno::ERESTARTSYS, Some(usr1), 0, bit1, 0);
        let blocked = mask_restore_facts(Errno::ERESTARTNOHAND, Some(usr1), bit1, bit1, 0);
        for (facts, reason) in [
            (
                erestartsys,
                UndecidableRestart::ErestartsysWithHandlerUnderPendingRestore,
            ),
            (
                blocked,
                UndecidableRestart::DeliveredSignalBlockedUnderPendingRestore,
            ),
        ] {
            match pending_mask_restore_outcome(&Config::default(), &facts) {
                Err(reverie::Error::Tool(error)) => {
                    let refusal = error
                        .downcast_ref::<RestartOutcomeRefusal>()
                        .unwrap_or_else(|| panic!("{error:?}"));
                    assert_eq!(
                        *refusal,
                        RestartOutcomeRefusal {
                            syscall: Sysno::ppoll,
                            code: facts.code,
                            reason,
                        }
                    );
                    let text = refusal.to_string();
                    assert!(
                        text.starts_with(&format!("restart code refused ({reason:?})")),
                        "{text}"
                    );
                    assert!(text.contains("--allow-unsupported-syscalls"), "{text}");
                }
                other => panic!("{reason:?}: {other:?}"),
            }
        }
        let admitted = Config {
            allow_unresolved_restart_codes: true,
            ..Config::default()
        };
        assert_eq!(
            pending_mask_restore_outcome(&admitted, &erestartsys).unwrap(),
            MaskRestoreOutcome::Interrupted { handler_runs: true }
        );
        assert_eq!(
            pending_mask_restore_outcome(&admitted, &blocked).unwrap(),
            MaskRestoreOutcome::Interrupted {
                handler_runs: false
            },
            "the delivered signal is caught but blocked by the mask in effect, so no \
             handler runs and the saved mask is restored"
        );
    }

    /// The mode's configuration prerequisites are checked where every launch
    /// passes (`facility_admission`): without RCB time, with a preemption
    /// record recorded or replayed, or with a happens-before program, it is
    /// refused before the guest starts;
    /// with RCB time and no record it is admitted, as is any configuration
    /// without the mode.
    #[test]
    fn facility_admission_refuses_untrapping_without_its_prerequisites() {
        let qualified = Config {
            untrap_passthrough_syscalls: true,
            sequentialize_threads: true,
            max_timeslice: std::num::NonZeroU64::new(10_000),
            ..Config::default()
        };
        assert!(qualified.use_rcb_time());
        assert_eq!(untrap_passthrough_admission(&qualified), Ok(()));
        <Detcore as Tool>::facility_admission(&qualified).unwrap();
        let refused = |config: Config, refusal: UntrapPassthroughRefusal| {
            assert_eq!(untrap_passthrough_admission(&config), Err(refusal));
            match <Detcore as Tool>::facility_admission(&config) {
                Err(reverie::Error::Tool(error)) => assert_eq!(
                    error.downcast_ref::<UntrapPassthroughRefusal>(),
                    Some(&refusal)
                ),
                other => panic!("{config:?}: {other:?}"),
            }
            let without = Config {
                untrap_passthrough_syscalls: false,
                ..config
            };
            assert_eq!(untrap_passthrough_admission(&without), Ok(()));
        };
        refused(
            Config {
                max_timeslice: None,
                ..qualified.clone()
            },
            UntrapPassthroughRefusal::NoRcbTime,
        );
        refused(
            Config {
                no_rcb_time: true,
                ..qualified.clone()
            },
            UntrapPassthroughRefusal::NoRcbTime,
        );
        refused(
            Config {
                record_preemptions: true,
                ..qualified.clone()
            },
            UntrapPassthroughRefusal::PreemptionRecord,
        );
        refused(
            Config {
                replay_schedule_from: Some(std::path::PathBuf::from("/nonexistent")),
                ..qualified.clone()
            },
            UntrapPassthroughRefusal::PreemptionRecord,
        );
        refused(
            Config {
                happens_before: Some(detcore_model::happens_before::HappensBeforeProgram {
                    version: 1,
                    anchors: Default::default(),
                    edges: Vec::new(),
                    max_hold_ns: None,
                }),
                ..qualified
            },
            UntrapPassthroughRefusal::HappensBefore,
        );
    }

    /// `--untrap-passthrough-syscalls` unsubscribes exactly its list, and a
    /// run without it still subscribes every syscall it did.
    #[test]
    fn untrap_passthrough_syscalls_unsubscribes_exactly_its_list() {
        use std::collections::BTreeSet;

        let subscribed = |untrap| {
            let config = Config {
                untrap_passthrough_syscalls: untrap,
                ..strict_config(false)
            };
            let subscriptions = <Detcore as Tool>::subscriptions(&config);
            (
                subscriptions.iter_syscalls().collect::<BTreeSet<_>>(),
                subscriptions.has_rdtsc(),
                subscriptions.has_cpuid(),
            )
        };
        let (trapped, rdtsc, cpuid) = subscribed(false);
        let (untrapped, untrapped_rdtsc, untrapped_cpuid) = subscribed(true);
        assert_eq!(
            trapped,
            <Detcore as Tool>::subscriptions(&strict_config(false))
                .iter_syscalls()
                .collect::<BTreeSet<_>>()
        );
        assert!(untrapped.is_subset(&trapped));
        assert_eq!(
            trapped
                .difference(&untrapped)
                .copied()
                .collect::<BTreeSet<_>>(),
            syscall_classification::UNTRAPPED_PASSTHROUGH
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
        assert_eq!((untrapped_rdtsc, untrapped_cpuid), (rdtsc, cpuid));
        // Every syscall whose output buffer `--detlog-io-buffers` hashes is
        // still trapped.
        for sysno in crate::io_buffers::HASHED_SYSCALLS {
            assert!(untrapped.contains(sysno), "{sysno}");
        }
    }

    /// Each untrapped syscall is one whose Detcore handler passes it through
    /// unchanged: classified PassThrough, outside the PassThrough calls that
    /// Detcore handles itself or observes, and none that names a file or a
    /// descriptor, reads virtual time, maps memory, or has an output buffer
    /// that `--detlog-io-buffers` hashes.
    #[test]
    fn untrapped_passthrough_syscalls_are_plain_passthroughs() {
        let handled = [
            Sysno::chroot,
            Sysno::brk,
            Sysno::set_tid_address,
            Sysno::set_robust_list,
            Sysno::rt_sigreturn,
            Sysno::mprotect,
            Sysno::pkey_mprotect,
        ];
        for &sysno in syscall_classification::UNTRAPPED_PASSTHROUGH {
            assert_eq!(
                syscall_classification::classify_syscall(sysno),
                syscall_classification::SyscallClassification::PassThrough,
                "{sysno}"
            );
            assert!(!handled.contains(&sysno), "{sysno}");
            assert!(
                !crate::syscalls::may_name_file_or_descriptor(sysno),
                "{sysno}"
            );
            assert!(!syscall_time::observes_virtual_time(sysno), "{sysno}");
            // `--detlog-io-buffers` hashes these calls' output buffers.
            assert!(
                !crate::io_buffers::HASHED_SYSCALLS.contains(&sysno),
                "{sysno}"
            );
        }
    }

    #[test]
    fn passthru_opt_leaves_unlisted_passthrough_syscalls_unsubscribed() {
        assert_eq!(
            syscall_classification::classify_syscall(Sysno::chdir),
            syscall_classification::SyscallClassification::PassThrough
        );

        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        assert!(
            !subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::chdir),
            "chdir is PassThrough and must remain outside the partial subscription"
        );
    }

    /// Inotify fault recovery decides from pkey_alloc and pkey_mprotect
    /// whether the address space has used protection keys
    /// (`MemoryMetadata::protection_keys`). Under `--passthru-opt` a
    /// PassThrough call is otherwise never seen, and recovery would rewrite
    /// bytes a protection key kept Linux from copying. pkey_free is seen as
    /// well, so that a backend's refusal of any of the three is named there
    /// too (`Detcore::report_backend_refusal`).
    #[test]
    fn passthru_opt_intercepts_the_protection_key_calls() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));
        for syscall in [Sysno::pkey_alloc, Sysno::pkey_mprotect, Sysno::pkey_free] {
            assert_eq!(
                syscall_classification::classify_syscall(syscall),
                syscall_classification::SyscallClassification::PassThrough
            );
            assert!(
                subscriptions.iter_syscalls().any(|sysno| sysno == syscall),
                "passthru_opt let {syscall} bypass Detcore's protection-key handling"
            );
        }
    }

    /// Under `--passthru-opt` the memory-lock calls reach Detcore exactly
    /// where it renders a process's `smaps` from the backend's memory map
    /// (KVM's capabilities), whose record of them a rendered file consults
    /// (`MemoryMetadata::mapping_flags_changed`); where the kernel's file is
    /// served (ptrace's), nothing reads that record, and they bypass Detcore
    /// as before.
    #[test]
    fn passthru_opt_intercepts_the_memory_lock_calls_where_smaps_is_rendered() {
        for (backend, intercepted) in [
            (reverie::BackendCapabilities::KVM, true),
            (reverie::BackendCapabilities::PTRACE, false),
        ] {
            let config = Config {
                backend,
                ..strict_config(true)
            };
            let subscriptions = <Detcore as Tool>::subscriptions(&config);
            for syscall in [Sysno::mlock, Sysno::mlock2, Sysno::mlockall] {
                assert_eq!(
                    syscall_classification::classify_syscall(syscall),
                    syscall_classification::SyscallClassification::PassThrough
                );
                assert_eq!(
                    subscriptions.iter_syscalls().any(|sysno| sysno == syscall),
                    intercepted,
                    "{syscall} on {backend:?}"
                );
            }
        }
    }

    /// A pkey_mprotect is recorded unless it cannot have applied a key: key
    /// -1, which is plain mprotect, however the argument register holds it;
    /// ENOSYS, which a backend without protection keys answers without
    /// running the call; no length; and a failure whose arguments Linux
    /// refuses before it changes any mapping (the ineffective controls).
    /// Success, and every failure that can follow a partial change, are
    /// recorded (the partially effective controls), as is a success reported
    /// for arguments Linux refuses.
    #[test]
    fn only_a_pkey_mprotect_that_may_apply_a_key_is_recorded() {
        let may_apply = pkey_mprotect_may_apply_a_key;
        let start = 0x7000_0000_usize;
        let rw = (libc::PROT_READ | libc::PROT_WRITE) as usize;
        let enosys = Err(Error::Errno(Errno::ENOSYS));
        let einval = Err(Error::Errno(Errno::EINVAL));
        for minus_one in [u32::MAX as usize, usize::MAX] {
            assert!(!may_apply(start, 4096, rw, minus_one, &Ok(0)));
            assert!(!may_apply(start, 4096, rw, minus_one, &enosys));
        }
        assert!(!may_apply(start, 4096, rw, 5, &enosys));
        assert!(!may_apply(start, 0, rw, 5, &Ok(0)), "no length");
        assert!(
            !may_apply(start + 1, 4096, rw, 5, &einval),
            "an unaligned start"
        );
        let both_growths = (libc::PROT_GROWSDOWN | libc::PROT_GROWSUP) as usize;
        assert!(!may_apply(start, 4096, rw | both_growths, 5, &einval));
        assert!(
            !may_apply(start, 4096, rw | 0x10, 5, &einval),
            "an unknown prot bit"
        );

        assert!(may_apply(start, 4096, rw, 5, &Ok(0)));
        assert!(
            may_apply(start, 4096, rw | 0x8, 5, &Ok(0)),
            "PROT_SEM is valid"
        );
        for errno in [Errno::EINVAL, Errno::ENOMEM, Errno::EACCES] {
            assert!(may_apply(start, 2 * 4096, rw, 5, &Err(Error::Errno(errno))));
        }
        assert!(
            may_apply(start + 1, 4096, rw, 5, &Ok(0)),
            "a success is believed"
        );
    }

    /// Io-buffer hashing can only hash a syscall Detcore is subscribed to.
    /// Under `--passthru-opt` the subscription narrows, so the check's coverage
    /// narrows with it -- silently, because a syscall that never reaches
    /// Detcore produces no record and no record is indistinguishable from a
    /// syscall that moved no bytes.
    ///
    /// Measured 2026-08-21 on `f05bf04e4f`, one probe calling `getcwd`,
    /// `recvmsg`, `readv` and `readlink`:
    ///
    /// ```text
    /// hermit --log=info run                --detlog-io-buffers -- ./probe   12 [iobuf] records
    /// hermit --log=info run --passthru-opt --detlog-io-buffers -- ./probe   11 [iobuf] records
    /// ```
    ///
    /// The single lost syscall is `getcwd`, and the reason is structural: 9 of
    /// the 20 are in the literal allow-list and 10 more arrive via the
    /// unconditional Determinized sweep at the end of `subscriptions`, but
    /// `getcwd` is classified `PassThrough`, so neither path picks it up.
    ///
    /// WHY THIS IS A TEST AND NOT A RUNTIME WARNING. The set is stable, so a
    /// warning would print the same sentence on every `--passthru-opt` run
    /// forever and be tuned out within a week. The exposure is not today's
    /// one-syscall gap; it is that 19 of 20 holds only because two
    /// INDEPENDENTLY MAINTAINED lists happen to agree -- the classification
    /// table in `syscall_classification.rs` and the match arms in
    /// `io_buffers.rs`. Reclassifying any one of those ten from `Determinized`
    /// to `PassThrough` would drop it out of the sweep and out of io-buffers'
    /// reach with nothing failing. This asserts the relationship so that edit
    /// cannot land quietly.
    ///
    /// It is deliberately an EQUALITY, not a subset check, so it fails in both
    /// directions: a nineteenth syscall going missing, and `getcwd` becoming
    /// covered while this expectation still claims it is not.
    #[test]
    fn passthru_opt_leaves_io_buffer_hashing_blind_only_for_getcwd() {
        let subscribed: Vec<Sysno> = <Detcore as Tool>::subscriptions(&strict_config(true))
            .iter_syscalls()
            .collect();
        let unreachable: Vec<Sysno> = crate::io_buffers::HASHED_SYSCALLS
            .iter()
            .copied()
            .filter(|sysno| !subscribed.contains(sysno))
            .collect();

        assert_eq!(
            unreachable,
            vec![Sysno::getcwd],
            "--passthru-opt changes which syscalls io-buffer hashing can reach, and the set \
             moved. {} of {} reachable. If a syscall was RECLASSIFIED out of Determinized, that \
             silently shrank an enabled determinism check -- re-derive rather than editing this \
             expectation to match.",
            crate::io_buffers::HASHED_SYSCALLS.len() - unreachable.len(),
            crate::io_buffers::HASHED_SYSCALLS.len()
        );
    }

    /// The other direction, and the reason the check above is worth having:
    /// with the default subscription every buffer-carrying syscall is
    /// reachable, so there is nothing to report on an ordinary run.
    #[test]
    fn the_default_subscription_reaches_every_io_buffer_syscall() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(false));
        let unreachable: Vec<Sysno> = crate::io_buffers::HASHED_SYSCALLS
            .iter()
            .copied()
            .filter(|sysno| !subscriptions.iter_syscalls().any(|s| s == *sysno))
            .collect();

        assert!(
            unreachable.is_empty(),
            "without --passthru-opt every io-buffer syscall must be reachable; missing {unreachable:?}"
        );
    }

    #[test]
    fn strict_subscriptions_intercept_every_event_by_default() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(false));

        // Every named event, plus unknown numbers trapped to the tool:
        // `Subscription::all()` alone would leave those to the host kernel.
        let mut expected = Subscription::all();
        expected.set_unknown_syscall_policy(UnknownSyscallPolicy::TrapToTool);
        assert_eq!(subscriptions, expected);
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::ppoll)
        );

        // On a backend without its own CPUID table (ptrace), `--no-virtualize-cpuid`
        // must not subscribe to `cpuid` in either mode. The
        // subscription is what makes Reverie probe and enable CPUID faulting, and
        // a host without faulting then logs an ERROR for each traced exec
        // (https://github.com/rrnewton/hermit/issues/3460). Everything else stays
        // as intercepted as it is with CPUID virtualization on.
        for passthru_opt in [false, true] {
            let virtualized = <Detcore as Tool>::subscriptions(&strict_config(passthru_opt));
            let config = Config {
                virtualize_cpuid: false,
                ..strict_config(passthru_opt)
            };
            let subscriptions = <Detcore as Tool>::subscriptions(&config);

            assert!(virtualized.has_cpuid(), "passthru_opt={passthru_opt}");
            assert!(!subscriptions.has_cpuid(), "passthru_opt={passthru_opt}");
            assert!(subscriptions.has_rdtsc(), "passthru_opt={passthru_opt}");
            assert!(
                subscriptions
                    .iter_syscalls()
                    .eq(virtualized.iter_syscalls()),
                "passthru_opt={passthru_opt}: the syscall set must not depend on CPUID virtualization"
            );
        }
    }

    /// aarch64: under `--passthru-opt` (record and replay turn it on),
    /// `mprotect` reaches Detcore exactly where the exclusive-loop scan reads
    /// guest tasks, which follows it; under `hermit record` and `hermit
    /// replay`, or a backend whose tasks are not the guest's, the event stream
    /// stays as it was. `pkey_mprotect` reaches it in every configuration,
    /// since inotify fault recovery learns protection-key use from it
    /// (`passthru_opt_intercepts_the_protection_key_calls`). Without
    /// `--passthru-opt` every call is delivered anyway.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn protection_changes_reach_detcore_where_the_exclusive_scan_runs() {
        let protection = [Sysno::mprotect, Sysno::pkey_mprotect];
        for recordreplay_modes in [false, true] {
            for host_task_reads_reach_guest_threads in [false, true] {
                for tool_shares_guest_descriptor_table in [false, true] {
                    for passthru_opt in [false, true] {
                        let mut config = Config {
                            recordreplay_modes,
                            ..strict_config(passthru_opt)
                        };
                        config.backend.host_task_reads_reach_guest_threads =
                            host_task_reads_reach_guest_threads;
                        config.backend.tool_shares_guest_descriptor_table =
                            tool_shares_guest_descriptor_table;
                        let scans = host_task_reads_reach_guest_threads
                            && !tool_shares_guest_descriptor_table
                            && !recordreplay_modes;
                        assert_eq!(crate::store_exclusive::reads_guest_tasks(&config), scans);
                        let delivered: Vec<Sysno> = <Detcore as Tool>::subscriptions(&config)
                            .iter_syscalls()
                            .collect();
                        for sysno in protection {
                            let expected = scans || !passthru_opt || sysno == Sysno::pkey_mprotect;
                            assert_eq!(
                                delivered.contains(&sysno),
                                expected,
                                "{sysno}: passthru_opt={passthru_opt} \
                                 recordreplay_modes={recordreplay_modes} \
                                 host_task_reads={host_task_reads_reach_guest_threads} \
                                 shared_table={tool_shares_guest_descriptor_table}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Detcore declares the serialized-execution contract only where it holds:
    /// threads sequentialized, and both seccomp-filter routes intercepted and
    /// refused.
    #[test]
    fn serialized_execution_is_declared_only_where_detcore_enforces_it() {
        let enforces = <Detcore as Tool>::enforces_serialized_execution;
        for passthru_opt in [false, true] {
            let config = strict_config(passthru_opt);
            let subscriptions = <Detcore as Tool>::subscriptions(&config);
            for sysno in [Sysno::seccomp, Sysno::prctl] {
                assert!(
                    subscriptions.iter_syscalls().any(|s| s == sysno),
                    "passthru_opt={passthru_opt}: {sysno} must reach its refusal"
                );
            }
            assert!(enforces(&config), "passthru_opt={passthru_opt}");
        }
        assert!(!enforces(&Config {
            sequentialize_threads: false,
            ..strict_config(false)
        }));
        // The refusals themselves are pinned in `syscalls::misc`'s tests.
    }

    #[test]
    fn passthru_opt_uses_the_partial_subscription_set() {
        let subscriptions = <Detcore as Tool>::subscriptions(&strict_config(true));

        assert_ne!(subscriptions, Subscription::all());
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::clock_gettime)
        );
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::rt_sigsuspend)
        );
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::ppoll)
        );
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::madvise)
        );
        // x86_64 only: arch_prctl is an x86 syscall.
        #[cfg(target_arch = "x86_64")]
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::arch_prctl)
        );
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::writev)
        );
        for sysno in [
            Sysno::read,
            Sysno::write,
            Sysno::pread64,
            Sysno::pwrite64,
            Sysno::readv,
            Sysno::writev,
            Sysno::preadv,
            Sysno::preadv2,
            Sysno::pwritev,
            Sysno::pwritev2,
            Sysno::prctl,
        ] {
            assert!(
                subscriptions
                    .iter_syscalls()
                    .any(|subscribed| subscribed == sysno),
                "timer-slack mediation requires {sysno:?}"
            );
        }
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::pwrite64)
        );
        assert!(
            subscriptions
                .iter_syscalls()
                .any(|sysno| sysno == Sysno::pidfd_open)
        );
    }
}

#[cfg(test)]
mod rcb_overshoot_tests {
    use std::fmt::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

    use reverie::TimerSchedule;
    use tracing::Event;
    use tracing::Id;
    use tracing::Level;
    use tracing::Metadata;
    use tracing::Subscriber;
    use tracing::field::Field;
    use tracing::field::Visit;
    use tracing::span::Attributes;
    use tracing::span::Record;
    use tracing::subscriber::with_default;

    use super::Config;
    use super::InstructionOffset;
    use super::KeptTimer;
    use super::ReplayTimer;
    use super::ThreadState;
    use super::kept_timer_schedule;
    use super::rcb_timer_overshot;
    use super::rearm_kept_timer;
    use super::replay_timer_target;
    use super::report_rcb_overshoot;

    struct ErrorSubscriber(Arc<Mutex<Option<String>>>);

    struct EventVisitor(String);

    impl Visit for EventVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            let _ = write!(self.0, "{}={:?}", field.name(), value);
        }
    }

    impl Subscriber for ErrorSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() == Level::ERROR
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::ERROR {
                let mut visitor = EventVisitor(String::new());
                event.record(&mut visitor);
                *self.0.lock().unwrap() = Some(visitor.0);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn default_overshoot_policy_emits_error_and_returns() {
        let _lock = crate::skid_overshoots::tests::lock_global_skid_overshoots();
        let _ = crate::skid_overshoots::take_skid_overshoots();
        let error = Arc::new(Mutex::new(None));
        with_default(ErrorSubscriber(error.clone()), || {
            report_rcb_overshoot(false, reverie::Tid::from_raw(5), 16_210, 16_249, 139, 100);
        });

        let error = error.lock().unwrap().take().expect("missing ERROR event");
        assert!(error.contains(reverie::SKID_OVERSHOOT_MARKER), "{error}");
        assert!(error.contains("PMU RCB overshoot"), "{error}");
        assert!(error.contains("16249"), "{error}");
        assert!(error.contains("139"), "{error}");
        assert!(error.contains("100"), "{error}");
        assert!(error.contains("tid=5 rcb_target=16210"), "{error}");
        assert_eq!(
            reverie::take_skid_overshoot_count(),
            1,
            "the log-and-continue path must feed the supervisor's structural count"
        );
        let reports = crate::skid_overshoots::take_rcb_overshoot_reports();
        assert_eq!(
            reports.kept,
            [crate::skid_overshoots::RcbOvershootReport {
                tid: reverie::Tid::from_raw(5),
                rcb_target: 16_210,
            }]
        );
    }

    /// Reverie's late-delivery guard records an event with its detail before
    /// the Tool's timer callback, whose prehook reports it again.
    fn reverie_reports_late_delivery(tid: i32, rcb_target: u64, rcb_actual: u64) {
        reverie::record_skid_overshoot();
        reverie::record_skid_overshoot_detail(reverie::SkidOvershootDetail {
            tid: reverie::Tid::from_raw(tid),
            kind: reverie::SkidOvershootKind::DeliveredLate,
            rcb_actual,
            rcb_target,
            overflow_point: Some(rcb_target),
            overflow_recorded: Some(true),
            sample_age_ns: None,
        });
    }

    /// The prehook's report of an event its thread `tid` ran past: due at
    /// `rcb_target`, found at `clock_value`. That the two sites name the same
    /// target for one event is what the CLI test
    /// `a_skid_overshoot_without_strict_is_refused_and_counted_in_the_summary`
    /// checks against a real run.
    fn detcore_reports(tid: i32, rcb_target: u64, clock_value: u64) {
        report_rcb_overshoot(
            false,
            reverie::Tid::from_raw(tid),
            rcb_target,
            clock_value,
            clock_value - (rcb_target - 500),
            500,
        );
    }

    #[test]
    fn both_sites_reporting_one_event_count_one_event() {
        let _lock = crate::skid_overshoots::tests::lock_global_skid_overshoots();
        let _ = crate::skid_overshoots::take_skid_overshoots();
        // Late delivery: Reverie first, then Detcore's timer-callback prehook.
        reverie_reports_late_delivery(5, 19_786_922, 19_786_961);
        detcore_reports(5, 19_786_922, 19_786_961);
        let (counts, details) = crate::skid_overshoots::take_skid_overshoots();
        assert_eq!((counts.events, counts.reports), (1, 2));
        assert_eq!(details.len(), 1);
        // An event another stop overtook: Detcore's prehook first, then
        // Reverie when the stop is settled after the callback.
        detcore_reports(7, 1_500, 1_600);
        reverie::record_skid_overshoot();
        reverie::record_skid_overshoot_detail(reverie::SkidOvershootDetail {
            tid: reverie::Tid::from_raw(7),
            kind: reverie::SkidOvershootKind::Missed {
                by: "Seccomp stop".to_owned(),
                notification_queued: false,
            },
            rcb_actual: 1_600,
            rcb_target: 1_500,
            overflow_point: Some(1_500),
            overflow_recorded: Some(false),
            sample_age_ns: None,
        });
        let (counts, _) = crate::skid_overshoots::take_skid_overshoots();
        assert_eq!((counts.events, counts.reports), (1, 2));
    }

    #[test]
    fn a_detection_only_detcore_made_counts_one_event() {
        let _lock = crate::skid_overshoots::tests::lock_global_skid_overshoots();
        let _ = crate::skid_overshoots::take_skid_overshoots();
        detcore_reports(5, 1_500, 1_600);
        let counts = crate::skid_overshoots::skid_overshoot_counts();
        assert_eq!((counts.events, counts.reports), (1, 1));
        let (taken, _) = crate::skid_overshoots::take_skid_overshoots();
        assert_eq!(taken, counts, "a read leaves the counts to the take");
    }

    #[test]
    fn two_events_reported_by_both_sites_count_two_events() {
        let _lock = crate::skid_overshoots::tests::lock_global_skid_overshoots();
        let _ = crate::skid_overshoots::take_skid_overshoots();
        reverie_reports_late_delivery(5, 1_500, 1_510);
        detcore_reports(5, 1_500, 1_510);
        reverie_reports_late_delivery(6, 1_500, 1_520);
        detcore_reports(6, 1_500, 1_520);
        let read = crate::skid_overshoots::skid_overshoot_counts();
        assert_eq!((read.events, read.reports), (2, 4));
        let (counts, details) = crate::skid_overshoots::take_skid_overshoots();
        assert_eq!(counts, read);
        assert_eq!(details.len(), 2, "the read put the details back in order");
        assert_eq!(details[0].tid, reverie::Tid::from_raw(5));
        assert_eq!(
            crate::skid_overshoots::take_skid_overshoots().0,
            crate::skid_overshoots::SkidOvershootCounts::default()
        );
    }

    /// A timer a dropped signal's stop cancelled is armed again for the same
    /// point: the same branch target and steps while the clock is short of
    /// the target, and no point the clock can name once it is not.
    #[test]
    fn a_kept_timer_reaches_the_same_instruction_offset() {
        let offset = InstructionOffset {
            rcb_target: 150,
            instructions: 3,
        };
        assert!(matches!(
            kept_timer_schedule(100, 50, Some(offset), 120),
            KeptTimer::Rearm(TimerSchedule::RcbsAndInstructions(30, 3))
        ));
        for now in [150, 152] {
            assert!(matches!(
                kept_timer_schedule(100, 50, Some(offset), now),
                KeptTimer::InsideOffset { target: 150 }
            ));
        }
        assert!(matches!(
            kept_timer_schedule(100, 50, None, 120),
            KeptTimer::Rearm(TimerSchedule::Rcbs(30))
        ));
        assert!(matches!(
            kept_timer_schedule(100, 50, None, 151),
            KeptTimer::Rearm(TimerSchedule::Rcbs(1))
        ));
    }

    /// The thread's armed offset and last timer after a dropped signal's
    /// stop are the re-armed timer's: armed again for the same target and
    /// steps, it keeps both; re-armed inside its steps, for one branch and no
    /// steps, it has no offset, so the batch that timer ends records none,
    /// takes no step-precise event and gets no step allowance, and its last
    /// timer is the one branch it is armed for. Before, the stale offset
    /// stayed on the one-branch timer.
    #[test]
    fn a_kept_timer_rearmed_inside_its_steps_leaves_no_armed_offset() {
        let offset = InstructionOffset {
            rcb_target: 150,
            instructions: 3,
        };
        let config = Config::default();
        let mut thread = ThreadState::new(crate::types::DetPid::from_raw(3), &config, ());
        thread.committed_clock_value = 100;
        thread.last_rcb_timer = Some(50);
        thread.armed_instruction_offset = Some(offset);
        let kept = kept_timer_schedule(100, 50, Some(offset), 120);
        assert!(matches!(
            rearm_kept_timer(&mut thread, kept, 120),
            TimerSchedule::RcbsAndInstructions(30, 3)
        ));
        assert_eq!(thread.armed_instruction_offset, Some(offset));
        assert_eq!(thread.last_rcb_timer, Some(50));
        let kept = kept_timer_schedule(100, 50, Some(offset), 152);
        assert!(matches!(
            rearm_kept_timer(&mut thread, kept, 152),
            TimerSchedule::Rcbs(1)
        ));
        assert_eq!(thread.armed_instruction_offset, None);
        // The one-branch timer's point, 153, is 53 branches past the clock
        // value of the last handler.
        assert_eq!(thread.last_rcb_timer, Some(53));
    }

    /// A replayed timeslice with a recorded offset is armed at the recorded
    /// branch target while the clock is short of it; at or past it the
    /// recorded point cannot be reached, so the hook fails closed instead of
    /// arming it. A timeslice without an offset keeps its recorded end.
    #[test]
    fn a_replay_inside_a_recorded_offset_is_not_armed_there() {
        let offset = InstructionOffset {
            rcb_target: 150,
            instructions: 3,
        };
        assert_eq!(
            replay_timer_target(Some(offset), 152, 149),
            ReplayTimer::Recorded(150)
        );
        for current in [150, 151] {
            assert_eq!(
                replay_timer_target(Some(offset), 152, current),
                ReplayTimer::InsideOffset(offset)
            );
        }
        // Within straight-line code the recorded end is the target itself.
        assert_eq!(
            replay_timer_target(Some(offset), 150, 149),
            ReplayTimer::Recorded(150)
        );
        assert_eq!(
            replay_timer_target(Some(offset), 150, 150),
            ReplayTimer::InsideOffset(offset)
        );
        assert_eq!(
            replay_timer_target(None, 152, 151),
            ReplayTimer::Recorded(152)
        );
    }

    #[test]
    fn exact_rcb_timer_hit_is_not_an_overshoot() {
        assert!(!rcb_timer_overshot(100, 100, 0));
        assert!(!rcb_timer_overshot(99, 100, 0));
        assert!(rcb_timer_overshot(101, 100, 0));
        // A timer armed 3 steps past its target may retire up to 3 more
        // branches, one per step, and no more.
        assert!(!rcb_timer_overshot(103, 100, 3));
        assert!(rcb_timer_overshot(104, 100, 3));
        assert!(!rcb_timer_overshot(u64::MAX, u64::MAX - 1, 3));
    }

    #[test]
    #[should_panic(expected = "PMU RCB overshoot")]
    fn opt_in_overshoot_policy_panics() {
        report_rcb_overshoot(true, reverie::Tid::from_raw(5), 16_210, 16_249, 139, 100);
    }
}

#[cfg(test)]
mod timeslice_timer_tests {
    use super::*;

    /// A dropped signal's stop re-requests the timer event for the point the
    /// last handler armed, whenever the host-timed stop came: before it, the
    /// remaining branches; at or past it, at once
    /// (https://github.com/rrnewton/hermit/issues/4304).
    #[test]
    fn a_kept_timer_aims_at_the_armed_point() {
        assert_eq!(kept_timer_rcbs(1_000, 500, 1_000), 500);
        assert_eq!(kept_timer_rcbs(1_000, 500, 1_200), 300);
        assert_eq!(kept_timer_rcbs(1_000, 500, 1_499), 1);
        assert_eq!(kept_timer_rcbs(1_000, 500, 1_500), 1);
        assert_eq!(kept_timer_rcbs(1_000, 500, 40_000_000_000), 1);
        assert_eq!(kept_timer_rcbs(u64::MAX - 10, 500, u64::MAX - 5), 5);
    }

    #[test]
    fn manual_interrupts_can_shorten_but_not_extend_maximum() {
        assert_eq!(choose_rcb_timer(100, 100, Some(150)), (50, false));
        assert_eq!(choose_rcb_timer(100, 100, Some(250)), (100, true));
        assert_eq!(choose_rcb_timer(100, 100, None), (100, true));
    }

    #[test]
    fn pmu_duration_conversion_applies_clock_multiplier() {
        let duration = crate::types::LogicalTime::from_nanos(100);
        assert_eq!(duration.into_rcbs_with_multiplier(2.0), 5);
        assert_eq!(duration.into_rcbs_with_multiplier(0.5), 20);
        assert_eq!(
            crate::types::LogicalTime::from_nanos(101).into_rcbs_with_multiplier(2.0),
            5
        );
    }

    #[test]
    #[should_panic(expected = "max_timeslice must be at least one RCB")]
    fn detcore_constructor_validates_programmatic_config() {
        let config = Config {
            max_timeslice: std::num::NonZeroU64::new(1),
            ..Default::default()
        };

        let _ = <Detcore as Tool>::new(Pid::from_raw(1), &config);
    }
}

/// [`Detcore::replay_allows_stopless_end`] for a run that replays a
/// schedule (`schedule_replay`) or not: whether a lone thread may take its
/// slice end at branch `end` without a stop. The post-hook asks before it
/// arms an end, and the catch-up after a skipped end asks again for the end
/// it leaves armed (`Detcore::catch_up_lone_slice_ends`'s last step), so both
/// refuse alike.
fn stopless_end_allowed<U>(schedule_replay: bool, thread_state: &ThreadState<U>, end: u64) -> bool {
    if thread_state
        .preemption_points
        .as_ref()
        .is_some_and(|points| points.has_chaos_epochs() || points.has_instruction_offsets())
    {
        return false;
    }
    if schedule_replay {
        return thread_state.replayed_stopless_end == Some(end);
    }
    thread_state
        .replay_rcb_end
        .is_none_or(|recorded| recorded == end)
}

#[cfg(test)]
mod stopless_end_permission_tests {
    use super::*;
    use crate::preemptions::ThreadHistory;
    use crate::resources::ChaosEpochTransition;
    use crate::types::RcbTimeMultiplier;

    /// A replay lets a lone thread take a slice end without a stop only at
    /// the end its record allows, at that exact branch count:
    /// - a preemption replay at its recorded end (`replay_rcb_end`), or past
    ///   the record, and not one branch before or after it;
    /// - a schedule replay only at an end its recording took without a stop
    ///   (`replayed_stopless_end`), and never where the recording stopped;
    /// - neither, when the record carries per-thread chaos rates, which a
    ///   slice end installs.
    #[test]
    fn a_replay_allows_a_stopless_end_only_where_its_record_does() {
        let config = Config::default();
        let mut thread = ThreadState::new(DetPid::from_raw(5), &config, ());
        assert!(stopless_end_allowed(false, &thread, 100), "past the record");
        assert!(!stopless_end_allowed(true, &thread, 100), "no marked end");

        thread.replay_rcb_end = Some(100);
        assert!(stopless_end_allowed(false, &thread, 100));
        assert!(!stopless_end_allowed(false, &thread, 99));
        assert!(!stopless_end_allowed(false, &thread, 101));

        thread.replayed_stopless_end = Some(100);
        assert!(stopless_end_allowed(true, &thread, 100));
        assert!(!stopless_end_allowed(true, &thread, 99));
        assert!(!stopless_end_allowed(true, &thread, 101));

        thread.preemption_points = Some(
            ThreadHistory::new()
                .with_chaos_epochs(vec![ChaosEpochTransition {
                    logical_time: LogicalTime::ZERO,
                    epoch: 1,
                    factor: RcbTimeMultiplier::from_f64(2.0),
                }])
                .into_iter(),
        );
        assert!(!stopless_end_allowed(false, &thread, 100), "chaos rates");
        assert!(!stopless_end_allowed(true, &thread, 100), "chaos rates");
    }

    /// A preemption replay of a thread whose recorded ends hold an
    /// instruction offset takes none of them without a stop, even at its
    /// recorded end: the offset is stepped from a stop at the branch target.
    /// The same record without the offset allows that end, as the control.
    #[test]
    fn a_replay_of_instruction_offset_rows_takes_no_stopless_end() {
        use crate::preemptions::InstructionOffset;
        let config = Config::default();
        let mut thread = ThreadState::new(DetPid::from_raw(5), &config, ());
        thread.replay_rcb_end = Some(100);
        let rows = |offset: Option<InstructionOffset>| {
            Some(
                ThreadHistory::new()
                    .with_preemption_instruction_offsets(vec![offset])
                    .into_iter(),
            )
        };
        thread.preemption_points = rows(None);
        assert!(stopless_end_allowed(false, &thread, 100), "no offset");
        thread.preemption_points = rows(Some(InstructionOffset {
            rcb_target: 100,
            instructions: 4,
        }));
        assert!(!stopless_end_allowed(false, &thread, 100), "an offset row");
        assert!(!stopless_end_allowed(false, &thread, 101), "an offset row");
        thread.replayed_stopless_end = Some(100);
        assert!(!stopless_end_allowed(true, &thread, 100), "an offset row");
    }
}

#[cfg(test)]
mod process_tree_guest_clock_tests {
    use super::*;

    #[test]
    fn forked_process_shares_guest_clock_domain() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let mut parent = ThreadState::new(DetPid::from_raw(1), &config, ());
        parent.clone_flags = Some(CloneFlags::empty());

        let child = <Detcore as Tool>::init_thread_state(
            &tool,
            Tid::from_raw(2),
            Some((Tid::from_raw(1), &parent)),
        );

        assert!(Arc::ptr_eq(&parent.guest_clock, &child.guest_clock));
    }
}

#[cfg(test)]
mod process_files_tests {
    use super::*;

    fn child(
        tool: &Detcore,
        parent: &mut ThreadState<()>,
        tid: i32,
        clone_flags: CloneFlags,
    ) -> ThreadState<()> {
        parent.clone_flags = Some(clone_flags);
        let mut child = <Detcore as Tool>::init_thread_state(
            tool,
            Tid::from_raw(tid),
            Some((Tid::from_raw(parent.dettid.as_raw()), parent)),
        );
        child.detpid = Some(if clone_flags.contains(CloneFlags::CLONE_THREAD) {
            parent.detpid.unwrap()
        } else {
            DetPid::from_raw(tid)
        });
        child
    }

    /// The table a thread group's leader holds, which procfs reads for the
    /// process's descriptor links, is known to every thread of the group,
    /// through every way a table is made: the root's, a thread's shared or
    /// own, a forked process's, a process made with `CLONE_FILES` (whose
    /// table was made for another process) and its threads, and the table an
    /// exec gives a thread that did not lead its process.
    #[test]
    fn every_thread_knows_the_table_its_process_holds() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let thread = CloneFlags::CLONE_VM
            | CloneFlags::CLONE_FS
            | CloneFlags::CLONE_FILES
            | CloneFlags::CLONE_SIGHAND
            | CloneFlags::CLONE_THREAD;
        let mut root = ThreadState::new(DetPid::from_raw(3), &config, ());
        root.detpid = Some(DetPid::from_raw(3));
        assert!(root.holds_process_files());

        // A thread that shares the leader's table holds it; one cloned
        // without CLONE_FILES holds its own.
        let shared = child(&tool, &mut root, 4, thread);
        assert_eq!(shared.process_files, root.process_files);
        assert!(shared.holds_process_files());
        let split = child(&tool, &mut root, 5, thread - CloneFlags::CLONE_FILES);
        assert_eq!(split.process_files, root.process_files);
        assert!(!split.holds_process_files());

        // A forked process holds its copy; its creator's group is unchanged.
        let mut forked = child(&tool, &mut root, 6, CloneFlags::empty());
        assert_ne!(forked.process_files, root.process_files);
        assert!(forked.holds_process_files());
        assert_eq!(root.process_files, Some(root.files_id()));

        // A process made with CLONE_FILES shares its creator's table, made
        // for that creator, and leads a group of its own: its thread holds
        // the process's table although the table's creator is neither the
        // thread nor its leader.
        let mut shares_files = child(&tool, &mut forked, 7, CloneFlags::CLONE_FILES);
        assert_eq!(shares_files.files_id(), forked.files_id());
        assert_eq!(shares_files.process_files, Some(forked.files_id()));
        let its_thread = child(&tool, &mut shares_files, 8, thread);
        assert_ne!(its_thread.files_id().creator(), DetPid::from_raw(7));
        assert!(its_thread.holds_process_files());

        // A thread that did not lead its process execs, as handle_execveat
        // gives it its new table: the new table is the process's, and a
        // thread the new image creates holds it. A failed exec restores
        // both.
        let mut worker = child(&tool, &mut root, 9, thread);
        let old_metadata = Arc::clone(&worker.file_metadata);
        let old_process_files = worker.process_files;
        let new_metadata = worker.file_metadata.lock().unwrap().for_exec(worker.dettid);
        worker.file_metadata = Arc::new(Mutex::new(new_metadata));
        worker.adopt_process_files();
        assert_eq!(worker.files_id().creator(), DetPid::from_raw(9));
        assert!(worker.holds_process_files());
        assert_ne!(worker.process_files, root.process_files);
        assert_eq!(root.process_files, Some(root.files_id()));
        let after_exec = child(&tool, &mut worker, 10, thread);
        assert!(after_exec.holds_process_files());
        worker.file_metadata = old_metadata;
        worker.process_files = old_process_files;
        assert_eq!(worker.process_files, root.process_files);
        assert!(worker.holds_process_files());
    }
}

#[cfg(test)]
mod child_rng_identity_tests {
    use super::*;

    fn child_state(
        tool: &Detcore,
        parent: &mut ThreadState<()>,
        host_tid: i32,
        clone_flags: CloneFlags,
    ) -> ThreadState<()> {
        parent.clone_flags = Some(clone_flags);
        <Detcore as Tool>::init_thread_state(
            tool,
            Tid::from_raw(host_tid),
            Some((Tid::from_raw(parent.dettid.as_raw()), parent)),
        )
    }

    fn rng_sample(child: &ThreadState<()>) -> [u64; 4] {
        let mut rng = child.prng.clone();
        std::array::from_fn(|_| rng.random())
    }

    fn chaos_rng_sample(child: &ThreadState<()>) -> [u64; 4] {
        let mut rng = child.chaos_prng.clone();
        std::array::from_fn(|_| rng.random())
    }

    #[test]
    fn common_child_rng_identity_ignores_backend_tid_for_every_clone_shape() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        for (label, clone_flags) in [
            ("fork", CloneFlags::empty()),
            ("vfork", CloneFlags::CLONE_VM | CloneFlags::CLONE_VFORK),
            ("clone-process", CloneFlags::CLONE_VM),
            (
                "clone-thread",
                CloneFlags::CLONE_VM | CloneFlags::CLONE_THREAD,
            ),
        ] {
            let mut low_tid_parent = ThreadState::new(DetPid::from_raw(1), &config, ());
            let mut high_tid_parent = ThreadState::new(DetPid::from_raw(1), &config, ());
            let low_tid_child = child_state(&tool, &mut low_tid_parent, 2, clone_flags);
            let high_tid_child = child_state(&tool, &mut high_tid_parent, 42_002, clone_flags);

            assert_eq!(format!("{}", low_tid_child.pedigree), "C", "{label}");
            assert_eq!(low_tid_child.dettid.as_raw(), 2, "{label}");
            assert_eq!(high_tid_child.dettid.as_raw(), 42_002, "{label}");
            assert_eq!(
                rng_sample(&low_tid_child),
                rng_sample(&high_tid_child),
                "{label} child RNG depended on the backend Tid"
            );
            assert_eq!(
                chaos_rng_sample(&low_tid_child),
                chaos_rng_sample(&high_tid_child),
                "{label} child chaos RNG depended on the backend Tid"
            );
            assert_ne!(
                rng_sample(&low_tid_child),
                chaos_rng_sample(&low_tid_child),
                "{label} child guest and chaos RNG streams were coupled"
            );
        }
    }

    #[test]
    fn serialized_siblings_receive_distinct_child_rng_streams() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let mut parent = ThreadState::new(DetPid::from_raw(1), &config, ());

        let first = child_state(&tool, &mut parent, 2, CloneFlags::empty());
        let first_pedigree = parent.pedigree.fork_mut();
        assert_eq!(format!("{}", first.pedigree), format!("{first_pedigree}"));
        let second = child_state(&tool, &mut parent, 3, CloneFlags::empty());

        assert_eq!(format!("{}", second.pedigree), "PC");
        assert_ne!(rng_sample(&first), rng_sample(&second));
    }
}

#[cfg(test)]
mod thread_exit_identity_tests {
    use super::*;

    #[test]
    fn initialized_thread_exit_identity_is_preserved() {
        let thread_detpid = DetPid::from_raw(41);
        let process_detpid = DetPid::from_raw(7);
        assert_eq!(
            select_thread_exit_detpid(Some(thread_detpid), process_detpid),
            (thread_detpid, false)
        );
    }

    #[test]
    fn missing_thread_exit_identity_uses_process_identity() {
        let process_detpid = DetPid::from_raw(7);
        assert_eq!(
            select_thread_exit_detpid(None, process_detpid),
            (process_detpid, true)
        );
    }
}

#[cfg(test)]
mod thread_start_identity_tests {
    use super::*;

    #[test]
    fn backend_process_identity_is_preserved() {
        let backend_detpid = DetPid::from_raw(3);
        assert_eq!(
            select_thread_start_detpid(Some(backend_detpid), Pid::from_raw(42_001)),
            backend_detpid
        );
        assert_eq!(
            select_thread_start_detpid(None, Pid::from_raw(42_001)),
            DetPid::from_raw(42_001)
        );
    }

    #[test]
    fn root_thread_uses_deterministic_process_identity() {
        let detpid = DetPid::from_raw(3);
        for past_first_execve in [false, true] {
            assert!(thread_start_needs_registration(
                true,
                past_first_execve,
                DetTid::from_raw(3),
                detpid
            ));
            for is_root_process in [false, true] {
                assert!(!thread_start_needs_registration(
                    is_root_process,
                    past_first_execve,
                    DetTid::from_raw(4),
                    detpid
                ));
            }
        }
        assert!(thread_start_needs_registration(
            false,
            false,
            DetTid::from_raw(3),
            detpid
        ));
        assert!(!thread_start_needs_registration(
            false,
            true,
            DetTid::from_raw(3),
            detpid
        ));
    }
}

#[cfg(test)]
mod thread_cpu_time_tests {
    use super::*;

    #[test]
    fn cloned_threads_and_processes_keep_absolute_time_without_inheriting_work() {
        for clone_flags in [
            CloneFlags::CLONE_THREAD,
            CloneFlags::empty(),
            CloneFlags::CLONE_VFORK | CloneFlags::CLONE_VM,
        ] {
            let config = Config::default();
            let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
            let mut parent = ThreadState::new(DetPid::from_raw(1), &config, ());
            parent.thread_logical_time.add_rcbs(7);
            parent.thread_logical_time.add_syscall_with_cost(101);
            parent.clone_flags = Some(clone_flags);
            let child = <Detcore as Tool>::init_thread_state(
                &tool,
                Tid::from_raw(2),
                Some((Tid::from_raw(1), &parent)),
            );
            assert_eq!(
                child.thread_logical_time.as_nanos(),
                parent.thread_logical_time.as_nanos()
            );
            assert_eq!(
                child.thread_logical_time.inherited_nanos(),
                LogicalTime::from_nanos(171)
            );
            let mut global = GlobalTime::new(&config);
            let epoch = global.as_nanos();
            for thread in [&parent, &child] {
                global.update_global_time(
                    thread.dettid,
                    thread.thread_logical_time.as_nanos(),
                    thread.thread_logical_time.inherited_nanos(),
                );
            }
            assert_eq!(global.as_nanos(), epoch + LogicalTime::from_nanos(171));
        }
    }

    #[test]
    fn cloned_thread_and_fork_child_start_with_zero_thread_cpu() {
        for clone_flags in [CloneFlags::CLONE_THREAD, CloneFlags::empty()] {
            let config = Config::default();
            let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
            let mut parent = ThreadState::new(DetPid::from_raw(1), &config, ());

            // Give the parent nonzero CPU before the child exists. The child's
            // absolute logical clock inherits this position for scheduler
            // ordering, but Linux per-thread CPU accounting must not.
            parent.thread_logical_time.add_rcbs(200);
            parent.thread_logical_time.add_syscall();
            parent.clone_flags = Some(clone_flags);

            let mut child = <Detcore as Tool>::init_thread_state(
                &tool,
                Tid::from_raw(2),
                Some((Tid::from_raw(1), &parent)),
            );
            assert_eq!(
                child.thread_cpu_time(),
                (LogicalTime::ZERO, LogicalTime::ZERO),
                "clone flags {clone_flags:?} inherited pre-creation CPU"
            );

            child.thread_logical_time.add_rcbs(4);
            child.thread_logical_time.add_syscall();
            let (user, system) = child.thread_cpu_time();
            assert!(user > LogicalTime::ZERO);
            assert!(system > LogicalTime::ZERO);
            assert!(user < parent.thread_logical_time.user_cpu_time());
            assert!(system <= parent.thread_logical_time.system_cpu_time());
        }
    }

    /// Another thread's CPU clock reads its process's per-thread table: a
    /// thread's own time as of its last accounting, zero before it has run,
    /// and nothing once it has exited, while its time stays in the process
    /// total. A fork child keeps a table of its own.
    #[test]
    fn the_per_thread_table_follows_each_threads_accounting() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let mut parent = ThreadState::new(DetPid::from_raw(1), &config, ());
        parent.thread_logical_time.add_rcbs(30);
        parent.thread_logical_time.add_syscall_with_cost(700);
        let zero = (LogicalTime::ZERO, LogicalTime::ZERO);
        let new_child = |parent: &mut ThreadState<()>, tid: i32, flags: CloneFlags| {
            parent.clone_flags = Some(flags);
            let child = <Detcore as Tool>::init_thread_state(
                &tool,
                Tid::from_raw(tid),
                Some((Tid::from_raw(1), &*parent)),
            );
            parent.clone_flags = None;
            child
        };
        let mut thread = new_child(&mut parent, 2, CloneFlags::CLONE_THREAD);
        let mut fork = new_child(&mut parent, 3, CloneFlags::empty());
        let thread_id = DetPid::from_raw(2);
        let fork_id = DetPid::from_raw(3);
        assert_eq!(parent.sibling_cpu_time(thread_id), zero);

        thread.thread_logical_time.add_rcbs(5);
        thread.thread_logical_time.add_syscall_with_cost(90);
        thread.account_process_cpu_time();
        let accounted = thread.thread_cpu_time();
        assert!(accounted.0 > LogicalTime::ZERO && accounted.1 > LogicalTime::ZERO);
        assert_eq!(parent.sibling_cpu_time(thread_id), accounted);
        assert_eq!(thread.sibling_cpu_time(DetPid::from_raw(1)), zero);

        // Work not yet accounted is not seen.
        thread.thread_logical_time.add_rcbs(1_000);
        assert_eq!(parent.sibling_cpu_time(thread_id), accounted);

        fork.thread_logical_time.add_syscall_with_cost(4_000);
        fork.account_process_cpu_time();
        assert_eq!(parent.sibling_cpu_time(fork_id), zero);

        let own = parent.thread_cpu_time();
        let total = parent.process_cpu_time();
        assert_eq!(total.user, own.0 + accounted.0);
        assert_eq!(total.system, own.1 + accounted.1);
        assert_eq!(parent.sibling_cpu_time(DetPid::from_raw(1)), own);

        thread.account_process_cpu_time();
        thread.release_thread_cpu_time_at_exit(thread_id, DetPid::from_raw(1));
        let exited = thread.thread_cpu_time();
        assert_eq!(parent.sibling_cpu_time(thread_id), zero);
        let total = parent.process_cpu_time();
        assert_eq!(total.user, own.0 + exited.0);
        assert_eq!(total.system, own.1 + exited.1);
    }

    /// A leader that exits before its threads stays a zombie whose thread
    /// clock reads its final time, not zero, as Linux's does
    /// (`pid_for_clock` still finds it, and `posix_cpu_clock_get` samples the
    /// exited task): its entry outlives its exit, while a non-leader's goes.
    #[test]
    fn an_exited_leaders_clock_keeps_its_final_time() {
        let config = Config::default();
        let tool = <Detcore as Tool>::new(Pid::from_raw(1), &config);
        let mut leader = ThreadState::new(DetPid::from_raw(1), &config, ());
        leader.detpid = Some(DetPid::from_raw(1));
        leader.clone_flags = Some(CloneFlags::CLONE_THREAD);
        let sibling = <Detcore as Tool>::init_thread_state(
            &tool,
            Tid::from_raw(2),
            Some((Tid::from_raw(1), &leader)),
        );
        leader.clone_flags = None;
        leader.thread_logical_time.add_rcbs(40);
        leader.thread_logical_time.add_syscall_with_cost(600);
        leader.account_process_cpu_time();
        let last = leader.thread_cpu_time();
        assert!(last.0 > LogicalTime::ZERO && last.1 > LogicalTime::ZERO);
        let leader_id = DetPid::from_raw(1);

        leader.release_thread_cpu_time_at_exit(leader_id, leader_id);
        assert_eq!(sibling.sibling_cpu_time(leader_id), last);
        assert_eq!(sibling.sibling_cpu_time(leader_id), last);
    }
}

/// Regression tests for <https://github.com/rrnewton/hermit/issues/3153>: a
/// failed syscall must not render an output buffer the kernel never wrote.
///
/// Each buffer is pre-filled with sentinel values standing in for the
/// uninitialized guest stack the issue observed, and the rendering is checked
/// through the same `finish syscall` format the DETLOG line uses.
#[cfg(test)]
mod finished_syscall_display_tests {
    use std::ffi::CString;

    use reverie::syscalls::AddrMut;
    use reverie::syscalls::AtFlags;
    use reverie::syscalls::ClockGettime;
    use reverie::syscalls::ClockId;
    use reverie::syscalls::Fstatat;
    use reverie::syscalls::Gettimeofday;
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::PathPtr;
    use reverie::syscalls::StatPtr;
    use reverie::syscalls::Statx;
    use reverie::syscalls::StatxMask;
    use reverie::syscalls::StatxPtr;
    use reverie::syscalls::Timespec;
    use reverie::syscalls::TimespecMutPtr;
    use reverie::syscalls::Timeval;
    use reverie::syscalls::TimevalMutPtr;

    use super::*;

    /// A value no real `st_size` or timestamp in these tests can take.
    const SENTINEL: i64 = 0x5EED_0BAD_F00D;

    /// Render exactly what the `finish syscall` DETLOG line renders.
    fn finish_line(syscall: &Syscall, result: Result<i64, Error>) -> String {
        let memory = LocalMemory::new();
        format!(
            "{} = {:?}",
            display_syscall_finished(syscall, &memory, &result),
            result
        )
    }

    fn sentinel_stat() -> libc::stat {
        // SAFETY: all-zero is a valid `struct stat`.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        stat.st_mode = libc::S_IFREG | 0o644;
        stat.st_size = SENTINEL;
        stat
    }

    fn sentinel_statx() -> reverie::syscalls::linux_abi::Statx {
        // SAFETY: all-zero is a valid `struct statx`.
        let mut statx: reverie::syscalls::linux_abi::Statx = unsafe { std::mem::zeroed() };
        statx.stx_mode = (libc::S_IFREG | 0o644) as u16;
        statx.stx_size = SENTINEL as u64;
        statx
    }

    /// `fstatat`, which x86_64 numbers as `newfstatat`.
    fn newfstatat(path: &CString, stat: &libc::stat) -> Syscall {
        crate::arch::fstatat_syscall(
            Fstatat::new()
                .with_dirfd(libc::AT_FDCWD)
                .with_path(PathPtr::from_ptr(path.as_ptr()))
                .with_stat(StatPtr::from_ptr(stat as *const libc::stat))
                .with_flags(AtFlags::empty()),
        )
    }

    fn statx(path: &CString, statx: &reverie::syscalls::linux_abi::Statx) -> Syscall {
        Syscall::Statx(
            Statx::new()
                .with_dirfd(libc::AT_FDCWD)
                .with_path(PathPtr::from_ptr(path.as_ptr()))
                .with_flags(AtFlags::empty())
                .with_mask(StatxMask::STATX_BASIC_STATS)
                .with_statx(StatxPtr::from_ptr(
                    statx as *const reverie::syscalls::linux_abi::Statx,
                )),
        )
    }

    fn assert_no_struct_rendered(line: &str) {
        assert!(!line.contains("st_mode"), "rendered st_mode: {line}");
        assert!(!line.contains("st_size"), "rendered st_size: {line}");
        assert!(
            !line.contains(&SENTINEL.to_string()),
            "rendered the unwritten sentinel: {line}"
        );
    }

    #[test]
    fn failed_newfstatat_renders_pointer_and_errno_but_not_the_buffer() {
        let path = CString::new("/nonexistent/issue-3153").unwrap();
        let stat = sentinel_stat();
        let line = finish_line(&newfstatat(&path, &stat), Err(Errno::ENOENT.into()));

        assert_no_struct_rendered(&line);
        assert!(
            line.contains(&format!("{:p}", &stat as *const libc::stat)),
            "stat pointer missing: {line}"
        );
        assert!(
            line.contains("\"/nonexistent/issue-3153\""),
            "path missing: {line}"
        );
        assert!(line.contains("ENOENT"), "errno missing: {line}");
    }

    #[test]
    fn successful_newfstatat_still_renders_the_buffer() {
        let path = CString::new("/dev/null").unwrap();
        let stat = sentinel_stat();
        let line = finish_line(&newfstatat(&path, &stat), Ok(0));

        assert!(
            line.contains(&format!(
                "{:p} -> {{st_mode=SFlag(S_IFREG) | 0644, st_size={}, ...}}",
                &stat as *const libc::stat, SENTINEL
            )),
            "stat struct missing: {line}"
        );
    }

    #[test]
    fn failed_statx_renders_pointer_and_errno_but_not_the_buffer() {
        let path = CString::new("/nonexistent/issue-3153").unwrap();
        let buf = sentinel_statx();
        let line = finish_line(&statx(&path, &buf), Err(Errno::ENOENT.into()));

        assert_no_struct_rendered(&line);
        assert!(
            line.contains(&format!(
                "{:p}",
                &buf as *const reverie::syscalls::linux_abi::Statx
            )),
            "statx pointer missing: {line}"
        );
        assert!(line.contains("ENOENT"), "errno missing: {line}");
    }

    #[test]
    fn successful_statx_still_renders_the_buffer() {
        let path = CString::new("/dev/null").unwrap();
        let buf = sentinel_statx();
        let line = finish_line(&statx(&path, &buf), Ok(0));

        assert!(
            line.contains(&format!(
                "{:p} -> {{st_mode=SFlag(S_IFREG) | 0644, st_size={}, ...}}",
                &buf as *const reverie::syscalls::linux_abi::Statx, SENTINEL
            )),
            "statx struct missing: {line}"
        );
    }

    #[test]
    fn failed_clock_gettime_does_not_render_the_timespec() {
        let tp = Timespec {
            tv_sec: SENTINEL,
            tv_nsec: 0,
        };
        let call = Syscall::ClockGettime(
            ClockGettime::new()
                .with_clockid(ClockId::CLOCK_MONOTONIC)
                .with_tp(Some(TimespecMutPtr(
                    AddrMut::from_ptr(&tp as *const Timespec).unwrap(),
                ))),
        );

        let failed = finish_line(&call, Err(Errno::EINVAL.into()));
        assert!(!failed.contains("tv_sec"), "rendered tv_sec: {failed}");
        assert!(
            failed.contains(&format!("{:p}", &tp as *const Timespec)),
            "tp pointer missing: {failed}"
        );
        assert!(failed.contains("EINVAL"), "errno missing: {failed}");

        let succeeded = finish_line(&call, Ok(0));
        assert!(
            succeeded.contains(&format!("tv_sec: {SENTINEL}")),
            "timespec missing on success: {succeeded}"
        );
    }

    /// EFAULT is also the error of a copy-out that faulted part way, after
    /// `copy_to_user()` stored a prefix the guest can read, so it must keep
    /// the buffer rendered for every allowlisted syscall.
    #[test]
    fn efault_failures_still_render_a_possible_partial_copy() {
        let path = CString::new("/dev/null").unwrap();
        let stat = sentinel_stat();
        let line = finish_line(&newfstatat(&path, &stat), Err(Errno::EFAULT.into()));
        assert!(
            line.contains(&format!(
                "{:p} -> {{st_mode=SFlag(S_IFREG) | 0644, st_size={}, ...}}",
                &stat as *const libc::stat, SENTINEL
            )),
            "partial stat copy hidden on EFAULT: {line}"
        );
        assert!(line.contains("EFAULT"), "errno missing: {line}");

        let buf = sentinel_statx();
        let line = finish_line(&statx(&path, &buf), Err(Errno::EFAULT.into()));
        assert!(
            line.contains(&format!(
                "{:p} -> {{st_mode=SFlag(S_IFREG) | 0644, st_size={}, ...}}",
                &buf as *const reverie::syscalls::linux_abi::Statx, SENTINEL
            )),
            "partial statx copy hidden on EFAULT: {line}"
        );

        let tp = Timespec {
            tv_sec: SENTINEL,
            tv_nsec: 0,
        };
        let call = Syscall::ClockGettime(
            ClockGettime::new()
                .with_clockid(ClockId::CLOCK_MONOTONIC)
                .with_tp(Some(TimespecMutPtr(
                    AddrMut::from_ptr(&tp as *const Timespec).unwrap(),
                ))),
        );
        let line = finish_line(&call, Err(Errno::EFAULT.into()));
        assert!(
            line.contains(&format!("tv_sec: {SENTINEL}")),
            "partial timespec copy hidden on EFAULT: {line}"
        );
    }

    /// A posthook anchor fires on a value or a final guest errno, `EINTR`
    /// included; an internal restart code is refused; a tool error and an
    /// entry with no posthook anchor make no request
    /// (https://github.com/rrnewton/hermit/issues/3929).
    #[test]
    fn a_posthook_checkpoint_fires_only_on_a_final_result() {
        let anchors = || vec!["p".to_owned()];
        let fires = |result: Result<i64, Error>| {
            matches!(
                posthook_checkpoint(9, anchors(), &result),
                Some(ResourceID::HappensBeforeSyscallCheckpoint { count: 9, anchors })
                    if anchors == ["p"]
            )
        };
        assert!(fires(Ok(0)));
        assert!(fires(Ok(6)));
        for errno in [Errno::EINTR, Errno::EAGAIN, Errno::EBADF, Errno::EFAULT] {
            assert!(fires(Err(errno.into())), "{errno}");
        }
        for errno in [
            Errno::ERESTARTSYS,
            Errno::ERESTARTNOINTR,
            Errno::ERESTARTNOHAND,
            Errno::ERESTART_RESTARTBLOCK,
        ] {
            match posthook_checkpoint(9, anchors(), &Err(errno.into())) {
                Some(ResourceID::HappensBeforePosthookInterrupted {
                    count: 9,
                    anchors,
                    code,
                }) => {
                    assert_eq!(anchors, ["p"]);
                    assert_eq!(Some(code.as_str()), errno.name());
                }
                other => panic!("{errno}: {other:?}"),
            }
        }
        assert!(
            posthook_checkpoint(9, anchors(), &Err(Error::Tool(anyhow::anyhow!("tool")))).is_none()
        );
        assert!(posthook_checkpoint(9, Vec::new(), &Ok(0)).is_none());
        assert!(posthook_checkpoint(9, Vec::new(), &Err(Errno::ERESTARTSYS.into())).is_none());
    }

    /// A tool error is not the syscall's result and proves nothing about the
    /// buffer, so only a guest errno other than EFAULT hides it.
    #[test]
    fn only_non_efault_guest_errnos_prove_the_buffer_unwritten() {
        for errno in [Errno::ENOENT, Errno::EINVAL, Errno::EBADF, Errno::ENOMEM] {
            assert!(failure_proves_outputs_unwritten(&Err(errno.into())));
        }
        assert!(!failure_proves_outputs_unwritten(
            &Err(Errno::EFAULT.into())
        ));
        assert!(!failure_proves_outputs_unwritten(&Ok(0)));
        assert!(!failure_proves_outputs_unwritten(&Err(Error::Tool(
            anyhow::anyhow!("tool failure")
        ))));

        let path = CString::new("/dev/null").unwrap();
        let stat = sentinel_stat();
        let line = finish_line(
            &newfstatat(&path, &stat),
            Err(Error::Tool(anyhow::anyhow!("tool failure"))),
        );
        assert!(
            line.contains(&format!("st_size={SENTINEL}")),
            "buffer hidden on a tool error: {line}"
        );
    }

    /// `gettimeofday` stores `tv` before it can fail with `EFAULT` on a bad
    /// `tz`, so a failed call can carry a kernel-written output. It must stay
    /// rendered: suppressing it would hide real evidence from DETLOG.
    #[test]
    fn failed_gettimeofday_still_renders_the_timeval() {
        let tv = Timeval {
            tv_sec: SENTINEL,
            tv_usec: 0,
        };
        let call = Syscall::Gettimeofday(
            Gettimeofday::new()
                .with_tv(Some(TimevalMutPtr(
                    AddrMut::from_ptr(&tv as *const Timeval).unwrap(),
                )))
                .with_tz(None),
        );

        let line = finish_line(&call, Err(Errno::EFAULT.into()));
        assert!(
            line.contains(&format!("tv_sec: {SENTINEL}")),
            "kernel-written timeval hidden on failure: {line}"
        );
        assert!(line.contains("EFAULT"), "errno missing: {line}");
    }

    /// `fstat` never renders its buffer (T136880615); the result must not
    /// change that in either direction.
    #[test]
    fn fstat_never_renders_the_buffer() {
        let stat = sentinel_stat();
        let call = Syscall::Fstat(
            reverie::syscalls::Fstat::new()
                .with_fd(3)
                .with_stat(StatPtr::from_ptr(&stat as *const libc::stat)),
        );
        for result in [Ok(0), Err(Errno::EBADF.into())] {
            assert_no_struct_rendered(&finish_line(&call, result));
        }
    }
}
